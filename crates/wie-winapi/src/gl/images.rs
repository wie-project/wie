//! The functions of textures, samplers, framebuffers and pixels.

use std::sync::Arc;

use anyhow::Result;
use safe_metal::blit::{Aspect, TextureRegion};
use safe_metal::buffer::Buffer as MetalBuffer;
use safe_metal::texture::{PixelFormat, Texture as MetalTexture};

use super::encode::{Rows, Work, new_buffer};
use super::pixels::{self, Format};
use super::state::{
    Attachment, Framebuffer, INVALID_ENUM, INVALID_FRAMEBUFFER_OPERATION, INVALID_OPERATION,
    INVALID_VALUE, Objects, Source, target_index,
};
use super::texture::{DEEPEST, LARGEST, Params, Texture, narrow, whole};
use super::{Call, GL_TEXTURE_1D_ARRAY, GL_TEXTURE_2D, GL_TEXTURE_3D, GL_TEXTURE_CUBE_MAP};
use crate::vulkan::format::numeric;
use crate::vulkan::meta::Stretch;
use crate::{HandlerContext, WinApiHandlerResult};

const GL_DEPTH_STENCIL: u32 = 0x84F9;
const GL_DEPTH_COMPONENT: u32 = 0x1902;
const GL_STENCIL_INDEX: u32 = 0x1901;
const GL_PIXEL_PACK_BUFFER: u32 = 0x88EB;
const GL_PIXEL_UNPACK_BUFFER: u32 = 0x88EC;

// ── Texture objects ────────────────────────────────────────────────────────

pub(super) fn gen_textures(call: &mut Call<'_>) -> Result<u64> {
    call.generate(|call, name| {
        let _new = call.objects.textures.insert(name, Texture::default());
    })
}

pub(super) fn delete_textures(call: &mut Call<'_>) -> Result<u64> {
    for name in call.names()?.into_iter().filter(|name| *name != 0) {
        let _old = call.objects.textures.remove(&name);
        for unit in &mut call.context.units {
            for bound in unit.textures.iter_mut().filter(|bound| **bound == name) {
                *bound = 0;
            }
        }
        detach(
            call,
            |attachment| matches!(attachment, Attachment::Texture { name: it, .. } if it == name),
        );
    }
    Ok(0)
}

/// Take what was deleted off the framebuffers that are bound.
fn detach(call: &mut Call<'_>, gone: impl Fn(Attachment) -> bool) {
    let context = &mut *call.context;
    for name in [context.draw_framebuffer, context.read_framebuffer] {
        if let Some(framebuffer) = context.framebuffers.get_mut(&name) {
            let planes = [&mut framebuffer.depth, &mut framebuffer.stencil];
            for attachment in framebuffer.colors.iter_mut().chain(planes) {
                if gone(*attachment) {
                    *attachment = Attachment::None;
                }
            }
        }
    }
}

pub(super) fn is_texture(call: &mut Call<'_>) -> Result<u64> {
    let name = call.u32(0)?;
    let texture = call.objects.textures.get(&name);
    Ok(texture.is_some_and(|texture| texture.target != 0).into())
}

pub(super) fn active_texture(call: &mut Call<'_>) -> Result<u64> {
    let unit = usize::try_from(call.u32(0)?.wrapping_sub(0x84C0))?;
    if unit < call.context.units.len() {
        call.context.active_unit = unit;
    } else {
        call.context.fail(INVALID_ENUM);
    }
    Ok(0)
}

pub(super) fn bind_texture(call: &mut Call<'_>) -> Result<u64> {
    let (target, name) = (call.u32(0)?, call.u32(1)?);
    let Some(index) = target_index(target) else {
        call.context.fail(INVALID_ENUM);
        return Ok(0);
    };
    if name != 0 {
        let texture = call.objects.textures.entry(name).or_default();
        if texture.target == 0 {
            *texture = Texture::new(target);
        } else if texture.target != target {
            call.context.fail(INVALID_OPERATION);
            return Ok(0);
        }
    }
    let unit = call.context.units.get_mut(call.context.active_unit);
    if let Some(slot) = unit.and_then(|unit| unit.textures.get_mut(index)) {
        *slot = name;
    }
    Ok(0)
}

/// What an image target means: the texture's own target, and the face of a cube.
const fn image_target(target: u32) -> (u32, u32) {
    match target {
        0x8515..=0x851A => (GL_TEXTURE_CUBE_MAP, target - 0x8515),
        _ => (target, 0),
    }
}

/// The texture a call names by its target. Texture 0 is not one: nothing in the
/// core profile draws with it.
fn bound(call: &mut Call<'_>, target: u32) -> Option<u32> {
    let name = call.context.bound_texture(image_target(target).0);
    if call.objects.textures.contains_key(&name) {
        return Some(name);
    }
    // The proxies only ask whether a size would do.
    if !matches!(
        target,
        0x8063 | 0x8064 | 0x8070 | 0x851B | 0x8C19 | 0x8C1B | 0x84F7
    ) {
        call.context.fail(INVALID_OPERATION);
    }
    None
}

/// The four values of a parameter call: one of `KIND`, or a pointer to them.
fn parameter<const KIND: u8, const POINTER: bool>(
    call: &mut Call<'_>,
    name: u32,
) -> Result<[f64; 4]> {
    let float = |bits: u32| {
        if KIND == b'f' {
            f64::from(f32::from_bits(bits))
        } else {
            f64::from(bits.cast_signed())
        }
    };
    if !POINTER {
        let value = if KIND == b'f' {
            call.f32(2)?.to_bits()
        } else {
            call.u32(2)?
        };
        return Ok([float(value), 0.0, 0.0, 0.0]);
    }
    let values = call.ptr(2)?;
    // Only the border and the swizzle have four.
    if matches!(name, 0x1004 | 0x8E46) {
        return Ok(call.engine_words::<4>(values)?.map(float));
    }
    let [value] = call.engine_words(values)?;
    Ok([float(value), 0.0, 0.0, 0.0])
}

/// `glTexParameter{i,f}[v]`.
pub(super) fn texture_parameter<const KIND: u8, const POINTER: bool>(
    call: &mut Call<'_>,
) -> Result<u64> {
    let (target, name) = (call.u32(0)?, call.u32(1)?);
    let values = parameter::<KIND, POINTER>(call, name)?;
    let Some(texture) = bound(call, target) else {
        return Ok(0);
    };
    let Some(texture) = call.objects.textures.get_mut(&texture) else {
        return Ok(0);
    };
    if texture.params.set(name, values) {
        return Ok(0);
    }
    let value = whole(values[0]);
    match name {
        0x813C => texture.levels[0] = value,
        0x813D => texture.levels[1] = value,
        0x8E42..=0x8E45 => texture.swizzle[usize::try_from(name - 0x8E42)?] = value,
        0x8E46 => texture.swizzle = values.map(whole),
        // `GL_GENERATE_MIPMAP` and `GL_DEPTH_TEXTURE_MODE` of the old profile.
        0x8191 | 0x884B => {}
        _ => {
            call.context.fail(INVALID_ENUM);
            return Ok(0);
        }
    }
    texture.touch();
    Ok(0)
}

fn write_parameter<const KIND: u8>(call: &mut Call<'_>, values: Option<Vec<f64>>) -> Result<u64> {
    let out = call.ptr(2)?;
    let Some(values) = values else {
        call.context.fail(INVALID_ENUM);
        return Ok(0);
    };
    let word = |value: &f64| {
        if KIND == b'f' {
            narrow(*value).to_bits()
        } else {
            whole(*value)
        }
    };
    let words: Vec<u32> = values.iter().map(word).collect();
    call.write_words(out, &words)?;
    Ok(0)
}

pub(super) fn get_texture_parameter<const KIND: u8>(call: &mut Call<'_>) -> Result<u64> {
    let (target, name) = (call.u32(0)?, call.u32(1)?);
    let Some(texture) = bound(call, target) else {
        return Ok(0);
    };
    let texture = call.objects.textures.get(&texture);
    let values = texture.and_then(|texture| match name {
        0x813C => Some(vec![texture.levels[0].into()]),
        0x813D => Some(vec![texture.levels[1].into()]),
        0x8E42..=0x8E45 => {
            let channel = usize::try_from(name - 0x8E42).ok()?;
            Some(vec![f64::from(*texture.swizzle.get(channel)?)])
        }
        0x8E46 => Some(texture.swizzle.map(f64::from).to_vec()),
        _ => texture.params.get(name),
    });
    write_parameter::<KIND>(call, values)
}

pub(super) fn get_level_parameter<const KIND: u8>(call: &mut Call<'_>) -> Result<u64> {
    let (target, level) = (call.u32(0)?, call.u32(1)?);
    let (name, out) = (call.u32(2)?, call.ptr(3)?);
    let Some(texture) = bound(call, target) else {
        call.write_words(out, &[0])?;
        return Ok(0);
    };
    let value = call.objects.textures.get(&texture).map_or(0, |texture| {
        if !texture.is_defined(level) {
            return 0;
        }
        let [width, height, depth] = texture.level(level);
        let depth = if texture.target == GL_TEXTURE_CUBE_MAP {
            1
        } else {
            depth
        };
        texture.format.map_or(0, |format| match name {
            0x1000 => width,
            0x1001 => height,
            0x8071 => depth,
            0x1003 => format.internal,
            0x86A1 => format.pixel.is_compressed().into(),
            0x86A0 => {
                let rows = format.pixel.row_count(height);
                format.pixel.min_bytes_per_row(width).saturating_mul(rows)
            }
            _ => channel_bits(format, name),
        })
    });
    let word = if KIND == b'f' {
        narrow(value.into()).to_bits()
    } else {
        value
    };
    call.write_words(out, &[word])?;
    Ok(0)
}

/// `GL_TEXTURE_RED_SIZE` and the names after it.
fn channel_bits(format: Format, name: u32) -> u32 {
    use pixels::Base;
    let channels = match format.base {
        Base::Red => 1,
        Base::Rg => 2,
        Base::Rgb => 3,
        Base::Rgba => 4,
        Base::Depth | Base::DepthStencil if name == 0x884A => {
            return if format.pixel == PixelFormat::Depth16Unorm {
                16
            } else {
                24
            };
        }
        Base::DepthStencil | Base::Stencil if name == 0x88F1 => return 8,
        _ => 0,
    };
    let stored = format.pixel.bytes_per_pixel().unwrap_or(0);
    let count = match channels {
        3 => 4,
        count => count,
    };
    let channel = name.wrapping_sub(0x805C);
    if channel < channels {
        (stored * 8).checked_div(count).unwrap_or(0)
    } else {
        0
    }
}

// ── Samplers ───────────────────────────────────────────────────────────────

pub(super) fn gen_samplers(call: &mut Call<'_>) -> Result<u64> {
    call.generate(|call, name| {
        let _new = call.objects.samplers.insert(name, Params::default());
    })
}

pub(super) fn delete_samplers(call: &mut Call<'_>) -> Result<u64> {
    for name in call.names()? {
        let _old = call.objects.samplers.remove(&name);
        for unit in call
            .context
            .units
            .iter_mut()
            .filter(|unit| unit.sampler == name)
        {
            unit.sampler = 0;
        }
    }
    Ok(0)
}

pub(super) fn is_sampler(call: &mut Call<'_>) -> Result<u64> {
    let name = call.u32(0)?;
    Ok(call.objects.samplers.contains_key(&name).into())
}

pub(super) fn bind_sampler(call: &mut Call<'_>) -> Result<u64> {
    let (unit, name) = (usize::try_from(call.u32(0)?)?, call.u32(1)?);
    match call.context.units.get_mut(unit) {
        Some(unit) => unit.sampler = name,
        None => call.context.fail(INVALID_VALUE),
    }
    Ok(0)
}

pub(super) fn sampler_parameter<const KIND: u8, const POINTER: bool>(
    call: &mut Call<'_>,
) -> Result<u64> {
    let (sampler, name) = (call.u32(0)?, call.u32(1)?);
    let values = parameter::<KIND, POINTER>(call, name)?;
    match call.objects.samplers.get_mut(&sampler) {
        Some(params) => {
            if !params.set(name, values) {
                call.context.fail(INVALID_ENUM);
            }
        }
        None => call.context.fail(INVALID_OPERATION),
    }
    Ok(0)
}

pub(super) fn get_sampler_parameter<const KIND: u8>(call: &mut Call<'_>) -> Result<u64> {
    let (sampler, name) = (call.u32(0)?, call.u32(1)?);
    let params = call.objects.samplers.get(&sampler);
    let values = params.and_then(|params| params.get(name));
    write_parameter::<KIND>(call, values)
}

// ── Images ─────────────────────────────────────────────────────────────────

/// A size of `DIMENSIONS` numbers as the program gives it; the others are 1.
fn size_from<const DIMENSIONS: usize>(
    call: &mut Call<'_>,
    first: usize,
) -> Result<Option<[u32; 3]>> {
    let mut size = [1; 3];
    for (axis, slot) in size.iter_mut().enumerate().take(DIMENSIONS) {
        let Ok(value) = u32::try_from(call.i32(first + axis)?) else {
            call.context.fail(INVALID_VALUE);
            return Ok(None);
        };
        *slot = value;
    }
    Ok(Some(size))
}

fn origin_from<const DIMENSIONS: usize>(
    call: &mut Call<'_>,
    first: usize,
) -> Result<Option<[u32; 3]>> {
    let origin = size_from::<DIMENSIONS>(call, first)?;
    Ok(origin.map(|mut origin| {
        for slot in origin.iter_mut().skip(DIMENSIONS) {
            *slot = 0;
        }
        origin
    }))
}

/// The rows of a one-dimensional array are its layers.
const fn stored(target: u32, [x, y, z]: [u32; 3], one: u32) -> [u32; 3] {
    if target == GL_TEXTURE_1D_ARRAY {
        [x, one, y]
    } else {
        [x, y, z]
    }
}

/// The bytes a call points to, in the program's memory or in a buffer.
fn source_bytes(call: &mut Call<'_>, data: u64, length: usize) -> Result<Option<Vec<u8>>> {
    let length = u64::try_from(length)?;
    let buffer = call.context.bound_buffer(GL_PIXEL_UNPACK_BUFFER);
    if buffer != 0 {
        let bytes = call.objects.read_buffer(buffer, data, length);
        if bytes.is_none() {
            call.context.fail(INVALID_OPERATION);
        }
        return Ok(bytes);
    }
    Ok(Some(call.read(data, length)?))
}

/// Put a program's texels in part of a level.
fn fill(
    call: &mut Call<'_>,
    name: u32,
    level: u32,
    (origin, size): ([u32; 3], [u32; 3]),
    (format, kind): (u32, u32),
    data: u64,
) -> Result<()> {
    let texture = call.objects.textures.get(&name);
    let found = texture
        .and_then(|texture| Some((texture.target, texture.format?, texture.texture.clone()?)));
    let Some((target, stored_format, storage)) = found else {
        return Ok(());
    };
    let Some(extent) = call.context.unpack.extent(format, kind, size) else {
        call.context.fail(INVALID_ENUM);
        return Ok(());
    };
    let start = data.wrapping_add(u64::try_from(extent.start)?);
    let Some(bytes) = source_bytes(call, start, extent.len)? else {
        return Ok(());
    };
    let pixel = stored_format.pixel;
    let combined = pixel.is_depth() && pixel.has_stencil();
    let place = (stored(target, origin, 0), stored(target, size, 1));
    let layered = target != GL_TEXTURE_3D;
    let Some(texels) = pixels::unpack(&bytes, extent, (format, kind), size, pixel) else {
        call.context.fail(INVALID_OPERATION);
        return Ok(());
    };
    let aspect = if combined {
        Aspect::Depth
    } else {
        Aspect::Whole
    };
    call.objects
        .upload(&storage, level, place, layered, (&texels, aspect));
    if combined
        && format == GL_DEPTH_STENCIL
        && let Some(stencil) = pixels::unpack_stencil(&bytes, extent, kind, size)
    {
        let stencil = (stencil.as_slice(), Aspect::Stencil);
        call.objects
            .upload(&storage, level, place, layered, stencil);
    }
    Ok(())
}

/// Give a level its format and size.
fn define(
    call: &mut Call<'_>,
    target: u32,
    level: u32,
    format: Format,
    size: [u32; 3],
) -> Option<u32> {
    let name = bound(call, target)?;
    let (own, _) = image_target(target);
    let mut size = stored(own, size, 1);
    if own == GL_TEXTURE_CUBE_MAP {
        size[2] = 6;
    }
    if size.contains(&0) {
        // An empty image: the texture has nothing until the next one.
        if let Some(texture) = call.objects.textures.get_mut(&name).filter(|_| level == 0) {
            texture.defined = 0;
            texture.touch();
        }
        return None;
    }
    let deepest = if own == GL_TEXTURE_CUBE_MAP {
        6
    } else {
        DEEPEST
    };
    if size[0] > LARGEST || size[1] > LARGEST || size[2] > deepest || level > 14 {
        call.context.fail(INVALID_VALUE);
        return None;
    }
    let texture = call.objects.textures.get_mut(&name)?;
    if !texture.define(&mut call.objects.recorder, level, format, size) {
        return None;
    }
    Some(name)
}

/// `glTexImage{1,2,3}D`.
pub(super) fn tex_image<const DIMENSIONS: usize>(call: &mut Call<'_>) -> Result<u64> {
    let (target, level, internal) = (call.u32(0)?, call.u32(1)?, call.u32(2)?);
    let Some(size) = size_from::<DIMENSIONS>(call, 3)? else {
        return Ok(0);
    };
    // The border comes first; it is 0.
    let next = 4 + DIMENSIONS;
    let (format, kind, data) = (call.u32(next)?, call.u32(next + 1)?, call.ptr(next + 2)?);
    let Some(wanted) = pixels::format(internal, kind) else {
        tracing::warn!(target: "wiegui", internal = format_args!("{internal:#x}"), "OpenGL: unknown internal format");
        call.context.fail(INVALID_ENUM);
        return Ok(0);
    };
    let Some(name) = define(call, target, level, wanted, size) else {
        return Ok(0);
    };
    if data != 0 || call.context.bound_buffer(GL_PIXEL_UNPACK_BUFFER) != 0 {
        let origin = [0, 0, image_target(target).1];
        fill(call, name, level, (origin, size), (format, kind), data)?;
    }
    Ok(0)
}

/// Whether part of a level lies in it.
fn is_inside(call: &mut Call<'_>, name: u32, level: u32, origin: [u32; 3], size: [u32; 3]) -> bool {
    let texture = call.objects.textures.get(&name);
    let inside = texture.is_some_and(|texture| {
        let (origin, size) = (
            stored(texture.target, origin, 0),
            stored(texture.target, size, 1),
        );
        let limits = texture.level(level);
        let mut axes = origin.into_iter().zip(size).zip(limits);
        texture.is_defined(level)
            && axes.all(|((origin, size), limit)| {
                origin.checked_add(size).is_some_and(|end| end <= limit)
            })
    });
    if !inside {
        call.context.fail(INVALID_VALUE);
    }
    inside && !size.contains(&0)
}

/// `glTexSubImage{1,2,3}D`.
pub(super) fn tex_sub_image<const DIMENSIONS: usize>(call: &mut Call<'_>) -> Result<u64> {
    let (target, level) = (call.u32(0)?, call.u32(1)?);
    let Some(mut origin) = origin_from::<DIMENSIONS>(call, 2)? else {
        return Ok(0);
    };
    let Some(size) = size_from::<DIMENSIONS>(call, 2 + DIMENSIONS)? else {
        return Ok(0);
    };
    let next = 2 + 2 * DIMENSIONS;
    let (format, kind, data) = (call.u32(next)?, call.u32(next + 1)?, call.ptr(next + 2)?);
    let Some(name) = bound(call, target) else {
        return Ok(0);
    };
    origin[2] += image_target(target).1;
    if is_inside(call, name, level, origin, size) {
        fill(call, name, level, (origin, size), (format, kind), data)?;
    }
    Ok(0)
}

/// Put compressed blocks in part of a level.
fn fill_compressed(
    call: &mut Call<'_>,
    name: u32,
    level: u32,
    place: ([u32; 3], [u32; 3]),
    data: u64,
    given: u32,
) -> Result<()> {
    let texture = call.objects.textures.get(&name);
    let found = texture.and_then(|texture| Some((texture.format?, texture.texture.clone()?)));
    let Some((format, storage)) = found else {
        return Ok(());
    };
    let [width, height, images] = place.1;
    let image = format
        .pixel
        .min_bytes_per_row(width)
        .saturating_mul(format.pixel.row_count(height));
    let length = image.saturating_mul(images);
    if length != given || !format.pixel.is_compressed() {
        call.context.fail(INVALID_VALUE);
        return Ok(());
    }
    if let Some(bytes) = source_bytes(call, data, usize::try_from(length)?)? {
        let layered = call
            .objects
            .textures
            .get(&name)
            .is_some_and(Texture::is_layered);
        call.objects
            .upload(&storage, level, place, layered, (&bytes, Aspect::Whole));
    }
    Ok(())
}

/// `glCompressedTexImage{2,3}D`.
pub(super) fn compressed_image<const DIMENSIONS: usize>(call: &mut Call<'_>) -> Result<u64> {
    let (target, level, internal) = (call.u32(0)?, call.u32(1)?, call.u32(2)?);
    let Some(size) = size_from::<DIMENSIONS>(call, 3)? else {
        return Ok(0);
    };
    let (length, data) = (call.u32(4 + DIMENSIONS)?, call.ptr(5 + DIMENSIONS)?);
    let format = pixels::format(internal, 0).filter(|format| format.pixel.is_compressed());
    let Some(format) = format else {
        call.context.fail(INVALID_ENUM);
        return Ok(0);
    };
    let Some(name) = define(call, target, level, format, size) else {
        return Ok(0);
    };
    if data != 0 || call.context.bound_buffer(GL_PIXEL_UNPACK_BUFFER) != 0 {
        let origin = [0, 0, image_target(target).1];
        fill_compressed(call, name, level, (origin, size), data, length)?;
    }
    Ok(0)
}

/// `glCompressedTexSubImage{2,3}D`.
pub(super) fn compressed_sub_image<const DIMENSIONS: usize>(call: &mut Call<'_>) -> Result<u64> {
    let (target, level) = (call.u32(0)?, call.u32(1)?);
    let Some(mut origin) = origin_from::<DIMENSIONS>(call, 2)? else {
        return Ok(0);
    };
    let Some(size) = size_from::<DIMENSIONS>(call, 2 + DIMENSIONS)? else {
        return Ok(0);
    };
    let next = 3 + 2 * DIMENSIONS;
    let (length, data) = (call.u32(next)?, call.ptr(next + 1)?);
    let Some(name) = bound(call, target) else {
        return Ok(0);
    };
    origin[2] += image_target(target).1;
    if is_inside(call, name, level, origin, size) {
        fill_compressed(call, name, level, (origin, size), data, length)?;
    }
    Ok(0)
}

pub(super) fn generate_mipmap(call: &mut Call<'_>) -> Result<u64> {
    let target = call.u32(0)?;
    if let Some(name) = bound(call, target) {
        let recorder = &mut call.objects.recorder;
        let texture = call.objects.textures.get_mut(&name);
        if !texture.is_some_and(|texture| texture.generate(recorder)) {
            call.context.fail(INVALID_OPERATION);
        }
    }
    Ok(0)
}

// ── Copies between framebuffers and textures ───────────────────────────────

/// Two corners, in texels. The first one is not the lower when it is flipped.
type Corners = [[i32; 2]; 2];

/// Copy a rectangle of one level to one of another, scaled or flipped when the
/// two differ. `limit` is what may change: left, bottom, width and height.
fn transfer(
    objects: &mut Objects,
    (src, from): (&Source, Corners),
    (dst, to): (&Arc<MetalTexture>, Corners),
    linear: bool,
    limit: [u32; 4],
) {
    let same = src.texture.pixel_format() == dst.pixel_format();
    let size = |[[x0, y0], [x1, y1]]: Corners| [x1.saturating_sub(x0), y1.saturating_sub(y0)];
    let extent = size(from);
    if same && extent == size(to) && extent.iter().all(|size| *size > 0) {
        // Leave out what is outside either texture, on both sides.
        let bounds = [src.texture.width(), src.texture.height()];
        let mut origin = [[0_u32; 3]; 2];
        let mut left = [0, 0, 1];
        for axis in 0..2 {
            let (a, b) = (i64::from(from[0][axis]), i64::from(to[0][axis]));
            let low = i64::from(limit[axis]);
            let high = low + i64::from(limit[axis + 2]);
            let start = 0.max(-a).max(low - b);
            let end = i64::from(extent[axis])
                .min(i64::from(bounds[axis]) - a)
                .min(high - b);
            let sizes = [a + start, b + start, end - start].map(u32::try_from);
            let [Ok(a), Ok(b), Ok(length @ 1..)] = sizes else {
                return;
            };
            (origin[0][axis], origin[1][axis], left[axis]) = (a, b, length);
        }
        objects.recorder.work(Work::CopyTexture {
            src: Arc::clone(&src.texture),
            region: TextureRegion {
                slice: 0,
                mip: 0,
                origin: origin[0],
                size: left,
            },
            dst: Arc::clone(dst),
            slice: 0,
            mip: 0,
            origin: origin[1],
        });
        return;
    }
    let (a, b) = (src.texture.pixel_format(), dst.pixel_format());
    if numeric(a) != numeric(b)
        || a.is_depth() != b.is_depth()
        || size(to).contains(&0)
        || extent.contains(&0)
    {
        return;
    }
    // shortcut: a scaled copy does not stop at the scissor, clip both boxes once
    // a program needs it.
    #[expect(
        clippy::cast_precision_loss,
        clippy::as_conversions,
        reason = "texel coordinates, far below 2^24"
    )]
    let floats = |corners: Corners| corners.map(|corner| corner.map(|at| at as f32));
    let (mut from, mut to) = (floats(from), floats(to));
    for axis in 0..2 {
        if to[0][axis] > to[1][axis] {
            for corners in [&mut from, &mut to] {
                let first = corners[0][axis];
                corners[0][axis] = corners[1][axis];
                corners[1][axis] = first;
            }
        }
    }
    let boxes = Stretch { src: from, dst: to };
    let (src, dst) = (Arc::clone(&src.texture), Arc::clone(dst));
    objects
        .recorder
        .work(Work::Stretch(src, dst, linear, boxes));
}

/// Copy from the framebuffer that is read to part of a level.
fn copy_level(
    call: &mut Call<'_>,
    name: u32,
    level: u32,
    ([x, y], layer): ([i32; 2], u32),
    [left, bottom, width, height]: [i32; 4],
) {
    let depth = |texture: &Texture| texture.format.is_some_and(Format::is_depth_stencil);
    let depth = call.objects.textures.get(&name).is_some_and(depth);
    let Some(source) = call.context.source(call.objects, depth) else {
        return call.context.fail(INVALID_FRAMEBUFFER_OPERATION);
    };
    let texture = call.objects.textures.get_mut(&name);
    let Some(target) = texture.and_then(|texture| texture.attachment(level, layer, false)) else {
        return call.context.fail(INVALID_OPERATION);
    };
    let corners = |x: i32, y: i32| [[x, y], [x.saturating_add(width), y.saturating_add(height)]];
    let limit = [0, 0, target.width(), target.height()];
    transfer(
        call.objects,
        (&source, corners(left, bottom)),
        (&target, corners(x, y)),
        false,
        limit,
    );
}

pub(super) fn copy_tex_image(call: &mut Call<'_>) -> Result<u64> {
    let (target, level, internal) = (call.u32(0)?, call.u32(1)?, call.u32(2)?);
    let area @ [_, _, width, height] = call.ints(3)?;
    let Some(format) = pixels::format(internal, pixels::GL_UNSIGNED_BYTE) else {
        call.context.fail(INVALID_ENUM);
        return Ok(0);
    };
    let size = [
        u32::try_from(width).unwrap_or(0),
        u32::try_from(height).unwrap_or(0),
        1,
    ];
    if let Some(name) = define(call, target, level, format, size) {
        copy_level(call, name, level, ([0, 0], image_target(target).1), area);
    }
    Ok(0)
}

/// `glCopyTexSubImage2D`, and `3D` with a layer.
pub(super) fn copy_tex_sub_image<const DIMENSIONS: usize>(call: &mut Call<'_>) -> Result<u64> {
    let (target, level) = (call.u32(0)?, call.u32(1)?);
    let to = call.ints(2)?;
    let layer = if DIMENSIONS == 3 {
        call.u32(4)?
    } else {
        image_target(target).1
    };
    let area = call.ints(2 + DIMENSIONS)?;
    if let Some(name) = bound(call, target) {
        copy_level(call, name, level, (to, layer), area);
    }
    Ok(0)
}

pub(super) fn blit_framebuffer(call: &mut Call<'_>) -> Result<u64> {
    let [x0, y0, x1, y1] = call.ints(0)?;
    let [u0, v0, u1, v1] = call.ints(4)?;
    let (mask, linear) = (call.u32(8)?, call.u32(9)? == 0x2601);
    let (from, to) = ([[x0, y0], [x1, y1]], [[u0, v0], [u1, v1]]);
    let Some(target) = call.context.target(call.objects) else {
        call.context.fail(INVALID_FRAMEBUFFER_OPERATION);
        return Ok(0);
    };
    let Some(limit) = call.context.visible(target.width, target.height) else {
        return Ok(0);
    };
    if mask & 0x4000 != 0
        && let Some(source) = call.context.source(call.objects, false)
    {
        for color in &target.colors {
            transfer(call.objects, (&source, from), (color, to), linear, limit);
        }
    }
    if mask & 0x0500 != 0
        && let (Some(source), Some(depth)) = (
            call.context.source(call.objects, true),
            &target.depth_stencil,
        )
    {
        transfer(call.objects, (&source, from), (depth, to), false, limit);
    }
    Ok(0)
}

// ── Framebuffers ───────────────────────────────────────────────────────────

pub(super) fn gen_framebuffers(call: &mut Call<'_>) -> Result<u64> {
    call.generate(|call, name| {
        let _new = call
            .context
            .framebuffers
            .insert(name, Framebuffer::on_first_color());
    })
}

pub(super) fn delete_framebuffers(call: &mut Call<'_>) -> Result<u64> {
    for name in call.names()?.into_iter().filter(|name| *name != 0) {
        let context = &mut *call.context;
        let _old = context.framebuffers.remove(&name);
        for bound in [&mut context.draw_framebuffer, &mut context.read_framebuffer] {
            if *bound == name {
                *bound = 0;
            }
        }
    }
    Ok(0)
}

pub(super) fn is_framebuffer(call: &mut Call<'_>) -> Result<u64> {
    let name = call.u32(0)?;
    Ok(call.context.framebuffers.contains_key(&name).into())
}

pub(super) fn bind_framebuffer(call: &mut Call<'_>) -> Result<u64> {
    let (target, name) = (call.u32(0)?, call.u32(1)?);
    if name != 0 {
        let framebuffers = &mut call.context.framebuffers;
        let _known = framebuffers
            .entry(name)
            .or_insert_with(Framebuffer::on_first_color);
    }
    if target != 0x8CA8 {
        call.context.draw_framebuffer = name;
    }
    if target != 0x8CA9 {
        call.context.read_framebuffer = name;
    }
    Ok(0)
}

/// The name of the framebuffer a target means.
fn framebuffer_name(call: &Call<'_>, target: u32) -> u32 {
    if target == 0x8CA8 {
        call.context.read_framebuffer
    } else {
        call.context.draw_framebuffer
    }
}

fn attach(call: &mut Call<'_>, target: u32, point: u32, attachment: Attachment) {
    let name = framebuffer_name(call, target);
    let Some(framebuffer) = call.context.framebuffers.get_mut(&name) else {
        return call.context.fail(INVALID_OPERATION);
    };
    match point {
        0x8D00 => framebuffer.depth = attachment,
        0x8D20 => framebuffer.stencil = attachment,
        0x821A => (framebuffer.depth, framebuffer.stencil) = (attachment, attachment),
        point => {
            let index = usize::try_from(point.wrapping_sub(0x8CE0)).ok();
            match index.and_then(|index| framebuffer.colors.get_mut(index)) {
                Some(slot) => *slot = attachment,
                None => call.context.fail(INVALID_ENUM),
            }
        }
    }
}

const fn texture_attachment(name: u32, level: u32, layer: u32) -> Attachment {
    match name {
        0 => Attachment::None,
        name => Attachment::Texture { name, level, layer },
    }
}

/// `glFramebufferTexture{1,2,3}D`.
pub(super) fn framebuffer_texture_of<const DIMENSIONS: usize>(call: &mut Call<'_>) -> Result<u64> {
    let (target, point, image) = (call.u32(0)?, call.u32(1)?, call.u32(2)?);
    let (name, level) = (call.u32(3)?, call.u32(4)?);
    let layer = if DIMENSIONS == 3 {
        call.u32(5)?
    } else {
        image_target(image).1
    };
    attach(call, target, point, texture_attachment(name, level, layer));
    Ok(0)
}

/// `glFramebufferTexture`, and `glFramebufferTextureLayer` with a layer.
pub(super) fn framebuffer_texture<const LAYER: bool>(call: &mut Call<'_>) -> Result<u64> {
    let (target, point) = (call.u32(0)?, call.u32(1)?);
    let (name, level) = (call.u32(2)?, call.u32(3)?);
    let layer = if LAYER { call.u32(4)? } else { 0 };
    attach(call, target, point, texture_attachment(name, level, layer));
    Ok(0)
}

pub(super) fn framebuffer_renderbuffer(call: &mut Call<'_>) -> Result<u64> {
    let (target, point, name) = (call.u32(0)?, call.u32(1)?, call.u32(3)?);
    let attachment = match name {
        0 => Attachment::None,
        name => Attachment::Renderbuffer(name),
    };
    attach(call, target, point, attachment);
    Ok(0)
}

pub(super) fn check_framebuffer(call: &mut Call<'_>) -> Result<u64> {
    let target = call.u32(0)?;
    let name = framebuffer_name(call, target);
    let Some(framebuffer) = call.context.framebuffers.get(&name) else {
        return Ok(0x8CD5);
    };
    let planes = [framebuffer.depth, framebuffer.stencil];
    if framebuffer
        .colors
        .iter()
        .chain(&planes)
        .all(|it| *it == Attachment::None)
    {
        return Ok(0x8CD7);
    }
    let bound = std::mem::replace(&mut call.context.draw_framebuffer, name);
    // Without a colour that is drawn to there is still something to read.
    let complete = call.context.target(call.objects).is_some()
        || call
            .context
            .framebuffers
            .get(&name)
            .is_some_and(|it| it.draws.iter().all(Option::is_none));
    call.context.draw_framebuffer = bound;
    Ok(if complete { 0x8CD5 } else { 0x8CD6 })
}

/// The attachment a `GL_COLOR_ATTACHMENTi` is.
fn color_index(buffer: u32) -> Option<usize> {
    usize::try_from(buffer.checked_sub(0x8CE0)?)
        .ok()
        .filter(|index| *index < 8)
}

pub(super) fn draw_buffer(call: &mut Call<'_>) -> Result<u64> {
    let buffer = call.u32(0)?;
    let name = call.context.draw_framebuffer;
    if let Some(framebuffer) = call.context.framebuffers.get_mut(&name) {
        framebuffer.draws = vec![color_index(buffer)];
    }
    Ok(0)
}

pub(super) fn draw_buffers(call: &mut Call<'_>) -> Result<u64> {
    let (count, list) = (call.u32(0)?.min(super::program::DRAW_BUFFERS), call.ptr(1)?);
    let buffers = call.words(list, count.into())?;
    let name = call.context.draw_framebuffer;
    if let Some(framebuffer) = call.context.framebuffers.get_mut(&name) {
        framebuffer.draws = buffers.into_iter().map(color_index).collect();
    }
    Ok(0)
}

pub(super) fn read_buffer(call: &mut Call<'_>) -> Result<u64> {
    let buffer = call.u32(0)?;
    let name = call.context.read_framebuffer;
    if let Some(framebuffer) = call.context.framebuffers.get_mut(&name) {
        framebuffer.reads = color_index(buffer);
    }
    Ok(0)
}

pub(super) fn get_attachment_parameter(call: &mut Call<'_>) -> Result<u64> {
    let (target, point) = (call.u32(0)?, call.u32(1)?);
    let (name, out) = (call.u32(2)?, call.ptr(3)?);
    let framebuffer = framebuffer_name(call, target);
    let framebuffer = call.context.framebuffers.get(&framebuffer);
    let attachment = framebuffer.map(|framebuffer| match point {
        0x8D00 | 0x821A => framebuffer.depth,
        0x8D20 => framebuffer.stencil,
        point => {
            let color = color_index(point).and_then(|index| framebuffer.colors.get(index));
            color.copied().unwrap_or_default()
        }
    });
    let value = match (name, attachment) {
        // The type: the window's own, none, a texture, a renderbuffer.
        (0x8CD0, None) => 0x8218,
        (0x8CD0, Some(Attachment::None)) => 0,
        (0x8CD0, Some(Attachment::Texture { .. })) => 0x1702,
        (0x8CD0, Some(Attachment::Renderbuffer(_))) => 0x8D41,
        (0x8CD1, Some(Attachment::Texture { name, .. } | Attachment::Renderbuffer(name))) => name,
        (0x8CD2, Some(Attachment::Texture { level, .. })) => level,
        (0x8CD4, Some(Attachment::Texture { layer, .. })) => layer,
        (0x8210, _) => 0x2601,
        (0x8211, _) => 0x8C17,
        (0x8212..=0x8215 | 0x8217, _) => 8,
        (0x8216, _) => 24,
        _ => 0,
    };
    call.write_words(out, &[value])?;
    Ok(0)
}

// ── Renderbuffers ──────────────────────────────────────────────────────────

pub(super) fn gen_renderbuffers(call: &mut Call<'_>) -> Result<u64> {
    call.generate(|call, name| {
        let new = Texture::new(GL_TEXTURE_2D);
        let _new = call.objects.renderbuffers.insert(name, new);
    })
}

pub(super) fn delete_renderbuffers(call: &mut Call<'_>) -> Result<u64> {
    for name in call.names()?.into_iter().filter(|name| *name != 0) {
        let _old = call.objects.renderbuffers.remove(&name);
        if call.context.renderbuffer == name {
            call.context.renderbuffer = 0;
        }
        detach(call, |attachment| {
            attachment == Attachment::Renderbuffer(name)
        });
    }
    Ok(0)
}

pub(super) fn is_renderbuffer(call: &mut Call<'_>) -> Result<u64> {
    let name = call.u32(0)?;
    Ok(call.objects.renderbuffers.contains_key(&name).into())
}

pub(super) fn bind_renderbuffer(call: &mut Call<'_>) -> Result<u64> {
    let name = call.u32(1)?;
    if name != 0 {
        let new = || Texture::new(GL_TEXTURE_2D);
        let _known = call.objects.renderbuffers.entry(name).or_insert_with(new);
    }
    call.context.renderbuffer = name;
    Ok(0)
}

/// `glRenderbufferStorage`, and the form with a number of samples.
// shortcut: always one sample, which `GL_MAX_SAMPLES` says too; draw with more
// once a program looks wrong without them.
pub(super) fn renderbuffer_storage<const SAMPLES: bool>(call: &mut Call<'_>) -> Result<u64> {
    let next = if SAMPLES { 2 } else { 1 };
    let internal = call.u32(next)?;
    let size = [call.u32(next + 1)?, call.u32(next + 2)?, 1];
    let format = pixels::format(internal, pixels::GL_UNSIGNED_BYTE);
    let Some(format) = format.filter(|format| !format.pixel.is_compressed()) else {
        call.context.fail(INVALID_ENUM);
        return Ok(0);
    };
    if size.iter().any(|size| *size > LARGEST) {
        call.context.fail(INVALID_VALUE);
        return Ok(0);
    }
    let texture = call
        .objects
        .renderbuffers
        .get_mut(&call.context.renderbuffer);
    match texture {
        Some(texture) if !size.contains(&0) => {
            let _made = texture.define(&mut call.objects.recorder, 0, format, size);
        }
        Some(_) => {}
        None => call.context.fail(INVALID_OPERATION),
    }
    Ok(0)
}

pub(super) fn get_renderbuffer_parameter(call: &mut Call<'_>) -> Result<u64> {
    let (name, out) = (call.u32(1)?, call.ptr(2)?);
    let texture = call.objects.renderbuffers.get(&call.context.renderbuffer);
    let value = texture.map_or(0, |texture| match (name, texture.format) {
        (0x8D42, _) => texture.size[0],
        (0x8D43, _) => texture.size[1],
        (0x8D44, Some(format)) => format.internal,
        (0x8D50..=0x8D53, Some(format)) => channel_bits(format, name - 0x8D50 + 0x805C),
        (0x8D54, Some(format)) => channel_bits(format, 0x884A),
        (0x8D55, Some(format)) => channel_bits(format, 0x88F1),
        _ => 0,
    });
    call.write_words(out, &[value])?;
    Ok(0)
}

// ── Reading back ───────────────────────────────────────────────────────────

/// Texels on their way from the GPU, in rows without gaps.
struct Reading {
    size: [u32; 3],
    format: Format,
    texels: Arc<MetalBuffer>,
    /// Beside the depth, when the program wants both.
    stencil: Option<Arc<MetalBuffer>>,
}

/// Record the copy of `region` of each slice to where it is in a picture of
/// `size` that starts at `origin`.
fn download(
    objects: &mut Objects,
    texture: &Arc<MetalTexture>,
    regions: &[TextureRegion],
    (origin, size): ([i64; 2], [u32; 3]),
    aspect: Aspect,
) -> Option<Arc<MetalBuffer>> {
    let pixel = match aspect {
        Aspect::Whole => texture.pixel_format(),
        Aspect::Depth => PixelFormat::Depth32Float,
        Aspect::Stencil => PixelFormat::Stencil8,
    };
    let texel = u64::from(pixel.bytes_per_pixel()?);
    let row = texel.checked_mul(size[0].into())?;
    let image = row.checked_mul(size[1].into())?;
    let buffer = Arc::new(new_buffer(image.checked_mul(size[2].into())?).ok()?);
    let mut start = 0;
    for region in regions {
        let right = u64::try_from(i64::from(region.origin[0]) - origin[0]).ok()?;
        let up = u64::try_from(i64::from(region.origin[1]) - origin[1]).ok()?;
        let rows = Rows {
            buffer: Arc::clone(&buffer),
            offset: start + up * row + right * texel,
            pitches: (row, image),
        };
        let texture = Arc::clone(texture);
        objects
            .recorder
            .work(Work::Download(texture, *region, rows, aspect));
        start += image;
    }
    Some(buffer)
}

fn start_reading(
    objects: &mut Objects,
    source: &Source,
    regions: &[TextureRegion],
    place: ([i64; 2], [u32; 3]),
    wanted: u32,
) -> Option<Reading> {
    let pixel = source.texture.pixel_format();
    let combined = pixel.is_depth() && pixel.has_stencil();
    let mut get = |aspect| download(objects, &source.texture, regions, place, aspect);
    let (format, texels, stencil) = match wanted {
        GL_STENCIL_INDEX if combined => (pixels::format(0x8D48, 0)?, get(Aspect::Stencil)?, None),
        GL_DEPTH_STENCIL if combined => (
            source.format,
            get(Aspect::Depth)?,
            Some(get(Aspect::Stencil)?),
        ),
        _ if combined => (source.format, get(Aspect::Depth)?, None),
        _ => (source.format, get(Aspect::Whole)?, None),
    };
    Some(Reading {
        size: place.1,
        format,
        texels,
        stencil,
    })
}

/// Give the program the texels it asked for, in its memory or in a buffer.
fn deliver(
    call: &mut Call<'_>,
    reading: &Reading,
    (format, kind): (u32, u32),
    out: u64,
) -> Result<()> {
    let Some(extent) = call.context.pack.extent(format, kind, reading.size) else {
        call.context.fail(INVALID_ENUM);
        return Ok(());
    };
    let take = |buffer: &MetalBuffer| -> Result<Vec<u8>> {
        let mut bytes = vec![0_u8; usize::try_from(buffer.len())?];
        buffer.read_bytes(0, &mut bytes)?;
        Ok(bytes)
    };
    let texels = take(&reading.texels)?;
    let start = out.wrapping_add(u64::try_from(extent.start)?);
    let length = u64::try_from(extent.len)?;
    let buffer = call.context.bound_buffer(GL_PIXEL_PACK_BUFFER);
    let memory = if buffer == 0 {
        Some(call.read(start, length)?)
    } else {
        call.objects.read_buffer(buffer, start, length)
    };
    let Some(mut memory) = memory else {
        call.context.fail(INVALID_OPERATION);
        return Ok(());
    };
    let client = (format, kind);
    let row = reading.format.pixel.bytes_per_pixel().unwrap_or(4);
    // The buffer has a least size; leave out what is no texel.
    let [width, height, images] = reading.size.map(u64::from);
    let texel = if reading.format.pixel == PixelFormat::Depth32FloatStencil8 {
        4
    } else {
        row
    };
    let used = usize::try_from(width * height * images * u64::from(texel))?;
    let texels = texels.get(..used).unwrap_or(&texels);
    if pixels::pack(
        texels,
        reading.format,
        reading.size,
        client,
        extent,
        &mut memory,
    )
    .is_none()
    {
        call.context.fail(INVALID_OPERATION);
        return Ok(());
    }
    if let Some(stencil) = &reading.stencil {
        let stencil = take(stencil)?;
        let used = usize::try_from(width * height)?;
        let stencil = stencil.get(..used).unwrap_or(&stencil);
        pixels::pack_stencil(stencil, reading.size, kind, extent, &mut memory);
    }
    if buffer == 0 {
        call.write(start, &memory)?;
    } else {
        let _written = call.objects.write_buffer(buffer, start, &memory, false);
    }
    Ok(())
}

/// Wait for a copy without the state lock, then hand it over.
fn finish_reading(
    ctx: &mut HandlerContext<'_>,
    reading: Option<Reading>,
    client: (u32, u32),
    out: u64,
) -> Result<WinApiHandlerResult> {
    let Some(reading) = reading else {
        return ctx.finish(0);
    };
    super::after_gpu(ctx, None, move |ctx, _done| {
        super::run(ctx, "", |call| {
            deliver(call, &reading, client, out)?;
            Ok(0)
        })
    })
}

// shortcut: a read into a buffer waits for the GPU too, leave the conversion to
// it once a program reads every frame.
pub(super) fn read_pixels(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let Some(mut call) = Call::of(ctx, "glreadpixels") else {
        return ctx.finish(0);
    };
    let [x, y, width, height] = call.ints(0)?;
    let (format, kind, out) = (call.u32(4)?, call.u32(5)?, call.ptr(6)?);
    let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
        call.context.fail(INVALID_VALUE);
        return ctx.finish(0);
    };
    let depth = matches!(
        format,
        GL_DEPTH_COMPONENT | GL_STENCIL_INDEX | GL_DEPTH_STENCIL
    );
    let Some(source) = call.context.source(call.objects, depth) else {
        call.context.fail(INVALID_FRAMEBUFFER_OPERATION);
        return ctx.finish(0);
    };
    // What is outside the framebuffer stays 0.
    let clip = |origin: i32, size: u32, limit: u32| {
        let start = i64::from(origin).clamp(0, limit.into());
        let end = (i64::from(origin) + i64::from(size)).clamp(start, limit.into());
        (
            u32::try_from(start).unwrap_or(0),
            u32::try_from(end - start).unwrap_or(0),
        )
    };
    let (left, across) = clip(x, width, source.texture.width());
    let (bottom, up) = clip(y, height, source.texture.height());
    if across == 0 || up == 0 {
        return ctx.finish(0);
    }
    let region = TextureRegion {
        slice: 0,
        mip: 0,
        origin: [left, bottom, 0],
        size: [across, up, 1],
    };
    let place = ([x.into(), y.into()], [width, height, 1]);
    let reading = start_reading(call.objects, &source, &[region], place, format);
    finish_reading(ctx, reading, (format, kind), out)
}

pub(super) fn get_tex_image(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let Some(mut call) = Call::of(ctx, "glgetteximage") else {
        return ctx.finish(0);
    };
    let (target, level, format) = (call.u32(0)?, call.u32(1)?, call.u32(2)?);
    let (kind, out) = (call.u32(3)?, call.ptr(4)?);
    let name = bound(&mut call, target);
    let texture = name.and_then(|name| call.objects.textures.get(&name));
    let found = texture
        .filter(|texture| texture.is_defined(level))
        .and_then(|texture| {
            let source = Source {
                texture: texture.texture.clone()?,
                format: texture.format?,
            };
            Some((source, texture.level(level), texture.is_layered()))
        });
    let Some((source, [width, height, depth], layered)) = found else {
        return ctx.finish(0);
    };
    let (own, face) = image_target(target);
    let images = if own == GL_TEXTURE_CUBE_MAP {
        face..face + 1
    } else {
        0..depth
    };
    let count = images.end - images.start;
    let region = |image: u32| TextureRegion {
        slice: if layered { image } else { 0 },
        mip: level,
        origin: [0, 0, if layered { 0 } else { image }],
        size: [width, height, 1],
    };
    let regions: Vec<TextureRegion> = images.map(region).collect();
    let place = ([0, 0], [width, height, count]);
    let reading = start_reading(call.objects, &source, &regions, place, format);
    finish_reading(ctx, reading, (format, kind), out)
}
