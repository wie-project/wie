//! The functions that change or read the state of a context, buffers, vertex
//! arrays, queries and draws.

use anyhow::Result;

use super::draw;
use super::encode::Target;
use super::pixels::read_attribute;
use super::state::{
    Attribute, INVALID_ENUM, INVALID_FRAMEBUFFER_OPERATION, INVALID_OPERATION, INVALID_VALUE,
    Mapping, OUT_OF_MEMORY, Query, VertexArray,
};
use super::texture::{DEEPEST, LARGEST, narrow, whole};
use super::{Call, GL_ELEMENT_ARRAY_BUFFER, GL_TIME_ELAPSED};

/// A count of objects no program means.
const MOST_NAMES: u64 = 0x1_0000;

const fn yes(value: bool) -> u64 {
    if value { 1 } else { 0 }
}

impl Call<'_> {
    fn count(&mut self, index: usize) -> Result<u64> {
        Ok(self.u32(index)?.into())
    }

    /// The names a `glDelete*` call lists.
    pub(super) fn names(&mut self) -> Result<Vec<u32>> {
        let (count, list) = (self.count(0)?, self.ptr(1)?);
        self.words(list, count.min(MOST_NAMES))
    }

    /// Answer a `glGen*` call with names that `make` starts to use.
    pub(super) fn generate(&mut self, mut make: impl FnMut(&mut Self, u32)) -> Result<u64> {
        let (count, out) = (self.count(0)?.min(MOST_NAMES), self.ptr(1)?);
        let mut names = Vec::new();
        for _ in 0..count {
            let name = self.objects.name();
            make(self, name);
            names.push(name);
        }
        self.write_words(out, &names)?;
        Ok(0)
    }
}

/// A function that has nothing to do here.
pub(super) fn accept(_call: &mut Call<'_>) -> Result<u64> {
    Ok(0)
}

/// A function this driver does not have.
pub(super) fn missing(call: &mut Call<'_>) -> Result<u64> {
    tracing::warn!(target: "wiegui", name = call.name, "OpenGL: not supported");
    call.context.fail(INVALID_OPERATION);
    Ok(0)
}

// ── State ──────────────────────────────────────────────────────────────────

pub(super) fn get_error(call: &mut Call<'_>) -> Result<u64> {
    Ok(std::mem::take(&mut call.context.error).into())
}

pub(super) fn enable(call: &mut Call<'_>) -> Result<u64> {
    let what = call.u32(0)?;
    call.context.enable(what, None, true);
    Ok(0)
}

pub(super) fn disable(call: &mut Call<'_>) -> Result<u64> {
    let what = call.u32(0)?;
    call.context.enable(what, None, false);
    Ok(0)
}

pub(super) fn enable_i(call: &mut Call<'_>) -> Result<u64> {
    let (what, index) = (call.u32(0)?, call.u32(1)?);
    call.context.enable(what, Some(index), true);
    Ok(0)
}

pub(super) fn disable_i(call: &mut Call<'_>) -> Result<u64> {
    let (what, index) = (call.u32(0)?, call.u32(1)?);
    call.context.enable(what, Some(index), false);
    Ok(0)
}

fn is_on(call: &Call<'_>, what: u32, index: u32) -> bool {
    if what == super::GL_BLEND {
        return call.context.blended & 1_u32.checked_shl(index).unwrap_or(0) != 0;
    }
    call.context.enabled.contains(&what)
}

pub(super) fn is_enabled(call: &mut Call<'_>) -> Result<u64> {
    let what = call.u32(0)?;
    Ok(yes(is_on(call, what, 0)))
}

pub(super) fn is_enabled_i(call: &mut Call<'_>) -> Result<u64> {
    let (what, index) = (call.u32(0)?, call.u32(1)?);
    Ok(yes(is_on(call, what, index)))
}

pub(super) fn clear_color(call: &mut Call<'_>) -> Result<u64> {
    call.context.clear_color = call.floats(0)?;
    Ok(0)
}

pub(super) fn clear_depth(call: &mut Call<'_>) -> Result<u64> {
    call.context.clear_depth = narrow(call.f64(0)?);
    Ok(0)
}

pub(super) fn clear_depth_f(call: &mut Call<'_>) -> Result<u64> {
    call.context.clear_depth = call.f32(0)?;
    Ok(0)
}

pub(super) fn clear_stencil(call: &mut Call<'_>) -> Result<u64> {
    call.context.clear_stencil = call.i32(0)?;
    Ok(0)
}

pub(super) fn clear(call: &mut Call<'_>) -> Result<u64> {
    let mask = call.u32(0)?;
    call.context.clear(call.objects, mask);
    Ok(0)
}

/// `glClearBuffer{f,i,ui}v`: the buffer, the draw buffer and the value.
pub(super) fn clear_buffer(call: &mut Call<'_>) -> Result<u64> {
    let (buffer, index, value) = (call.u32(0)?, call.u32(1)?, call.ptr(2)?);
    let Some(target) = call.context.target(call.objects) else {
        call.context.fail(INVALID_FRAMEBUFFER_OPERATION);
        return Ok(0);
    };
    match buffer {
        0x1800 => {
            let words = call.engine_words::<4>(value)?;
            let index = usize::try_from(index).unwrap_or(usize::MAX);
            let context = &*call.context;
            context.clear_color_of(call.objects, &target, index, words);
        }
        0x1801 => {
            let [depth] = call.engine_words::<1>(value)?;
            clear_planes(
                call,
                &target,
                super::encode::DEPTH,
                f32::from_bits(depth),
                0,
            );
        }
        0x1802 => {
            let [stencil] = call.engine_words::<1>(value)?;
            clear_planes(
                call,
                &target,
                super::encode::STENCIL,
                0.0,
                stencil.cast_signed(),
            );
        }
        _ => {
            call.context.fail(INVALID_ENUM);
        }
    }
    Ok(0)
}

fn clear_planes(
    call: &mut Call<'_>,
    target: &std::sync::Arc<Target>,
    aspects: u32,
    depth: f32,
    stencil: i32,
) {
    let context = &*call.context;
    context.clear_depth_stencil(call.objects, target, aspects, depth, stencil);
}

pub(super) fn clear_buffer_fi(call: &mut Call<'_>) -> Result<u64> {
    let (depth, stencil) = (call.f32(2)?, call.i32(3)?);
    let Some(target) = call.context.target(call.objects) else {
        call.context.fail(INVALID_FRAMEBUFFER_OPERATION);
        return Ok(0);
    };
    let both = super::encode::DEPTH | super::encode::STENCIL;
    clear_planes(call, &target, both, depth, stencil);
    Ok(0)
}

pub(super) fn scissor(call: &mut Call<'_>) -> Result<u64> {
    let area: [i32; 4] = call.ints(0)?;
    if area[2] < 0 || area[3] < 0 {
        call.context.fail(INVALID_VALUE);
        return Ok(0);
    }
    call.context.scissor = area;
    Ok(0)
}

pub(super) fn depth_range(call: &mut Call<'_>) -> Result<u64> {
    let range = [narrow(call.f64(0)?), narrow(call.f64(1)?)];
    call.context.depth_range = range.map(|value| value.clamp(0.0, 1.0));
    Ok(0)
}

pub(super) fn depth_range_f(call: &mut Call<'_>) -> Result<u64> {
    let range: [f32; 2] = call.floats(0)?;
    call.context.depth_range = range.map(|value| value.clamp(0.0, 1.0));
    Ok(0)
}

pub(super) fn depth_func(call: &mut Call<'_>) -> Result<u64> {
    call.context.depth_compare = call.u32(0)?;
    Ok(0)
}

pub(super) fn depth_mask(call: &mut Call<'_>) -> Result<u64> {
    call.context.depth_write = call.flag(0)?;
    Ok(0)
}

pub(super) fn color_mask(call: &mut Call<'_>) -> Result<u64> {
    call.context.color_mask = [mask(call, 0)?; 8];
    Ok(0)
}

pub(super) fn color_mask_i(call: &mut Call<'_>) -> Result<u64> {
    let (index, mask) = (call.u32(0)?, mask(call, 1)?);
    let index = usize::try_from(index)?;
    if let Some(slot) = call.context.color_mask.get_mut(index) {
        *slot = mask;
    }
    Ok(0)
}

fn mask(call: &mut Call<'_>, first: usize) -> Result<u8> {
    let mut mask = 0;
    for channel in 0..4 {
        mask |= u8::from(call.flag(first + channel)?) << channel;
    }
    Ok(mask)
}

/// Set the blend of every colour, or of the one `index` names.
fn set_blend(call: &mut Call<'_>, index: Option<u32>, set: impl Fn(&mut [u32; 6])) {
    for (slot, blend) in call.context.blend.iter_mut().enumerate() {
        if index.is_none_or(|index| u32::try_from(slot) == Ok(index)) {
            set(blend);
        }
    }
}

/// `glBlendFunc` and its forms: `EACH` starts with a colour, `SPLIT` has other
/// factors for alpha.
pub(super) fn blend_func<const EACH: bool, const SPLIT: bool>(call: &mut Call<'_>) -> Result<u64> {
    let first = usize::from(EACH);
    let index = if EACH { Some(call.u32(0)?) } else { None };
    let (src, dst) = (call.u32(first)?, call.u32(first + 1)?);
    let (src_alpha, dst_alpha) = if SPLIT {
        (call.u32(first + 2)?, call.u32(first + 3)?)
    } else {
        (src, dst)
    };
    set_blend(call, index, |blend| {
        [blend[1], blend[2], blend[4], blend[5]] = [src, dst, src_alpha, dst_alpha];
    });
    Ok(0)
}

pub(super) fn blend_equation<const EACH: bool, const SPLIT: bool>(
    call: &mut Call<'_>,
) -> Result<u64> {
    let first = usize::from(EACH);
    let index = if EACH { Some(call.u32(0)?) } else { None };
    let color = call.u32(first)?;
    let alpha = if SPLIT { call.u32(first + 1)? } else { color };
    set_blend(call, index, |blend| [blend[0], blend[3]] = [color, alpha]);
    Ok(0)
}

pub(super) fn blend_color(call: &mut Call<'_>) -> Result<u64> {
    call.context.blend_color = call.floats(0)?;
    Ok(0)
}

/// The faces a stencil call names.
const fn faces(face: u32) -> [bool; 2] {
    [face != 0x0405, face != 0x0404]
}

fn set_stencil(
    call: &mut Call<'_>,
    face: u32,
    set: impl Fn(&mut super::state::StencilSide),
) -> Result<u64> {
    for (side, named) in call.context.stencil.iter_mut().zip(faces(face)) {
        if named {
            set(side);
        }
    }
    Ok(0)
}

/// `glStencilFunc`, or with a face before the rest.
pub(super) fn stencil_func<const FACE: bool>(call: &mut Call<'_>) -> Result<u64> {
    let first = usize::from(FACE);
    let face = if FACE { call.u32(0)? } else { 0x0408 };
    let (compare, reference) = (call.u32(first)?, call.i32(first + 1)?);
    let mask = call.u32(first + 2)?;
    set_stencil(call, face, |side| {
        side.compare = compare;
        side.reference = reference;
        side.compare_mask = mask;
    })
}

pub(super) fn stencil_op<const FACE: bool>(call: &mut Call<'_>) -> Result<u64> {
    let first = usize::from(FACE);
    let face = if FACE { call.u32(0)? } else { 0x0408 };
    let operations = [call.u32(first)?, call.u32(first + 1)?, call.u32(first + 2)?];
    set_stencil(call, face, |side| side.operations = operations)
}

pub(super) fn stencil_mask<const FACE: bool>(call: &mut Call<'_>) -> Result<u64> {
    let face = if FACE { call.u32(0)? } else { 0x0408 };
    let mask = call.u32(usize::from(FACE))?;
    set_stencil(call, face, |side| side.write_mask = mask)
}

pub(super) fn cull_face(call: &mut Call<'_>) -> Result<u64> {
    call.context.cull = call.u32(0)?;
    Ok(0)
}

pub(super) fn front_face(call: &mut Call<'_>) -> Result<u64> {
    call.context.front = call.u32(0)?;
    Ok(0)
}

pub(super) fn polygon_mode(call: &mut Call<'_>) -> Result<u64> {
    call.context.polygon_mode = call.u32(1)?;
    Ok(0)
}

pub(super) fn polygon_offset(call: &mut Call<'_>) -> Result<u64> {
    let [factor, units] = call.floats(0)?;
    call.context.polygon_offset = [units, factor];
    Ok(0)
}

pub(super) fn line_width(call: &mut Call<'_>) -> Result<u64> {
    call.context.line_width = call.f32(0)?;
    Ok(0)
}

pub(super) fn primitive_restart_index(call: &mut Call<'_>) -> Result<u64> {
    call.context.restart_index = call.u32(0)?;
    Ok(0)
}

pub(super) fn provoking_vertex(call: &mut Call<'_>) -> Result<u64> {
    call.context.provoking_first = call.u32(0)? == 0x8E4D;
    Ok(0)
}

pub(super) fn pixel_store_i(call: &mut Call<'_>) -> Result<u64> {
    let (name, value) = (call.u32(0)?, call.i32(1)?);
    set_store(call, name, value)
}

pub(super) fn pixel_store_f(call: &mut Call<'_>) -> Result<u64> {
    let (name, value) = (call.u32(0)?, call.f32(1)?);
    let value = whole(value.into()).cast_signed();
    set_store(call, name, value)
}

fn set_store(call: &mut Call<'_>, name: u32, value: i32) -> Result<u64> {
    let Ok(value) = usize::try_from(value) else {
        call.context.fail(INVALID_VALUE);
        return Ok(0);
    };
    let context = &mut *call.context;
    let (store, base) = if name >= 0x0D00 && name != 0x806D && name != 0x806E {
        (&mut context.pack, 0x0D00)
    } else {
        (&mut context.unpack, 0x0CF0)
    };
    match name {
        0x806C | 0x806E => store.image_height = value,
        0x806B | 0x806D => store.skip_images = value,
        // Swapped bytes and bits: no program asks for them any more.
        name => match name.wrapping_sub(base) {
            0 | 1 => {}
            2 => store.row_length = value,
            3 => store.skip_rows = value,
            4 => store.skip_pixels = value,
            5 => store.alignment = value,
            _ => context.fail(INVALID_ENUM),
        },
    }
    Ok(0)
}

// ── What is asked ──────────────────────────────────────────────────────────

/// The value of a `glGet*` name.
fn state_of(call: &mut Call<'_>, name: u32) -> Option<Vec<f64>> {
    let context = &mut *call.context;
    let one = |value: u32| Some(vec![f64::from(value)]);
    let bit = |value: bool| Some(vec![f64::from(u8::from(value))]);
    let size = |value: usize| {
        u32::try_from(value)
            .ok()
            .map(|value| vec![f64::from(value)])
    };
    let floats = |values: &[f32]| Some(values.iter().map(|value| f64::from(*value)).collect());
    let mask = |mask: u8| (0..4).map(|bit| f64::from(mask >> bit & 1)).collect();
    let texture = |target: u32| one(context.bound_texture(target));
    let buffer = |target: u32| one(context.bound_buffer(target));
    let [front, back] = &context.stencil;
    let blend = &context.blend[0];
    match name {
        // Versions
        0x821B | 0x821C => one(3),
        0x821D => size(super::EXTENSIONS.len()),
        0x821E => one(0),
        0x9126 => one(1),
        // Limits
        0x0D33 | 0x84E8 | 0x851C | 0x84F8 => one(LARGEST),
        0x8073 | 0x88FF => one(DEEPEST),
        0x0D3A => Some(vec![f64::from(LARGEST); 2]),
        0x0D32 | 0x0D31 => one(8),
        0x8872 | 0x8B4C | 0x84E2 => one(16),
        0x8B4D => size(super::state::UNITS),
        0x8869 => one(super::program::ATTRIBUTES),
        0x8824 | 0x8CDF => one(super::program::DRAW_BUFFERS),
        0x88FC => one(1),
        0x8D57 | 0x8E59 | 0x910E | 0x910F | 0x9110 => one(1),
        0x80A8..=0x80AA => one(0),
        0x80E8 | 0x80E9 => one(1 << 20),
        0x8B49 | 0x8B4A | 0x8A31 | 0x8A33 => one(4096),
        0x8DFB | 0x8DFD => one(1024),
        0x8B4B | 0x9122 | 0x9125 => one(124),
        0x8DFC => one(31),
        0x8A2B | 0x8A2D => one(12),
        0x8A2E => one(24),
        0x8A2F => size(super::state::UNIFORM_BINDINGS),
        0x8A30 => one(0x1_0000),
        0x8A34 => one(256),
        0x9111 => Some(vec![1e10]),
        0x84FF => one(16),
        0x84FD => one(2),
        0x8904 => Some(vec![-8.0]),
        0x8905 => one(7),
        0x86A2 => one(4),
        0x86A3 => Some([0x83F0, 0x83F1, 0x83F2, 0x83F3].map(f64::from).to_vec()),
        0x846E | 0x0B22 => Some(vec![1.0, 1.0]),
        0x846D | 0x0B12 => Some(vec![1.0, 511.0]),
        0x0B23 | 0x0B13 => one(1),
        0x8C29 | 0x8DE0 | 0x8DE1 | 0x8C2B => one(0),
        0x8E28 => {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
            let microseconds = now.map_or(0, |now| now.as_micros());
            Some(vec![
                f64::from(u32::try_from(microseconds % 4_000_000_000).unwrap_or(0)) * 1000.0,
            ])
        }
        // The window
        0x0C32 => one(1),
        0x0C33 => one(0),
        0x0D52..=0x0D55 | 0x0D57 => one(8),
        0x0D56 => one(24),
        0x8B9A => one(super::pixels::GL_RGBA),
        0x8B9B => one(super::pixels::GL_UNSIGNED_BYTE),
        // Tests and writes
        0x0C22 => floats(&context.clear_color),
        0x0B73 => floats(&[context.clear_depth]),
        0x0B91 => Some(vec![context.clear_stencil.into()]),
        0x0BA2 => floats(&context.viewport),
        0x0B70 => floats(&context.depth_range),
        0x0C10 => Some(context.scissor.map(f64::from).to_vec()),
        0x0B72 => bit(context.depth_write),
        0x0B74 => one(context.depth_compare),
        0x0C23 => Some(mask(context.color_mask[0])),
        0x8005 => floats(&context.blend_color),
        0x8009 => one(blend[0]),
        0x80C9 | 0x0BE1 => one(blend[1]),
        0x80C8 | 0x0BE0 => one(blend[2]),
        0x883D => one(blend[3]),
        0x80CB => one(blend[4]),
        0x80CA => one(blend[5]),
        0x0B45 => one(context.cull),
        0x0B46 => one(context.front),
        0x0B40 => Some(vec![context.polygon_mode.into(); 2]),
        0x2A00 => floats(&context.polygon_offset[..1]),
        0x8038 => floats(&context.polygon_offset[1..]),
        0x0B21 => floats(&[context.line_width]),
        0x0B11 => one(1),
        0x8F9E => one(context.restart_index),
        0x8E4F => one(if context.provoking_first {
            0x8E4D
        } else {
            0x8E4E
        }),
        0x0B92 => one(front.compare),
        0x0B97 => Some(vec![front.reference.into()]),
        0x0B93 => one(front.compare_mask),
        0x0B98 => one(front.write_mask),
        0x0B94 => one(front.operations[0]),
        0x0B95 => one(front.operations[1]),
        0x0B96 => one(front.operations[2]),
        0x8800 => one(back.compare),
        0x8CA3 => Some(vec![back.reference.into()]),
        0x8CA4 => one(back.compare_mask),
        0x8CA5 => one(back.write_mask),
        0x8801 => one(back.operations[0]),
        0x8802 => one(back.operations[1]),
        0x8803 => one(back.operations[2]),
        // Pixels
        0x0D05 => size(context.pack.alignment),
        0x0D02 => size(context.pack.row_length),
        0x0D03 => size(context.pack.skip_rows),
        0x0D04 => size(context.pack.skip_pixels),
        0x806C => size(context.pack.image_height),
        0x806B => size(context.pack.skip_images),
        0x0CF5 => size(context.unpack.alignment),
        0x0CF2 => size(context.unpack.row_length),
        0x0CF3 => size(context.unpack.skip_rows),
        0x0CF4 => size(context.unpack.skip_pixels),
        0x806E => size(context.unpack.image_height),
        0x806D => size(context.unpack.skip_images),
        // Bindings
        0x84E0 => size(context.active_unit).map(|unit| vec![unit[0] + f64::from(0x84C0)]),
        0x8068 => texture(super::GL_TEXTURE_1D),
        0x8069 => texture(super::GL_TEXTURE_2D),
        0x806A => texture(super::GL_TEXTURE_3D),
        0x8514 => texture(super::GL_TEXTURE_CUBE_MAP),
        0x8C1C => texture(super::GL_TEXTURE_1D_ARRAY),
        0x8C1D => texture(super::GL_TEXTURE_2D_ARRAY),
        0x84F6 => texture(super::GL_TEXTURE_RECTANGLE),
        0x8919 => one(context.units.get(context.active_unit)?.sampler),
        0x8894 => buffer(0x8892),
        0x8895 => buffer(GL_ELEMENT_ARRAY_BUFFER),
        0x88ED => buffer(0x88EB),
        0x88EF => buffer(0x88EC),
        0x8A28 => buffer(0x8A11),
        0x8F36 | 0x8F37 => buffer(name),
        0x85B5 => one(context.vertex_array),
        0x8B8D => one(context.program),
        0x8CA6 => one(context.draw_framebuffer),
        0x8CAA => one(context.read_framebuffer),
        0x8CA7 => one(context.renderbuffer),
        0x0C01 | 0x0C02 | 0x8825 => one(0x0405),
        _ if context.enabled.contains(&name) => one(1),
        // What `glEnable` takes and is off.
        0x0B44
        | 0x0B71
        | 0x0B90
        | 0x0BD0
        | 0x0BE2
        | 0x0BF2
        | 0x0C11
        | 0x0B20
        | 0x0B41
        | 0x2A01
        | 0x2A02
        | 0x8037
        | 0x809D..=0x80A0
        | 0x8DB9
        | 0x8F9D
        | 0x864F
        | 0x8642
        | 0x884F
        | 0x8C89
        | 0x3000..=0x3007 => bit(is_on(call, name, 0)),
        _ => None,
    }
}

/// How `glGet*` writes a value: as a byte, an `int`, a `float`, a `double` or
/// an `int64`.
fn write_values(call: &mut Call<'_>, out: u64, values: &[f64], kind: u8) -> Result<()> {
    let mut bytes = Vec::new();
    for value in values {
        match kind {
            b'b' => bytes.push(u8::from(*value != 0.0)),
            b'i' => bytes.extend(whole(*value).to_le_bytes()),
            b'f' => bytes.extend(narrow(*value).to_le_bytes()),
            b'd' => bytes.extend(value.to_le_bytes()),
            _ => bytes.extend(wide(*value).to_le_bytes()),
        }
    }
    call.write(out, &bytes)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::as_conversions,
    reason = "the cast saturates; no limit is near"
)]
fn wide(value: f64) -> i64 {
    value as i64
}

/// `glGetBooleanv`, `glGetIntegerv`, … by the letter of [`write_values`].
pub(super) fn get<const KIND: u8>(call: &mut Call<'_>) -> Result<u64> {
    let (name, out) = (call.u32(0)?, call.ptr(1)?);
    match state_of(call, name) {
        // Colours and depths are the whole range of an integer; nothing asks.
        Some(values) => write_values(call, out, &values, KIND)?,
        None => {
            tracing::debug!(target: "wiegui", name = format_args!("{name:#x}"), "OpenGL: glGet");
            call.context.fail(INVALID_ENUM);
        }
    }
    Ok(0)
}

pub(super) fn get_indexed<const KIND: u8>(call: &mut Call<'_>) -> Result<u64> {
    let (name, index, out) = (call.u32(0)?, call.u32(1)?, call.ptr(2)?);
    let slot = usize::try_from(index)?;
    let bound = call.context.uniform_buffers.get(slot).copied();
    let value = match (name, bound) {
        (0x8A28, Some((buffer, ..))) => vec![f64::from(buffer)],
        (0x8A29, Some((_, offset, _))) => vec![f64::from(u32::try_from(offset)?)],
        (0x8A2A, Some((_, _, size))) => vec![f64::from(u32::try_from(size)?)],
        (0x0C23, _) => {
            let mask = call.context.color_mask.get(slot).copied().unwrap_or(0);
            (0..4).map(|bit| f64::from(mask >> bit & 1)).collect()
        }
        _ => {
            call.context.fail(INVALID_ENUM);
            return Ok(0);
        }
    };
    write_values(call, out, &value, KIND)?;
    Ok(0)
}

pub(super) fn get_string(call: &mut Call<'_>) -> Result<u64> {
    let text = match call.u32(0)? {
        // Some programs work around the faults of the vendors they know.
        0x1F00 => "WIE".to_owned(),
        0x1F01 => "WIE OpenGL on Metal".to_owned(),
        0x1F02 => "3.3.0 WIE".to_owned(),
        0x8B8C => "3.30".to_owned(),
        0x1F03 => super::EXTENSIONS.join(" "),
        _ => {
            call.context.fail(INVALID_ENUM);
            return Ok(0);
        }
    };
    call.string(&text)
}

pub(super) fn get_string_i(call: &mut Call<'_>) -> Result<u64> {
    let (name, index) = (call.u32(0)?, call.u32(1)?);
    match super::EXTENSIONS.get(usize::try_from(index)?) {
        Some(extension) if name == 0x1F03 => call.string(extension),
        _ => {
            call.context.fail(INVALID_VALUE);
            Ok(0)
        }
    }
}

// ── Buffers ────────────────────────────────────────────────────────────────

pub(super) fn gen_buffers(call: &mut Call<'_>) -> Result<u64> {
    call.generate(|call, name| {
        let _new = call
            .objects
            .buffers
            .insert(name, super::state::Buffer::default());
    })
}

pub(super) fn delete_buffers(call: &mut Call<'_>) -> Result<u64> {
    for name in call.names()? {
        if let Some(buffer) = call.objects.buffers.remove(&name) {
            call.free(buffer.block.0)?;
        }
        let context = &mut *call.context;
        context.buffers.retain(|_, bound| *bound != name);
        for bound in &mut context.uniform_buffers {
            if bound.0 == name {
                *bound = (0, 0, 0);
            }
        }
        let array = context.array();
        if array.elements == name {
            array.elements = 0;
        }
    }
    Ok(0)
}

pub(super) fn is_buffer(call: &mut Call<'_>) -> Result<u64> {
    let name = call.u32(0)?;
    Ok(yes(call.objects.buffers.contains_key(&name)))
}

fn bind_buffer_to(call: &mut Call<'_>, target: u32, name: u32) {
    // A name of the program's own is an object from now on.
    if name != 0 {
        let _known = call.objects.buffers.entry(name).or_default();
    }
    if target == GL_ELEMENT_ARRAY_BUFFER {
        call.context.array().elements = name;
    } else {
        let _old = call.context.buffers.insert(target, name);
    }
}

pub(super) fn bind_buffer(call: &mut Call<'_>) -> Result<u64> {
    let (target, name) = (call.u32(0)?, call.u32(1)?);
    bind_buffer_to(call, target, name);
    Ok(0)
}

/// `glBindBufferBase`, and `glBindBufferRange` with an offset and a size.
pub(super) fn bind_buffer_range<const RANGE: bool>(call: &mut Call<'_>) -> Result<u64> {
    let (target, index, name) = (call.u32(0)?, call.u32(1)?, call.u32(2)?);
    let (offset, size) = if RANGE {
        (call.ptr(3)?, call.ptr(4)?)
    } else {
        (0, 0)
    };
    bind_buffer_to(call, target, name);
    let slot = call
        .context
        .uniform_buffers
        .get_mut(usize::try_from(index)?);
    match slot {
        Some(slot) if target == 0x8A11 => *slot = (name, offset, size),
        None => call.context.fail(INVALID_VALUE),
        Some(_) => {}
    }
    Ok(0)
}

/// The buffer a call names by its target; none is an error.
fn target_buffer(call: &mut Call<'_>) -> Result<Option<u32>> {
    let target = call.u32(0)?;
    let name = call.context.bound_buffer(target);
    if call.objects.buffers.contains_key(&name) {
        return Ok(Some(name));
    }
    call.context.fail(INVALID_OPERATION);
    Ok(None)
}

pub(super) fn buffer_data(call: &mut Call<'_>) -> Result<u64> {
    let (size, data, usage) = (call.ptr(1)?, call.ptr(2)?, call.u32(3)?);
    let Some(name) = target_buffer(call)? else {
        return Ok(0);
    };
    let bytes = if data == 0 {
        None
    } else {
        Some(call.read(data, size)?)
    };
    if !call.objects.define_buffer(name, size, bytes.as_deref()) {
        call.context.fail(OUT_OF_MEMORY);
    }
    if let Some(buffer) = call.objects.buffers.get_mut(&name) {
        buffer.usage = usage;
    }
    Ok(0)
}

pub(super) fn buffer_sub_data(call: &mut Call<'_>) -> Result<u64> {
    let (offset, size, data) = (call.ptr(1)?, call.ptr(2)?, call.ptr(3)?);
    let Some(name) = target_buffer(call)? else {
        return Ok(0);
    };
    let bytes = call.read(data, size)?;
    if !call.objects.write_buffer(name, offset, &bytes, false) {
        call.context.fail(INVALID_VALUE);
    }
    Ok(0)
}

pub(super) fn get_buffer_sub_data(call: &mut Call<'_>) -> Result<u64> {
    let (offset, size, out) = (call.ptr(1)?, call.ptr(2)?, call.ptr(3)?);
    let Some(name) = target_buffer(call)? else {
        return Ok(0);
    };
    match call.objects.read_buffer(name, offset, size) {
        Some(bytes) => call.write(out, &bytes)?,
        None => call.context.fail(INVALID_VALUE),
    }
    Ok(0)
}

pub(super) fn copy_buffer_sub_data(call: &mut Call<'_>) -> Result<u64> {
    let (from, to) = (call.u32(0)?, call.u32(1)?);
    let (src, dst, size) = (call.ptr(2)?, call.ptr(3)?, call.ptr(4)?);
    let (from, to) = (
        call.context.bound_buffer(from),
        call.context.bound_buffer(to),
    );
    if !call.objects.copy_buffer((from, src), (to, dst), size) {
        call.context.fail(INVALID_VALUE);
    }
    Ok(0)
}

const MAP_READ: u32 = 0x1;
const MAP_WRITE: u32 = 0x2;
const MAP_INVALIDATE: u32 = 0x4 | 0x8;
const MAP_FLUSH_EXPLICIT: u32 = 0x10;
const MAP_UNSYNCHRONIZED: u32 = 0x20;

// shortcut: the program gets memory that is copied at the end, share Metal's own
// pages once a program maps large buffers every frame.
fn map(call: &mut Call<'_>, name: u32, offset: u64, length: u64, access: u32) -> Result<u64> {
    let Some(buffer) = call.objects.buffers.get(&name) else {
        return Ok(0);
    };
    let fits = offset
        .checked_add(length)
        .is_some_and(|end| end <= buffer.size);
    if buffer.mapped.is_some() || !fits || length == 0 {
        call.context.fail(INVALID_OPERATION);
        return Ok(0);
    }
    let mut block = buffer.block;
    if block.1 < length {
        call.free(block.0)?;
        block = (call.allocate(length)?, length);
        if let Some(buffer) = call.objects.buffers.get_mut(&name) {
            buffer.block = if block.0 == 0 { (0, 0) } else { block };
        }
        if block.0 == 0 {
            call.context.fail(OUT_OF_MEMORY);
            return Ok(0);
        }
    }
    if access & MAP_INVALIDATE == 0
        && access & (MAP_FLUSH_EXPLICIT | MAP_READ) != MAP_FLUSH_EXPLICIT
    {
        let bytes = call.objects.read_buffer(name, offset, length);
        call.write(block.0, &bytes.unwrap_or_default())?;
    }
    if let Some(buffer) = call.objects.buffers.get_mut(&name) {
        buffer.mapped = Some(Mapping {
            offset,
            length,
            access,
        });
    }
    Ok(block.0)
}

pub(super) fn map_buffer(call: &mut Call<'_>) -> Result<u64> {
    let access = match call.u32(1)? {
        0x88B8 => MAP_READ,
        0x88B9 => MAP_WRITE,
        _ => MAP_READ | MAP_WRITE,
    };
    let Some(name) = target_buffer(call)? else {
        return Ok(0);
    };
    let size = call
        .objects
        .buffers
        .get(&name)
        .map_or(0, |buffer| buffer.size);
    map(call, name, 0, size, access)
}

pub(super) fn map_buffer_range(call: &mut Call<'_>) -> Result<u64> {
    let (offset, length, access) = (call.ptr(1)?, call.ptr(2)?, call.u32(3)?);
    match target_buffer(call)? {
        Some(name) => map(call, name, offset, length, access),
        None => Ok(0),
    }
}

/// Copy what the program wrote at `offset` of a mapping to the buffer.
fn flush(call: &mut Call<'_>, name: u32, offset: u64, length: u64) -> Result<()> {
    let buffer = call.objects.buffers.get(&name);
    let Some((mapping, block)) = buffer.and_then(|buffer| Some((buffer.mapped?, buffer.block.0)))
    else {
        return Ok(());
    };
    if mapping.access & MAP_WRITE != 0 && offset.saturating_add(length) <= mapping.length {
        let bytes = call.read(block.wrapping_add(offset), length)?;
        let racing = mapping.access & MAP_UNSYNCHRONIZED != 0;
        let at = mapping.offset.saturating_add(offset);
        let _written = call.objects.write_buffer(name, at, &bytes, racing);
    }
    Ok(())
}

pub(super) fn flush_mapped_buffer_range(call: &mut Call<'_>) -> Result<u64> {
    let (offset, length) = (call.ptr(1)?, call.ptr(2)?);
    if let Some(name) = target_buffer(call)? {
        flush(call, name, offset, length)?;
    }
    Ok(0)
}

pub(super) fn unmap_buffer(call: &mut Call<'_>) -> Result<u64> {
    let Some(name) = target_buffer(call)? else {
        return Ok(0);
    };
    let mapped = call
        .objects
        .buffers
        .get(&name)
        .and_then(|buffer| buffer.mapped);
    let Some(mapping) = mapped else {
        call.context.fail(INVALID_OPERATION);
        return Ok(0);
    };
    if mapping.access & MAP_FLUSH_EXPLICIT == 0 {
        flush(call, name, 0, mapping.length)?;
    }
    if let Some(buffer) = call.objects.buffers.get_mut(&name) {
        buffer.mapped = None;
    }
    Ok(1)
}

/// `glGetBufferParameteriv`, and with 8 bytes `glGetBufferParameteri64v`.
pub(super) fn get_buffer_parameter<const KIND: u8>(call: &mut Call<'_>) -> Result<u64> {
    let (name, out) = (call.u32(1)?, call.ptr(2)?);
    let Some(buffer) = target_buffer(call)? else {
        return Ok(0);
    };
    let Some(buffer) = call.objects.buffers.get(&buffer) else {
        return Ok(0);
    };
    let mapping = buffer.mapped;
    let value = match name {
        0x8764 => buffer.size,
        0x8765 => buffer.usage.into(),
        0x88BC => yes(mapping.is_some()),
        0x911F => mapping.map_or(0, |mapping| mapping.access.into()),
        0x9120 => mapping.map_or(0, |mapping| mapping.length),
        0x9121 => mapping.map_or(0, |mapping| mapping.offset),
        _ => 0,
    };
    let value = f64::from(u32::try_from(value).unwrap_or(u32::MAX >> 1));
    write_values(call, out, &[value], KIND)?;
    Ok(0)
}

pub(super) fn get_buffer_pointer(call: &mut Call<'_>) -> Result<u64> {
    let out = call.ptr(2)?;
    if let Some(name) = target_buffer(call)? {
        let buffer = call.objects.buffers.get(&name);
        let pointer = buffer.map_or(0, |buffer| buffer.mapped.map_or(0, |_| buffer.block.0));
        call.write(out, &pointer.to_le_bytes())?;
    }
    Ok(0)
}

// ── Vertex arrays ──────────────────────────────────────────────────────────

pub(super) fn gen_vertex_arrays(call: &mut Call<'_>) -> Result<u64> {
    call.generate(|call, name| {
        let _new = call
            .context
            .vertex_arrays
            .insert(name, VertexArray::default());
    })
}

pub(super) fn delete_vertex_arrays(call: &mut Call<'_>) -> Result<u64> {
    for name in call.names()?.into_iter().filter(|name| *name != 0) {
        let _old = call.context.vertex_arrays.remove(&name);
        if call.context.vertex_array == name {
            call.context.vertex_array = 0;
        }
    }
    Ok(0)
}

pub(super) fn is_vertex_array(call: &mut Call<'_>) -> Result<u64> {
    let name = call.u32(0)?;
    Ok(yes(
        name != 0 && call.context.vertex_arrays.contains_key(&name)
    ))
}

pub(super) fn bind_vertex_array(call: &mut Call<'_>) -> Result<u64> {
    let name = call.u32(0)?;
    if call.context.vertex_arrays.contains_key(&name) {
        call.context.vertex_array = name;
    } else {
        call.context.fail(INVALID_OPERATION);
    }
    Ok(0)
}

fn with_attribute(call: &mut Call<'_>, set: impl FnOnce(&mut Attribute)) -> Result<u64> {
    let index = usize::try_from(call.u32(0)?)?;
    match call.context.array().attributes.get_mut(index) {
        Some(attribute) => set(attribute),
        None => call.context.fail(INVALID_VALUE),
    }
    Ok(0)
}

pub(super) fn enable_attribute<const ON: bool>(call: &mut Call<'_>) -> Result<u64> {
    with_attribute(call, |attribute| attribute.enabled = ON)
}

pub(super) fn attribute_divisor(call: &mut Call<'_>) -> Result<u64> {
    let divisor = call.u32(1)?;
    with_attribute(call, |attribute| attribute.divisor = divisor)
}

/// `glVertexAttribPointer`, and `glVertexAttribIPointer` without `normalized`.
pub(super) fn attribute_pointer<const INTEGER: bool>(call: &mut Call<'_>) -> Result<u64> {
    let (size, kind) = (call.u32(1)?, call.u32(2)?);
    let (normalized, next) = if INTEGER {
        (false, 3)
    } else {
        (call.flag(3)?, 4)
    };
    let (stride, offset) = (call.u32(next)?, call.ptr(next + 1)?);
    let buffer = call.context.bound_buffer(super::GL_ARRAY_BUFFER);
    let swapped = size == 0x80E1;
    let size = if swapped { 4 } else { size };
    if !(1..=4).contains(&size) || stride > i32::MAX.cast_unsigned() {
        call.context.fail(INVALID_VALUE);
        return Ok(0);
    }
    if buffer == 0 && offset != 0 {
        call.context.fail(INVALID_OPERATION);
        return Ok(0);
    }
    let size = usize::try_from(size)?;
    with_attribute(call, |attribute| {
        *attribute = Attribute {
            enabled: attribute.enabled,
            divisor: attribute.divisor,
            size,
            swapped,
            kind,
            normalized,
            integer: INTEGER,
            stride,
            offset,
            buffer,
        };
    })
}

/// `glVertexAttrib*` with a pointer to `N` values of the type `KIND`.
pub(super) fn attribute_vector<const N: usize, const KIND: u32, const NORMALIZED: bool>(
    call: &mut Call<'_>,
) -> Result<u64> {
    let (index, values) = (call.u32(0)?, call.ptr(1)?);
    let size = super::pixels::attribute_size(N, KIND);
    let bytes = call.read(values, u64::try_from(size)?)?;
    let value = read_attribute(&bytes, N, KIND, NORMALIZED);
    set_attribute(call, index, value.map(f32::to_bits))
}

/// `glVertexAttribI4{i,ui}v`.
pub(super) fn attribute_integers(call: &mut Call<'_>) -> Result<u64> {
    let (index, values) = (call.u32(0)?, call.ptr(1)?);
    let value = call.engine_words(values)?;
    set_attribute(call, index, value)
}

/// `glVertexAttrib{1,2,3,4}f`.
pub(super) fn attribute_floats<const N: usize>(call: &mut Call<'_>) -> Result<u64> {
    let index = call.u32(0)?;
    let mut value = [0.0, 0.0, 0.0, 1.0];
    for (slot, given) in value.iter_mut().zip(call.floats::<N>(1)?) {
        *slot = given;
    }
    set_attribute(call, index, value.map(f32::to_bits))
}

/// `glVertexAttribI4{i,ui}`.
pub(super) fn attribute_integers4(call: &mut Call<'_>) -> Result<u64> {
    let index = call.u32(0)?;
    let value = call.ints(1)?.map(i32::cast_unsigned);
    set_attribute(call, index, value)
}

fn set_attribute(call: &mut Call<'_>, index: u32, value: [u32; 4]) -> Result<u64> {
    match call.context.attributes.get_mut(usize::try_from(index)?) {
        Some(slot) => *slot = value,
        None => call.context.fail(INVALID_VALUE),
    }
    Ok(0)
}

/// `glGetVertexAttrib{i,f}v`.
pub(super) fn get_attribute<const KIND: u8>(call: &mut Call<'_>) -> Result<u64> {
    let (index, name, out) = (usize::try_from(call.u32(0)?)?, call.u32(1)?, call.ptr(2)?);
    let current = call
        .context
        .attributes
        .get(index)
        .copied()
        .unwrap_or_default();
    let array = call.context.array().attributes.get(index).copied();
    let Some(attribute) = array else {
        call.context.fail(INVALID_VALUE);
        return Ok(0);
    };
    let values = match name {
        0x8622 => vec![f64::from(u8::from(attribute.enabled))],
        0x8623 => vec![f64::from(u32::try_from(attribute.size)?)],
        0x8624 => vec![f64::from(attribute.stride)],
        0x8625 => vec![f64::from(attribute.kind)],
        0x8626 => current.map(|word| f64::from(f32::from_bits(word))).to_vec(),
        0x886A => vec![f64::from(u8::from(attribute.normalized))],
        0x88FD => vec![f64::from(u8::from(attribute.integer))],
        0x88FE => vec![f64::from(attribute.divisor)],
        0x889F => vec![f64::from(attribute.buffer)],
        _ => {
            call.context.fail(INVALID_ENUM);
            return Ok(0);
        }
    };
    write_values(call, out, &values, KIND)?;
    Ok(0)
}

pub(super) fn get_attribute_pointer(call: &mut Call<'_>) -> Result<u64> {
    let (index, out) = (usize::try_from(call.u32(0)?)?, call.ptr(2)?);
    let offset = call
        .context
        .array()
        .attributes
        .get(index)
        .map_or(0, |found| found.offset);
    call.write(out, &offset.to_le_bytes())?;
    Ok(0)
}

// ── Draws ──────────────────────────────────────────────────────────────────

fn draw(call: &mut Call<'_>, wanted: &draw::Call) -> Result<u64> {
    call.context.draw(call.objects, wanted);
    Ok(0)
}

/// `glDrawArrays`, and `glDrawArraysInstanced` with a count of instances.
pub(super) fn draw_arrays<const INSTANCED: bool>(call: &mut Call<'_>) -> Result<u64> {
    let (mode, first, count) = (call.u32(0)?, call.i32(1)?, call.i32(2)?);
    let instances = if INSTANCED { call.i32(3)? } else { 1 };
    let sizes = [first, count, instances].map(u32::try_from);
    let [Ok(first), Ok(count), Ok(instances)] = sizes else {
        call.context.fail(INVALID_VALUE);
        return Ok(0);
    };
    let wanted = draw::Call {
        mode,
        first,
        count,
        indices: None,
        instances,
        base_vertex: 0,
    };
    draw(call, &wanted)
}

/// `glDrawElements` and its forms: with a range before the count, a count of
/// instances and a base vertex.
pub(super) fn draw_elements<const RANGE: bool, const INSTANCED: bool, const BASE: bool>(
    call: &mut Call<'_>,
) -> Result<u64> {
    let mode = call.u32(0)?;
    let next = if RANGE { 3 } else { 1 };
    let count = call.i32(next)?;
    let (kind, offset) = (call.u32(next + 1)?, call.ptr(next + 2)?);
    let instances = if INSTANCED { call.i32(next + 3)? } else { 1 };
    let last = next + 3 + usize::from(INSTANCED);
    let base_vertex = if BASE { call.i32(last)? } else { 0 };
    let (Ok(count), Ok(instances)) = (u32::try_from(count), u32::try_from(instances)) else {
        call.context.fail(INVALID_VALUE);
        return Ok(0);
    };
    if call.context.array().elements == 0 {
        call.context.fail(INVALID_OPERATION);
        return Ok(0);
    }
    let wanted = draw::Call {
        mode,
        first: 0,
        count,
        indices: Some((kind, offset)),
        instances,
        base_vertex,
    };
    draw(call, &wanted)
}

pub(super) fn multi_draw_arrays(call: &mut Call<'_>) -> Result<u64> {
    let (mode, first, count) = (call.u32(0)?, call.ptr(1)?, call.ptr(2)?);
    let draws = u64::from(call.u32(3)?).min(MOST_NAMES);
    let (first, count) = (call.words(first, draws)?, call.words(count, draws)?);
    for (first, count) in first.into_iter().zip(count) {
        let wanted = draw::Call {
            mode,
            first,
            count,
            indices: None,
            instances: 1,
            base_vertex: 0,
        };
        let _done = draw(call, &wanted)?;
    }
    Ok(0)
}

pub(super) fn multi_draw_elements<const BASE: bool>(call: &mut Call<'_>) -> Result<u64> {
    let (mode, count, kind) = (call.u32(0)?, call.ptr(1)?, call.u32(2)?);
    let (offsets, draws) = (call.ptr(3)?, u64::from(call.u32(4)?).min(MOST_NAMES));
    let count = call.words(count, draws)?;
    let offsets = call.read(offsets, draws * 8)?;
    let bases = if BASE {
        let bases = call.ptr(5)?;
        call.words(bases, draws)?
    } else {
        vec![0; count.len()]
    };
    for ((count, offset), base) in count.into_iter().zip(offsets.chunks_exact(8)).zip(bases) {
        let wanted = draw::Call {
            mode,
            first: 0,
            count,
            indices: Some((kind, u64::from_le_bytes(offset.try_into()?))),
            instances: 1,
            base_vertex: base.cast_signed(),
        };
        let _done = draw(call, &wanted)?;
    }
    Ok(0)
}

// ── Queries and fences ─────────────────────────────────────────────────────

pub(super) fn gen_queries(call: &mut Call<'_>) -> Result<u64> {
    call.generate(|call, name| {
        let _new = call.context.queries.insert(name, Query::default());
    })
}

pub(super) fn delete_queries(call: &mut Call<'_>) -> Result<u64> {
    for name in call.names()? {
        let _old = call.context.queries.remove(&name);
        if call.context.counting == Some(name) {
            call.context.counting = None;
        }
    }
    Ok(0)
}

pub(super) fn is_query(call: &mut Call<'_>) -> Result<u64> {
    let name = call.u32(0)?;
    Ok(yes(call.context.queries.contains_key(&name)))
}

const fn counts_samples(target: u32) -> bool {
    matches!(target, 0x8914 | 0x8C2F | 0x8D6A)
}

// shortcut: a `GL_TIME_ELAPSED` query is the time this call and `glEndQuery` are
// apart, take Metal's own times once a program adapts to them.
pub(super) fn begin_query(call: &mut Call<'_>) -> Result<u64> {
    let (target, name) = (call.u32(0)?, call.u32(1)?);
    let query = Query {
        target,
        started: Some(std::time::Instant::now()),
        value: (!counts_samples(target)).then_some(0),
        ..Query::default()
    };
    let _old = call.context.queries.insert(name, query);
    if counts_samples(target) {
        call.context.counting = Some(name);
    }
    Ok(0)
}

pub(super) fn end_query(call: &mut Call<'_>) -> Result<u64> {
    let target = call.u32(0)?;
    if counts_samples(target) {
        let name = call.context.counting.take();
        let serial = call.objects.recorder.recorded();
        if let Some(query) = name.and_then(|name| call.context.queries.get_mut(&name)) {
            query.serial = serial;
        }
        return Ok(0);
    }
    let mut running = call.context.queries.values_mut();
    let query = running.find(|query| query.target == target && query.started.is_some());
    if let Some(query) = query {
        let started = query.started.take();
        let elapsed = started.map_or(0, |started| started.elapsed().as_nanos());
        let elapsed = u64::try_from(elapsed).unwrap_or(u64::MAX);
        query.value = Some(if target == GL_TIME_ELAPSED {
            elapsed
        } else {
            0
        });
    }
    Ok(0)
}

pub(super) fn query_counter(call: &mut Call<'_>) -> Result<u64> {
    let (name, target) = (call.u32(0)?, call.u32(1)?);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let now = now.map_or(0, |now| u64::try_from(now.as_nanos()).unwrap_or(0));
    let query = Query {
        target,
        value: Some(now),
        ..Query::default()
    };
    let _old = call.context.queries.insert(name, query);
    Ok(0)
}

pub(super) fn get_query(call: &mut Call<'_>) -> Result<u64> {
    let (target, name, out) = (call.u32(0)?, call.u32(1)?, call.ptr(2)?);
    let value = match name {
        0x8864 => 64,
        _ if counts_samples(target) => call.context.counting.unwrap_or(0),
        _ => 0,
    };
    call.write_words(out, &[value])?;
    Ok(0)
}

pub(super) fn fence_sync(call: &mut Call<'_>) -> Result<u64> {
    let (name, serial) = (call.objects.name(), call.objects.recorder.recorded());
    let _new = call.objects.fences.insert(name, serial);
    Ok(name.into())
}

pub(super) fn is_sync(call: &mut Call<'_>) -> Result<u64> {
    let name = u32::try_from(call.ptr(0)?).unwrap_or(0);
    Ok(yes(call.objects.fences.contains_key(&name)))
}

pub(super) fn delete_sync(call: &mut Call<'_>) -> Result<u64> {
    let name = u32::try_from(call.ptr(0)?).unwrap_or(0);
    let _old = call.objects.fences.remove(&name);
    Ok(0)
}

pub(super) fn get_sync(call: &mut Call<'_>) -> Result<u64> {
    let (name, what) = (u32::try_from(call.ptr(0)?).unwrap_or(0), call.u32(1)?);
    let (size, length, out) = (call.u32(2)?, call.ptr(3)?, call.ptr(4)?);
    let Some(serial) = call.objects.fences.get(&name).copied() else {
        call.context.fail(INVALID_VALUE);
        return Ok(0);
    };
    let value = match what {
        0x9112 => 0x9116,
        0x9113 => 0x9117,
        0x9114 => {
            // A program that asks again and again would never see it end.
            let _serial = call.objects.recorder.flush();
            if call.objects.recorder.is_busy(serial) {
                0x9118
            } else {
                0x9119
            }
        }
        _ => 0,
    };
    if length != 0 {
        call.write_words(length, &[1])?;
    }
    if size > 0 {
        call.write_words(out, &[value])?;
    }
    Ok(0)
}

pub(super) fn submit(call: &mut Call<'_>) -> Result<u64> {
    let _serial = call.objects.recorder.flush();
    Ok(0)
}
