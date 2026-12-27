//! Draws and clears: from the state of a context to a recorded [`Draw`].

use std::sync::Arc;

use safe_metal::depth_stencil::CompareFunction;
use safe_metal::depth_stencil::StencilOp;
use safe_metal::pipeline::VertexFormat;
use safe_metal::render::{CullMode, FillMode, IndexType, PrimitiveType, Winding};

use super::encode::{
    Clear, Cleared, DEPTH, Draw, Fixed, Input, PipelineKey, Resource, STENCIL, Step, Target,
    transient,
};
use super::pixels::{attribute_size, read_attribute};
use super::program::{Attribute as Wanted, Linked, Numeric, VERTEX};
use super::state::{
    Attribute, Context, INVALID_ENUM, INVALID_FRAMEBUFFER_OPERATION, INVALID_OPERATION, Objects,
    StencilSide,
};
use super::{
    GL_BLEND, GL_CULL_FACE, GL_DEPTH_CLAMP, GL_DEPTH_TEST, GL_PRIMITIVE_RESTART,
    GL_RASTERIZER_DISCARD, GL_STENCIL_TEST,
};
use crate::vulkan::graphics::{DepthState, StencilFace};

const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_UNSIGNED_SHORT: u32 = 0x1403;
const GL_UNSIGNED_INT: u32 = 0x1405;

/// What a `glDraw*` call says.
#[derive(Debug, Clone, Copy)]
pub(super) struct Call {
    pub(super) mode: u32,
    pub(super) first: u32,
    pub(super) count: u32,
    /// The type of the indices and where they start in the element buffer.
    pub(super) indices: Option<(u32, u64)>,
    pub(super) instances: u32,
    pub(super) base_vertex: i32,
}

/// `GL_POINTS` and so on, by their numbers.
fn primitive(mode: u32) -> Option<PrimitiveType> {
    Some(match mode {
        0 => PrimitiveType::Point,
        1 => PrimitiveType::Line,
        2 | 3 => PrimitiveType::LineStrip,
        4 | 6 => PrimitiveType::Triangle,
        5 => PrimitiveType::TriangleStrip,
        _ => return None,
    })
}

/// Turn a primitive Metal has not, or whose flat colour comes from the wrong
/// corner, into a list. Metal takes the first corner, OpenGL the last one: a
/// triangle is turned, which keeps the side it shows.
fn relist(
    mode: u32,
    indices: &[u32],
    restart: Option<u32>,
    last: bool,
) -> (PrimitiveType, Vec<u32>) {
    let mut out = Vec::with_capacity(indices.len().saturating_mul(3));
    let mut line = |a: u32, b: u32| out.extend(if last { [b, a] } else { [a, b] });
    let runs = indices.split(|index| Some(*index) == restart);
    match mode {
        0 => return (PrimitiveType::Point, runs.flatten().copied().collect()),
        1 => {
            for run in runs {
                run.chunks_exact(2).for_each(|pair| line(pair[0], pair[1]));
            }
            return (PrimitiveType::Line, out);
        }
        2 | 3 => {
            for run in runs {
                run.windows(2).for_each(|pair| line(pair[0], pair[1]));
                if let (2, [first, .., end]) = (mode, run) {
                    line(*end, *first);
                }
            }
            return (PrimitiveType::Line, out);
        }
        _ => {}
    }
    let mut triangle =
        |a: u32, b: u32, c: u32| out.extend(if last { [c, a, b] } else { [a, b, c] });
    for run in runs {
        match mode {
            4 => run
                .chunks_exact(3)
                .for_each(|corners| triangle(corners[0], corners[1], corners[2])),
            5 => {
                for (index, corners) in run.windows(3).enumerate() {
                    let [a, b, c] = [corners[0], corners[1], corners[2]];
                    // Every other one is the other way round.
                    if index % 2 == 0 {
                        triangle(a, b, c);
                    } else if last {
                        triangle(b, a, c);
                    } else {
                        triangle(a, c, b);
                    }
                }
            }
            _ => {
                if let Some((first, rest)) = run.split_first() {
                    rest.windows(2)
                        .for_each(|pair| triangle(*first, pair[0], pair[1]));
                }
            }
        }
    }
    (PrimitiveType::Triangle, out)
}

/// The Metal format of an attribute for a shader that reads `wanted`, `None`
/// when the values must be converted first. `room` is what a vertex leaves for it.
fn vertex_format(array: &Attribute, wanted: &Wanted, room: u64) -> Option<VertexFormat> {
    use VertexFormat as V;
    let float = wanted.numeric == Numeric::Float;
    let size = if array.size == 3 && attribute_size(1, array.kind) < 4 {
        4
    } else {
        array.size
    };
    // Metal has no three small ones; a fourth is read and must not be seen.
    if size != array.size {
        let seen = !matches!(
            wanted.gl_type,
            0x1406 | 0x8B50 | 0x8B51 | 0x1404 | 0x1405 | 0x8B53 | 0x8B54 | 0x8DC6 | 0x8DC7
        );
        let fits = u64::try_from(attribute_size(4, array.kind)).is_ok_and(|bytes| bytes <= room);
        if seen || !fits {
            return None;
        }
    }
    let format = match (array.kind, size, float, array.normalized) {
        (0x1406, 1, true, _) => V::Float1,
        (0x1406, 2, true, _) => V::Float2,
        (0x1406, 3, true, _) => V::Float3,
        (0x1406, 4, true, _) => V::Float4,
        (0x140B, 1, true, _) => V::Half1,
        (0x140B, 2, true, _) => V::Half2,
        (0x140B, 4, true, _) => V::Half4,
        (0x1401, 4, true, true) if array.swapped => V::UChar4NormalizedBgra,
        _ if array.swapped => return None,
        (0x1401, 1, true, true) => V::UChar1Normalized,
        (0x1401, 2, true, true) => V::UChar2Normalized,
        (0x1401, 4, true, true) => V::UChar4Normalized,
        (0x1400, 1, true, true) => V::Char1Normalized,
        (0x1400, 2, true, true) => V::Char2Normalized,
        (0x1400, 4, true, true) => V::Char4Normalized,
        (0x1403, 1, true, true) => V::UShort1Normalized,
        (0x1403, 2, true, true) => V::UShort2Normalized,
        (0x1403, 4, true, true) => V::UShort4Normalized,
        (0x1402, 1, true, true) => V::Short1Normalized,
        (0x1402, 2, true, true) => V::Short2Normalized,
        (0x1402, 4, true, true) => V::Short4Normalized,
        (0x8368, 4, true, true) => V::UInt1010102Normalized,
        (0x1401, 1, false, _) => V::UChar1,
        (0x1401, 2, false, _) => V::UChar2,
        (0x1401, 4, false, _) => V::UChar4,
        (0x1400, 1, false, _) => V::Char1,
        (0x1400, 2, false, _) => V::Char2,
        (0x1400, 4, false, _) => V::Char4,
        (0x1403, 1, false, _) => V::UShort1,
        (0x1403, 2, false, _) => V::UShort2,
        (0x1403, 4, false, _) => V::UShort4,
        (0x1402, 1, false, _) => V::Short1,
        (0x1402, 2, false, _) => V::Short2,
        (0x1402, 4, false, _) => V::Short4,
        (0x1405, 1, false, _) => V::UInt1,
        (0x1405, 2, false, _) => V::UInt2,
        (0x1405, 3, false, _) => V::UInt3,
        (0x1405, 4, false, _) => V::UInt4,
        (0x1404, 1, false, _) => V::Int1,
        (0x1404, 2, false, _) => V::Int2,
        (0x1404, 3, false, _) => V::Int3,
        (0x1404, 4, false, _) => V::Int4,
        _ => return None,
    };
    let signed = matches!(array.kind, 0x1400 | 0x1402 | 0x1404);
    let matches = float || signed == (wanted.numeric == Numeric::Signed);
    matches.then_some(format)
}

fn stencil_operation(operation: u32) -> StencilOp {
    match operation {
        0 => StencilOp::Zero,
        0x1E01 => StencilOp::Replace,
        0x1E02 => StencilOp::IncrementClamp,
        0x1E03 => StencilOp::DecrementClamp,
        0x150A => StencilOp::Invert,
        0x8507 => StencilOp::IncrementWrap,
        0x8508 => StencilOp::DecrementWrap,
        _ => StencilOp::Keep,
    }
}

/// OpenGL's comparisons are Vulkan's from `GL_NEVER` on.
fn compare(function: u32) -> CompareFunction {
    crate::vulkan::graphics::compare(function.wrapping_sub(0x0200))
}

fn stencil_face(side: &StencilSide) -> StencilFace {
    let [fail, depth_fail, pass] = side.operations.map(stencil_operation);
    StencilFace {
        fail,
        pass,
        depth_fail,
        compare: compare(side.compare),
        compare_mask: side.compare_mask & 0xFF,
        write_mask: side.write_mask & 0xFF,
        reference: side.reference.clamp(0, 0xFF).cast_unsigned(),
    }
}

/// The indices of a draw, ready for Metal, and the vertices they reach.
struct Indexed {
    primitive: PrimitiveType,
    buffer: Option<(Arc<safe_metal::buffer::Buffer>, u64, IndexType)>,
    first: u32,
    count: u32,
    /// The highest vertex, worked out when it is asked for.
    highest: Option<u32>,
}

/// The indices as numbers.
fn read_indices(objects: &mut Objects, elements: u32, call: &Call) -> Option<Vec<u32>> {
    let (kind, offset) = call.indices?;
    let size = match kind {
        GL_UNSIGNED_BYTE => 1,
        GL_UNSIGNED_SHORT => 2,
        _ => 4,
    };
    let bytes = objects.read_buffer(elements, offset, u64::from(call.count).checked_mul(size)?)?;
    Some(match kind {
        GL_UNSIGNED_BYTE => bytes.iter().map(|byte| u32::from(*byte)).collect(),
        GL_UNSIGNED_SHORT => {
            let pairs = bytes.chunks_exact(2);
            pairs
                .map(|pair| u32::from(u16::from_le_bytes([pair[0], pair[1]])))
                .collect()
        }
        _ => {
            let words = bytes.chunks_exact(4);
            words
                .map(|word| u32::from_le_bytes(word.try_into().unwrap_or_default()))
                .collect()
        }
    })
}

impl Context {
    fn restart(&self, kind: u32) -> Option<u32> {
        let most = match kind {
            GL_UNSIGNED_BYTE => 0xFF,
            GL_UNSIGNED_SHORT => 0xFFFF,
            _ => u32::MAX,
        };
        // `GL_PRIMITIVE_RESTART_FIXED_INDEX`.
        if self.enabled.contains(&0x8D69) {
            return Some(most);
        }
        self.enabled
            .contains(&GL_PRIMITIVE_RESTART)
            .then_some(self.restart_index)
    }

    fn indexed(&mut self, objects: &mut Objects, call: &Call, flat: bool) -> Option<Indexed> {
        let primitive = primitive(call.mode)?;
        let last = flat && !self.provoking_first;
        let elements = self.array().elements;
        let turned = last && call.mode != 0;
        let Some((kind, offset)) = call.indices else {
            if !turned && !matches!(call.mode, 2 | 6) {
                return Some(Indexed {
                    primitive,
                    buffer: None,
                    first: call.first,
                    count: call.count,
                    highest: Some(call.first.saturating_add(call.count.saturating_sub(1))),
                });
            }
            let end = call.first.checked_add(call.count)?;
            let all: Vec<u32> = (call.first..end).collect();
            return listed(call.mode, &all, None, last);
        };
        let index = match kind {
            GL_UNSIGNED_SHORT => Some((IndexType::U16, 2, 0xFFFF)),
            GL_UNSIGNED_INT => Some((IndexType::U32, 4, u32::MAX)),
            _ => None,
        };
        let restart = self.restart(kind);
        if let Some((index, size, most)) = index
            && !turned
            && !matches!(call.mode, 2 | 6)
            && offset.is_multiple_of(size)
            // Metal always restarts a strip at the highest index, and nowhere else.
            && restart.is_none_or(|restart| restart == most && matches!(call.mode, 3 | 5))
        {
            let size = u64::from(call.count).checked_mul(size)?;
            if offset.checked_add(size)? > objects.buffers.get(&elements)?.size {
                return None;
            }
            return Some(Indexed {
                primitive,
                buffer: Some((objects.use_buffer(elements)?, offset, index)),
                first: 0,
                count: call.count,
                highest: None,
            });
        }
        let all = read_indices(objects, elements, call)?;
        listed(call.mode, &all, restart, last)
    }

    fn fixed(&self, target: &Target, triangles: bool) -> Option<Fixed> {
        let on = |what: u32| self.enabled.contains(&what);
        let cull = match self.cull {
            _ if !on(GL_CULL_FACE) || !triangles => CullMode::None,
            0x0404 => CullMode::Front,
            0x0405 => CullMode::Back,
            _ => return None,
        };
        let [x, y, width, height] = self.viewport;
        let [near, far] = self.depth_range;
        let format = target.layout.depth_stencil;
        let depth = on(GL_DEPTH_TEST) && format.is_some_and(|format| format.is_depth());
        let stencil = on(GL_STENCIL_TEST) && format.is_some_and(|format| format.has_stencil());
        let offset = match self.polygon_mode {
            0x1B01 => on(0x2A02),
            _ => on(0x8037),
        };
        Some(Fixed {
            viewport: [x, y, width, height, near, far],
            scissor: self.visible(target.width, target.height)?,
            cull,
            // The row OpenGL calls the lowest is Metal's first, so what turns
            // left for one turns right for the other.
            winding: if self.front == 0x0901 {
                Winding::Clockwise
            } else {
                Winding::CounterClockwise
            },
            fill: if self.polygon_mode == 0x1B01 {
                FillMode::Lines
            } else {
                FillMode::Fill
            },
            depth_clamp: on(GL_DEPTH_CLAMP),
            depth: DepthState {
                compare: if depth {
                    compare(self.depth_compare)
                } else {
                    compare(0x0207)
                },
                write: depth && self.depth_write,
                stencil: stencil.then(|| {
                    [
                        stencil_face(&self.stencil[0]),
                        stencil_face(&self.stencil[1]),
                    ]
                }),
            },
            bias: if offset && triangles {
                self.polygon_offset
            } else {
                [0.0; 2]
            },
            blend_color: self.blend_color,
        })
    }

    /// Record one draw.
    pub(super) fn draw(&mut self, objects: &mut Objects, call: &Call) {
        if primitive(call.mode).is_none() {
            return self.fail(INVALID_ENUM);
        }
        if call.count == 0 || call.instances == 0 {
            return;
        }
        // `GL_CLIP_DISTANCE0` and the seven after it.
        let planes = (0..8).filter(|plane| self.enabled.contains(&(0x3000 + plane)));
        let planes = planes.fold(0, |all, plane| all | (1 << plane));
        let program = objects.programs.get_mut(&self.program);
        let Some(program) = program.and_then(|program| program.linked.as_mut()) else {
            return self.fail(INVALID_OPERATION);
        };
        program.set_clip_planes(planes);
        let program = program.clone();
        let Some(target) = self.target(objects) else {
            return self.fail(INVALID_FRAMEBUFFER_OPERATION);
        };
        let executable = Arc::clone(&program.executable);
        let triangles = call.mode >= 4;
        let Some(fixed) = self.fixed(&target, triangles) else {
            return;
        };
        let Some(mut indexed) = self.indexed(objects, call, executable.flat) else {
            return self.fail(INVALID_OPERATION);
        };
        if indexed.count == 0 {
            return;
        }
        let mut resources = Vec::new();
        let mut inputs = Vec::new();
        for wanted in &executable.attributes {
            for column in 0..wanted.locations {
                let location = wanted.location.saturating_add(column);
                let (input, resource) =
                    self.attribute(objects, wanted, location, call, &mut indexed);
                resources.push((VERTEX, location, resource));
                inputs.push(input);
            }
        }
        self.bind(objects, &program, &mut resources);

        let colors = 0..target.layout.colors.len();
        let colors = colors.map(|index| {
            let written = u32::try_from(index)
                .is_ok_and(|index| program.outputs.iter().any(|(_, color, _)| *color == index));
            let blended = self.blended & (1 << index) != 0;
            let blend = self.blend.get(index).copied().filter(|_| blended);
            let mask = self.color_mask.get(index).copied().filter(|_| written);
            (blend, mask.unwrap_or(0))
        });
        let key = PipelineKey {
            layout: target.layout.clone(),
            inputs,
            colors: colors.collect(),
            topology: indexed.primitive,
            alpha_to_coverage: self.enabled.contains(&0x809E),
            rasterize: !self.enabled.contains(&GL_RASTERIZER_DISCARD),
        };
        let made = crate::port::releasing(|| executable.pipelines.get(&executable, key));
        let Ok(pipeline) = made else {
            return self.fail(INVALID_OPERATION);
        };
        let counter = self.counting.and_then(|name| self.queries.get(&name));
        let draw = Draw {
            pipeline,
            fixed,
            resources,
            primitive: indexed.primitive,
            indices: indexed.buffer,
            first: indexed.first,
            count: indexed.count,
            instances: call.instances,
            base_vertex: call.base_vertex,
            counter: counter.map(|query| Arc::clone(&query.counter)),
        };
        objects.recorder.draw(&target, draw);
    }

    /// The input and the buffer of one location.
    fn attribute(
        &mut self,
        objects: &mut Objects,
        wanted: &Wanted,
        location: u32,
        call: &Call,
        indexed: &mut Indexed,
    ) -> (Input, Resource) {
        let slot = usize::try_from(location).unwrap_or(0);
        let constant = self.attributes.get(slot).copied().unwrap_or_default();
        let array = self.array();
        let (elements, attribute) = (array.elements, array.attributes.get(slot).copied());
        let attribute = attribute.filter(|attribute| attribute.enabled);
        let Some(attribute) = attribute else {
            return (
                constant_input(location, wanted.numeric),
                Resource::Value(constant),
            );
        };
        let size = attribute_size(attribute.size, attribute.kind);
        let packed = u64::try_from(size).unwrap_or(0);
        let stride = match attribute.stride {
            0 => packed,
            stride => stride.into(),
        };
        let step = match attribute.divisor {
            0 => Step::Vertex,
            divisor => Step::Instance(divisor),
        };
        let aligned = stride.is_multiple_of(4) && attribute.offset.is_multiple_of(4);
        if let Some(format) = vertex_format(&attribute, wanted, stride).filter(|_| aligned) {
            return match objects.use_buffer(attribute.buffer) {
                Some(buffer) if attribute.offset < buffer.len() => (
                    Input {
                        location,
                        format,
                        stride,
                        step,
                    },
                    Resource::Buffer(buffer, attribute.offset),
                ),
                _ => (
                    constant_input(location, wanted.numeric),
                    Resource::Value([0; 4]),
                ),
            };
        }
        // No format of Metal's: read the values here.
        let highest = if attribute.divisor > 0 {
            (call.instances - 1) / attribute.divisor
        } else {
            let highest = indexed.highest.or_else(|| {
                let all = read_indices(objects, elements, call)?;
                let restart = self.restart(call.indices?.0);
                all.into_iter()
                    .filter(|index| Some(*index) != restart)
                    .max()
            });
            indexed.highest = highest;
            highest.unwrap_or(0).saturating_add_signed(call.base_vertex)
        };
        let total = objects
            .buffers
            .get(&attribute.buffer)
            .map_or(0, |buffer| buffer.size);
        let left = total.saturating_sub(attribute.offset);
        let most = left.saturating_sub(packed).checked_div(stride).unwrap_or(0);
        let count = most.min(highest.into()).saturating_add(1);
        let length = (count - 1).saturating_mul(stride).saturating_add(packed);
        let bytes = objects.read_buffer(attribute.buffer, attribute.offset, length);
        let Some(bytes) = bytes else {
            return (
                constant_input(location, wanted.numeric),
                Resource::Value([0; 4]),
            );
        };
        let mut words = Vec::new();
        let step_bytes = usize::try_from(stride).unwrap_or(1).max(1);
        for at in 0..usize::try_from(count).unwrap_or(0) {
            let start = at.saturating_mul(step_bytes);
            let bytes = bytes.get(start..start.saturating_add(size)).unwrap_or(&[]);
            let words_of = convert(&attribute, wanted.numeric, bytes);
            words.extend(words_of.iter().flat_map(|word| word.to_le_bytes()));
        }
        let input = Input {
            step,
            ..constant_input(location, wanted.numeric)
        };
        match transient(&words) {
            Ok(buffer) => (input, Resource::Buffer(Arc::new(buffer), 0)),
            Err(_) => (
                constant_input(location, wanted.numeric),
                Resource::Value([0; 4]),
            ),
        }
    }

    /// Uniforms, uniform blocks, textures and samplers.
    fn bind(
        &self,
        objects: &mut Objects,
        program: &Linked,
        resources: &mut Vec<(usize, u32, Resource)>,
    ) {
        let executable = &program.executable;
        for (stage, (slot, data)) in executable
            .uniform_slots
            .iter()
            .zip(&program.data)
            .enumerate()
        {
            if let Some(slot) = slot {
                resources.push((stage, *slot, Resource::Bytes(Arc::clone(data))));
            }
        }
        for slot in &executable.blocks {
            let binding = program.block_bindings.get(slot.block).copied().unwrap_or(0);
            let binding = usize::try_from(binding).ok();
            let bound = binding.and_then(|binding| self.uniform_buffers.get(binding));
            let (name, offset, _) = bound.copied().unwrap_or_default();
            let resource = match objects.use_buffer(name) {
                Some(buffer) if offset < buffer.len() => Resource::Buffer(buffer, offset),
                _ => Resource::Nothing,
            };
            resources.push((slot.stage, slot.index, resource));
        }
        for slot in &executable.textures {
            let unit = program.units.get(slot.sampler).copied().unwrap_or(0);
            let unit = usize::try_from(unit)
                .ok()
                .and_then(|unit| self.units.get(unit));
            let unit = unit.copied().unwrap_or_default();
            let index = super::state::target_index(slot.target).unwrap_or(0);
            let name = unit.textures.get(index).copied().unwrap_or(0);
            let resource = if slot.is_texture {
                let texture = objects.textures.get_mut(&name);
                let texture = texture.and_then(super::texture::Texture::sampled);
                texture
                    .or_else(|| objects.black(slot.target))
                    .map(Resource::Texture)
            } else {
                objects.sampler(name, unit.sampler).map(Resource::Sampler)
            };
            if let Some(resource) = resource {
                resources.push((slot.stage, slot.index, resource));
            }
        }
    }

    /// `glClear`.
    pub(super) fn clear(&mut self, objects: &mut Objects, mask: u32) {
        let Some(target) = self.target(objects) else {
            return self.fail(INVALID_FRAMEBUFFER_OPERATION);
        };
        if mask & 0x4000 != 0 {
            let value = self.clear_color.map(f32::to_bits);
            for index in 0..target.colors.len() {
                self.clear_color_of(objects, &target, index, value);
            }
        }
        let depth = if mask & 0x0100 != 0 { DEPTH } else { 0 };
        let stencil = if mask & 0x0400 != 0 { STENCIL } else { 0 };
        let (value, reference) = (self.clear_depth, self.clear_stencil);
        self.clear_depth_stencil(objects, &target, depth | stencil, value, reference);
    }

    pub(super) fn clear_color_of(
        &self,
        objects: &mut Objects,
        target: &Arc<Target>,
        index: usize,
        value: [u32; 4],
    ) {
        let mask = self.color_mask.get(index).copied().unwrap_or(0);
        let area = self.visible(target.width, target.height);
        if let Some(area) = area.filter(|_| mask != 0 && index < target.colors.len()) {
            let what = Cleared::Color(index, value, mask);
            objects.recorder.clear(target, Clear { area, what });
        }
    }

    pub(super) fn clear_depth_stencil(
        &self,
        objects: &mut Objects,
        target: &Arc<Target>,
        mut aspects: u32,
        depth: f32,
        stencil: i32,
    ) {
        let mask = self.stencil[0].write_mask & 0xFF;
        let format = target.layout.depth_stencil;
        if !self.depth_write || !format.is_some_and(|format| format.is_depth()) {
            aspects &= !DEPTH;
        }
        if mask == 0 || !format.is_some_and(|format| format.has_stencil()) {
            aspects &= !STENCIL;
        }
        let area = self.visible(target.width, target.height);
        if let Some(area) = area.filter(|_| aspects != 0) {
            let depth = depth.clamp(0.0, 1.0);
            let what = Cleared::DepthStencil(aspects, depth, stencil.cast_unsigned() & 0xFF, mask);
            objects.recorder.clear(target, Clear { area, what });
        }
    }

    /// `glEnable`, `glDisable` and the forms for one colour.
    pub(super) fn enable(&mut self, what: u32, index: Option<u32>, on: bool) {
        if what == GL_BLEND {
            let bits = index.map_or(0xFF, |index| 1_u32.checked_shl(index).unwrap_or(0));
            self.blended = if on {
                self.blended | bits
            } else {
                self.blended & !bits
            };
        } else if on {
            let _new = self.enabled.insert(what);
        } else {
            let _old = self.enabled.remove(&what);
        }
    }
}

/// An input with one value for every vertex.
const fn constant_input(location: u32, numeric: Numeric) -> Input {
    Input {
        location,
        format: match numeric {
            Numeric::Float => VertexFormat::Float4,
            Numeric::Signed => VertexFormat::Int4,
            Numeric::Unsigned => VertexFormat::UInt4,
        },
        stride: 16,
        step: Step::Constant,
    }
}

/// The four words a shader reads for one vertex.
fn convert(attribute: &Attribute, numeric: Numeric, bytes: &[u8]) -> [u32; 4] {
    if numeric != Numeric::Float {
        let width = attribute_size(1, attribute.kind);
        let mut words = [0, 0, 0, 1];
        for (word, bytes) in words.iter_mut().zip(bytes.chunks_exact(width)) {
            *word = match (attribute.kind, bytes) {
                (0x1400, [a]) => i32::from(a.cast_signed()).cast_unsigned(),
                (0x1402, [a, b]) => i32::from(i16::from_le_bytes([*a, *b])).cast_unsigned(),
                (_, [a]) => u32::from(*a),
                (_, [a, b]) => u32::from(u16::from_le_bytes([*a, *b])),
                (_, bytes) => u32::from_le_bytes(bytes.try_into().unwrap_or_default()),
            };
        }
        return words;
    }
    let mut value = read_attribute(bytes, attribute.size, attribute.kind, attribute.normalized);
    if attribute.swapped {
        value.swap(0, 2);
    }
    value.map(f32::to_bits)
}

fn listed(mode: u32, indices: &[u32], restart: Option<u32>, last: bool) -> Option<Indexed> {
    let (primitive, list) = relist(mode, indices, restart, last);
    let bytes: Vec<u8> = list.iter().flat_map(|index| index.to_le_bytes()).collect();
    let buffer = transient(if bytes.is_empty() { &[0; 4] } else { &bytes }).ok()?;
    Some(Indexed {
        primitive,
        buffer: Some((Arc::new(buffer), 0, IndexType::U32)),
        first: 0,
        count: u32::try_from(list.len()).ok()?,
        highest: list.iter().copied().max(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_keep_their_side_and_their_last_corner() {
        let list = |mode, indices: &[u32], last| relist(mode, indices, Some(9), last).1;
        assert_eq!(list(4, &[0, 1, 2], true), [2, 0, 1]);
        assert_eq!(list(5, &[0, 1, 2, 3], true), [2, 0, 1, 3, 2, 1]);
        assert_eq!(list(5, &[0, 1, 2, 3], false), [0, 1, 2, 1, 3, 2]);
        assert_eq!(list(6, &[0, 1, 2, 3], false), [0, 1, 2, 0, 2, 3]);
        assert_eq!(
            list(2, &[0, 1, 2, 9, 4, 5], false),
            [0, 1, 1, 2, 2, 0, 4, 5, 5, 4]
        );
    }
}
