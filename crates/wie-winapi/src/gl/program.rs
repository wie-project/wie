//! Shaders and programs: compiling, linking, and the uniforms' values.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::Arc;

use naga::{ArraySize, Binding, ScalarKind, ShaderStage, TypeInner};
use safe_metal::library::Function;

use super::glsl::{
    self, CLIP_PLANES, LOCATION_STEP, Rewritten, SAMPLER_SET, UNIFORM_SET, UNIFORMS, Variable,
};
use crate::vulkan::shader::{ShaderModule, SlotKind, Stage, StageRequest};

/// `GL_MAX_VERTEX_ATTRIBS`. Each attribute has the Metal buffer slot of its
/// location; what a shader reads itself starts after them.
pub(super) const ATTRIBUTES: u32 = 16;
/// `GL_MAX_VARYING_VECTORS` with some room: Metal's own limit is higher.
const VARYINGS: u32 = 31;
/// `GL_MAX_DRAW_BUFFERS`.
pub(super) const DRAW_BUFFERS: u32 = 8;

pub(super) const VERTEX: usize = 0;
pub(super) const FRAGMENT: usize = 1;

const GL_FLOAT: u32 = 0x1406;
const GL_INT: u32 = 0x1404;
const GL_UNSIGNED_INT: u32 = 0x1405;

/// A compiled shader.
#[derive(Debug)]
pub(super) struct Shader {
    stage: ShaderStage,
    module: naga::Module,
    source: Rewritten,
}

impl Shader {
    pub(super) fn compile(stage: ShaderStage, source: &str) -> Result<Self, String> {
        let rewritten = glsl::rewrite(stage, source)?;
        let options = naga::front::glsl::Options::from(stage);
        let parsed = naga::front::glsl::Frontend::default().parse(&options, &rewritten.text);
        let mut module = parsed.map_err(|errors| {
            tracing::debug!(target: "wiegui", text = %rewritten.text, "OpenGL: rewritten shader");
            format!("error: {}", errors.emit_to_string(&rewritten.text))
        })?;
        size_clip_distances(&mut module, rewritten.clip_distances);
        Ok(Self {
            stage,
            module,
            source: rewritten,
        })
    }
}

/// naga leaves `gl_ClipDistance` without a size; give it its own.
fn size_clip_distances(module: &mut naga::Module, count: u32) {
    let Some(count) = NonZeroU32::new(count) else {
        return;
    };
    let unsized_array = module
        .types
        .iter()
        .find_map(|(handle, kind)| match kind.inner {
            TypeInner::Array {
                base,
                size: ArraySize::Dynamic,
                stride: 4,
            } => Some((handle, base)),
            _ => None,
        });
    let Some((handle, base)) = unsized_array else {
        return;
    };
    let sized = naga::Type {
        name: None,
        inner: TypeInner::Array {
            base,
            size: ArraySize::Constant(count),
            stride: 4,
        },
    };
    let Some(existing) = module.types.get(&sized) else {
        module.types.replace(handle, sized);
        return;
    };
    for (_, global) in module.global_variables.iter_mut() {
        if global.ty == handle {
            global.ty = existing;
        }
    }
    for entry in &module.entry_points {
        let Some(result) = &entry.function.result else {
            continue;
        };
        let mut kind = module.types[result.ty].clone();
        if let TypeInner::Struct { members, .. } = &mut kind.inner {
            for member in members {
                if member.ty == handle {
                    member.ty = existing;
                }
            }
            module.types.replace(result.ty, kind);
        }
    }
}

/// What the program said before the link.
#[derive(Debug, Clone, Default)]
pub(super) struct Bindings {
    pub(super) attributes: HashMap<String, u32>,
    /// The colour number and index of a fragment output.
    pub(super) outputs: HashMap<String, (u32, u32)>,
}

/// An attribute of a linked program.
#[derive(Debug, Clone)]
pub(super) struct Attribute {
    pub(super) name: String,
    pub(super) location: u32,
    /// Consecutive locations: the columns of a matrix, the elements of an array.
    pub(super) locations: u32,
    pub(super) gl_type: u32,
    pub(super) numeric: Numeric,
}

/// What the shader sees in a register.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Numeric {
    Float,
    Signed,
    Unsigned,
}

/// Where a uniform is in the bytes of one stage.
#[derive(Debug, Clone, Copy)]
struct Place {
    offset: usize,
    /// From one array element to the next.
    stride: usize,
}

/// One active uniform.
#[derive(Debug, Clone)]
pub(super) struct Uniform {
    pub(super) name: String,
    pub(super) gl_type: u32,
    /// 1 when it is not an array.
    pub(super) count: u32,
    pub(super) is_array: bool,
    /// Its first location; elements follow each other. `None` in a block.
    pub(super) location: Option<u32>,
    /// The block it is in, with its offset, stride and column stride there.
    pub(super) block: Option<(u32, [u32; 3])>,
    columns: usize,
    rows: usize,
    places: [Option<Place>; 2],
    /// Its place among the units, for a sampler.
    sampler: Option<usize>,
}

/// One uniform block of the program.
#[derive(Debug, Clone)]
pub(super) struct UniformBlock {
    pub(super) name: String,
    pub(super) size: u32,
    /// Whether each stage reads it.
    pub(super) stages: [bool; 2],
}

/// A Metal slot a stage reads, and what goes there.
#[derive(Debug, Clone, Copy)]
pub(super) struct TextureSlot {
    pub(super) stage: usize,
    /// Its place among the units.
    pub(super) sampler: usize,
    pub(super) is_texture: bool,
    pub(super) index: u32,
    pub(super) target: u32,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct BlockSlot {
    pub(super) stage: usize,
    pub(super) block: usize,
    pub(super) index: u32,
}

/// What draws need of a program, and never changes.
pub(super) struct Executable {
    vertex_module: ShaderModule,
    pub(super) vertex: Function,
    /// The same for points, whose size Metal wants written; made when needed.
    points: std::sync::OnceLock<Result<Function, String>>,
    pub(super) fragment: Option<Function>,
    pub(super) attributes: Vec<Attribute>,
    pub(super) textures: Vec<TextureSlot>,
    pub(super) blocks: Vec<BlockSlot>,
    /// Where each stage reads its loose uniforms, when it has some.
    pub(super) uniform_slots: [Option<u32>; 2],
    /// Whether an input is the same for a whole primitive.
    pub(super) flat: bool,
    pub(super) pipelines: super::encode::Pipelines,
}

impl std::fmt::Debug for Executable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Executable")
            .field("attributes", &self.attributes)
            .finish_non_exhaustive()
    }
}

impl Executable {
    pub(super) fn vertex_for(&self, points: bool) -> Result<Function, String> {
        if !points {
            return Ok(self.vertex.clone());
        }
        let made = self
            .points
            .get_or_init(|| translate(&self.vertex_module, ShaderStage::Vertex, true)?.compile());
        made.clone()
    }
}

/// A linked program: the executable and the values of its uniforms.
#[derive(Debug, Clone)]
pub(super) struct Linked {
    pub(super) executable: Arc<Executable>,
    pub(super) uniforms: Arc<Vec<Uniform>>,
    /// The uniform and the element at each location.
    locations: Arc<Vec<(usize, u32)>>,
    /// The loose uniforms of each stage, as the shader reads them. A draw keeps
    /// the ones it was recorded with.
    pub(super) data: [Arc<Vec<u8>>; 2],
    /// The texture unit of each sampler.
    pub(super) units: Vec<u32>,
    pub(super) uniform_blocks: Arc<Vec<UniformBlock>>,
    /// The binding point of each block.
    pub(super) block_bindings: Vec<u32>,
    pub(super) outputs: Arc<Vec<(String, u32, u32)>>,
    clip_planes: Option<usize>,
}

fn translate(module: &ShaderModule, stage: ShaderStage, points: bool) -> Result<Stage, String> {
    module.translate(&StageRequest {
        stage,
        entry: "main".to_owned(),
        first_buffer: if stage == ShaderStage::Vertex {
            ATTRIBUTES
        } else {
            0
        },
        points,
        constants: naga::back::PipelineConstants::default(),
    })
}

/// Give every variable a location: the one the shader says, the one the program
/// asked for, or the first that is free.
fn place(
    variables: &[Variable],
    asked: impl Fn(&str) -> Option<u32>,
    limit: u32,
    what: &str,
) -> Result<Vec<u32>, String> {
    let mut taken = 0_u64;
    let bits = |location: u32, count: u32| -> Option<u64> {
        let end = location.checked_add(count)?;
        (end <= limit).then(|| (1_u64 << end) - (1_u64 << location))
    };
    let mut places = vec![0; variables.len()];
    let fixed = |variable: &Variable| variable.location.or_else(|| asked(&variable.name));
    for (variable, place) in variables.iter().zip(&mut places) {
        if let Some(location) = fixed(variable) {
            taken |= bits(location, variable.locations).ok_or_else(|| {
                format!(
                    "error: no location {location} for {what} '{}'",
                    variable.name
                )
            })?;
            *place = location;
        }
    }
    for (variable, place) in variables.iter().zip(&mut places) {
        if fixed(variable).is_none() {
            let free = (0..limit).find_map(|location| {
                let bits = bits(location, variable.locations)?;
                (taken & bits == 0).then_some((location, bits))
            });
            let (location, bits) = free.ok_or_else(|| format!("error: too many {what}s"))?;
            taken |= bits;
            *place = location;
        }
    }
    Ok(places)
}

/// Replace a provisional location.
fn relocate(binding: &mut Binding, places: &[u32], sources: Option<&[u32]>) {
    if let Binding::Location {
        location,
        blend_src,
        ..
    } = binding
    {
        let index = usize::try_from(*location / LOCATION_STEP).unwrap_or(usize::MAX);
        let element = *location % LOCATION_STEP;
        *location = places
            .get(index)
            .copied()
            .unwrap_or(0)
            .saturating_add(element);
        *blend_src = sources.and_then(|sources| sources.get(index)).copied();
    }
}

/// The module with its final locations.
fn located(
    shader: &Shader,
    inputs: &[u32],
    outputs: &[u32],
    sources: Option<&[u32]>,
) -> naga::Module {
    let mut module = shader.module.clone();
    for entry in &mut module.entry_points {
        for argument in &mut entry.function.arguments {
            if let Some(binding) = &mut argument.binding {
                relocate(binding, inputs, None);
            }
        }
        let Some(result) = &entry.function.result else {
            continue;
        };
        let mut kind = module.types[result.ty].clone();
        if let TypeInner::Struct { members, .. } = &mut kind.inner {
            for member in members {
                // These are places in memory only for a type the host shares;
                // naga's own overlap after the array of clip distances.
                member.offset = 0;
                if let Some(binding) = &mut member.binding {
                    relocate(binding, outputs, sources);
                }
            }
            if kind != module.types[result.ty] {
                module.types.replace(result.ty, kind);
            }
        }
    }
    module
}

fn has_flat_inputs(module: &naga::Module) -> bool {
    let mut arguments = module
        .entry_points
        .iter()
        .flat_map(|entry| &entry.function.arguments);
    arguments.any(|argument| {
        let flat = Some(naga::Interpolation::Flat);
        matches!(argument.binding, Some(Binding::Location { interpolation, .. }) if interpolation == flat)
    })
}

/// Columns, rows and `GLenum` of a type that is not a struct or an array.
fn shape(inner: &TypeInner) -> Option<(usize, usize, u32)> {
    let vector = |kind: ScalarKind, size: u32| match kind {
        ScalarKind::Float if size == 1 => GL_FLOAT,
        ScalarKind::Float => 0x8B4E + size,
        ScalarKind::Sint if size == 1 => GL_INT,
        ScalarKind::Sint => 0x8B51 + size,
        _ if size == 1 => GL_UNSIGNED_INT,
        _ => 0x8DC4 + size,
    };
    let count = |size: naga::VectorSize| u32::from(size as u8);
    Some(match *inner {
        TypeInner::Scalar(scalar) => (1, 1, vector(scalar.kind, 1)),
        TypeInner::Vector { size, scalar } => {
            let rows = usize::try_from(count(size)).ok()?;
            (1, rows, vector(scalar.kind, count(size)))
        }
        TypeInner::Matrix { columns, rows, .. } => {
            let gl_type = match (count(columns), count(rows)) {
                (2, 2) => 0x8B5A,
                (3, 3) => 0x8B5B,
                (4, 4) => 0x8B5C,
                (2, 3) => 0x8B65,
                (2, 4) => 0x8B66,
                (3, 2) => 0x8B67,
                (3, 4) => 0x8B68,
                (4, 2) => 0x8B69,
                _ => 0x8B6A,
            };
            let size = |size| usize::try_from(count(size)).ok();
            (size(columns)?, size(rows)?, gl_type)
        }
        _ => return None,
    })
}

fn sampler_type(kind: &str) -> u32 {
    match kind {
        "sampler3D" => 0x8B5F,
        "samplerCube" => 0x8B60,
        "sampler2DShadow" => 0x8B62,
        "sampler2DArray" => 0x8DC1,
        "sampler2DArrayShadow" => 0x8DC4,
        "samplerCubeShadow" => 0x8DC5,
        "isampler2D" => 0x8DCA,
        "isampler3D" => 0x8DCB,
        "isamplerCube" => 0x8DCC,
        "isampler2DArray" => 0x8DCF,
        "usampler2D" => 0x8DD2,
        "usampler3D" => 0x8DD3,
        "usamplerCube" => 0x8DD4,
        "usampler2DArray" => 0x8DD7,
        "sampler2DMS" => 0x9108,
        "isampler2DMS" => 0x9109,
        "usampler2DMS" => 0x910A,
        _ => 0x8B5E,
    }
}

/// The texture target a sampler type reads.
fn sampler_target(kind: &str) -> u32 {
    let shape = kind.trim_start_matches(['i', 'u']);
    match shape {
        "sampler3D" => super::GL_TEXTURE_3D,
        "samplerCube" | "samplerCubeShadow" => super::GL_TEXTURE_CUBE_MAP,
        "sampler2DArray" | "sampler2DArrayShadow" => super::GL_TEXTURE_2D_ARRAY,
        "sampler2DMS" => super::GL_TEXTURE_2D_MULTISAMPLE,
        _ => super::GL_TEXTURE_2D,
    }
}

/// The type a boolean uniform has for the program.
fn boolean_type(kind: &str) -> u32 {
    match kind {
        "bvec2" => 0x8B57,
        "bvec3" => 0x8B58,
        "bvec4" => 0x8B59,
        _ => 0x8B56,
    }
}

const fn is_boolean(gl_type: u32) -> bool {
    matches!(gl_type, 0x8B56..=0x8B59)
}

/// One value inside a block: its name, type and place.
struct Leaf {
    name: String,
    gl_type: u32,
    count: u32,
    is_array: bool,
    offset: u32,
    stride: u32,
    columns: usize,
    rows: usize,
}

/// List the values in a struct, down to scalars, vectors and matrices.
fn leaves(
    module: &naga::Module,
    ty: naga::Handle<naga::Type>,
    name: &str,
    offset: u32,
    found: &mut Vec<Leaf>,
) {
    let mut leaf = |inner: &TypeInner, array: Option<(u32, u32)>| {
        if let Some((columns, rows, gl_type)) = shape(inner) {
            found.push(Leaf {
                name: name.to_owned(),
                gl_type,
                count: array.map_or(1, |(count, _)| count),
                is_array: array.is_some(),
                offset,
                stride: array.map_or(0, |(_, stride)| stride),
                columns,
                rows,
            });
        }
    };
    match &module.types[ty].inner {
        TypeInner::Struct { members, .. } => {
            for member in members {
                // The rewriter renames what is a word of the new language.
                let own = member.name.as_deref().unwrap_or_default();
                let own = own.strip_suffix("_wie").unwrap_or(own);
                let name = if name.is_empty() {
                    own.to_owned()
                } else {
                    format!("{name}.{own}")
                };
                leaves(
                    module,
                    member.ty,
                    &name,
                    offset.saturating_add(member.offset),
                    found,
                );
            }
        }
        TypeInner::Array { base, size, stride } => {
            let count = match size {
                ArraySize::Constant(count) => count.get(),
                _ => 1,
            };
            let base_inner = &module.types[*base].inner;
            if shape(base_inner).is_some() {
                leaf(base_inner, Some((count, *stride)));
            } else {
                for index in 0..count {
                    let offset = offset.saturating_add(stride.saturating_mul(index));
                    leaves(module, *base, &format!("{name}[{index}]"), offset, found);
                }
            }
        }
        inner => leaf(inner, None),
    }
}

/// The block's type and size, by the name of its type.
fn block_type(module: &naga::Module, name: &str) -> Option<(naga::Handle<naga::Type>, u32)> {
    module.global_variables.iter().find_map(|(_, global)| {
        let kind = &module.types[global.ty];
        match kind.inner {
            TypeInner::Struct { span, .. } if kind.name.as_deref() == Some(name) => {
                Some((global.ty, span))
            }
            _ => None,
        }
    })
}

/// Link two compiled shaders. Slow: it ends in Metal's compiler.
pub(super) fn link(
    vertex: &Shader,
    fragment: Option<&Shader>,
    bindings: &Bindings,
) -> Result<Linked, String> {
    if vertex.stage != ShaderStage::Vertex {
        return Err("error: no vertex shader".to_owned());
    }
    let attribute_places = place(
        &vertex.source.inputs,
        |name| bindings.attributes.get(name).copied(),
        ATTRIBUTES,
        "attribute",
    )?;
    let varyings: Vec<Variable> = vertex.source.outputs.clone();
    let varying_places = place(&varyings, |_| None, VARYINGS, "varying")?;
    let vertex_module = located(vertex, &attribute_places, &varying_places, None);

    let mut outputs = Vec::new();
    let fragment_module = match fragment {
        Some(fragment) => {
            let inputs = fragment.source.inputs.iter().map(|input| {
                let same = varyings.iter().zip(&varying_places).find(|(varying, _)| {
                    varying.name == input.name
                        || (input.location.is_some() && varying.location == input.location)
                });
                let missing = || {
                    format!(
                        "error: '{}' is not written by the vertex shader",
                        input.name
                    )
                };
                same.map(|(_, place)| *place).ok_or_else(missing)
            });
            let inputs = inputs.collect::<Result<Vec<u32>, String>>()?;
            let declared = &fragment.source.outputs;
            // Two outputs may share a colour, as the two sources of a blend.
            let source_of = |name: &str| bindings.outputs.get(name).map_or(0, |(_, index)| *index);
            let (first, second): (Vec<_>, Vec<_>) = declared
                .iter()
                .cloned()
                .partition(|output| source_of(&output.name) == 0);
            let asked = |name: &str| bindings.outputs.get(name).map(|(color, _)| *color);
            let mut placed = HashMap::new();
            for (index, group) in [(0, &first), (1, &second)] {
                let places = place(group, asked, DRAW_BUFFERS, "output")?;
                for (output, place) in group.iter().zip(places) {
                    placed.insert(output.name.clone(), place);
                    outputs.push((output.name.clone(), place, index));
                }
            }
            let place_of = |output: &Variable| placed.get(&output.name).copied().unwrap_or(0);
            let places: Vec<u32> = declared.iter().map(place_of).collect();
            let sources: Vec<u32> = declared
                .iter()
                .map(|output| source_of(&output.name))
                .collect();
            let sources = (!second.is_empty()).then_some(sources.as_slice());
            Some(located(fragment, &inputs, &places, sources))
        }
        None => None,
    };

    let flat = fragment_module.as_ref().is_some_and(has_flat_inputs);
    let mut builder = Builder::default();
    let mut stages = vec![(VERTEX, vertex, &vertex_module)];
    if let (Some(shader), Some(module)) = (fragment, &fragment_module) {
        stages.push((FRAGMENT, shader, module));
    }
    let mut data = [Vec::new(), Vec::new()];
    for (stage, shader, module) in stages {
        if let Some(bytes) = data.get_mut(stage) {
            *bytes = builder.add(stage, shader, module)?;
        }
    }

    let vertex_module = ShaderModule::new(vertex_module)?;
    let vertex_stage = translate(&vertex_module, ShaderStage::Vertex, false)?;
    let fragment_stage = fragment_module
        .map(|module| translate(&ShaderModule::new(module)?, ShaderStage::Fragment, false))
        .transpose()?;
    let mut uniform_slots = [None; 2];
    let stages = [Some(&vertex_stage), fragment_stage.as_ref()];
    let (mut textures, mut blocks) = (Vec::new(), Vec::new());
    for (index, stage) in stages.into_iter().enumerate() {
        let Some(stage) = stage else {
            continue;
        };
        for slot in &stage.slots {
            let binding = usize::try_from(slot.binding).unwrap_or(usize::MAX);
            if slot.set == UNIFORM_SET {
                if let Some(place) = uniform_slots.get_mut(index) {
                    *place = Some(slot.index);
                }
            } else if slot.set == SAMPLER_SET {
                let sampler = builder.sampler_of(index, binding / 2);
                if let Some((sampler, target)) = sampler {
                    textures.push(TextureSlot {
                        stage: index,
                        sampler,
                        is_texture: slot.kind == SlotKind::Texture,
                        index: slot.index,
                        target,
                    });
                }
            } else if let Some(block) = builder.block_of(index, binding) {
                blocks.push(BlockSlot {
                    stage: index,
                    block,
                    index: slot.index,
                });
            }
        }
    }
    let attributes = vertex.source.inputs.iter().zip(&attribute_places);
    let attributes = attributes
        .map(|(input, place)| {
            let (gl_type, numeric) = attribute_type(&input.kind);
            Attribute {
                name: input.name.clone(),
                location: *place,
                locations: input.locations,
                gl_type,
                numeric,
            }
        })
        .collect();
    let executable = Executable {
        vertex: vertex_stage.compile()?,
        fragment: fragment_stage.map(|stage| stage.compile()).transpose()?,
        vertex_module,
        points: std::sync::OnceLock::new(),
        attributes,
        textures,
        blocks,
        uniform_slots,
        flat,
        pipelines: super::encode::Pipelines::default(),
    };
    Ok(builder.finish(executable, data, outputs))
}

/// The `GLenum` of an attribute's type, and what its registers hold.
fn attribute_type(kind: &str) -> (u32, Numeric) {
    let size = |prefix: &str| {
        let size = kind.strip_prefix(prefix)?;
        size.parse::<u32>()
            .ok()
            .filter(|size| (2..=4).contains(size))
    };
    if let Some(size) = size("vec") {
        (0x8B4E + size, Numeric::Float)
    } else if let Some(size) = size("ivec") {
        (0x8B51 + size, Numeric::Signed)
    } else if let Some(size) = size("uvec") {
        (0x8DC4 + size, Numeric::Unsigned)
    } else {
        match kind {
            "int" => (GL_INT, Numeric::Signed),
            "uint" => (GL_UNSIGNED_INT, Numeric::Unsigned),
            "mat2" => (0x8B5A, Numeric::Float),
            "mat3" => (0x8B5B, Numeric::Float),
            "mat4" => (0x8B5C, Numeric::Float),
            _ => (GL_FLOAT, Numeric::Float),
        }
    }
}

/// Gathers the uniforms of both stages: one name is one uniform.
#[derive(Default)]
struct Builder {
    uniforms: Vec<Uniform>,
    units: Vec<u32>,
    uniform_blocks: Vec<UniformBlock>,
    block_bindings: Vec<u32>,
    /// For each stage, the unit entry and target of its samplers.
    samplers: [Vec<(usize, u32)>; 2],
    blocks: [Vec<usize>; 2],
    clip_planes: Option<usize>,
}

impl Builder {
    fn sampler_of(&self, stage: usize, index: usize) -> Option<(usize, u32)> {
        self.samplers.get(stage)?.get(index).copied()
    }

    fn block_of(&self, stage: usize, index: usize) -> Option<usize> {
        self.blocks.get(stage)?.get(index).copied()
    }

    /// Add what one stage reads; the answer is its loose uniforms at the start.
    fn add(
        &mut self,
        stage: usize,
        shader: &Shader,
        module: &naga::Module,
    ) -> Result<Vec<u8>, String> {
        let mut data = Vec::new();
        if let Some((ty, span)) = block_type(module, UNIFORMS) {
            let size = usize::try_from(span.next_multiple_of(16)).unwrap_or(0);
            data = vec![0_u8; size];
            let mut found = Vec::new();
            leaves(module, ty, "", 0, &mut found);
            for leaf in found {
                let place = Place {
                    offset: usize::try_from(leaf.offset).unwrap_or(0),
                    stride: usize::try_from(leaf.stride).unwrap_or(0),
                };
                if leaf.name == CLIP_PLANES {
                    self.clip_planes = Some(place.offset);
                    continue;
                }
                let gl_type = shader
                    .source
                    .booleans
                    .get(&leaf.name)
                    .map_or(leaf.gl_type, |kind| boolean_type(kind));
                self.add_uniform(stage, place, gl_type, &leaf)?;
            }
        }
        for sampler in &shader.source.samplers {
            let known = self
                .uniforms
                .iter()
                .find(|known| known.name == sampler.name);
            let index = match known.and_then(|known| known.sampler) {
                Some(index) => index,
                None => {
                    let index = self.units.len();
                    self.units.push(sampler.unit);
                    self.uniforms.push(Uniform {
                        name: sampler.name.clone(),
                        gl_type: sampler_type(&sampler.kind),
                        count: 1,
                        is_array: false,
                        location: None,
                        block: None,
                        columns: 1,
                        rows: 1,
                        places: [None; 2],
                        sampler: Some(index),
                    });
                    index
                }
            };
            if let Some(list) = self.samplers.get_mut(stage) {
                list.push((index, sampler_target(&sampler.kind)));
            }
        }
        for block in &shader.source.blocks {
            self.add_block(stage, block, module);
        }
        Ok(data)
    }

    fn add_uniform(
        &mut self,
        stage: usize,
        place: Place,
        gl_type: u32,
        leaf: &Leaf,
    ) -> Result<(), String> {
        let known = self
            .uniforms
            .iter()
            .position(|known| known.name == leaf.name);
        let index = known.unwrap_or(self.uniforms.len());
        if known.is_none() {
            self.uniforms.push(Uniform {
                name: leaf.name.clone(),
                gl_type,
                count: leaf.count,
                is_array: leaf.is_array,
                location: None,
                block: None,
                columns: leaf.columns,
                rows: leaf.rows,
                places: [None; 2],
                sampler: None,
            });
        }
        if let Some(uniform) = self.uniforms.get_mut(index) {
            if uniform.gl_type != gl_type || uniform.count != leaf.count {
                return Err(format!(
                    "error: uniform '{}' has another type in the other shader",
                    leaf.name
                ));
            }
            if let Some(slot) = uniform.places.get_mut(stage) {
                *slot = Some(place);
            }
        }
        Ok(())
    }

    fn add_block(&mut self, stage: usize, block: &glsl::Block, module: &naga::Module) {
        let known = self
            .uniform_blocks
            .iter()
            .position(|known| known.name == block.name);
        let index = known.unwrap_or(self.uniform_blocks.len());
        if let (None, Some((ty, size))) = (known, block_type(module, &block.name)) {
            self.uniform_blocks.push(UniformBlock {
                name: block.name.clone(),
                size,
                stages: [false; 2],
            });
            self.block_bindings.push(block.binding);
            let mut found = Vec::new();
            // Members read through an instance go by the name of the block.
            let prefix = if block.instance.is_some() {
                block.name.as_str()
            } else {
                ""
            };
            leaves(module, ty, prefix, 0, &mut found);
            for leaf in found {
                let column_stride = if leaf.columns > 1 { 16 } else { 0 };
                self.uniforms.push(Uniform {
                    name: leaf.name,
                    gl_type: leaf.gl_type,
                    count: leaf.count,
                    is_array: leaf.is_array,
                    location: None,
                    block: Some((
                        u32::try_from(index).unwrap_or(0),
                        [leaf.offset, leaf.stride, column_stride],
                    )),
                    columns: leaf.columns,
                    rows: leaf.rows,
                    places: [None; 2],
                    sampler: None,
                });
            }
        }
        let record = self.uniform_blocks.get_mut(index);
        if let Some(used) = record.and_then(|record| record.stages.get_mut(stage)) {
            *used = true;
        }
        if let Some(list) = self.blocks.get_mut(stage) {
            list.push(index);
        }
    }

    fn finish(
        mut self,
        executable: Executable,
        data: [Vec<u8>; 2],
        outputs: Vec<(String, u32, u32)>,
    ) -> Linked {
        let mut locations = Vec::new();
        for (index, uniform) in self.uniforms.iter_mut().enumerate() {
            if uniform.block.is_none() {
                uniform.location = u32::try_from(locations.len()).ok();
                locations.extend((0..uniform.count).map(|element| (index, element)));
            }
        }
        Linked {
            executable: Arc::new(executable),
            uniforms: Arc::new(self.uniforms),
            locations: Arc::new(locations),
            data: data.map(Arc::new),
            units: self.units,
            uniform_blocks: Arc::new(self.uniform_blocks),
            block_bindings: self.block_bindings,
            outputs: Arc::new(outputs),
            clip_planes: self.clip_planes,
        }
    }
}

impl Linked {
    /// Set the uniforms the shaders give a value themselves.
    pub(super) fn apply_defaults(&mut self, shaders: &[&Shader]) {
        for shader in shaders {
            for (name, values) in &shader.source.defaults {
                let Some(location) = self.location(name) else {
                    continue;
                };
                let uniform = self.uniforms.iter().find(|uniform| uniform.name == *name);
                let Some(uniform) = uniform else {
                    continue;
                };
                let size = uniform.columns.saturating_mul(uniform.rows);
                let is_float = uniform.gl_type == GL_FLOAT
                    || matches!(uniform.gl_type, 0x8B50..=0x8B52 | 0x8B5A..=0x8B6A);
                let count = usize::try_from(uniform.count).unwrap_or(1);
                // `vec3(1.0)` is all three.
                let mut words: Vec<u32> =
                    values.iter().map(|value| word(*value, is_float)).collect();
                if let [only] = *words.as_slice() {
                    words = vec![only; size.saturating_mul(count)];
                }
                let (columns, rows) = (uniform.columns, uniform.rows);
                self.write(location, columns, rows, &words, false);
            }
        }
    }

    pub(super) fn location(&self, name: &str) -> Option<u32> {
        let find = |name: &str| self.uniforms.iter().find(|uniform| uniform.name == name);
        if let Some(uniform) = find(name) {
            return uniform.location;
        }
        // `name[index]`
        let (base, index) = name.strip_suffix(']')?.rsplit_once('[')?;
        let index = index.parse::<u32>().ok()?;
        let uniform = find(base).filter(|uniform| uniform.is_array && index < uniform.count)?;
        uniform.location?.checked_add(index)
    }

    /// The uniform at a location, and which of its elements.
    pub(super) fn at(&self, location: u32) -> Option<(&Uniform, u32)> {
        let (index, element) = *self.locations.get(usize::try_from(location).ok()?)?;
        Some((self.uniforms.get(index)?, element))
    }

    /// Store elements from `location` on, each of `columns` by `rows` words.
    /// `false` when the uniform is not that shape.
    pub(super) fn write(
        &mut self,
        location: u32,
        columns: usize,
        rows: usize,
        words: &[u32],
        transpose: bool,
    ) -> bool {
        let Some((uniform, first)) = self.at(location) else {
            return false;
        };
        if let Some(sampler) = uniform.sampler {
            if let (Some(unit), Some(word)) = (self.units.get_mut(sampler), words.first()) {
                *unit = *word;
            }
            return columns == 1 && rows == 1;
        }
        if uniform.columns != columns || uniform.rows != rows {
            return false;
        }
        let boolean = is_boolean(uniform.gl_type);
        let (places, left) = (uniform.places, uniform.count.saturating_sub(first));
        let size = columns.saturating_mul(rows).max(1);
        // A column of three takes the room of four; of two, only of two.
        let column_stride = if rows == 2 { 8 } else { 16 };
        let left = usize::try_from(left).unwrap_or(0);
        for (place, data) in places.iter().zip(&mut self.data) {
            let Some(place) = place else {
                continue;
            };
            let data = Arc::make_mut(data);
            let first = usize::try_from(first).unwrap_or(0);
            for (element, value) in words.chunks_exact(size).take(left).enumerate() {
                let index = first.saturating_add(element);
                let base = place
                    .offset
                    .saturating_add(place.stride.saturating_mul(index));
                for column in 0..columns {
                    for row in 0..rows {
                        let from = if transpose {
                            row.saturating_mul(columns).saturating_add(column)
                        } else {
                            column.saturating_mul(rows).saturating_add(row)
                        };
                        let word = value.get(from).copied().unwrap_or(0);
                        let word = if boolean {
                            u32::from(word << 1 != 0)
                        } else {
                            word
                        };
                        let at = base
                            .saturating_add(column.saturating_mul(column_stride))
                            .saturating_add(row.saturating_mul(4));
                        if let Some(slot) = data.get_mut(at..at.saturating_add(4)) {
                            slot.copy_from_slice(&word.to_le_bytes());
                        }
                    }
                }
            }
        }
        true
    }

    /// The words of one element, for `glGetUniform*`.
    pub(super) fn read(&self, location: u32) -> Option<(u32, Vec<u32>)> {
        let (uniform, element) = self.at(location)?;
        if let Some(sampler) = uniform.sampler {
            return Some((GL_INT, vec![*self.units.get(sampler)?]));
        }
        let (place, data) = uniform
            .places
            .iter()
            .zip(&self.data)
            .find_map(|(place, data)| Some(((*place)?, data)))?;
        let index = usize::try_from(element).ok()?;
        let base = place
            .offset
            .saturating_add(place.stride.saturating_mul(index));
        let column_stride = if uniform.rows == 2 { 8 } else { 16 };
        let mut words = Vec::new();
        for column in 0..uniform.columns {
            for row in 0..uniform.rows {
                let at = base + column * column_stride + row * 4;
                let bytes = data.get(at..at.checked_add(4)?)?;
                words.push(u32::from_le_bytes(bytes.try_into().ok()?));
            }
        }
        Some((uniform.gl_type, words))
    }

    /// Tell the shader which `GL_CLIP_DISTANCEi` are on.
    pub(super) fn set_clip_planes(&mut self, planes: u32) {
        let Some(offset) = self.clip_planes else {
            return;
        };
        let bytes = planes.to_le_bytes();
        let range = offset..offset.saturating_add(4);
        let data = &mut self.data[VERTEX];
        if data.get(range.clone()) != Some(&bytes)
            && let Some(slot) = Arc::make_mut(data).get_mut(range)
        {
            slot.copy_from_slice(&bytes);
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::as_conversions,
    reason = "a constant is rounded to the type of its uniform, as GLSL does"
)]
fn word(value: f64, is_float: bool) -> u32 {
    if is_float {
        (value as f32).to_bits()
    } else {
        (value as i64 as i32).cast_unsigned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linked(vertex: &str, fragment: &str, bindings: &Bindings) -> Option<Linked> {
        let _gpu = crate::gpu::shared_gpu()?;
        let vertex = Shader::compile(ShaderStage::Vertex, vertex).expect("a vertex shader");
        let fragment = Shader::compile(ShaderStage::Fragment, fragment).expect("a fragment shader");
        let mut linked = link(&vertex, Some(&fragment), bindings).expect("a program");
        linked.apply_defaults(&[&vertex, &fragment]);
        Some(linked)
    }

    /// The way PPSSPP writes its shaders: no locations, loose uniforms, lights
    /// and bones in arrays, two outputs for one colour, clip distances.
    #[test]
    fn a_hardware_transform_shader_links() {
        let vertex = "#version 330
#define gl_VertexIndex gl_VertexID
#define lowp
#define mediump
#define highp
#define splat3(x) vec3(x)
#define mul(x, y) ((x) * (y))
in vec3 position;
in vec2 texcoord;
in mediump vec4 color0;
in mediump vec4 w1, w2;
uniform mat4 u_proj;
uniform mat4 u_bone0;
uniform mat4 u_bone1;
uniform mat3x4 u_texmtx;
uniform vec4 u_uvscaleoffset;
uniform lowp vec3 u_lightambient0;
uniform highp vec4 u_cullRangeMin;
uniform lowp uint u_spline_counts;
uniform bool u_fog;
flat out lowp vec4 v_color0;
out mediump vec3 v_texcoord;
out highp float v_fogdepth;
out float gl_ClipDistance[1];
vec3 normalizeOr001(vec3 v) {
   return length(v) == 0.0 ? vec3(0.0, 0.0, 1.0) : normalize(v);
}
void main() {
  mat4 skinMatrix = mul(w1.x, u_bone0) + mul(w1.y, u_bone1);
  vec3 worldpos = mul(vec4(position, 1.0), skinMatrix).xyz;
  vec4 outPos = mul(u_proj, vec4(worldpos, 1.0));
  if (outPos.w <= u_cullRangeMin.w || u_fog) {
    outPos.xyzw = vec4(u_cullRangeMin.w);
  }
  v_color0 = color0 + vec4(u_lightambient0, 0.0) * w2;
  v_texcoord = vec3(texcoord.xy * u_uvscaleoffset.xy, 0.0);
  v_fogdepth = float(u_spline_counts & 0xFFu) + normalizeOr001(worldpos).z + u_texmtx[1].x;
  gl_ClipDistance[0] = outPos.z + outPos.w;
  gl_Position = outPos;
}
";
        let fragment = "#version 330
#extension GL_ARB_blend_func_extended : enable
// Driver: \u{e9} is not ASCII
#define DISCARD discard
#define lowp
uniform sampler2D tex;
uniform sampler2D pal;
uniform usampler2D bits;
uniform vec4 u_blendFixA;
uniform uint u_mask;
uniform vec4 weights[3];
flat in lowp vec4 v_color0;
in vec3 v_texcoord;
in float v_fogdepth;
out vec4 fragColor0;
out vec4 fragColor1;
float mymod(float a, float b) { return a - b * floor(a / b); }
lowp vec4 lookup(sampler2D from, vec2 at) { return texture(from, at) + texelFetch(from, ivec2(at), 0); }
void main() {
  vec4 t = texture(tex, v_texcoord.xy) * v_color0;
  vec2 size = vec2(textureSize(tex, 0));
  uint a = uint(floor(t.a * 255.99)) & u_mask;
  if (a == 0u) DISCARD;
  t += lookup(pal, size) + weights[2] + vec4(texelFetch(bits, ivec2(0), 0).r);
  for (int i = 0; i < 3; i++) { t.r += weights[i].x; }
  fragColor0 = t;
  fragColor1 = u_blendFixA * mymod(v_fogdepth, 2.0);
  gl_FragDepth = gl_FragCoord.z;
}
";
        let mut bindings = Bindings::default();
        for (location, name) in ["position", "texcoord", "normal", "w1", "w2", "color0"]
            .iter()
            .enumerate()
        {
            let location = u32::try_from(location).expect("small");
            bindings.attributes.insert((*name).to_owned(), location);
        }
        bindings.outputs.insert("fragColor0".to_owned(), (0, 0));
        bindings.outputs.insert("fragColor1".to_owned(), (0, 1));
        let Some(mut program) = linked(vertex, fragment, &bindings) else {
            return;
        };
        let place = |name: &str| {
            let mut all = program.executable.attributes.iter();
            all.find(|attribute| attribute.name == name)
                .map(|attribute| attribute.location)
        };
        assert_eq!(place("w1"), Some(3));
        assert_eq!(place("color0"), Some(5));
        assert_eq!(program.units.len(), 3);
        let weights = program.location("weights[2]").expect("an element");
        assert_eq!(program.location("weights"), program.location("weights[0]"));
        assert!(program.write(weights, 1, 4, &[1, 2, 3, 4], false));
        assert_eq!(program.read(weights), Some((0x8B52, vec![1, 2, 3, 4])));
        assert_eq!(program.location("nothing"), None);
        let _points = program.executable.vertex_for(true).expect("point size");
    }

    /// What older programs write, and uniform blocks.
    #[test]
    fn old_shaders_and_blocks_link() {
        let vertex = "attribute vec4 a_position;
attribute vec2 a_uv;
uniform mat4 u_matrix;
uniform vec2 u_scale = vec2(2.0);
varying vec2 v_uv;
void main(void) { v_uv = a_uv * u_scale; gl_Position = u_matrix * a_position; }
";
        let fragment = "varying vec2 v_uv;
uniform sampler2D u_texture;
void main() { gl_FragColor = texture2D(u_texture, v_uv); if (gl_FragColor.a < 0.5) discard; }
";
        let Some(program) = linked(vertex, fragment, &Bindings::default()) else {
            return;
        };
        let scale = program.location("u_scale").expect("a uniform");
        let two = 2.0_f32.to_bits();
        assert_eq!(program.read(scale), Some((0x8B50, vec![two, two])));

        let vertex = "#version 330 core
layout(location = 2) in vec4 at;
in mat4 instance;
layout(std140) uniform Scene { mat4 view; vec3 eye; float time; vec4 lights[4]; };
layout(std140) uniform Item { vec4 tint; } item;
out vec4 color;
void main() { color = item.tint * time + lights[1]; gl_Position = view * instance * at; }
";
        let fragment = "#version 330 core
in vec4 color;
uniform samplerCube sky;
uniform sampler2DShadow shadow;
layout(location = 0) out vec4 target;
void main() { target = color + texture(sky, color.xyz) * texture(shadow, color.xyz); }
";
        let Some(program) = linked(vertex, fragment, &Bindings::default()) else {
            return;
        };
        let sizes: Vec<_> = program
            .uniform_blocks
            .iter()
            .map(|block| (block.name.as_str(), block.size))
            .collect();
        assert_eq!(sizes, [("Scene", 144), ("Item", 16)]);
        assert!(
            program
                .uniforms
                .iter()
                .any(|uniform| uniform.name == "Item.tint")
        );
        let _points = program.executable.vertex_for(true).expect("point size");

        // Booleans in a block, the way Godot has them.
        let vertex = "#version 330
struct Data { mat4 view; bool turned; float scale; };
layout(std140) uniform Scene { Data data[2]; } scene;
layout(std140) uniform Loose { bool shown; };
in vec4 at;
void main() { gl_Position = at * ((shown && !scene.data[int(at.x)].turned) ? scene.data[0].scale : 1.0); }
";
        let fragment = "#version 330
out vec4 target;
void main() { target = vec4(1.0); }
";
        let program = linked(vertex, fragment, &Bindings::default()).expect("a program");
        assert_eq!(program.uniform_blocks.len(), 2);
    }
}
