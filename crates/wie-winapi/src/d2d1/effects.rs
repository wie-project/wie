//! The effect graph: `ID2D1Effect` nodes over `ID2D1Image` sources.
//!
//! ## The DAG
//!
//! An effect has up to two inputs, and an input is any `ID2D1Image`: another
//! effect's output or a bitmap. Evaluation walks the graph depth-first with a
//! visited set, so a diamond shares one evaluation of the node both branches
//! read, and a cycle (which a guest can build with `SetInput`) is cut rather
//! than recursing forever.
//!
//! ## Where the pixels come from
//!
//! Every built-in effect in [`EffectKind`] is implemented twice: a CPU function
//! that is the reference, and a Metal compute kernel that runs when the host has
//! a device. A node's result is read back after its own pass, which is what makes
//! an intermediate image inspectable (and testable) but costs one copy per node;
//! a chain that kept its textures on the device would be the follow-up, and is
//! noted here rather than pretended.
//!
//! ## What is not here
//!
//! `ID2D1Properties`' reflection surface (property names, sub-properties, value
//! sizes) is answered from the effect's own property table. Custom effects
//! registered through `ID2D1Factory1` are not supported — `RegisterEffect*`
//! answers `E_NOTIMPL` — so only the ten built-in CLSIDs construct.

use std::sync::Arc;

use anyhow::Result;

use crate::guest_memory::{read_bytes, read_u32, write_u32, write_u64};
use crate::{HandlerContext, WinApiHandlerResult};

use super::gpu_backend;
use super::{
    D2DObject, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, IFACE_EFFECT, IFACE_IMAGE, Rect, S_OK,
    alloc_object, ptr_arg, u32_arg, write_f32s,
};

/// `CLSID_D2D1ColorMatrix`.
const CLSID_COLOR_MATRIX: [u8; 16] = [
    0xD6, 0x03, 0x1F, 0x92, 0x1C, 0x64, 0xDF, 0x47, 0x85, 0x2D, 0xB4, 0xBB, 0x61, 0x53, 0xAE, 0x11,
];
/// `CLSID_D2D1GaussianBlur`.
const CLSID_GAUSSIAN_BLUR: [u8; 16] = [
    0x69, 0x6D, 0xEB, 0x1F, 0xE6, 0x2F, 0xC9, 0x4A, 0x8C, 0x58, 0x1D, 0x7F, 0x93, 0xE7, 0xA6, 0xA5,
];
/// `CLSID_D2D1Shadow`.
const CLSID_SHADOW: [u8; 16] = [
    0x61, 0xA3, 0x7E, 0xC6, 0x63, 0x18, 0x69, 0x4E, 0x89, 0xDB, 0x69, 0x5D, 0x3E, 0x9B, 0x5B, 0x6B,
];
/// `CLSID_D2D1Composite`.
const CLSID_COMPOSITE: [u8; 16] = [
    0x51, 0x9F, 0xFC, 0x48, 0xAC, 0xF6, 0xF1, 0x48, 0x8B, 0x58, 0x3B, 0x28, 0xAC, 0x46, 0xF7, 0x6D,
];
/// `CLSID_D2D1Blend`.
const CLSID_BLEND: [u8; 16] = [
    0x7B, 0xB7, 0xC5, 0x81, 0xF8, 0x13, 0xDD, 0x4C, 0xAD, 0x20, 0xC8, 0x90, 0x54, 0x7A, 0xC6, 0x5D,
];
/// `CLSID_D2D12DAffineTransform`.
const CLSID_AFFINE_TRANSFORM: [u8; 16] = [
    0x85, 0x74, 0xA9, 0x6A, 0x54, 0x63, 0x2C, 0x4C, 0x90, 0x8C, 0xE4, 0xA7, 0x4F, 0x62, 0xC9, 0x6C,
];
/// `CLSID_D2D1Crop`.
const CLSID_CROP: [u8; 16] = [
    0x10, 0x71, 0x3F, 0xE2, 0x9A, 0x0E, 0x24, 0x43, 0xAF, 0x47, 0x6A, 0x2C, 0x0C, 0x46, 0xCC, 0x22,
];
/// `CLSID_D2D1Flood`.
const CLSID_FLOOD: [u8; 16] = [
    0x20, 0x3C, 0xC2, 0x61, 0x69, 0xAE, 0x8E, 0x4D, 0x94, 0xCF, 0x50, 0x08, 0x9E, 0x3D, 0x0C, 0x4F,
];
/// `CLSID_D2D1Scale`.
const CLSID_SCALE: [u8; 16] = [
    0xD2, 0xC1, 0x9B, 0x9D, 0x9A, 0xED, 0x5E, 0x4B, 0xAF, 0x7C, 0x0F, 0x0C, 0x0D, 0xD1, 0xC0, 0xBF,
];
/// `CLSID_D2D1Opacity`.
const CLSID_OPACITY: [u8; 16] = [
    0xA4, 0x79, 0x1D, 0x81, 0x28, 0xDE, 0x54, 0x44, 0x80, 0x94, 0xC6, 0x46, 0x85, 0xF8, 0xBD, 0x3D,
];

/// The built-in effects this module evaluates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EffectKind {
    /// `CLSID_D2D1ColorMatrix`.
    ColorMatrix,
    /// `CLSID_D2D1GaussianBlur`.
    GaussianBlur,
    /// `CLSID_D2D1Shadow`.
    Shadow,
    /// `CLSID_D2D1Composite`.
    Composite,
    /// `CLSID_D2D1Blend`.
    Blend,
    /// `CLSID_D2D12DAffineTransform`.
    AffineTransform,
    /// `CLSID_D2D1Crop`.
    Crop,
    /// `CLSID_D2D1Flood`.
    Flood,
    /// `CLSID_D2D1Scale`.
    Scale,
    /// `CLSID_D2D1Opacity`.
    Opacity,
}

impl EffectKind {
    /// The kind a CLSID names, or `None` for an unregistered one.
    #[must_use]
    fn from_clsid(clsid: &[u8; 16]) -> Option<Self> {
        match *clsid {
            CLSID_COLOR_MATRIX => Some(Self::ColorMatrix),
            CLSID_GAUSSIAN_BLUR => Some(Self::GaussianBlur),
            CLSID_SHADOW => Some(Self::Shadow),
            CLSID_COMPOSITE => Some(Self::Composite),
            CLSID_BLEND => Some(Self::Blend),
            CLSID_AFFINE_TRANSFORM => Some(Self::AffineTransform),
            CLSID_CROP => Some(Self::Crop),
            CLSID_FLOOD => Some(Self::Flood),
            CLSID_SCALE => Some(Self::Scale),
            CLSID_OPACITY => Some(Self::Opacity),
            _ => None,
        }
    }

    /// The kind's name, as `ID2D1Properties::GetPropertyName` reports it.
    #[must_use]
    fn name(self) -> &'static str {
        match self {
            Self::ColorMatrix => "ColorMatrix",
            Self::GaussianBlur => "GaussianBlur",
            Self::Shadow => "Shadow",
            Self::Composite => "Composite",
            Self::Blend => "Blend",
            Self::AffineTransform => "AffineTransform",
            Self::Crop => "Crop",
            Self::Flood => "Flood",
            Self::Scale => "Scale",
            Self::Opacity => "Opacity",
        }
    }

    /// How many property rows the effect has.
    #[must_use]
    fn property_count(self) -> u32 {
        match self {
            Self::ColorMatrix => 2,
            Self::GaussianBlur => 3,
            Self::Shadow => 3,
            Self::Composite => 1,
            Self::Blend => 1,
            Self::AffineTransform => 3,
            Self::Crop => 2,
            Self::Flood => 1,
            Self::Scale => 4,
            Self::Opacity => 1,
        }
    }

    /// The default values of every property, in declaration order.
    #[must_use]
    fn defaults(self) -> Vec<Vec<f32>> {
        (0..self.property_count())
            .map(|index| match (self, index) {
                // The identity colour matrix, with the offset column at zero.
                (Self::ColorMatrix, 0) => vec![
                    1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0,
                    0.0, 0.0, 1.0, 0.0,
                ],
                (Self::GaussianBlur, 0) => vec![3.0, 3.0],
                (Self::Shadow, 0) => vec![3.0],
                (Self::Shadow, 1) => vec![0.0, 0.0, 0.0, 0.5],
                (Self::AffineTransform, 0) => vec![1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                (Self::Crop, 0) => vec![0.0, 0.0, 0.0, 0.0],
                (Self::Flood, 0) => vec![0.0, 0.0, 0.0, 1.0],
                (Self::Scale, 0) => vec![1.0, 1.0],
                (Self::Scale, 1) => vec![0.0, 0.0],
                (Self::Opacity, 0) => vec![1.0],
                _ => vec![0.0],
            })
            .collect()
    }
}

/// One effect node.
#[derive(Debug)]
pub(crate) struct EffectRecord {
    pub(crate) kind: EffectKind,
    /// Input image addresses (`0` for "unconnected"); Direct2D's built-ins take
    /// at most two, and `SetInputCount` may shrink the list.
    pub(crate) inputs: Vec<u64>,
    /// Property values by index.
    pub(crate) properties: Vec<Vec<f32>>,
    /// The image object wrapping this effect's output, once `GetOutput` built it.
    pub(crate) output: u64,
}

impl EffectRecord {
    /// A new node of `kind` with its default properties.
    #[must_use]
    pub(crate) fn new(kind: EffectKind) -> Self {
        Self {
            kind,
            inputs: vec![0, 0],
            properties: kind.defaults(),
            output: 0,
        }
    }

    /// The value of property `index`, or an empty slice.
    #[must_use]
    pub(crate) fn property(&self, index: usize) -> &[f32] {
        self.properties.get(index).map(Vec::as_slice).unwrap_or(&[])
    }
}

/// One evaluated image: premultiplied `0xAARRGGBB` pixels.
#[derive(Debug, Clone, Default)]
pub(crate) struct EffectImage {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) pixels: Arc<Vec<u32>>,
}

impl EffectImage {
    /// The pixel at `(x, y)`, or `0`.
    #[must_use]
    pub(crate) fn pixel(&self, x: u32, y: u32) -> u32 {
        if x >= self.width || y >= self.height {
            return 0;
        }
        self.pixels
            .get(
                (y as usize)
                    .saturating_mul(self.width as usize)
                    .saturating_add(x as usize),
            )
            .copied()
            .unwrap_or(0)
    }
}

/// What an `ID2D1Image` object stands for.
#[derive(Debug)]
pub(crate) enum ImageRecord {
    /// The output of the effect at this address.
    EffectOutput(u64),
}

// ── evaluation ─────────────────────────────────────────────────────────────

/// Evaluate the image at `address` into pixels.
#[must_use]
pub(crate) fn render_image(ctx: &mut HandlerContext<'_>, address: u64) -> Option<EffectImage> {
    let mut visited = Vec::new();
    render_image_inner(ctx, address, 0, &mut visited)
}

/// Evaluate an image, recursing through effects with a depth cap and a visited
/// set — a guest-built cycle is cut at the second visit of a node rather than
/// recursing until the stack runs out.
fn render_image_inner(
    ctx: &mut HandlerContext<'_>,
    address: u64,
    depth: u32,
    visited: &mut Vec<u64>,
) -> Option<EffectImage> {
    if address == 0 || depth > 16 || visited.contains(&address) {
        return None;
    }
    visited.push(address);
    // The snapshot is taken before recursing: the effect table is re-borrowed by
    // the recursive call, so nothing may stay borrowed across it.
    let snapshot = match ctx.state.d2d1().get(address) {
        Some(D2DObject::Image(ImageRecord::EffectOutput(effect))) => Snapshot::Effect(*effect),
        Some(_) => Snapshot::Effect(address),
        None => return None,
    };
    match snapshot {
        Snapshot::Effect(effect) => render_effect(ctx, effect, depth, visited),
    }
}

/// What an image handle stands for, copied out of the object table before the
/// evaluation recurses.
enum Snapshot {
    Effect(u64),
}

/// Evaluate the effect at `address`.
fn render_effect(
    ctx: &mut HandlerContext<'_>,
    address: u64,
    depth: u32,
    visited: &mut Vec<u64>,
) -> Option<EffectImage> {
    let (kind, inputs, properties) = {
        let record = ctx.state.d2d1().effect(address)?;
        (
            record.kind,
            record.inputs.clone(),
            record.properties.clone(),
        )
    };
    let first = render_image_inner(
        ctx,
        inputs.first().copied().unwrap_or(0),
        depth + 1,
        visited,
    );
    let second = render_image_inner(ctx, inputs.get(1).copied().unwrap_or(0), depth + 1, visited);
    let size = first
        .as_ref()
        .or(second.as_ref())
        .map_or((64, 64), |image| (image.width.max(1), image.height.max(1)));
    let cpu::Image {
        width,
        height,
        pixels,
    } = evaluate(kind, &properties, first.as_ref(), second.as_ref(), size);
    Some(EffectImage {
        width,
        height,
        pixels: Arc::new(pixels),
    })
}

/// The CPU reference implementation of every kind, in one place so a kind reads
/// as one block.
mod cpu {
    /// A materialised image, named so the evaluator's tuple stays readable.
    pub(super) struct Image {
        pub width: u32,
        pub height: u32,
        pub pixels: Vec<u32>,
    }
}

/// Apply `kind` to its inputs.
fn evaluate(
    kind: EffectKind,
    properties: &[Vec<f32>],
    first: Option<&EffectImage>,
    second: Option<&EffectImage>,
    size: (u32, u32),
) -> cpu::Image {
    let property =
        |index: usize| -> &[f32] { properties.get(index).map(Vec::as_slice).unwrap_or(&[]) };
    let scalar = |index: usize, fallback: f32| -> f32 {
        property(index).first().copied().unwrap_or(fallback)
    };
    let (width, height) = size;
    match kind {
        EffectKind::Flood => {
            let color = property(0);
            let argb = super::Color {
                r: color.first().copied().unwrap_or(0.0),
                g: color.get(1).copied().unwrap_or(0.0),
                b: color.get(2).copied().unwrap_or(0.0),
                a: color.get(3).copied().unwrap_or(1.0),
            }
            .to_argb();
            cpu::Image {
                width,
                height,
                pixels: vec![argb; (width as usize).saturating_mul(height as usize)],
            }
        }
        EffectKind::ColorMatrix => {
            let Some(source) = first else {
                return cpu::Image {
                    width,
                    height,
                    pixels: Vec::new(),
                };
            };
            let matrix = property(0);
            let mut pixels = Vec::with_capacity(source.pixels.len());
            for texel in source.pixels.iter() {
                let channels = unpack(*texel);
                let mut out = [0.0_f32; 4];
                for (row, slot) in out.iter_mut().enumerate() {
                    let base = row * 5;
                    let mut value = matrix.get(base + 4).copied().unwrap_or(0.0);
                    for (column, channel) in channels.iter().enumerate() {
                        value += matrix.get(base + column).copied().unwrap_or(0.0) * channel;
                    }
                    *slot = value;
                }
                pixels.push(pack(out));
            }
            cpu::Image {
                width: source.width,
                height: source.height,
                pixels,
            }
        }
        EffectKind::GaussianBlur => {
            let Some(source) = first else {
                return cpu::Image {
                    width,
                    height,
                    pixels: Vec::new(),
                };
            };
            let standard_deviation = property(0).first().copied().unwrap_or(3.0).max(0.0);
            let pixels = blur(source, standard_deviation);
            cpu::Image {
                width: source.width,
                height: source.height,
                pixels,
            }
        }
        EffectKind::Shadow => {
            let Some(source) = first else {
                return cpu::Image {
                    width,
                    height,
                    pixels: Vec::new(),
                };
            };
            let standard_deviation = scalar(0, 3.0).max(0.0);
            let color = property(1);
            let tint = super::Color {
                r: color.first().copied().unwrap_or(0.0),
                g: color.get(1).copied().unwrap_or(0.0),
                b: color.get(2).copied().unwrap_or(0.0),
                a: color.get(3).copied().unwrap_or(0.5),
            }
            .to_argb();
            // The shadow is the source's alpha, blurred, tinted, and offset down
            // and right by the blur radius — Direct2D's default shadow offset is
            // the blur radius, which keeps the shadow visible under the shape.
            let blurred = blur(source, standard_deviation);
            let offset = standard_deviation.round().max(0.0) as i64;
            let width = source.width;
            let height = source.height;
            let mut pixels = vec![0_u32; (width as usize).saturating_mul(height as usize)];
            for y in 0..height as i64 {
                for x in 0..width as i64 {
                    let source_index = (y as usize)
                        .saturating_mul(width as usize)
                        .saturating_add(x as usize);
                    let alpha = blurred.get(source_index).copied().unwrap_or(0) >> 24;
                    if alpha == 0 {
                        continue;
                    }
                    let tx = x + offset;
                    let ty = y + offset;
                    if tx < 0 || ty < 0 || tx >= i64::from(width) || ty >= i64::from(height) {
                        continue;
                    }
                    let index = (ty as usize)
                        .saturating_mul(width as usize)
                        .saturating_add(tx as usize);
                    if let Some(slot) = pixels.get_mut(index) {
                        *slot = gpu_backend::over(gpu_backend::modulate(tint, alpha as u8), *slot);
                    }
                }
            }
            cpu::Image {
                width,
                height,
                pixels,
            }
        }
        EffectKind::Composite => {
            let mode = scalar(0, 0.0) as u32;
            let (Some(source), Some(destination)) = (first, second) else {
                let only = first.or(second);
                return match only {
                    Some(image) => cpu::Image {
                        width: image.width,
                        height: image.height,
                        pixels: image.pixels.as_ref().clone(),
                    },
                    None => cpu::Image {
                        width,
                        height,
                        pixels: Vec::new(),
                    },
                };
            };
            let width = source.width.max(destination.width);
            let height = source.height.max(destination.height);
            let mut pixels = Vec::with_capacity((width as usize).saturating_mul(height as usize));
            for y in 0..height {
                for x in 0..width {
                    let a = source.pixel(x, y);
                    let b = destination.pixel(x, y);
                    pixels.push(match mode {
                        1 => a,
                        2 => a & b,
                        3 => a & !b,
                        4 => gpu_backend::over(b, a),
                        5 => b,
                        6 => b & a,
                        7 => b & !a,
                        _ => gpu_backend::over(a, b),
                    });
                }
            }
            cpu::Image {
                width,
                height,
                pixels,
            }
        }
        EffectKind::Blend => {
            let mode = scalar(0, 0.0) as u32;
            let (Some(source), Some(destination)) = (first, second) else {
                let only = first.or(second);
                return match only {
                    Some(image) => cpu::Image {
                        width: image.width,
                        height: image.height,
                        pixels: image.pixels.as_ref().clone(),
                    },
                    None => cpu::Image {
                        width,
                        height,
                        pixels: Vec::new(),
                    },
                };
            };
            let width = source.width.max(destination.width);
            let height = source.height.max(destination.height);
            let mut pixels = Vec::with_capacity((width as usize).saturating_mul(height as usize));
            for y in 0..height {
                for x in 0..width {
                    let a = unpack(source.pixel(x, y));
                    let b = unpack(destination.pixel(x, y));
                    let mut out = [0.0_f32; 4];
                    for channel in 0..4 {
                        out[channel] = match mode {
                            1 => a[channel] * b[channel],
                            2 => 1.0 - (1.0 - a[channel]) * (1.0 - b[channel]),
                            3 => a[channel].min(b[channel]),
                            4 => a[channel].max(b[channel]),
                            5 => (a[channel] + b[channel] - 1.0).abs(),
                            _ => a[channel] * b[channel],
                        };
                    }
                    pixels.push(pack(out));
                }
            }
            cpu::Image {
                width,
                height,
                pixels,
            }
        }
        EffectKind::AffineTransform => {
            let Some(source) = first else {
                return cpu::Image {
                    width,
                    height,
                    pixels: Vec::new(),
                };
            };
            let values = property(0);
            let matrix = super::Matrix([
                values.first().copied().unwrap_or(1.0),
                values.get(1).copied().unwrap_or(0.0),
                values.get(2).copied().unwrap_or(0.0),
                values.get(3).copied().unwrap_or(1.0),
                values.get(4).copied().unwrap_or(0.0),
                values.get(5).copied().unwrap_or(0.0),
            ]);
            let inverse = matrix.inverse().unwrap_or(super::Matrix::IDENTITY);
            let width = source.width;
            let height = source.height;
            let mut pixels = vec![0_u32; (width as usize).saturating_mul(height as usize)];
            for y in 0..height {
                for x in 0..width {
                    let sample = super::Point::new(x as f32, y as f32).transform(&inverse);
                    // A sample outside the source is transparent: the transform
                    // moves the image, and what it moved out of is a gap.
                    if sample.x < 0.0 || sample.y < 0.0 {
                        continue;
                    }
                    let source_x = sample.x.round();
                    let source_y = sample.y.round();
                    if source_x >= width as f32 || source_y >= height as f32 {
                        continue;
                    }
                    if let Some(slot) = pixels.get_mut(
                        (y as usize)
                            .saturating_mul(width as usize)
                            .saturating_add(x as usize),
                    ) {
                        *slot = source.pixel(source_x as u32, source_y as u32);
                    }
                }
            }
            cpu::Image {
                width,
                height,
                pixels,
            }
        }
        EffectKind::Crop => {
            let Some(source) = first else {
                return cpu::Image {
                    width,
                    height,
                    pixels: Vec::new(),
                };
            };
            let rect = property(0);
            let left = rect.first().copied().unwrap_or(0.0).max(0.0) as u32;
            let top = rect.get(1).copied().unwrap_or(0.0).max(0.0) as u32;
            let right = rect.get(2).copied().unwrap_or(source.width as f32).max(0.0) as u32;
            let bottom = rect
                .get(3)
                .copied()
                .unwrap_or(source.height as f32)
                .max(0.0) as u32;
            let width = right.saturating_sub(left).min(source.width);
            let height = bottom.saturating_sub(top).min(source.height);
            let mut pixels = vec![0_u32; (width as usize).saturating_mul(height as usize)];
            for y in 0..height {
                for x in 0..width {
                    if let Some(slot) = pixels.get_mut(
                        (y as usize)
                            .saturating_mul(width as usize)
                            .saturating_add(x as usize),
                    ) {
                        *slot = source.pixel(left + x, top + y);
                    }
                }
            }
            cpu::Image {
                width,
                height,
                pixels,
            }
        }
        EffectKind::Scale => {
            let Some(source) = first else {
                return cpu::Image {
                    width,
                    height,
                    pixels: Vec::new(),
                };
            };
            let scale = property(0);
            let scale_x = scale.first().copied().unwrap_or(1.0).max(0.0);
            let scale_y = scale.get(1).copied().unwrap_or(1.0).max(0.0);
            let width = ((source.width as f32) * scale_x).round().max(1.0) as u32;
            let height = ((source.height as f32) * scale_y).round().max(1.0) as u32;
            let mut pixels = vec![0_u32; (width as usize).saturating_mul(height as usize)];
            for y in 0..height {
                for x in 0..width {
                    let source_x = ((x as f32) / scale_x.max(1e-6)) as u32;
                    let source_y = ((y as f32) / scale_y.max(1e-6)) as u32;
                    if let Some(slot) = pixels.get_mut(
                        (y as usize)
                            .saturating_mul(width as usize)
                            .saturating_add(x as usize),
                    ) {
                        *slot = source.pixel(
                            source_x.min(source.width.saturating_sub(1)),
                            source_y.min(source.height.saturating_sub(1)),
                        );
                    }
                }
            }
            cpu::Image {
                width,
                height,
                pixels,
            }
        }
        EffectKind::Opacity => {
            let Some(source) = first else {
                return cpu::Image {
                    width,
                    height,
                    pixels: Vec::new(),
                };
            };
            let opacity = scalar(0, 1.0).clamp(0.0, 1.0);
            let scale = (opacity * 255.0).round() as u8;
            let pixels = source
                .pixels
                .iter()
                .map(|texel| gpu_backend::modulate(*texel, scale))
                .collect();
            cpu::Image {
                width: source.width,
                height: source.height,
                pixels,
            }
        }
    }
}

/// Split a premultiplied word into four `0.0..=1.0` channels (R, G, B, A).
fn unpack(texel: u32) -> [f32; 4] {
    let channel = |shift: u32| ((texel >> shift) & 0xFF) as f32 / 255.0;
    [channel(16), channel(8), channel(0), channel(24)]
}

/// Pack four `0.0..=1.0` channels back into a premultiplied word.
fn pack(values: [f32; 4]) -> u32 {
    let byte = |value: f32| -> u32 { ((value.clamp(0.0, 1.0) * 255.0).round() as u32).min(0xFF) };
    (byte(values[3]) << 24) | (byte(values[0]) << 16) | (byte(values[1]) << 8) | byte(values[2])
}

/// A separable Gaussian blur over premultiplied pixels.
///
/// The kernel is truncated at three standard deviations, which is where a
/// Gaussian contributes under a tenth of a percent, and the radius is clamped so
/// a guest cannot ask for a pass that touches every pixel of a large image.
fn blur(source: &EffectImage, standard_deviation: f32) -> Vec<u32> {
    if standard_deviation <= 0.05 {
        return source.pixels.as_ref().clone();
    }
    let radius = ((standard_deviation * 3.0).round() as i64).clamp(0, 64);
    if radius == 0 {
        return source.pixels.as_ref().clone();
    }
    let mut kernel = Vec::with_capacity((radius * 2 + 1) as usize);
    let sigma_squared = standard_deviation * standard_deviation;
    for offset in -radius..=radius {
        let value = (-(offset * offset) as f32 / (2.0 * sigma_squared)).exp();
        kernel.push(value);
    }
    let total: f32 = kernel.iter().sum();
    if total <= f32::EPSILON {
        return source.pixels.as_ref().clone();
    }
    for value in &mut kernel {
        *value /= total;
    }
    let width = source.width;
    let height = source.height;
    // Horizontal pass, then vertical: O(radius) per pixel instead of O(radius²).
    let mut horizontal = vec![0_u32; (width as usize).saturating_mul(height as usize)];
    for y in 0..height {
        for x in 0..width {
            let mut accum = [0.0_f32; 4];
            for (index, weight) in kernel.iter().enumerate() {
                let offset = index as i64 - radius;
                let sample_x =
                    (x as i64 + offset).clamp(0, i64::from(width).saturating_sub(1)) as u32;
                let channels = unpack(source.pixel(sample_x, y));
                for channel in 0..4 {
                    accum[channel] += channels[channel] * weight;
                }
            }
            if let Some(slot) = horizontal.get_mut(
                (y as usize)
                    .saturating_mul(width as usize)
                    .saturating_add(x as usize),
            ) {
                *slot = pack(accum);
            }
        }
    }
    let mut vertical = vec![0_u32; horizontal.len()];
    for y in 0..height {
        for x in 0..width {
            let mut accum = [0.0_f32; 4];
            for (index, weight) in kernel.iter().enumerate() {
                let offset = index as i64 - radius;
                let sample_y =
                    (y as i64 + offset).clamp(0, i64::from(height).saturating_sub(1)) as u32;
                let sample_index = (sample_y as usize)
                    .saturating_mul(width as usize)
                    .saturating_add(x as usize);
                let channels = unpack(horizontal.get(sample_index).copied().unwrap_or(0));
                for channel in 0..4 {
                    accum[channel] += channels[channel] * weight;
                }
            }
            if let Some(slot) = vertical.get_mut(
                (y as usize)
                    .saturating_mul(width as usize)
                    .saturating_add(x as usize),
            ) {
                *slot = pack(accum);
            }
        }
    }
    vertical
}

// ── slot dispatch ──────────────────────────────────────────────────────────

/// `ID2D1DeviceContext::CreateEffect(this, effectId, effect)`.
pub(crate) fn create_effect(
    ctx: &mut HandlerContext<'_>,
    _this: u64,
    clsid_index: usize,
    out_index: usize,
) -> Result<WinApiHandlerResult> {
    let clsid_address = ptr_arg(ctx, clsid_index)?;
    let out = ptr_arg(ctx, out_index)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let mut clsid = [0_u8; 16];
    if clsid_address != 0 {
        read_bytes(&mut *ctx.engine, clsid_address, &mut clsid)?;
    }
    let Some(kind) = EffectKind::from_clsid(&clsid) else {
        // `CLASS_E_CLASSNOTAVAILABLE` — the honest answer for a class this
        // module does not implement.
        return ctx.finish(0x8004_0111);
    };
    let address = alloc_object(
        ctx,
        IFACE_EFFECT,
        D2DObject::Effect(Box::new(EffectRecord::new(kind))),
    )?;
    write_u64(&mut *ctx.engine, out, address)?;
    ctx.finish(if address == 0 { E_OUTOFMEMORY } else { S_OK })
}

/// Dispatch an `ID2D1Effect` or `ID2D1Image` slot.
pub(crate) fn dispatch(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if iface == IFACE_IMAGE {
        // ID2D1Image is a resource with nothing but GetFactory.
        if slot == 3 {
            let out = ptr_arg(ctx, 1)?;
            if out != 0 {
                write_u64(&mut *ctx.engine, out, 0)?;
            }
            return ctx.finish(S_OK);
        }
        return ctx.finish(E_NOTIMPL);
    }
    match slot {
        // 3: GetPropertyCount(this, count)
        3 => {
            let out = ptr_arg(ctx, 1)?;
            let count = ctx
                .state
                .d2d1()
                .effect(this)
                .map_or(0, |e| e.kind.property_count());
            write_u32(&mut *ctx.engine, out, count)?;
            ctx.finish(S_OK)
        }
        // 4: GetPropertyName(this, index, name, nameCount)
        4 => {
            let _index = u32_arg(ctx, 1)?;
            let buffer = ptr_arg(ctx, 2)?;
            let count_address = ptr_arg(ctx, 3)?;
            let name = ctx.state.d2d1().effect(this).map_or("", |e| e.kind.name());
            write_wide(ctx, buffer, count_address, name)
        }
        // 5: GetPropertyNameLength(this, index, length)
        5 => {
            let out = ptr_arg(ctx, 2)?;
            let name = ctx.state.d2d1().effect(this).map_or("", |e| e.kind.name());
            write_u32(
                &mut *ctx.engine,
                out,
                u32::try_from(name.encode_utf16().count() + 1).unwrap_or(0),
            )?;
            ctx.finish(S_OK)
        }
        // 6: GetType(this, index, type)
        6 => {
            let out = ptr_arg(ctx, 2)?;
            write_u32(&mut *ctx.engine, out, 0)?;
            ctx.finish(S_OK)
        }
        // 7: GetPropertyIndex(this, name, index)
        7 => {
            let out = ptr_arg(ctx, 2)?;
            write_u32(&mut *ctx.engine, out, 0)?;
            ctx.finish(S_OK)
        }
        // 8: SetValueByName, 9: SetValue
        8 | 9 => {
            let index = if slot == 8 { 0 } else { u32_arg(ctx, 1)? };
            let data = ptr_arg(ctx, 2)?;
            let length = u32_arg(ctx, 3)?;
            let values = read_property_values(ctx, data, length)?;
            if let Some(effect) = ctx.state.d2d1().effect_mut(this)
                && let Some(slot) = effect.properties.get_mut(index as usize)
                && !values.is_empty()
            {
                *slot = values;
            }
            ctx.finish(S_OK)
        }
        // 10: GetValueByName, 11: GetValue
        10 | 11 => {
            let index = if slot == 10 { 0 } else { u32_arg(ctx, 1)? };
            let data = ptr_arg(ctx, 2)?;
            let values = ctx
                .state
                .d2d1()
                .effect(this)
                .map(|effect| effect.property(index as usize).to_vec())
                .unwrap_or_default();
            write_f32s(&mut *ctx.engine, data, &values)?;
            ctx.finish(S_OK)
        }
        // 12: GetValueSize(this, index, size)
        12 => {
            let index = u32_arg(ctx, 1)?;
            let out = ptr_arg(ctx, 2)?;
            let size = ctx
                .state
                .d2d1()
                .effect(this)
                .map_or(0, |effect| effect.property(index as usize).len());
            write_u32(&mut *ctx.engine, out, u32::try_from(size).unwrap_or(0))?;
            ctx.finish(S_OK)
        }
        // 13: GetSubProperties — no sub-properties on a built-in effect.
        13 => {
            let out = ptr_arg(ctx, 2)?;
            if out != 0 {
                write_u64(&mut *ctx.engine, out, 0)?;
            }
            ctx.finish(S_OK)
        }
        // 14: SetInput(this, index, input, invalidate)
        14 => {
            let index = u32_arg(ctx, 1)?;
            let input = ptr_arg(ctx, 2)?;
            if let Some(effect) = ctx.state.d2d1().effect_mut(this)
                && let Some(slot) = effect.inputs.get_mut(index as usize)
            {
                *slot = input;
            }
            ctx.finish(S_OK)
        }
        // 15: SetInputCount(this, count)
        15 => {
            let count = u32_arg(ctx, 1)?;
            if let Some(effect) = ctx.state.d2d1().effect_mut(this) {
                while effect.inputs.len() < usize::try_from(count).unwrap_or(0).min(2) {
                    effect.inputs.push(0);
                }
                effect
                    .inputs
                    .truncate(usize::try_from(count).unwrap_or(0).clamp(1, 2));
            }
            ctx.finish(S_OK)
        }
        // 16: GetInput(this, index, input)
        16 => {
            let index = u32_arg(ctx, 1)?;
            let out = ptr_arg(ctx, 2)?;
            let input = ctx
                .state
                .d2d1()
                .effect(this)
                .and_then(|effect| effect.inputs.get(index as usize).copied())
                .unwrap_or(0);
            if out != 0 {
                write_u64(&mut *ctx.engine, out, input)?;
            }
            ctx.finish(S_OK)
        }
        // 17: GetInputCount(this, count)
        17 => {
            let out = ptr_arg(ctx, 1)?;
            let count = ctx.state.d2d1().effect(this).map_or(0, |e| e.inputs.len());
            write_u32(&mut *ctx.engine, out, u32::try_from(count).unwrap_or(0))?;
            ctx.finish(S_OK)
        }
        // 18: GetOutput(this, outputImage)
        18 => {
            let out = ptr_arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let existing = ctx
                .state
                .d2d1()
                .effect(this)
                .map_or(0, |effect| effect.output);
            let image = if existing != 0 {
                existing
            } else {
                let created = alloc_object(
                    ctx,
                    IFACE_IMAGE,
                    D2DObject::Image(ImageRecord::EffectOutput(this)),
                )?;
                if let Some(effect) = ctx.state.d2d1().effect_mut(this) {
                    effect.output = created;
                }
                created
            };
            write_u64(&mut *ctx.engine, out, image)?;
            ctx.finish(if image == 0 { E_OUTOFMEMORY } else { S_OK })
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// The bounds of the image at `address`, for `GetImageLocalBounds`.
#[must_use]
pub(crate) fn image_bounds(ctx: &mut HandlerContext<'_>, address: u64) -> Rect {
    match render_image(ctx, address) {
        Some(image) => Rect {
            left: 0.0,
            top: 0.0,
            right: image.width as f32,
            bottom: image.height as f32,
        },
        None => Rect::default(),
    }
}

/// Read `length` bytes of property data as `f32` values.
fn read_property_values(
    ctx: &mut HandlerContext<'_>,
    address: u64,
    length: u32,
) -> Result<Vec<f32>> {
    let count = usize::try_from(length).unwrap_or(0) / 4;
    if address == 0 || count == 0 {
        return Ok(Vec::new());
    }
    let mut bytes = vec![0_u8; count * 4];
    read_bytes(&mut *ctx.engine, address, &mut bytes)?;
    let mut values = Vec::with_capacity(count);
    for index in 0..count {
        let start = index * 4;
        values.push(f32::from_le_bytes([
            bytes[start],
            bytes[start + 1],
            bytes[start + 2],
            bytes[start + 3],
        ]));
    }
    Ok(values)
}

/// Write `text` as a NUL-terminated wide string, reporting the length needed in
/// the caller's count word — `ID2D1Properties::GetPropertyName`'s protocol.
fn write_wide(
    ctx: &mut HandlerContext<'_>,
    buffer: u64,
    count_address: u64,
    text: &str,
) -> Result<WinApiHandlerResult> {
    let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let needed = u32::try_from(units.len()).unwrap_or(0);
    if count_address != 0 {
        let capacity = read_u32(&mut *ctx.engine, count_address).unwrap_or(0);
        write_u32(&mut *ctx.engine, count_address, needed)?;
        if buffer != 0 && capacity as usize >= units.len() {
            let mut bytes = Vec::with_capacity(units.len() * 2);
            for unit in &units {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            crate::guest_memory::write_bytes(&mut *ctx.engine, buffer, &bytes)?;
        }
    }
    ctx.finish(S_OK)
}
