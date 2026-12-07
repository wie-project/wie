//! NEON (128-bit, 4-lane) helpers for the triangle span loop.
//!
//! The scalar span loop in `raster.rs` evaluates, per pixel: three edge
//! functions, the top-left inside test, the barycentric weights, and (per
//! interpolated attribute) a perspective-correct lerp. On a span those are
//! the same formula applied to 4 consecutive pixel centers, so the vector
//! form processes 4 pixels per step with one lane per pixel.
//!
//! **Bit-exactness contract.** Every lane computes the *same operation
//! sequence in the same order* as the scalar code: plain `vmul`/`vadd`/
//! `vsub`/`vdiv` (never `vfma` — Rust never contracts scalar float ops, and
//! a fused multiply-add would round differently), and IEEE `vdiv`, which
//! matches the scalar `fdiv` exactly. Lanes whose weights a pixel would
//! never use (outside, depth-failed, `iw == 0`) still compute garbage —
//! division by zero and NaN propagation are defined, non-trapping behaviors
//! on aarch64 — discarded through the caller's lane masks. `pack_colors4`
//! reproduces `color::pack_rgba_unit` lane-for-lane, including its NaN → 0
//! byte and its clamp-input-then-scale order.
//!
//! Only value-in/value-out intrinsics live here; every framebuffer load and
//! store stays in safe code in `raster.rs` (and in `fragment.rs` for the
//! per-lane shader/texture tails). Non-aarch64 targets never compile this
//! module — `raster.rs` falls back to the scalar walker, which produces the
//! same pixels by construction.

/// One 4-pixel span chunk: lane `k` is pixel `px0 + k`.
#[derive(Debug, Clone, Copy)]
pub(super) struct SpanChunk {
    /// Bit `k`: pixel `k` passes all three edge tests.
    pub inside: u32,
    /// Bit `k`: pixel `k` passes the depth compare (all set when the depth
    /// test is disabled).
    pub depth_pass: u32,
    /// Interpolated depth per lane (the scalar `interp(a.z, b.z, c.z)`).
    pub z: [f32; 4],
    /// Barycentric weights per lane (`e_bc/sum`, `e_ca/sum`, `e_ab/sum`).
    pub wa: [f32; 4],
    pub wb: [f32; 4],
    pub wc: [f32; 4],
    /// Perspective-correction denominator per lane.
    pub iw: [f32; 4],
}

/// Perspective-correct interpolation of one attribute across the chunk —
/// the vector form of the scalar `interp` closure.
///
/// # Safety
/// Pure-value NEON arithmetic (NEON is baseline on aarch64); no memory
/// access.
#[cfg(target_arch = "aarch64")]
#[expect(unsafe_code)]
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
unsafe fn interp_lane(
    wa: std::arch::aarch64::float32x4_t,
    wb: std::arch::aarch64::float32x4_t,
    wc: std::arch::aarch64::float32x4_t,
    ia: f32,
    ib: f32,
    ic: f32,
    attr_a: f32,
    attr_b: f32,
    attr_c: f32,
    iw: std::arch::aarch64::float32x4_t,
) -> std::arch::aarch64::float32x4_t {
    use std::arch::aarch64::{
        vaddq_f32, vbslq_f32, vceqq_f32, vdivq_f32, vdupq_n_f32, vmulq_f32, vmvnq_u32,
    };
    // Pure-value NEON arithmetic; no memory access.
    {
        let attr_a_vec = vdupq_n_f32(attr_a);
        let attr_b_vec = vdupq_n_f32(attr_b);
        let attr_c_vec = vdupq_n_f32(attr_c);
        // Scalar order: (wa·attr_a)·ia + (wb·attr_b)·ib + (wc·attr_c)·ic.
        let weighted_a = vmulq_f32(wa, attr_a_vec);
        let weighted_b = vmulq_f32(wb, attr_b_vec);
        let weighted_c = vmulq_f32(wc, attr_c_vec);
        let num = vaddq_f32(
            vaddq_f32(
                vmulq_f32(weighted_a, vdupq_n_f32(ia)),
                vmulq_f32(weighted_b, vdupq_n_f32(ib)),
            ),
            vmulq_f32(weighted_c, vdupq_n_f32(ic)),
        );
        // The affine fallback skips the 1/w terms entirely.
        let affine = vaddq_f32(vaddq_f32(weighted_a, weighted_b), weighted_c);
        let persp_value = vdivq_f32(num, iw);
        let iw_nonzero = vmvnq_u32(vceqq_f32(iw, vdupq_n_f32(0.0)));
        vbslq_f32(iw_nonzero, persp_value, affine)
    }
}

/// Convert a per-lane `0x00000000 / 0xFFFFFFFF` mask vector to a lane
/// bitmask (bit `k` = lane `k`).
#[cfg(target_arch = "aarch64")]
#[expect(unsafe_code)]
#[target_feature(enable = "neon")]
unsafe fn mask_to_bits(mask: std::arch::aarch64::uint32x4_t) -> u32 {
    use std::arch::aarch64::vgetq_lane_u32;
    // Pure-value NEON arithmetic; no memory access.
    {
        (u32::from(vgetq_lane_u32(mask, 0) != 0))
            | (u32::from(vgetq_lane_u32(mask, 1) != 0) << 1)
            | (u32::from(vgetq_lane_u32(mask, 2) != 0) << 2)
            | (u32::from(vgetq_lane_u32(mask, 3) != 0) << 3)
    }
}

/// Store a vector to a fixed-size array (lane `k` → `dst[k]`).
#[cfg(target_arch = "aarch64")]
#[expect(unsafe_code)]
#[target_feature(enable = "neon")]
unsafe fn lanes_to_array(lanes: std::arch::aarch64::float32x4_t) -> [f32; 4] {
    use std::arch::aarch64::vgetq_lane_f32;
    // Pure-value NEON arithmetic; no memory access.
    {
        [
            vgetq_lane_f32(lanes, 0),
            vgetq_lane_f32(lanes, 1),
            vgetq_lane_f32(lanes, 2),
            vgetq_lane_f32(lanes, 3),
        ]
    }
}

/// `e > 0 || (e == 0 && top_or_left)` per lane (`fragment::edge_inside`).
#[cfg(target_arch = "aarch64")]
#[expect(unsafe_code)]
#[target_feature(enable = "neon")]
unsafe fn edge_inside_mask(
    e: std::arch::aarch64::float32x4_t,
    top_left: std::arch::aarch64::uint32x4_t,
) -> std::arch::aarch64::uint32x4_t {
    use std::arch::aarch64::{vandq_u32, vceqq_f32, vcgtq_f32, vdupq_n_f32, vorrq_u32};
    // Pure-value NEON arithmetic; no memory access.
    {
        let gt = vcgtq_f32(e, vdupq_n_f32(0.0));
        let eq_tl = vandq_u32(vceqq_f32(e, vdupq_n_f32(0.0)), top_left);
        vorrq_u32(gt, eq_tl)
    }
}

/// Evaluate one 4-pixel chunk of a span: edge functions, inside mask,
/// barycentric weights, the interpolated z, and the depth compare.
///
/// `existing` carries the 4 depth-buffer values at the chunk's indices
/// (loaded by the caller; ignored when `depth_test` is false).
///
/// # Safety
/// NEON is baseline on aarch64; the only memory read is through the
/// caller-provided `existing` slice reference.
#[cfg(target_arch = "aarch64")]
#[expect(unsafe_code)]
#[target_feature(enable = "neon")]
pub(super) unsafe fn span_chunk(
    span: &super::raster::SpanParams,
    px0: i32,
    cy: f32,
    existing: &[f32; 4],
    depth_test: bool,
    depth_func: u32,
) -> SpanChunk {
    use super::{GL_EQUAL, GL_GEQUAL, GL_GREATER, GL_LEQUAL, GL_LESS, GL_NEVER, GL_NOTEQUAL};
    use std::arch::aarch64::{
        vaddq_f32, vandq_u32, vceqq_f32, vcgeq_f32, vcgtq_f32, vcleq_f32, vcltq_f32, vdivq_f32,
        vdupq_n_f32, vdupq_n_u32, vld1q_f32, vmulq_f32, vmvnq_u32, vsubq_f32,
    };
    // SAFETY: pure-value NEON arithmetic plus one read through the valid
    // `existing` slice reference.
    unsafe {
        // Pixel centers (px0+0.5 .. px0+3.5) — integer-valued adds stay
        // exact, so each lane equals the scalar `(px as f32) + 0.5`.
        let center_offsets = vld1q_f32(const { &[0.5_f32, 1.5, 2.5, 3.5] }.as_ptr());
        let cx = vaddq_f32(vdupq_n_f32(px0 as f32), center_offsets);
        let y_delta_a = vdupq_n_f32(cy - span.a.y);
        let y_delta_b = vdupq_n_f32(cy - span.b.y);
        let y_delta_c = vdupq_n_f32(cy - span.c.y);
        let x_delta_a = vsubq_f32(cx, vdupq_n_f32(span.a.x));
        let x_delta_b = vsubq_f32(cx, vdupq_n_f32(span.b.x));
        let x_delta_c = vsubq_f32(cx, vdupq_n_f32(span.c.x));
        // Scalar form: (dx·(cy − vy)) − (dy·(cx − vx)) per edge.
        let e_ab = vsubq_f32(
            vmulq_f32(vdupq_n_f32(span.dx_ab), y_delta_a),
            vmulq_f32(vdupq_n_f32(span.dy_ab), x_delta_a),
        );
        let e_bc = vsubq_f32(
            vmulq_f32(vdupq_n_f32(span.dx_bc), y_delta_b),
            vmulq_f32(vdupq_n_f32(span.dy_bc), x_delta_b),
        );
        let e_ca = vsubq_f32(
            vmulq_f32(vdupq_n_f32(span.dx_ca), y_delta_c),
            vmulq_f32(vdupq_n_f32(span.dy_ca), x_delta_c),
        );
        // Top-left rule: `e > 0 || (e == 0 && top_or_left)`.
        let inside = vandq_u32(
            vandq_u32(
                edge_inside_mask(e_ab, vdupq_n_u32(u32::from(span.tl_ab))),
                edge_inside_mask(e_bc, vdupq_n_u32(u32::from(span.tl_bc))),
            ),
            edge_inside_mask(e_ca, vdupq_n_u32(u32::from(span.tl_ca))),
        );
        // sum = 2·area — constant per triangle and non-zero (degenerate
        // triangles return before the span walk), so no zero-divide guard
        // is needed; garbage lanes are masked off through `inside`.
        let sum = vaddq_f32(vaddq_f32(e_ab, e_bc), e_ca);
        let wa = vdivq_f32(e_bc, sum);
        let wb = vdivq_f32(e_ca, sum);
        let wc = vdivq_f32(e_ab, sum);
        let ia = vdupq_n_f32(span.ia);
        let ib = vdupq_n_f32(span.ib);
        let ic = vdupq_n_f32(span.ic);
        let iw = vaddq_f32(
            vaddq_f32(vmulq_f32(wa, ia), vmulq_f32(wb, ib)),
            vmulq_f32(wc, ic),
        );
        let z_vec = interp_lane(
            wa, wb, wc, span.ia, span.ib, span.ic, span.a.z, span.b.z, span.c.z, iw,
        );
        // Depth compare per lane, matching `fragment::depth_pass` (NaN
        // compares behave identically: only NOTEQUAL passes, like `!=`).
        let depth_pass = if !depth_test {
            0xF
        } else {
            let existing_vec = vld1q_f32(existing.as_ptr());
            let pass_mask = match depth_func {
                GL_NEVER => vdupq_n_u32(0),
                GL_EQUAL => vceqq_f32(z_vec, existing_vec),
                GL_NOTEQUAL => vmvnq_u32(vceqq_f32(z_vec, existing_vec)),
                GL_LESS => vcltq_f32(z_vec, existing_vec),
                GL_LEQUAL => vcleq_f32(z_vec, existing_vec),
                GL_GREATER => vcgtq_f32(z_vec, existing_vec),
                GL_GEQUAL => vcgeq_f32(z_vec, existing_vec),
                // GL_ALWAYS and unknown funcs always pass.
                _ => vdupq_n_u32(u32::MAX),
            };
            mask_to_bits(pass_mask)
        };
        SpanChunk {
            inside: mask_to_bits(inside),
            depth_pass,
            z: lanes_to_array(z_vec),
            wa: lanes_to_array(wa),
            wb: lanes_to_array(wb),
            wc: lanes_to_array(wc),
            iw: lanes_to_array(iw),
        }
    }
}

/// Perspective-correct interpolation of one attribute across the chunk —
/// the public form of [`interp_lane`] for callers outside this module.
///
/// # Safety
/// Pure-value NEON arithmetic; the only memory reads are through the
/// caller-provided array references.
#[cfg(target_arch = "aarch64")]
#[expect(unsafe_code)]
#[target_feature(enable = "neon")]
pub(super) unsafe fn interp_attr4(
    span: &super::raster::SpanParams,
    chunk: &SpanChunk,
    attr_a: f32,
    attr_b: f32,
    attr_c: f32,
) -> [f32; 4] {
    use std::arch::aarch64::vld1q_f32;
    // SAFETY: reads through valid 4-element array references held by the
    // caller.
    unsafe {
        let wa = vld1q_f32(chunk.wa.as_ptr());
        let wb = vld1q_f32(chunk.wb.as_ptr());
        let wc = vld1q_f32(chunk.wc.as_ptr());
        let iw = vld1q_f32(chunk.iw.as_ptr());
        lanes_to_array(interp_lane(
            wa, wb, wc, span.ia, span.ib, span.ic, attr_a, attr_b, attr_c, iw,
        ))
    }
}

/// Pack 4 RGBA (0..1) lanes into `0xAARRGGBB` — the lane-wise form of
/// `color::pack_rgba_unit`, bit-exact per lane including its NaN → 0 byte
/// and its clamp-input-then-scale order.
///
/// # Safety
/// Pure-value NEON arithmetic; the only memory reads are through the
/// caller-provided array references.
#[cfg(target_arch = "aarch64")]
#[expect(unsafe_code)]
#[target_feature(enable = "neon")]
pub(super) unsafe fn pack_colors4(
    r: &[f32; 4],
    g: &[f32; 4],
    b: &[f32; 4],
    a: &[f32; 4],
) -> [u32; 4] {
    use std::arch::aarch64::{
        vbslq_f32, vceqq_f32, vcgtq_f32, vcltq_f32, vcvtq_s32_f32, vdupq_n_f32, vgetq_lane_u32,
        vld1q_f32, vmulq_f32, vmvnq_u32, vorrq_u32, vreinterpretq_u32_s32, vrndaq_f32, vshlq_n_u32,
    };
    // SAFETY: reads through valid 4-element array references held by the
    // caller; the rest is pure-value NEON arithmetic.
    unsafe {
        // Scalar channel: (v.clamp(0.0, 1.0) * 255.0).round() as i32 → u8.
        // NaN lanes: scalar clamp yields NaN and `NaN as i32` saturates to
        // 0, so a NaN lane must end as 0 — the NaN override below pins that.
        let clamp255 = |channel_ptr: *const f32| {
            let channel_lanes = vld1q_f32(channel_ptr);
            // hi clamp: v < 1 ? v : 1 (a NaN lane falls through to 1 and is
            // overridden to 0 below, matching the scalar NaN → 0 byte).
            let hi = vbslq_f32(
                vcltq_f32(channel_lanes, vdupq_n_f32(1.0)),
                channel_lanes,
                vdupq_n_f32(1.0),
            );
            // lo clamp: v > 0 ? v : 0 (−0.0 → +0.0; same byte).
            let lo = vbslq_f32(vcgtq_f32(hi, vdupq_n_f32(0.0)), hi, vdupq_n_f32(0.0));
            let nan = vmvnq_u32(vceqq_f32(channel_lanes, channel_lanes));
            vbslq_f32(nan, vdupq_n_f32(0.0), lo)
        };
        // round (half away from zero) then the saturating `as i32` (FCVTS:
        // NaN → 0, out-of-range saturates — identical to Rust's float→int
        // cast over the clamped 0..=255 range).
        let scale = |channel_lanes: std::arch::aarch64::float32x4_t| {
            vcvtq_s32_f32(vrndaq_f32(vmulq_f32(channel_lanes, vdupq_n_f32(255.0))))
        };
        let r_bits = vreinterpretq_u32_s32(scale(clamp255(r.as_ptr())));
        let g_bits = vreinterpretq_u32_s32(scale(clamp255(g.as_ptr())));
        let b_bits = vreinterpretq_u32_s32(scale(clamp255(b.as_ptr())));
        let a_bits = vreinterpretq_u32_s32(scale(clamp255(a.as_ptr())));
        // (a << 24) | (r << 16) | (g << 8) | b, lane-wise.
        let packed = vorrq_u32(
            vorrq_u32(vshlq_n_u32(a_bits, 24), vshlq_n_u32(r_bits, 16)),
            vorrq_u32(vshlq_n_u32(g_bits, 8), b_bits),
        );
        [
            vgetq_lane_u32(packed, 0),
            vgetq_lane_u32(packed, 1),
            vgetq_lane_u32(packed, 2),
            vgetq_lane_u32(packed, 3),
        ]
    }
}
