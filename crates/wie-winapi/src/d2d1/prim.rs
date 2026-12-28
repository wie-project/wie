//! The types a `d2d1.dll` call speaks in: points, rectangles, matrices and
//! colours, their guest memory layouts, and the readers that pull them out of a
//! call's registers and out-parameters.
//!
//! Kept apart from [`super`] so the interface ids, the object table and the
//! twelve exports read as one page; everything here is a value type with no
//! dispatch in it.

use anyhow::{Context, Result};
use wie_cpu::CpuEngine;

use crate::guest_memory::{read_bytes, write_bytes};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

use super::S_OK;

// ── geometry and colour primitives ─────────────────────────────────────────

/// A `D2D1_POINT_2F`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Point {
    pub(crate) x: f32,
    pub(crate) y: f32,
}

impl Point {
    /// `(x, y)`.
    #[must_use]
    pub(crate) const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    /// This point transformed by `matrix`.
    #[must_use]
    pub(crate) fn transform(self, matrix: &Matrix) -> Self {
        Self {
            x: matrix.0[0] * self.x + matrix.0[2] * self.y + matrix.0[4],
            y: matrix.0[1] * self.x + matrix.0[3] * self.y + matrix.0[5],
        }
    }

    /// Distance to `other`.
    #[must_use]
    pub(crate) fn distance(self, other: Self) -> f32 {
        let dx = self.x - other.x;
        let dy = self.y - other.y;
        (dx * dx + dy * dy).sqrt()
    }
}

/// A `D2D1_RECT_F`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Rect {
    pub(crate) left: f32,
    pub(crate) top: f32,
    pub(crate) right: f32,
    pub(crate) bottom: f32,
}

impl Rect {
    /// Width, never negative.
    #[must_use]
    pub(crate) fn width(self) -> f32 {
        (self.right - self.left).max(0.0)
    }

    /// Height, never negative.
    #[must_use]
    pub(crate) fn height(self) -> f32 {
        (self.bottom - self.top).max(0.0)
    }

    /// The smallest rectangle containing both.
    #[must_use]
    pub(crate) fn union(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }
}

/// A `D2D1_MATRIX_3X2_F`: row-major `m11 m12 m21 m22 dx dy`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Matrix(pub(crate) [f32; 6]);

impl Default for Matrix {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl Matrix {
    /// The identity transform.
    pub(crate) const IDENTITY: Self = Self([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);

    /// `self * other` — `other` applied first, then `self`, which is the order a
    /// transform stack composes in.
    #[must_use]
    pub(crate) fn mul(self, other: Self) -> Self {
        let a = self.0;
        let b = other.0;
        Self([
            a[0] * b[0] + a[2] * b[1],
            a[1] * b[0] + a[3] * b[1],
            a[0] * b[2] + a[2] * b[3],
            a[1] * b[2] + a[3] * b[3],
            a[0] * b[4] + a[2] * b[5] + a[4],
            a[1] * b[4] + a[3] * b[5] + a[5],
        ])
    }

    /// The determinant `m11*m22 - m12*m21`.
    #[must_use]
    pub(crate) fn determinant(self) -> f32 {
        self.0[0] * self.0[3] - self.0[1] * self.0[2]
    }

    /// The inverse, or `None` when the matrix is singular (or not finite).
    #[must_use]
    pub(crate) fn inverse(self) -> Option<Self> {
        let determinant = self.determinant();
        if !determinant.is_finite() || determinant.abs() <= f32::MIN_POSITIVE {
            return None;
        }
        let inverse = 1.0 / determinant;
        let [m11, m12, m21, m22, dx, dy] = self.0;
        Some(Self([
            m22 * inverse,
            -m12 * inverse,
            -m21 * inverse,
            m11 * inverse,
            (m21 * dy - m22 * dx) * inverse,
            (m12 * dx - m11 * dy) * inverse,
        ]))
    }

    /// The largest factor this matrix scales a unit vector by — the value
    /// `D2D1ComputeMaximumScaleFactor` reports, and the factor a flattening
    /// tolerance has to be divided by to stay tight in device space.
    #[must_use]
    pub(crate) fn maximum_scale_factor(self) -> f32 {
        // The largest singular value of the 2x2 part, i.e. the square root of
        // the largest eigenvalue of `M * Mᵀ`.
        let [m11, m12, m21, m22, _, _] = self.0;
        let a = m11 * m11 + m12 * m12;
        let b = m11 * m21 + m12 * m22;
        let d = m21 * m21 + m22 * m22;
        let trace = a + d;
        let discriminant = ((a - d) * (a - d) + 4.0 * b * b).max(0.0).sqrt();
        ((trace + discriminant) * 0.5).max(0.0).sqrt()
    }

    /// The translation by `(x, y)`.
    #[must_use]
    pub(crate) const fn translation(x: f32, y: f32) -> Self {
        Self([1.0, 0.0, 0.0, 1.0, x, y])
    }
}

/// A `D2D1_COLOR_F`: straight (non-premultiplied) `r g b a` in `0.0..=1.0`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Color {
    pub(crate) r: f32,
    pub(crate) g: f32,
    pub(crate) b: f32,
    pub(crate) a: f32,
}

impl Color {
    /// Opaque white.
    #[cfg(test)]
    pub(crate) const WHITE: Self = Self {
        r: 1.0,
        g: 1.0,
        b: 1.0,
        a: 1.0,
    };

    /// Transparent black — the identity a clear of `NULL` colour leaves.
    pub(crate) const TRANSPARENT: Self = Self {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 0.0,
    };

    /// A colour from 8-bit straight-alpha channels, for the tests' fixtures.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn from_rgba8(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self {
            r: f32::from(r) / 255.0,
            g: f32::from(g) / 255.0,
            b: f32::from(b) / 255.0,
            a: f32::from(a) / 255.0,
        }
    }

    /// This colour premultiplied and quantised to the `0xAARRGGBB` word the
    /// render-target buffer stores.
    ///
    /// Premultiplied because that is what the compositor needs: `over` is then
    /// one add and one multiply per channel, and the buffer's bytes are already
    /// what `crate::present` expects once the alpha byte is masked away.
    #[must_use]
    pub(crate) fn to_argb(self) -> u32 {
        let alpha = self.a.clamp(0.0, 1.0);
        let channel = |value: f32| {
            let premultiplied = (value.clamp(0.0, 1.0) * alpha * 255.0).round();
            // The clamp above bounds the value, so the cast cannot saturate.
            (premultiplied as u32).min(0xFF)
        };
        (to_byte(alpha) << 24) | (channel(self.r) << 16) | (channel(self.g) << 8) | channel(self.b)
    }

    /// This colour with `factor` (from a brush's opacity) applied to its alpha.
    #[must_use]
    pub(crate) fn scaled_alpha(self, factor: f32) -> Self {
        Self {
            a: (self.a * factor.clamp(0.0, 1.0)).clamp(0.0, 1.0),
            ..self
        }
    }

    /// Linear interpolation towards `other` by `t`, per channel including alpha.
    #[must_use]
    pub(crate) fn lerp(self, other: Self, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        Self {
            r: self.r + (other.r - self.r) * t,
            g: self.g + (other.g - self.g) * t,
            b: self.b + (other.b - self.b) * t,
            a: self.a + (other.a - self.a) * t,
        }
    }
}

/// An 8-bit channel from a `0.0..=1.0` fraction.
fn to_byte(value: f32) -> u32 {
    let rounded = (value.clamp(0.0, 1.0) * 255.0).round();
    (rounded as u32).min(0xFF)
}

// ── guest struct I/O ───────────────────────────────────────────────────────

/// Read `N` consecutive `f32` values at `address`.
pub(crate) fn read_f32s<const N: usize>(
    engine: &mut dyn CpuEngine,
    address: u64,
) -> Result<[f32; N]> {
    if address == 0 {
        return Ok([0.0; N]);
    }
    let mut bytes = vec![0_u8; 4 * N];
    read_bytes(engine, address, &mut bytes).context("guest float array")?;
    let mut values = [0.0_f32; N];
    for (index, slot) in values.iter_mut().enumerate() {
        let start = index * 4;
        let mut word = [0_u8; 4];
        if let Some(slice) = bytes.get(start..start + 4) {
            word.copy_from_slice(slice);
        }
        *slot = f32::from_le_bytes(word);
    }
    Ok(values)
}

/// The little-endian bytes of `values` — the one place a guest `f32` array's
/// layout is written down.
#[cfg(test)]
pub(crate) fn write_f32s_bytes(values: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for value in values {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

/// Write `values` as consecutive little-endian `f32` values at `address`.
pub(crate) fn write_f32s(engine: &mut dyn CpuEngine, address: u64, values: &[f32]) -> Result<()> {
    if address == 0 {
        return Ok(());
    }
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for value in values {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    write_bytes(engine, address, &bytes).context("guest float array write")
}

/// Read a `D2D1_POINT_2F` at `address`.
pub(crate) fn read_point(engine: &mut dyn CpuEngine, address: u64) -> Result<Point> {
    let [x, y] = read_f32s::<2>(engine, address)?;
    Ok(Point { x, y })
}

/// Read a `D2D1_RECT_F` at `address`.
pub(crate) fn read_rect(engine: &mut dyn CpuEngine, address: u64) -> Result<Rect> {
    let [left, top, right, bottom] = read_f32s::<4>(engine, address)?;
    Ok(Rect {
        left,
        top,
        right,
        bottom,
    })
}

/// Read a `D2D1_MATRIX_3X2_F` at `address`.
pub(crate) fn read_matrix(engine: &mut dyn CpuEngine, address: u64) -> Result<Matrix> {
    Ok(Matrix(read_f32s::<6>(engine, address)?))
}

/// Read a `D2D1_COLOR_F` at `address`.
pub(crate) fn read_color(engine: &mut dyn CpuEngine, address: u64) -> Result<Color> {
    let [r, g, b, a] = read_f32s::<4>(engine, address)?;
    Ok(Color { r, g, b, a })
}

/// Write a `D2D1_RECT_F` at `address`.
pub(crate) fn write_rect(engine: &mut dyn CpuEngine, address: u64, rect: Rect) -> Result<()> {
    write_f32s(
        engine,
        address,
        &[rect.left, rect.top, rect.right, rect.bottom],
    )
}

/// Write a `D2D1_POINT_2F` at `address`.
pub(crate) fn write_point(engine: &mut dyn CpuEngine, address: u64, point: Point) -> Result<()> {
    write_f32s(engine, address, &[point.x, point.y])
}

/// Write a `D2D1_MATRIX_3X2_F` at `address`.
pub(crate) fn write_matrix(engine: &mut dyn CpuEngine, address: u64, matrix: Matrix) -> Result<()> {
    write_f32s(engine, address, &matrix.0)
}

/// Write a `D2D1_COLOR_F` at `address`.
pub(crate) fn write_color(engine: &mut dyn CpuEngine, address: u64, color: Color) -> Result<()> {
    write_f32s(engine, address, &[color.r, color.g, color.b, color.a])
}

// ── argument-shaped guest readers ──────────────────────────────────────────
//
// A handler needs the *value* an argument points at, and the borrow of the
// engine that reads it must not overlap the borrow that fetches the pointer.
// One helper per shape keeps every call site to a single statement.

/// The `D2D1_POINT_2F` passed by value as argument `index`: a structure of 8
/// bytes travels in an integer register, `x` in the low half.
pub(crate) fn point_arg(ctx: &mut HandlerContext<'_>, index: usize) -> Result<Point> {
    let raw = ptr_arg(ctx, index)?;
    let half = |bits: u64| f32::from_bits((bits & u64::from(u32::MAX)) as u32);
    Ok(Point::new(half(raw), half(raw >> 32)))
}

/// The `D2D1_RECT_F` at argument `index`.
pub(crate) fn rect_arg(ctx: &mut HandlerContext<'_>, index: usize) -> Result<Rect> {
    let address = ptr_arg(ctx, index)?;
    read_rect(&mut *ctx.engine, address)
}

/// The `D2D1_COLOR_F` at argument `index`.
pub(crate) fn color_arg(ctx: &mut HandlerContext<'_>, index: usize) -> Result<Color> {
    let address = ptr_arg(ctx, index)?;
    read_color(&mut *ctx.engine, address)
}

/// The `D2D1_MATRIX_3X2_F` at argument `index`.
pub(crate) fn matrix_arg(ctx: &mut HandlerContext<'_>, index: usize) -> Result<Matrix> {
    let address = ptr_arg(ctx, index)?;
    read_matrix(&mut *ctx.engine, address)
}

/// `N` `f32` values at the address argument `index` points at.
pub(crate) fn f32s_arg<const N: usize>(
    ctx: &mut HandlerContext<'_>,
    index: usize,
) -> Result<[f32; N]> {
    let address = ptr_arg(ctx, index)?;
    read_f32s::<N>(&mut *ctx.engine, address)
}

// ── test-only byte encoders ────────────────────────────────────────────────
//
// The fixtures write guest structs by address; these are the one place that
// knows their byte layout, so a test cannot disagree with a reader.

/// A `D2D1_RECT_F`'s bytes.
#[cfg(test)]
pub(crate) fn rect_bytes(rect: Rect) -> Vec<u8> {
    write_f32s_bytes(&[rect.left, rect.top, rect.right, rect.bottom])
}

/// A `D2D1_POINT_2F`'s bytes.
#[cfg(test)]
pub(crate) fn point_bytes(point: Point) -> Vec<u8> {
    write_f32s_bytes(&[point.x, point.y])
}

/// A `D2D1_MATRIX_3X2_F`'s bytes.
#[cfg(test)]
pub(crate) fn matrix_bytes(matrix: Matrix) -> Vec<u8> {
    write_f32s_bytes(&matrix.0)
}

/// A `D2D1_COLOR_F`'s bytes.
#[cfg(test)]
pub(crate) fn color_bytes(color: Color) -> Vec<u8> {
    write_f32s_bytes(&[color.r, color.g, color.b, color.a])
}

/// A UTF-16 string's bytes, without a terminator.
#[cfg(test)]
pub(crate) fn utf16_bytes(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len() * 2);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

// ── argument helpers ───────────────────────────────────────────────────────

/// Read argument `index` as a guest pointer.
pub(crate) fn ptr_arg(ctx: &mut HandlerContext<'_>, index: usize) -> Result<u64> {
    arg(&mut *ctx.engine, index)
}

/// Read a `UINT32` argument.
pub(crate) fn u32_arg(ctx: &mut HandlerContext<'_>, index: usize) -> Result<u32> {
    Ok(u32::try_from(arg(&mut *ctx.engine, index)? & u64::from(u32::MAX)).unwrap_or(0))
}

/// Read a `float` argument.
///
/// Win64 gives positional argument `index` the register of its class: a float at
/// positions `0..=3` rides `XMM<index>`, and positions `4` and up sit in the
/// caller's shadow-space slots regardless of class.
pub(crate) fn f32_arg(ctx: &mut HandlerContext<'_>, index: usize) -> Result<f32> {
    if index < 4 {
        let snapshot = ctx.engine.snapshot_thread_context();
        let raw = snapshot.xmm.get(index).copied().unwrap_or(0);
        let bits = u32::try_from(raw & u128::from(u32::MAX)).unwrap_or(0);
        return Ok(f32::from_bits(bits));
    }
    let raw = arg(&mut *ctx.engine, index)?;
    let bits = u32::try_from(raw & u64::from(u32::MAX)).unwrap_or(0);
    Ok(f32::from_bits(bits))
}

/// Return a `float` in `XMM0`.
pub(crate) fn finish_f32(ctx: &mut HandlerContext<'_>, value: f32) -> Result<WinApiHandlerResult> {
    ctx.engine.write_xmm0(u64::from(value.to_bits()))?;
    ctx.finish(S_OK)
}

/// Return a small aggregate of floats in `XMM0..`, packed two per register.
///
/// Win64 returns a struct of four floats — `D2D1_COLOR_F` is the only one the
/// `d2d1.dll` exports hand back — in `XMM0` and `XMM1`, low float in the low
/// dword. The engine exposes a single-register write, so the aggregate goes
/// through one snapshot/restore of the thread context instead.
pub(crate) fn finish_floats(
    ctx: &mut HandlerContext<'_>,
    values: &[f32],
) -> Result<WinApiHandlerResult> {
    let mut snapshot = ctx.engine.snapshot_thread_context();
    for (register, pair) in values.chunks(2).enumerate() {
        let low = pair.first().copied().unwrap_or(0.0);
        let high = pair.get(1).copied().unwrap_or(0.0);
        let packed =
            u128::from(u64::from(low.to_bits())) | (u128::from(u64::from(high.to_bits())) << 32);
        if let Some(slot) = snapshot.xmm.get_mut(register) {
            *slot = packed;
        }
    }
    ctx.engine.restore_thread_context(&snapshot);
    ctx.finish(S_OK)
}
