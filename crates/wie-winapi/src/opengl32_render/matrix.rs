// ── Matrix construction (GL column-major conventions) ───────────────────
//
// The standard GL projection/transform matrices as `Mat4` arrays. GL's
// column-major storage feeds the shared `d3d9_render` helpers unchanged (see
// the module doc on the transform conventions).

use super::*;

// ── Matrix construction (GL column-major conventions) ───────────────────

/// `glOrtho(l, r, b, t, n, f)` — maps NDC z to [-1, 1] (GL convention; the
/// viewport stage re-maps to the [0, 1] depth range).
#[must_use]
pub(super) fn ortho_matrix(l: f32, r: f32, b: f32, t: f32, n: f32, f: f32) -> Mat4 {
    let width = r - l;
    let height = t - b;
    let depth_range = f - n;
    if width == 0.0 || height == 0.0 || depth_range == 0.0 {
        return IDENTITY;
    }
    let mut m = IDENTITY;
    m[0] = 2.0 / width;
    m[5] = 2.0 / height;
    m[10] = -2.0 / depth_range;
    m[12] = -(r + l) / width;
    m[13] = -(t + b) / height;
    m[14] = -(f + n) / depth_range;
    m
}

/// `glFrustum(l, r, b, t, n, f)`.
#[must_use]
pub(super) fn frustum_matrix(l: f32, r: f32, b: f32, t: f32, n: f32, f: f32) -> Mat4 {
    let width = r - l;
    let height = t - b;
    let depth_range = f - n;
    if width == 0.0 || height == 0.0 || depth_range == 0.0 || n == 0.0 {
        return IDENTITY;
    }
    let mut m = [0.0_f32; 16];
    m[0] = 2.0 * n / width;
    m[5] = 2.0 * n / height;
    m[8] = (r + l) / width;
    m[9] = (t + b) / height;
    m[10] = -(f + n) / depth_range;
    m[11] = -1.0;
    m[14] = -2.0 * f * n / depth_range;
    m
}

/// `glTranslatef(x, y, z)`.
#[must_use]
pub(super) fn translate_matrix(x: f32, y: f32, z: f32) -> Mat4 {
    let mut m = IDENTITY;
    m[12] = x;
    m[13] = y;
    m[14] = z;
    m
}

/// `glScalef(x, y, z)`.
#[must_use]
pub(super) fn scale_matrix(x: f32, y: f32, z: f32) -> Mat4 {
    let mut m = IDENTITY;
    m[0] = x;
    m[5] = y;
    m[10] = z;
    m
}

/// `glRotatef(angle, x, y, z)` — axis-angle rotation, `angle` in degrees.
#[must_use]
pub(super) fn rotate_matrix(angle: f32, x: f32, y: f32, z: f32) -> Mat4 {
    let axis_len_sq = x * x + y * y + z * z;
    if axis_len_sq < 1.0e-8 {
        // Zero axis: GL leaves the matrix undefined; identity is the safe
        // choice.
        return IDENTITY;
    }
    let inv_len = 1.0 / axis_len_sq.sqrt();
    let (x, y, z) = (x * inv_len, y * inv_len, z * inv_len);
    let rad = angle.to_radians();
    let cos_theta = rad.cos();
    let sin_theta = rad.sin();
    let one_minus_cos = 1.0 - cos_theta;
    let mut m = [0.0_f32; 16];
    m[0] = cos_theta + x * x * one_minus_cos;
    m[1] = x * y * one_minus_cos + z * sin_theta;
    m[2] = x * z * one_minus_cos - y * sin_theta;
    m[4] = x * y * one_minus_cos - z * sin_theta;
    m[5] = cos_theta + y * y * one_minus_cos;
    m[6] = y * z * one_minus_cos + x * sin_theta;
    m[8] = x * z * one_minus_cos + y * sin_theta;
    m[9] = y * z * one_minus_cos - x * sin_theta;
    m[10] = cos_theta + z * z * one_minus_cos;
    m[15] = 1.0;
    m
}
