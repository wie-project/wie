// ── Texture sampling ────────────────────────────────────────────────────
//
// The texel fetch + filter helpers used by the fragment stage and the
// rasterizers. Pure host-side: textures are stored top-down in
// `0xAARRGGBB`, and GL's bottom-up upload rows are flipped at upload time.

use super::*;

// ── Texture sampling ────────────────────────────────────────────────────

/// Resolve a texel coordinate measured from the bottom/left (GL `(0,0)` =
/// the first upload row) to a top-down row / column index, honoring the wrap.
#[must_use]
fn address_index(coord: i32, size: u32, wrap_enabled: bool) -> i32 {
    let size_i = i32::try_from(size).unwrap_or(1).max(1);
    if wrap_enabled {
        ((coord % size_i) + size_i) % size_i
    } else {
        coord.clamp(0, size_i - 1)
    }
}

/// Fetch one texel (`0xAARRGGBB`) at bottom-left-origin integer coords.
#[must_use]
fn texel_at(tex: &TextureObject, x: i32, y: i32) -> u32 {
    let w = usize::try_from(tex.width).unwrap_or(0);
    let h_i = i32::try_from(tex.height).unwrap_or(0).max(1);
    let row = (h_i - 1 - y).max(0);
    let index = usize::try_from(row)
        .unwrap_or(0)
        .saturating_mul(w)
        .saturating_add(usize::try_from(x.max(0)).unwrap_or(0));
    tex.pixels.get(index).copied().unwrap_or(0)
}

/// Sample `(u, v)` with the `GL_NEAREST` filter.
#[must_use]
fn sample_nearest(tex: &TextureObject, u: f32, v: f32) -> u32 {
    let repeat_s = tex.wrap_s == GL_REPEAT;
    let repeat_t = tex.wrap_t == GL_REPEAT;
    let x = address_index((u * tex.width as f32).floor() as i32, tex.width, repeat_s);
    let y = address_index((v * tex.height as f32).floor() as i32, tex.height, repeat_t);
    texel_at(tex, x, y)
}

/// Sample `(u, v)` with bilinear interpolation (`GL_LINEAR`).
#[must_use]
fn sample_linear(tex: &TextureObject, u: f32, v: f32) -> u32 {
    let repeat_s = tex.wrap_s == GL_REPEAT;
    let repeat_t = tex.wrap_t == GL_REPEAT;
    let xf = u * tex.width as f32 - 0.5;
    let yf = v * tex.height as f32 - 0.5;
    let x0 = xf.floor() as i32;
    let y0 = yf.floor() as i32;
    let frac_x = xf - x0 as f32;
    let frac_y = yf - y0 as f32;
    let ix0 = address_index(x0, tex.width, repeat_s);
    let ix1 = address_index(x0 + 1, tex.width, repeat_s);
    let iy0 = address_index(y0, tex.height, repeat_t);
    let iy1 = address_index(y0 + 1, tex.height, repeat_t);
    let t00 = texel_at(tex, ix0, iy0);
    let t10 = texel_at(tex, ix1, iy0);
    let t01 = texel_at(tex, ix0, iy1);
    let t11 = texel_at(tex, ix1, iy1);
    let mix = |from: u8, to: u8, frac: f32| {
        let from = f32::from(from);
        let to = f32::from(to);
        (from + (to - from) * frac).round() as u8
    };
    let channel = |t: u32, shift: u32| u8::try_from((t >> shift) & 0xFF).unwrap_or(0);
    let top_r = mix(channel(t00, 16), channel(t10, 16), frac_x);
    let top_g = mix(channel(t00, 8), channel(t10, 8), frac_x);
    let top_b = mix(channel(t00, 0), channel(t10, 0), frac_x);
    let top_a = mix(channel(t00, 24), channel(t10, 24), frac_x);
    let bot_r = mix(channel(t01, 16), channel(t11, 16), frac_x);
    let bot_g = mix(channel(t01, 8), channel(t11, 8), frac_x);
    let bot_b = mix(channel(t01, 0), channel(t11, 0), frac_x);
    let bot_a = mix(channel(t01, 24), channel(t11, 24), frac_x);
    let r = mix(top_r, bot_r, frac_y);
    let g = mix(top_g, bot_g, frac_y);
    let b = mix(top_b, bot_b, frac_y);
    let a = mix(top_a, bot_a, frac_y);
    (u32::from(a) << 24) | (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)
}

/// Sample a texel as RGBA (0..1), `linear` selects the filter.
#[must_use]
pub(super) fn sample_texel(tex: &TextureObject, u: f32, v: f32, linear: bool) -> [f32; 4] {
    let t = if linear {
        sample_linear(tex, u, v)
    } else {
        sample_nearest(tex, u, v)
    };
    unpack_color(t)
}

/// The texel footprint (texels-per-pixel) of a triangle's uv field — selects
/// the magnification filter when ≤ 1 and the minification filter otherwise.
#[must_use]
pub(super) fn texel_footprint(
    tex: &TextureObject,
    vert_a: ScreenVertex,
    vert_b: ScreenVertex,
    vert_c: ScreenVertex,
    area: f32,
) -> f32 {
    let area_abs = area.abs();
    if area_abs <= 1.0e-6 {
        return 1.0;
    }
    let du_dx = (vert_a.u * (vert_c.y - vert_b.y)
        + vert_b.u * (vert_a.y - vert_c.y)
        + vert_c.u * (vert_b.y - vert_a.y))
        / area_abs;
    let dv_dy = (vert_a.v * (vert_b.x - vert_c.x)
        + vert_b.v * (vert_c.x - vert_a.x)
        + vert_c.v * (vert_a.x - vert_b.x))
        / area_abs;
    (du_dx.abs() * tex.width as f32)
        .max(dv_dy.abs() * tex.height as f32)
        .max(1.0)
}
