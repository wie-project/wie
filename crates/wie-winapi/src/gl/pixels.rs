//! Pixel formats: what OpenGL calls them, how Metal stores them, and the
//! conversion between a program's memory and a texture.

use safe_metal::texture::{PixelFormat, Swizzle};

const GL_BYTE: u32 = 0x1400;
pub(super) const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_SHORT: u32 = 0x1402;
const GL_UNSIGNED_SHORT: u32 = 0x1403;
const GL_INT: u32 = 0x1404;
const GL_UNSIGNED_INT: u32 = 0x1405;
const GL_FLOAT: u32 = 0x1406;
const GL_HALF_FLOAT: u32 = 0x140B;
const GL_UNSIGNED_INT_24_8: u32 = 0x84FA;
const GL_FLOAT_32_UNSIGNED_INT_24_8_REV: u32 = 0x8DAD;

const GL_STENCIL_INDEX: u32 = 0x1901;
const GL_DEPTH_COMPONENT: u32 = 0x1902;
const GL_RED: u32 = 0x1903;
const GL_RGB: u32 = 0x1907;
pub(super) const GL_RGBA: u32 = 0x1908;
const GL_BGR: u32 = 0x80E0;
const GL_BGRA: u32 = 0x80E1;
const GL_RG: u32 = 0x8227;
const GL_DEPTH_STENCIL: u32 = 0x84F9;

/// Which channels an internal format has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Base {
    Red,
    Rg,
    Rgb,
    Rgba,
    Depth,
    DepthStencil,
    Stencil,
    Alpha,
    Luminance,
    LuminanceAlpha,
}

/// How an internal format is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Format {
    /// The sized internal format, which `glGetTexLevelParameteriv` answers.
    pub(super) internal: u32,
    pub(super) pixel: PixelFormat,
    pub(super) base: Base,
}

impl Format {
    /// What a shader reads in each channel. Metal has no three-channel formats,
    /// so the fourth one is there and must not show.
    pub(super) fn swizzle(self) -> [Swizzle; 4] {
        use Swizzle::{Alpha, Blue, Green, One, Red, Zero};
        match self.base {
            Base::Red | Base::Depth | Base::Stencil | Base::DepthStencil => [Red, Zero, Zero, One],
            Base::Rg => [Red, Green, Zero, One],
            Base::Rgb => [Red, Green, Blue, One],
            Base::Rgba => [Red, Green, Blue, Alpha],
            Base::Alpha => [Zero, Zero, Zero, Red],
            Base::Luminance => [Red, Red, Red, One],
            Base::LuminanceAlpha => [Red, Red, Red, Green],
        }
    }

    pub(super) fn is_depth_stencil(self) -> bool {
        matches!(self.base, Base::Depth | Base::DepthStencil | Base::Stencil)
    }
}

/// The storage of an internal format. An unsized one takes the size that suits
/// the type of the data it comes with.
pub(super) fn format(internal: u32, kind: u32) -> Option<Format> {
    use PixelFormat as P;
    let wide = matches!(kind, GL_FLOAT | GL_HALF_FLOAT);
    let (internal, pixel, base) = match internal {
        1 | 0x1909 | 0x8040 => (0x8040, P::R8Unorm, Base::Luminance),
        2 | 0x190A | 0x8045 => (0x8045, P::Rg8Unorm, Base::LuminanceAlpha),
        0x1906 | 0x803C => (0x803C, P::R8Unorm, Base::Alpha),
        GL_RED if kind == GL_UNSIGNED_SHORT => (0x822A, P::R16Unorm, Base::Red),
        GL_RED if wide => (0x822E, P::R32Float, Base::Red),
        GL_RED | 0x8229 | 0x8225 => (0x8229, P::R8Unorm, Base::Red),
        0x822A => (internal, P::R16Unorm, Base::Red),
        GL_RG | 0x822B | 0x8226 => (0x822B, P::Rg8Unorm, Base::Rg),
        0x822C => (internal, P::Rg16Unorm, Base::Rg),
        0x822D => (internal, P::R16Float, Base::Red),
        0x822E => (internal, P::R32Float, Base::Red),
        0x822F => (internal, P::Rg16Float, Base::Rg),
        0x8230 => (internal, P::Rg32Float, Base::Rg),
        0x8231 => (internal, P::R8Sint, Base::Red),
        0x8232 => (internal, P::R8Uint, Base::Red),
        0x8233 => (internal, P::R16Sint, Base::Red),
        0x8234 => (internal, P::R16Uint, Base::Red),
        0x8235 => (internal, P::R32Sint, Base::Red),
        0x8236 => (internal, P::R32Uint, Base::Red),
        0x8237 => (internal, P::Rg8Sint, Base::Rg),
        0x8238 => (internal, P::Rg8Uint, Base::Rg),
        0x8239 => (internal, P::Rg16Sint, Base::Rg),
        0x823A => (internal, P::Rg16Uint, Base::Rg),
        0x823B => (internal, P::Rg32Sint, Base::Rg),
        0x823C => (internal, P::Rg32Uint, Base::Rg),
        3 | GL_RGB | 0x8051 | 0x2A10 | 0x804F | 0x8050 | 0x8D62 | 0x84ED => {
            (0x8051, P::Rgba8Unorm, Base::Rgb)
        }
        0x8052 => (internal, P::Rgb10a2Unorm, Base::Rgb),
        0x8053 | 0x8054 => (0x8054, P::Rgba16Unorm, Base::Rgb),
        4 | GL_RGBA | 0x8058 | 0x8055 | 0x8056 | 0x8057 | 0x84EE | GL_BGRA => {
            (0x8058, P::Rgba8Unorm, Base::Rgba)
        }
        0x8059 => (internal, P::Rgb10a2Unorm, Base::Rgba),
        0x906F => (internal, P::Rgb10a2Uint, Base::Rgba),
        0x805A | 0x805B => (0x805B, P::Rgba16Unorm, Base::Rgba),
        0x8814 => (internal, P::Rgba32Float, Base::Rgba),
        0x8815 => (internal, P::Rgba32Float, Base::Rgb),
        0x881A => (internal, P::Rgba16Float, Base::Rgba),
        0x881B => (internal, P::Rgba16Float, Base::Rgb),
        0x8C3A => (internal, P::Rg11b10Float, Base::Rgb),
        0x8C3D => (internal, P::Rgb9e5Float, Base::Rgb),
        0x8C40 | 0x8C41 => (0x8C41, P::Rgba8UnormSrgb, Base::Rgb),
        0x8C42 | 0x8C43 => (0x8C43, P::Rgba8UnormSrgb, Base::Rgba),
        0x8D70 => (internal, P::Rgba32Uint, Base::Rgba),
        0x8D71 => (internal, P::Rgba32Uint, Base::Rgb),
        0x8D76 => (internal, P::Rgba16Uint, Base::Rgba),
        0x8D77 => (internal, P::Rgba16Uint, Base::Rgb),
        0x8D7C => (internal, P::Rgba8Uint, Base::Rgba),
        0x8D7D => (internal, P::Rgba8Uint, Base::Rgb),
        0x8D82 => (internal, P::Rgba32Sint, Base::Rgba),
        0x8D83 => (internal, P::Rgba32Sint, Base::Rgb),
        0x8D88 => (internal, P::Rgba16Sint, Base::Rgba),
        0x8D89 => (internal, P::Rgba16Sint, Base::Rgb),
        0x8D8E => (internal, P::Rgba8Sint, Base::Rgba),
        0x8D8F => (internal, P::Rgba8Sint, Base::Rgb),
        0x8F94 => (internal, P::R8Snorm, Base::Red),
        0x8F95 => (internal, P::Rg8Snorm, Base::Rg),
        0x8F96 => (internal, P::Rgba8Snorm, Base::Rgb),
        0x8F97 => (internal, P::Rgba8Snorm, Base::Rgba),
        0x8F98 => (internal, P::R16Snorm, Base::Red),
        0x8F99 => (internal, P::Rg16Snorm, Base::Rg),
        0x8F9A => (internal, P::Rgba16Snorm, Base::Rgb),
        0x8F9B => (internal, P::Rgba16Snorm, Base::Rgba),
        0x81A5 => (internal, P::Depth16Unorm, Base::Depth),
        // Apple GPUs have no 24-bit depths; the float ones hold them exactly.
        GL_DEPTH_COMPONENT | 0x81A6 | 0x81A7 => (0x81A6, P::Depth32Float, Base::Depth),
        0x8CAC => (internal, P::Depth32Float, Base::Depth),
        GL_DEPTH_STENCIL | 0x88F0 => (0x88F0, P::Depth32FloatStencil8, Base::DepthStencil),
        0x8CAD => (internal, P::Depth32FloatStencil8, Base::DepthStencil),
        GL_STENCIL_INDEX | 0x8D48 => (0x8D48, P::Stencil8, Base::Stencil),
        0x83F0 => (internal, P::Bc1Rgba, Base::Rgb),
        0x83F1 => (internal, P::Bc1Rgba, Base::Rgba),
        0x83F2 => (internal, P::Bc2Rgba, Base::Rgba),
        0x83F3 => (internal, P::Bc3Rgba, Base::Rgba),
        0x8C4C => (internal, P::Bc1RgbaSrgb, Base::Rgb),
        0x8C4D => (internal, P::Bc1RgbaSrgb, Base::Rgba),
        0x8C4E => (internal, P::Bc2RgbaSrgb, Base::Rgba),
        0x8C4F => (internal, P::Bc3RgbaSrgb, Base::Rgba),
        0x8DBB => (internal, P::Bc4RUnorm, Base::Red),
        0x8DBC => (internal, P::Bc4RSnorm, Base::Red),
        0x8DBD => (internal, P::Bc5RgUnorm, Base::Rg),
        0x8DBE => (internal, P::Bc5RgSnorm, Base::Rg),
        0x8E8C => (internal, P::Bc7RgbaUnorm, Base::Rgba),
        0x8E8D => (internal, P::Bc7RgbaUnormSrgb, Base::Rgba),
        0x8E8E => (internal, P::Bc6HFloat, Base::Rgb),
        0x8E8F => (internal, P::Bc6HUfloat, Base::Rgb),
        _ => return None,
    };
    Some(Format {
        internal,
        pixel,
        base,
    })
}

/// How the numbers of a texel are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scalar {
    Unorm8,
    Snorm8,
    Uint8,
    Sint8,
    Unorm16,
    Snorm16,
    Uint16,
    Sint16,
    Float16,
    Unorm32,
    Snorm32,
    Uint32,
    Sint32,
    Float32,
    /// Bit fields of one word: the width of each channel and where it starts,
    /// channel by channel.
    Packed(Fields),
    Rg11b10,
    Rgb9e5,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fields {
    bytes: usize,
    /// Width and shift of each channel, in the order of the format.
    channels: [(u32, u32); 4],
    normalized: bool,
}

impl Scalar {
    const fn size(self) -> usize {
        match self {
            Self::Unorm8 | Self::Snorm8 | Self::Uint8 | Self::Sint8 => 1,
            Self::Unorm16 | Self::Snorm16 | Self::Uint16 | Self::Sint16 | Self::Float16 => 2,
            _ => 4,
        }
    }
}

/// A texel's layout in memory: its scalars and which channel each one is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Layout {
    scalar: Scalar,
    channels: &'static [usize],
}

impl Layout {
    fn size(self) -> usize {
        match self.scalar {
            Scalar::Packed(fields) => fields.bytes,
            Scalar::Rg11b10 | Scalar::Rgb9e5 => 4,
            scalar => scalar.size().saturating_mul(self.channels.len()),
        }
    }

    /// The texel at the start of `bytes`. A 32-bit integer is exact in an
    /// `f64`, so one type does for all.
    fn read(self, bytes: &[u8]) -> [f64; 4] {
        let mut texel = [0.0, 0.0, 0.0, 1.0];
        let word = |count: usize| {
            let mut word = [0_u8; 4];
            for (slot, byte) in word.iter_mut().zip(bytes.iter().take(count)) {
                *slot = *byte;
            }
            u32::from_le_bytes(word)
        };
        match self.scalar {
            Scalar::Packed(fields) => {
                let word = word(fields.bytes);
                for (channel, (width, shift)) in self.channels.iter().zip(fields.channels) {
                    let most = (1_u64 << width) - 1;
                    let value = u64::from(word >> shift) & most;
                    let value = f64::from(u32::try_from(value).unwrap_or(0));
                    let most = f64::from(u32::try_from(most).unwrap_or(1).max(1));
                    if let Some(slot) = texel.get_mut(*channel) {
                        *slot = if fields.normalized {
                            value / most
                        } else {
                            value
                        };
                    }
                }
            }
            Scalar::Rg11b10 => {
                let word = word(4);
                texel = [
                    small_float(word & 0x7FF, 6),
                    small_float((word >> 11) & 0x7FF, 6),
                    small_float(word >> 22, 5),
                    1.0,
                ];
            }
            Scalar::Rgb9e5 => {
                let word = word(4);
                let scale = 2_f64.powi((word >> 27).cast_signed() - 24);
                let part = |shift: u32| f64::from((word >> shift) & 0x1FF) * scale;
                texel = [part(0), part(9), part(18), 1.0];
            }
            scalar => {
                for (channel, bytes) in self.channels.iter().zip(bytes.chunks_exact(scalar.size()))
                {
                    if let Some(slot) = texel.get_mut(*channel) {
                        *slot = read_scalar(scalar, bytes);
                    }
                }
            }
        }
        texel
    }

    fn write(self, texel: [f64; 4], bytes: &mut [u8]) {
        let value = |channel: usize| texel.get(channel).copied().unwrap_or(0.0);
        match self.scalar {
            Scalar::Packed(fields) => {
                let mut word = 0_u32;
                for (channel, (width, shift)) in self.channels.iter().zip(fields.channels) {
                    let most = f64::from(u32::try_from((1_u64 << width) - 1).unwrap_or(1));
                    let value = value(*channel);
                    let value = if fields.normalized {
                        value * most
                    } else {
                        value
                    };
                    word |= to_u32(value.clamp(0.0, most)) << shift;
                }
                for (slot, byte) in bytes.iter_mut().zip(word.to_le_bytes()).take(fields.bytes) {
                    *slot = byte;
                }
            }
            Scalar::Rg11b10 => {
                let word = to_small_float(value(0), 6)
                    | (to_small_float(value(1), 6) << 11)
                    | (to_small_float(value(2), 5) << 22);
                copy(bytes, &word.to_le_bytes());
            }
            Scalar::Rgb9e5 => copy(bytes, &shared_exponent(texel).to_le_bytes()),
            scalar => {
                for (channel, bytes) in self
                    .channels
                    .iter()
                    .zip(bytes.chunks_exact_mut(scalar.size()))
                {
                    write_scalar(scalar, value(*channel), bytes);
                }
            }
        }
    }
}

fn copy(to: &mut [u8], from: &[u8]) {
    for (slot, byte) in to.iter_mut().zip(from) {
        *slot = *byte;
    }
}

/// The nearest whole number.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::as_conversions,
    reason = "the cast saturates, which is what a conversion between pixel formats does"
)]
fn to_u32(value: f64) -> u32 {
    value.round() as u32
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::as_conversions,
    reason = "the cast saturates, which is what a conversion between pixel formats does"
)]
fn to_i32(value: f64) -> i32 {
    value.round() as i32
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::as_conversions,
    reason = "the nearest float is what the format can hold"
)]
fn to_f32(value: f64) -> f32 {
    value as f32
}

fn read_scalar(scalar: Scalar, bytes: &[u8]) -> f64 {
    let one = || bytes.first().copied().unwrap_or(0);
    let two = || <[u8; 2]>::try_from(bytes).unwrap_or_default();
    let four = || <[u8; 4]>::try_from(bytes).unwrap_or_default();
    match scalar {
        Scalar::Unorm8 => f64::from(one()) / 255.0,
        Scalar::Snorm8 => (f64::from(one().cast_signed()) / 127.0).max(-1.0),
        Scalar::Uint8 => one().into(),
        Scalar::Sint8 => one().cast_signed().into(),
        Scalar::Unorm16 => f64::from(u16::from_le_bytes(two())) / 65535.0,
        Scalar::Snorm16 => (f64::from(i16::from_le_bytes(two())) / 32767.0).max(-1.0),
        Scalar::Uint16 => u16::from_le_bytes(two()).into(),
        Scalar::Sint16 => i16::from_le_bytes(two()).into(),
        Scalar::Float16 => half(u16::from_le_bytes(two())),
        Scalar::Unorm32 => f64::from(u32::from_le_bytes(four())) / f64::from(u32::MAX),
        Scalar::Snorm32 => (f64::from(i32::from_le_bytes(four())) / f64::from(i32::MAX)).max(-1.0),
        Scalar::Uint32 => u32::from_le_bytes(four()).into(),
        Scalar::Sint32 => i32::from_le_bytes(four()).into(),
        _ => f32::from_le_bytes(four()).into(),
    }
}

fn write_scalar(scalar: Scalar, value: f64, bytes: &mut [u8]) {
    let unsigned = |most: f64| to_u32(value.clamp(0.0, 1.0) * most).to_le_bytes();
    let signed = |most: f64| to_i32(value.clamp(-1.0, 1.0) * most).to_le_bytes();
    let word = match scalar {
        Scalar::Unorm8 => unsigned(255.0),
        Scalar::Snorm8 => signed(127.0),
        Scalar::Uint8 => to_u32(value.clamp(0.0, 255.0)).to_le_bytes(),
        Scalar::Sint8 => to_i32(value.clamp(-128.0, 127.0)).to_le_bytes(),
        Scalar::Unorm16 => unsigned(65535.0),
        Scalar::Snorm16 => signed(32767.0),
        Scalar::Uint16 => to_u32(value.clamp(0.0, 65535.0)).to_le_bytes(),
        Scalar::Sint16 => to_i32(value.clamp(-32768.0, 32767.0)).to_le_bytes(),
        Scalar::Float16 => u32::from(to_half(value)).to_le_bytes(),
        Scalar::Unorm32 => unsigned(u32::MAX.into()),
        Scalar::Snorm32 => signed(i32::MAX.into()),
        Scalar::Uint32 => to_u32(value).to_le_bytes(),
        Scalar::Sint32 => to_i32(value).to_le_bytes(),
        _ => to_f32(value).to_le_bytes(),
    };
    copy(bytes, &word);
}

/// An unsigned float of 5 exponent bits and `mantissa` others.
fn small_float(bits: u32, mantissa: u32) -> f64 {
    let fraction = f64::from(bits & ((1 << mantissa) - 1)) / f64::from(1_u32 << mantissa);
    match bits >> mantissa {
        0 => fraction * 2_f64.powi(-14),
        31 if fraction == 0.0 => f64::INFINITY,
        31 => f64::NAN,
        exponent => (1.0 + fraction) * 2_f64.powi(exponent.cast_signed() - 15),
    }
}

fn to_small_float(value: f64, mantissa: u32) -> u32 {
    // The half has the same exponent and more mantissa. Negative ones are zero.
    u32::from(to_half(value.max(0.0))) >> (10 - mantissa)
}

fn half(bits: u16) -> f64 {
    let magnitude = small_float(u32::from(bits & 0x7FFF), 10);
    if bits & 0x8000 == 0 {
        magnitude
    } else {
        -magnitude
    }
}

fn to_half(value: f64) -> u16 {
    let sign = if value.is_sign_negative() { 0x8000 } else { 0 };
    let magnitude = value.abs();
    let bits = if magnitude.is_nan() {
        0x7E00
    } else if magnitude >= 65520.0 {
        0x7C00
    } else if magnitude < 2_f64.powi(-14) {
        to_u32(magnitude * 2_f64.powi(24))
    } else {
        let exponent = to_i32(magnitude.log2().floor());
        let fraction = magnitude / 2_f64.powi(exponent) - 1.0;
        // A mantissa that rounds up to the next power carries into the exponent.
        to_u32(fraction * 1024.0).saturating_add(exponent.saturating_add(15).cast_unsigned() << 10)
    };
    sign | u16::try_from(bits).unwrap_or(0x7C00)
}

fn shared_exponent(texel: [f64; 4]) -> u32 {
    let [red, green, blue, _] = texel.map(|value| value.clamp(0.0, 65408.0));
    let most = red.max(green).max(blue);
    if most <= 0.0 {
        return 0;
    }
    let exponent = to_i32(most.log2().floor()).max(-16) + 16;
    let scale = 2_f64.powi(exponent - 24);
    let part = |value: f64| to_u32(value / scale).min(511);
    part(red) | (part(green) << 9) | (part(blue) << 18) | (exponent.cast_unsigned() << 27)
}

const R: &[usize] = &[0];
const RG: &[usize] = &[0, 1];
const RGB: &[usize] = &[0, 1, 2];
const RGBA: &[usize] = &[0, 1, 2, 3];

/// How a texture's texels are laid out for a copy.
fn storage(pixel: PixelFormat) -> Option<Layout> {
    use PixelFormat as P;
    let (scalar, channels) = match pixel {
        P::R8Unorm => (Scalar::Unorm8, R),
        P::Rg8Unorm => (Scalar::Unorm8, RG),
        P::Rgba8Unorm | P::Rgba8UnormSrgb => (Scalar::Unorm8, RGBA),
        P::Bgra8Unorm | P::Bgra8UnormSrgb => (Scalar::Unorm8, BGRA),
        P::R8Snorm => (Scalar::Snorm8, R),
        P::Rg8Snorm => (Scalar::Snorm8, RG),
        P::Rgba8Snorm => (Scalar::Snorm8, RGBA),
        P::R8Uint | P::Stencil8 => (Scalar::Uint8, R),
        P::Rg8Uint => (Scalar::Uint8, RG),
        P::Rgba8Uint => (Scalar::Uint8, RGBA),
        P::R8Sint => (Scalar::Sint8, R),
        P::Rg8Sint => (Scalar::Sint8, RG),
        P::Rgba8Sint => (Scalar::Sint8, RGBA),
        P::R16Unorm | P::Depth16Unorm => (Scalar::Unorm16, R),
        P::Rg16Unorm => (Scalar::Unorm16, RG),
        P::Rgba16Unorm => (Scalar::Unorm16, RGBA),
        P::R16Snorm => (Scalar::Snorm16, R),
        P::Rg16Snorm => (Scalar::Snorm16, RG),
        P::Rgba16Snorm => (Scalar::Snorm16, RGBA),
        P::R16Uint => (Scalar::Uint16, R),
        P::Rg16Uint => (Scalar::Uint16, RG),
        P::Rgba16Uint => (Scalar::Uint16, RGBA),
        P::R16Sint => (Scalar::Sint16, R),
        P::Rg16Sint => (Scalar::Sint16, RG),
        P::Rgba16Sint => (Scalar::Sint16, RGBA),
        P::R16Float => (Scalar::Float16, R),
        P::Rg16Float => (Scalar::Float16, RG),
        P::Rgba16Float => (Scalar::Float16, RGBA),
        P::R32Uint => (Scalar::Uint32, R),
        P::Rg32Uint => (Scalar::Uint32, RG),
        P::Rgba32Uint => (Scalar::Uint32, RGBA),
        P::R32Sint => (Scalar::Sint32, R),
        P::Rg32Sint => (Scalar::Sint32, RG),
        P::Rgba32Sint => (Scalar::Sint32, RGBA),
        // The stencil of a combined format is copied apart.
        P::R32Float | P::Depth32Float | P::Depth32FloatStencil8 => (Scalar::Float32, R),
        P::Rg32Float => (Scalar::Float32, RG),
        P::Rgba32Float => (Scalar::Float32, RGBA),
        P::Rgb10a2Unorm => (packed(4, RGB10A2, true), RGBA),
        P::Rgb10a2Uint => (packed(4, RGB10A2, false), RGBA),
        P::Rg11b10Float => (Scalar::Rg11b10, RGB),
        P::Rgb9e5Float => (Scalar::Rgb9e5, RGB),
        _ => return None,
    };
    Some(Layout { scalar, channels })
}

const BGRA: &[usize] = &[2, 1, 0, 3];
const RGB10A2: [(u32, u32); 4] = [(10, 0), (10, 10), (10, 20), (2, 30)];

const fn packed(bytes: usize, channels: [(u32, u32); 4], normalized: bool) -> Scalar {
    Scalar::Packed(Fields {
        bytes,
        channels,
        normalized,
    })
}

/// How a program's memory is laid out, from the `format` and `type` of a call.
fn client(format: u32, kind: u32) -> Option<Layout> {
    let integer = matches!(format, 0x8D94..=0x8D9B | 0x8228 | GL_STENCIL_INDEX);
    let channels = match format {
        GL_RED | 0x8D94 | GL_DEPTH_COMPONENT | GL_STENCIL_INDEX | 0x1909 | GL_DEPTH_STENCIL => R,
        0x1904 | 0x8D95 => &[1],
        0x1905 | 0x8D96 => &[2],
        // An alpha texture is stored in its red channel.
        0x1906 => R,
        GL_RG | 0x8228 | 0x190A => RG,
        GL_RGB | 0x8D98 => RGB,
        GL_BGR | 0x8D9A => &[2, 1, 0],
        GL_RGBA | 0x8D99 => RGBA,
        GL_BGRA | 0x8D9B => BGRA,
        _ => return None,
    };
    let normalized = !integer;
    let scalar = match (kind, integer) {
        (GL_BYTE, false) => Scalar::Snorm8,
        (GL_BYTE, true) => Scalar::Sint8,
        (GL_UNSIGNED_BYTE, false) => Scalar::Unorm8,
        (GL_UNSIGNED_BYTE, true) => Scalar::Uint8,
        (GL_SHORT, false) => Scalar::Snorm16,
        (GL_SHORT, true) => Scalar::Sint16,
        (GL_UNSIGNED_SHORT, false) => Scalar::Unorm16,
        (GL_UNSIGNED_SHORT, true) => Scalar::Uint16,
        (GL_INT, false) => Scalar::Snorm32,
        (GL_INT, true) => Scalar::Sint32,
        (GL_UNSIGNED_INT, false) => Scalar::Unorm32,
        (GL_UNSIGNED_INT, true) => Scalar::Uint32,
        (GL_FLOAT, _) => Scalar::Float32,
        (GL_HALF_FLOAT, _) => Scalar::Float16,
        // The first channel is in the high bits, but in the `_REV` types.
        (0x8032, _) => packed(1, [(3, 5), (3, 2), (2, 0), (0, 0)], normalized),
        (0x8362, _) => packed(1, [(3, 0), (3, 3), (2, 6), (0, 0)], normalized),
        (0x8363, _) => packed(2, [(5, 11), (6, 5), (5, 0), (0, 0)], normalized),
        (0x8364, _) => packed(2, [(5, 0), (6, 5), (5, 11), (0, 0)], normalized),
        (0x8033, _) => packed(2, [(4, 12), (4, 8), (4, 4), (4, 0)], normalized),
        (0x8365, _) => packed(2, [(4, 0), (4, 4), (4, 8), (4, 12)], normalized),
        (0x8034, _) => packed(2, [(5, 11), (5, 6), (5, 1), (1, 0)], normalized),
        (0x8366, _) => packed(2, [(5, 0), (5, 5), (5, 10), (1, 15)], normalized),
        (0x8035, _) => packed(4, [(8, 24), (8, 16), (8, 8), (8, 0)], normalized),
        (0x8367, _) => packed(4, [(8, 0), (8, 8), (8, 16), (8, 24)], normalized),
        (0x8036, _) => packed(4, [(10, 22), (10, 12), (10, 2), (2, 0)], normalized),
        (0x8368, _) => packed(4, RGB10A2, normalized),
        // The depth; the stencil in the low bits is read apart.
        (GL_UNSIGNED_INT_24_8, _) => packed(4, [(24, 8), (0, 0), (0, 0), (0, 0)], true),
        (GL_FLOAT_32_UNSIGNED_INT_24_8_REV, _) => Scalar::Float32,
        (0x8C3B, _) => Scalar::Rg11b10,
        (0x8C3E, _) => Scalar::Rgb9e5,
        _ => return None,
    };
    Some(Layout { scalar, channels })
}

/// The bytes one texel takes in a program's memory.
fn client_size(format: u32, kind: u32) -> Option<usize> {
    match kind {
        GL_FLOAT_32_UNSIGNED_INT_24_8_REV => Some(8),
        _ => Some(client(format, kind)?.size()),
    }
}

/// `glPixelStore` for one direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Store {
    pub(super) alignment: usize,
    pub(super) row_length: usize,
    pub(super) image_height: usize,
    pub(super) skip_pixels: usize,
    pub(super) skip_rows: usize,
    pub(super) skip_images: usize,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            alignment: 4,
            row_length: 0,
            image_height: 0,
            skip_pixels: 0,
            skip_rows: 0,
            skip_images: 0,
        }
    }
}

/// Where the texels of a call are in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Extent {
    /// From the pointer to the first texel.
    pub(super) start: usize,
    /// From the first texel to the end of the last.
    pub(super) len: usize,
    row: usize,
    image: usize,
    texel: usize,
}

impl Store {
    pub(super) fn extent(self, format: u32, kind: u32, size: [u32; 3]) -> Option<Extent> {
        let texel = client_size(format, kind)?;
        let size = size.map(|size| usize::try_from(size).unwrap_or(0));
        let [width, height, depth] = size;
        let or = |given: usize, size: usize| if given == 0 { size } else { given };
        let row = or(self.row_length, width)
            .checked_mul(texel)?
            .checked_next_multiple_of(self.alignment.max(1))?;
        let image = or(self.image_height, height).checked_mul(row)?;
        let start = self
            .skip_images
            .checked_mul(image)?
            .checked_add(self.skip_rows.checked_mul(row)?)?
            .checked_add(self.skip_pixels.checked_mul(texel)?)?;
        let len = if size.contains(&0) {
            0
        } else {
            let last = (depth - 1)
                .checked_mul(image)?
                .checked_add((height - 1).checked_mul(row)?)?;
            last.checked_add(width.checked_mul(texel)?)?
        };
        Some(Extent {
            start,
            len,
            row,
            image,
            texel,
        })
    }
}

/// Convert a program's texels to rows without gaps in the texture's format.
/// `bytes` starts at the first one.
pub(super) fn unpack(
    bytes: &[u8],
    extent: Extent,
    (format, kind): (u32, u32),
    size: [u32; 3],
    pixel: PixelFormat,
) -> Option<Vec<u8>> {
    let (from, to) = (client(format, kind)?, storage(pixel)?);
    let [width, height, depth] = size.map(|size| usize::try_from(size).unwrap_or(0));
    let out_row = width.checked_mul(to.size())?;
    let total = out_row.checked_mul(height)?.checked_mul(depth)?;
    let mut out = vec![0_u8; total];
    if total == 0 {
        return Some(out);
    }
    let same = from == to && extent.texel == to.size();
    let short = short_colors(format, kind, to);
    for (index, target) in out.chunks_exact_mut(out_row).enumerate() {
        let (image, row) = (index / height, index % height);
        let at = image * extent.image + row * extent.row;
        let source = bytes.get(at..)?;
        if same {
            target.copy_from_slice(source.get(..out_row)?);
        } else if let Some(convert) = short {
            for (texel, target) in source.chunks_exact(2).zip(target.chunks_exact_mut(4)) {
                target.copy_from_slice(&convert(u16::from_le_bytes([texel[0], texel[1]])));
            }
        } else if to.scalar == Scalar::Unorm8 && from.scalar == Scalar::Unorm8 {
            for (texel, target) in source
                .chunks_exact(extent.texel)
                .zip(target.chunks_exact_mut(to.size()))
            {
                let mut wide = [0, 0, 0, 255];
                for (channel, byte) in from.channels.iter().zip(texel) {
                    wide[*channel] = *byte;
                }
                for (channel, byte) in to.channels.iter().zip(target) {
                    *byte = wide[*channel];
                }
            }
        } else {
            for (texel, target) in source
                .chunks(extent.texel)
                .zip(target.chunks_exact_mut(to.size()))
            {
                to.write(from.read(texel), target);
            }
        }
    }
    Some(out)
}

/// The 16-bit colours most textures of old consoles have, without going through
/// floats.
fn short_colors(format: u32, kind: u32, to: Layout) -> Option<fn(u16) -> [u8; 4]> {
    fn bits(value: u16, shift: u32, width: u32) -> u8 {
        let value = u32::from(value >> shift) & ((1 << width) - 1);
        let wide = match width {
            4 => value * 17,
            5 => (value << 3) | (value >> 2),
            6 => (value << 2) | (value >> 4),
            _ => value * 255,
        };
        u8::try_from(wide).unwrap_or(255)
    }
    if to.scalar != Scalar::Unorm8 || to.channels != RGBA {
        return None;
    }
    Some(match (format, kind) {
        (GL_RGBA, 0x8033) => |c| [bits(c, 12, 4), bits(c, 8, 4), bits(c, 4, 4), bits(c, 0, 4)],
        (GL_RGBA, 0x8034) => |c| [bits(c, 11, 5), bits(c, 6, 5), bits(c, 1, 5), bits(c, 0, 1)],
        (GL_RGB, 0x8363) => |c| [bits(c, 11, 5), bits(c, 5, 6), bits(c, 0, 5), 255],
        (GL_RGBA, 0x8365) => |c| [bits(c, 0, 4), bits(c, 4, 4), bits(c, 8, 4), bits(c, 12, 4)],
        (GL_RGBA, 0x8366) => |c| [bits(c, 0, 5), bits(c, 5, 5), bits(c, 10, 5), bits(c, 15, 1)],
        (GL_BGRA, 0x8365) => |c| [bits(c, 8, 4), bits(c, 4, 4), bits(c, 0, 4), bits(c, 12, 4)],
        (GL_BGRA, 0x8366) => |c| [bits(c, 10, 5), bits(c, 5, 5), bits(c, 0, 5), bits(c, 15, 1)],
        _ => return None,
    })
}

/// The stencil values of texels that hold both.
pub(super) fn unpack_stencil(
    bytes: &[u8],
    extent: Extent,
    kind: u32,
    size: [u32; 3],
) -> Option<Vec<u8>> {
    let place = match kind {
        GL_UNSIGNED_INT_24_8 => 0,
        GL_FLOAT_32_UNSIGNED_INT_24_8_REV => 4,
        _ => return None,
    };
    let [width, height, depth] = size.map(|size| usize::try_from(size).unwrap_or(0));
    let mut out = Vec::with_capacity(width.checked_mul(height)?.checked_mul(depth)?);
    for image in 0..depth {
        for row in 0..height {
            for column in 0..width {
                let at = image * extent.image + row * extent.row + column * extent.texel + place;
                out.push(bytes.get(at).copied()?);
            }
        }
    }
    Some(out)
}

/// Convert rows without gaps in the texture's format to a program's texels,
/// over what its memory holds already. `memory` starts at the first one.
pub(super) fn pack(
    texels: &[u8],
    pixel: Format,
    size: [u32; 3],
    (format, kind): (u32, u32),
    extent: Extent,
    memory: &mut [u8],
) -> Option<()> {
    let (from, to) = (storage(pixel.pixel)?, client(format, kind)?);
    let [width, height, _] = size.map(|size| usize::try_from(size).unwrap_or(0));
    let in_row = width.checked_mul(from.size())?;
    if in_row == 0 {
        return Some(());
    }
    let same = from == to && extent.texel == to.size() && pixel.base != Base::Rgb;
    for (index, source) in texels.chunks_exact(in_row).enumerate() {
        let (image, row) = (index / height, index % height);
        let at = image * extent.image + row * extent.row;
        let target = memory.get_mut(at..)?;
        if same {
            target.get_mut(..in_row)?.copy_from_slice(source);
            continue;
        }
        for (texel, target) in source
            .chunks_exact(from.size())
            .zip(target.chunks_mut(extent.texel))
        {
            let mut texel = from.read(texel);
            if pixel.base == Base::Rgb {
                texel[3] = 1.0;
            }
            to.write(texel, target);
        }
    }
    Some(())
}

/// Write the stencil values of texels that hold both.
pub(super) fn pack_stencil(
    stencil: &[u8],
    size: [u32; 3],
    kind: u32,
    extent: Extent,
    memory: &mut [u8],
) {
    let place = if kind == GL_UNSIGNED_INT_24_8 { 0 } else { 4 };
    let width = usize::try_from(size[0]).unwrap_or(0).max(1);
    for (row, values) in stencil.chunks_exact(width).enumerate() {
        for (column, value) in values.iter().enumerate() {
            let at = row * extent.row + column * extent.texel + place;
            if let Some(slot) = memory.get_mut(at) {
                *slot = *value;
            }
        }
    }
}

/// Read one vertex attribute as four floats, for the layouts Metal has none for.
pub(super) fn read_attribute(bytes: &[u8], size: usize, kind: u32, normalized: bool) -> [f32; 4] {
    if kind == 0x140A || kind == 0x140C {
        // Doubles, and 16.16 fixed point.
        let mut value = [0.0, 0.0, 0.0, 1.0];
        let width = if kind == 0x140A { 8 } else { 4 };
        for (slot, bytes) in value.iter_mut().zip(bytes.chunks_exact(width)).take(size) {
            *slot = match <[u8; 8]>::try_from(bytes) {
                Ok(bytes) => to_f32(f64::from_le_bytes(bytes)),
                Err(_) => to_f32(
                    f64::from(i32::from_le_bytes(bytes.try_into().unwrap_or_default())) / 65536.0,
                ),
            };
        }
        return value;
    }
    let format = match (size, normalized) {
        (1, true) => GL_RED,
        (1, false) => 0x8D94,
        (2, true) => GL_RG,
        (2, false) => 0x8228,
        (3, true) => GL_RGB,
        (3, false) => 0x8D98,
        (_, true) => GL_RGBA,
        (_, false) => 0x8D99,
    };
    client(format, kind).map_or([0.0; 4], |layout| layout.read(bytes).map(to_f32))
}

/// The bytes one vertex attribute takes.
pub(super) fn attribute_size(size: usize, kind: u32) -> usize {
    let scalar = match kind {
        GL_BYTE | GL_UNSIGNED_BYTE => 1,
        GL_SHORT | GL_UNSIGNED_SHORT | GL_HALF_FLOAT => 2,
        0x140A => 8,
        0x8368 | 0x8D9F => return 4,
        _ => 4,
    };
    scalar * size
}

#[cfg(test)]
mod tests {
    use super::*;

    fn converted(format: u32, kind: u32, bytes: &[u8], pixel: PixelFormat) -> Vec<u8> {
        let extent = Store::default()
            .extent(format, kind, [1, 1, 1])
            .expect("a known layout");
        unpack(bytes, extent, (format, kind), [1, 1, 1], pixel).expect("a conversion")
    }

    #[test]
    fn colours_keep_their_channels() {
        let rgba8 = PixelFormat::Rgba8Unorm;
        assert_eq!(
            converted(GL_BGRA, GL_UNSIGNED_BYTE, &[1, 2, 3, 4], rgba8),
            [3, 2, 1, 4]
        );
        assert_eq!(
            converted(GL_RGB, GL_UNSIGNED_BYTE, &[1, 2, 3], rgba8),
            [1, 2, 3, 255]
        );
        // Red is in the high bits, but not in a `_REV` type.
        let word = 0xF80F_u16.to_le_bytes();
        assert_eq!(converted(GL_RGB, 0x8363, &word, rgba8), [255, 0, 123, 255]);
        assert_eq!(
            converted(GL_RGBA, 0x8033, &0xF0A5_u16.to_le_bytes(), rgba8),
            [255, 0, 170, 85]
        );
        assert_eq!(
            converted(GL_RGBA, 0x8365, &0xF0A5_u16.to_le_bytes(), rgba8),
            [85, 170, 0, 255]
        );
    }

    #[test]
    fn floats_survive_the_small_formats() {
        for value in [
            0.0,
            1.0,
            -2.5,
            0.000_061_035,
            65504.0,
            0.000_000_059_604_645,
        ] {
            assert!(
                (half(to_half(value)) - value).abs() <= value.abs() * 0.001,
                "{value}"
            );
        }
        let layout = storage(PixelFormat::Rgb9e5Float).expect("a layout");
        let mut bytes = [0; 4];
        layout.write([1.0, 0.5, 4.0, 1.0], &mut bytes);
        assert_eq!(layout.read(&bytes), [1.0, 0.5, 4.0, 1.0]);
    }

    /// A row length and an alignment leave gaps that are not touched.
    #[test]
    fn rows_have_the_gaps_the_program_asked_for() {
        let store = Store {
            row_length: 3,
            skip_pixels: 1,
            ..Store::default()
        };
        let extent = store
            .extent(GL_RGB, GL_UNSIGNED_BYTE, [2, 2, 1])
            .expect("an extent");
        assert_eq!((extent.start, extent.len, extent.row), (3, 18, 12));
        let format = format(GL_RGB, GL_UNSIGNED_BYTE).expect("a format");
        let texels = [1, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9, 0, 10, 11, 12, 0];
        let mut memory = [0xEE; 18];
        let client = (GL_RGB, GL_UNSIGNED_BYTE);
        pack(&texels, format, [2, 2, 1], client, extent, &mut memory).expect("packed");
        assert_eq!(
            memory,
            [
                1, 2, 3, 4, 5, 6, 0xEE, 0xEE, 0xEE, 0xEE, 0xEE, 0xEE, 7, 8, 9, 10, 11, 12
            ]
        );
        let back = unpack(&memory, extent, client, [2, 2, 1], format.pixel).expect("unpacked");
        assert_eq!(
            back,
            [1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]
        );
    }
}
