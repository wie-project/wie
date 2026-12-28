//! The Naga types, global variables and output structure the lowering builds.
//!
//! [`Types`] holds the handful of type handles every operation needs, [`Globals`]
//! the one `GlobalVariable` handle per planned resource, and
//! [`declare_resources`] turns a [`BindingPlan`](super::bindings::BindingPlan)
//! into those global variables.

use naga::{
    AddressSpace, ArraySize, BuiltIn, Expression, GlobalVariable, Handle, ImageClass,
    ImageDimension, Literal, Module, ResourceBinding, Scalar, ScalarKind, StorageAccess,
    StorageFormat, Type, TypeInner, UniqueArena, VectorSize,
};

use super::super::ir::{LANES, SRV_BUFFER, ShaderModule, TextureShape};

use super::bindings::BindingPlan;

/// The size every UAV buffer array is declared with.
///
/// A guest's `u#` is sized at runtime, so a fixed count is only expressible for
/// a module whose buffers the caller allocates itself — the geometry pre-pass.
/// Everything else stays runtime-sized and reaches Metal as an array whose
/// length Naga passes in `_mslBufferSizes`.
fn uav_array_size(words: Option<u32>) -> ArraySize {
    match words {
        Some(words) => ArraySize::Constant(
            std::num::NonZeroU32::new(words.max(4)).unwrap_or(std::num::NonZeroU32::MIN),
        ),
        None => ArraySize::Dynamic,
    }
}

// ── Types ────────────────────────────────────────────────────────────────────

/// The handful of types the lowering needs handles to, all in the module's own
/// arena so the handles stay valid.
pub(super) struct Types {
    pub(super) f32: Handle<Type>,
    pub(super) u32: Handle<Type>,
    pub(super) i32: Handle<Type>,
    pub(super) vec2f: Handle<Type>,
    pub(super) vec2u: Handle<Type>,
    pub(super) vec3f: Handle<Type>,
    pub(super) vec4f: Handle<Type>,
    pub(super) vec3u: Handle<Type>,
    pub(super) vec4u: Handle<Type>,
    pub(super) vec2i: Handle<Type>,
    pub(super) vec3i: Handle<Type>,
    pub(super) vec4i: Handle<Type>,
}

impl Types {
    pub(super) fn new(arena: &mut UniqueArena<Type>) -> Self {
        let span = naga::Span::UNDEFINED;
        let scalar = |arena: &mut UniqueArena<Type>, kind: ScalarKind, width: u8| {
            arena.insert(
                Type {
                    name: None,
                    inner: TypeInner::Scalar(Scalar { kind, width }),
                },
                span,
            )
        };
        let f32_ty = scalar(arena, ScalarKind::Float, 4);
        let u32_ty = scalar(arena, ScalarKind::Uint, 4);
        let i32_ty = scalar(arena, ScalarKind::Sint, 4);
        let vector = |arena: &mut UniqueArena<Type>, size: VectorSize, scalar: Scalar| {
            arena.insert(
                Type {
                    name: None,
                    inner: TypeInner::Vector { size, scalar },
                },
                span,
            )
        };
        let float = Scalar {
            kind: ScalarKind::Float,
            width: 4,
        };
        let uint = Scalar {
            kind: ScalarKind::Uint,
            width: 4,
        };
        let sint = Scalar {
            kind: ScalarKind::Sint,
            width: 4,
        };
        Self {
            f32: f32_ty,
            u32: u32_ty,
            i32: i32_ty,
            vec2f: vector(arena, VectorSize::Bi, float),
            vec2u: vector(arena, VectorSize::Bi, uint),
            vec3f: vector(arena, VectorSize::Tri, float),
            vec4f: vector(arena, VectorSize::Quad, float),
            vec3u: vector(arena, VectorSize::Tri, uint),
            vec4u: vector(arena, VectorSize::Quad, uint),
            vec2i: vector(arena, VectorSize::Bi, sint),
            vec3i: vector(arena, VectorSize::Tri, sint),
            vec4i: vector(arena, VectorSize::Quad, sint),
        }
    }
}

// ── Globals ──────────────────────────────────────────────────────────────────

/// The global variables a module declared, by register.
pub(super) struct Globals {
    pub(super) constant_buffers: Vec<(u32, u32, Handle<GlobalVariable>)>,
    /// The `dcl_immediateConstantBuffer` payload, when the module declared one.
    pub(super) immediate_constants: Option<Handle<GlobalVariable>>,
    pub(super) textures: Vec<(u32, u32, Handle<GlobalVariable>)>,
    pub(super) uav_buffers: Vec<(u32, u32, Handle<GlobalVariable>)>,
    /// `(register, space, signed, handle)`: the atomic views of the buffer UAVs.
    pub(super) uav_atomics: Vec<(u32, u32, bool, Handle<GlobalVariable>)>,
    pub(super) uav_textures: Vec<(u32, u32, Handle<GlobalVariable>)>,
    pub(super) samplers: Vec<(u32, u32, Handle<GlobalVariable>)>,
}

impl Globals {
    /// Every global variable this module declares, in declaration order.
    pub(super) fn all_handles(&self) -> Vec<Handle<GlobalVariable>> {
        let mut handles: Vec<Handle<GlobalVariable>> = Vec::new();
        handles.extend(self.constant_buffers.iter().map(|(_, _, handle)| *handle));
        if let Some(handle) = self.immediate_constants {
            handles.push(handle);
        }
        handles.extend(self.uav_buffers.iter().map(|(_, _, handle)| *handle));
        handles.extend(self.uav_atomics.iter().map(|(_, _, _, handle)| *handle));
        handles.extend(self.textures.iter().map(|(_, _, handle)| *handle));
        handles.extend(self.uav_textures.iter().map(|(_, _, handle)| *handle));
        handles.extend(self.samplers.iter().map(|(_, _, handle)| *handle));
        handles.sort_by_key(|handle| handle.index());
        handles
    }

    /// The atomic view of UAV `register`, read as `i32` when `signed`.
    pub(super) fn uav_atomic(
        &self,
        register: u32,
        space: u32,
        signed: bool,
    ) -> Option<Handle<GlobalVariable>> {
        self.uav_atomics
            .iter()
            .find(|(r, s, sign, _)| *r == register && *s == space && *sign == signed)
            .map(|(_, _, _, handle)| *handle)
    }

    pub(super) fn constant_buffer(
        &self,
        register: u32,
        space: u32,
    ) -> Option<Handle<GlobalVariable>> {
        self.constant_buffers
            .iter()
            .find(|(r, s, _)| *r == register && *s == space)
            .map(|(_, _, handle)| *handle)
    }

    pub(super) fn texture(&self, register: u32) -> Option<Handle<GlobalVariable>> {
        self.textures
            .iter()
            .find(|(r, _, _)| *r == register)
            .map(|(_, _, handle)| *handle)
    }

    pub(super) fn sampler(&self, register: u32) -> Option<Handle<GlobalVariable>> {
        self.samplers
            .iter()
            .find(|(r, _, _)| *r == register)
            .map(|(_, _, handle)| *handle)
    }

    pub(super) fn uav_buffer(&self, register: u32) -> Option<Handle<GlobalVariable>> {
        self.uav_buffers
            .iter()
            .find(|(r, _, _)| *r == register)
            .map(|(_, _, handle)| *handle)
    }
}

/// Declare one global variable per planned resource, in plan order.
///
/// `uav_words` sizes every UAV buffer array when the caller has one — the
/// geometry pre-pass allocates those buffers itself — and leaves them
/// runtime-sized otherwise.
///
/// The order fixes the `(group, binding)` numbering that [`entry_point_map`]
/// reproduces, and keeps the emitted Metal argument list identical between two
/// compilations of the same bytecode.
pub(super) fn declare_resources(
    plan: &BindingPlan,
    types: &Types,
    module: &mut Module,
    source: &ShaderModule,
) -> Globals {
    let uav_words = source.uav_words;
    let span = naga::Span::UNDEFINED;
    let mut globals = Globals {
        constant_buffers: Vec::new(),
        immediate_constants: declare_immediate_constants(
            &source.immediate_constants,
            types,
            module,
            span,
        ),
        textures: Vec::new(),
        uav_buffers: Vec::new(),
        uav_atomics: Vec::new(),
        uav_textures: Vec::new(),
        samplers: Vec::new(),
    };
    let mut binding = 0u32;

    // Constant buffers: `struct { data: array<vec4<f32>, N> }`, so a register
    // read is one indexed load of a 16-byte register.
    for (register, space, registers, _) in &plan.constant_buffers {
        let count = (*registers).max(1);
        let size = ArraySize::Constant(
            std::num::NonZeroU32::new(count).unwrap_or(std::num::NonZeroU32::MIN),
        );
        let array = module.types.insert(
            Type {
                name: None,
                inner: TypeInner::Array {
                    base: types.vec4f,
                    size,
                    stride: 16,
                },
            },
            span,
        );
        let struct_ty = module.types.insert(
            Type {
                name: Some(format!("Cb{register}")),
                inner: TypeInner::Struct {
                    members: vec![naga::StructMember {
                        name: Some("data".to_string()),
                        ty: array,
                        binding: None,
                        offset: 0,
                    }],
                    span: count.saturating_mul(16),
                },
            },
            span,
        );
        let handle = module.global_variables.append(
            GlobalVariable {
                name: Some(format!("cb{register}")),
                space: AddressSpace::Uniform,
                binding: Some(ResourceBinding { group: 0, binding }),
                ty: struct_ty,
                init: None,
                memory_decorations: naga::MemoryDecorations::empty(),
            },
            span,
        );
        binding = binding.saturating_add(1);
        globals.constant_buffers.push((*register, *space, handle));
    }

    // UAV buffers: `struct { data: array<u32> }`, so an address is a word index
    // and a structured buffer's stride is arithmetic on the shader side.
    //
    // A fixed-size array has to be reflected in the struct's span: Naga checks
    // the declared span against the last member's own size. Dynamic arrays keep
    // the old placeholder span because their length comes from the binding.
    let uav_span = uav_words.map_or(4, |words| words.max(4).saturating_mul(4));
    for (register, space, _, _) in &plan.uav_buffers {
        let array = module.types.insert(
            Type {
                name: None,
                inner: TypeInner::Array {
                    base: types.u32,
                    size: uav_array_size(uav_words),
                    stride: 4,
                },
            },
            span,
        );
        let struct_ty = module.types.insert(
            Type {
                name: Some(format!("Uav{register}")),
                inner: TypeInner::Struct {
                    members: vec![naga::StructMember {
                        name: Some("data".to_string()),
                        ty: array,
                        binding: None,
                        offset: 0,
                    }],
                    span: uav_span,
                },
            },
            span,
        );
        let handle = module.global_variables.append(
            GlobalVariable {
                name: Some(format!("uav{register}")),
                space: AddressSpace::Storage {
                    access: if register & SRV_BUFFER == 0 {
                        StorageAccess::LOAD | StorageAccess::STORE
                    } else {
                        StorageAccess::LOAD
                    },
                },
                binding: Some(ResourceBinding { group: 0, binding }),
                ty: struct_ty,
                init: None,
                memory_decorations: naga::MemoryDecorations::empty(),
            },
            span,
        );
        binding = binding.saturating_add(1);
        globals.uav_buffers.push((*register, *space, handle));
    }

    // Atomic views of the same buffers: `struct { data: array<atomic<u32>> }`,
    // so a read-modify-write is one `atomic_*_explicit` on an element. A buffer
    // that needs both interpretations gets one view each; the caller binds the
    // same `MTLBuffer` at both slots.
    for (register, space, signed, _) in &plan.uav_atomics {
        let scalar = if *signed {
            Scalar {
                kind: ScalarKind::Sint,
                width: 4,
            }
        } else {
            Scalar {
                kind: ScalarKind::Uint,
                width: 4,
            }
        };
        let atomic = module.types.insert(
            Type {
                name: None,
                inner: TypeInner::Atomic(scalar),
            },
            span,
        );
        let array = module.types.insert(
            Type {
                name: None,
                inner: TypeInner::Array {
                    base: atomic,
                    size: ArraySize::Dynamic,
                    stride: 4,
                },
            },
            span,
        );
        let struct_ty = module.types.insert(
            Type {
                name: Some(format!("Atomic{register}")),
                inner: TypeInner::Struct {
                    members: vec![naga::StructMember {
                        name: Some("data".to_string()),
                        ty: array,
                        binding: None,
                        offset: 0,
                    }],
                    span: 4,
                },
            },
            span,
        );
        let handle = module.global_variables.append(
            GlobalVariable {
                name: Some(format!(
                    "atomic{register}_{}",
                    if *signed { "i" } else { "u" }
                )),
                space: AddressSpace::Storage {
                    access: StorageAccess::LOAD | StorageAccess::STORE,
                },
                binding: Some(ResourceBinding { group: 0, binding }),
                ty: struct_ty,
                init: None,
                memory_decorations: naga::MemoryDecorations::empty(),
            },
            span,
        );
        binding = binding.saturating_add(1);
        globals
            .uav_atomics
            .push((*register, *space, *signed, handle));
    }

    // Sampled textures.
    for (register, space, shape, arrayed, _) in &plan.textures {
        let ty = module.types.insert(
            Type {
                name: None,
                inner: TypeInner::Image {
                    dim: image_dimension(*shape),
                    arrayed: *arrayed,
                    class: if source.textures.iter().any(|texture| {
                        texture.depth && (texture.register, texture.space) == (*register, *space)
                    }) {
                        ImageClass::Depth { multi: false }
                    } else {
                        ImageClass::Sampled {
                            kind: ScalarKind::Float,
                            multi: false,
                        }
                    },
                },
            },
            span,
        );
        let handle = module.global_variables.append(
            GlobalVariable {
                name: Some(format!("t{register}")),
                space: AddressSpace::Handle,
                binding: Some(ResourceBinding { group: 0, binding }),
                ty,
                init: None,
                memory_decorations: naga::MemoryDecorations::empty(),
            },
            span,
        );
        binding = binding.saturating_add(1);
        globals.textures.push((*register, *space, handle));
    }

    // Typed UAV textures.
    for (register, space, shape, _) in &plan.uav_textures {
        let ty = module.types.insert(
            Type {
                name: None,
                inner: TypeInner::Image {
                    dim: image_dimension(*shape),
                    arrayed: false,
                    class: ImageClass::Storage {
                        format: StorageFormat::Rgba32Float,
                        access: StorageAccess::LOAD | StorageAccess::STORE,
                    },
                },
            },
            span,
        );
        let handle = module.global_variables.append(
            GlobalVariable {
                name: Some(format!("u{register}")),
                space: AddressSpace::Handle,
                binding: Some(ResourceBinding { group: 0, binding }),
                ty,
                init: None,
                memory_decorations: naga::MemoryDecorations::empty(),
            },
            span,
        );
        binding = binding.saturating_add(1);
        globals.uav_textures.push((*register, *space, handle));
    }

    // Samplers, last so their slots follow the textures.
    for (register, space, _) in &plan.samplers {
        let ty = module.types.insert(
            Type {
                name: None,
                inner: TypeInner::Sampler {
                    comparison: source.samplers.iter().any(|sampler| {
                        sampler.comparison
                            && (sampler.register, sampler.space) == (*register, *space)
                    }),
                },
            },
            span,
        );
        let handle = module.global_variables.append(
            GlobalVariable {
                name: Some(format!("s{register}")),
                space: AddressSpace::Handle,
                binding: Some(ResourceBinding { group: 0, binding }),
                ty,
                init: None,
                memory_decorations: naga::MemoryDecorations::empty(),
            },
            span,
        );
        binding = binding.saturating_add(1);
        globals.samplers.push((*register, *space, handle));
    }

    globals
}

/// Declare the `dcl_immediateConstantBuffer` payload as a private
/// `array<vec4<u32>, N>` global initialised from a constant, when the module
/// declared one.
///
/// The payload is raw 32-bit words — the IR is untyped — so a read bitcasts
/// them into the float lanes the way every other value enters the lowering.
/// The global takes no binding: it is data the bytecode itself carries, not a
/// resource the caller binds.
fn declare_immediate_constants(
    rows: &[[u32; LANES]],
    types: &Types,
    module: &mut Module,
    span: naga::Span,
) -> Option<Handle<GlobalVariable>> {
    let count = u32::try_from(rows.len()).ok()?;
    let size = ArraySize::Constant(std::num::NonZeroU32::new(count)?);
    let array = module.types.insert(
        Type {
            name: Some("ImmediateConstantBuffer".to_string()),
            inner: TypeInner::Array {
                base: types.vec4u,
                size,
                stride: 16,
            },
        },
        span,
    );
    let mut vectors = Vec::with_capacity(rows.len());
    for row in rows {
        let mut lanes = Vec::with_capacity(LANES);
        for value in row {
            let literal = module
                .global_expressions
                .append(Expression::Literal(Literal::U32(*value)), span);
            lanes.push(literal);
        }
        let vector = module.global_expressions.append(
            Expression::Compose {
                ty: types.vec4u,
                components: lanes,
            },
            span,
        );
        vectors.push(vector);
    }
    let init = module.global_expressions.append(
        Expression::Compose {
            ty: array,
            components: vectors,
        },
        span,
    );
    Some(module.global_variables.append(
        GlobalVariable {
            name: Some("icb".to_string()),
            space: AddressSpace::Private,
            binding: None,
            ty: array,
            init: Some(init),
            memory_decorations: naga::MemoryDecorations::empty(),
        },
        span,
    ))
}

/// The Naga image dimension for a texture shape.
pub(super) fn image_dimension(shape: TextureShape) -> ImageDimension {
    match shape {
        TextureShape::Tex1d => ImageDimension::D1,
        TextureShape::Tex2d => ImageDimension::D2,
        TextureShape::Tex3d => ImageDimension::D3,
        TextureShape::Cube => ImageDimension::Cube,
    }
}

pub(super) const fn align_up(value: u32, align: u32) -> u32 {
    if align == 0 {
        return value;
    }
    let remainder = value % align;
    if remainder == 0 {
        value
    } else {
        value.saturating_add(align - remainder)
    }
}

/// A Metal-identifier-safe name from a semantic.
pub(super) fn sanitize(semantic: &str, index: u32) -> String {
    let mut name = String::new();
    for byte in semantic.bytes() {
        if byte.is_ascii_alphanumeric() {
            name.push((byte as char).to_ascii_lowercase());
        } else {
            name.push('_');
        }
    }
    if name.is_empty() {
        name.push_str("varying");
    }
    format!("{name}{index}")
}

/// The conventional parameter name for a builtin.
pub(super) fn builtin_name(builtin: BuiltIn) -> &'static str {
    match builtin {
        BuiltIn::GlobalInvocationId => "thread_position_in_grid",
        BuiltIn::WorkGroupId => "threadgroup_position_in_grid",
        BuiltIn::LocalInvocationId => "thread_position_in_threadgroup",
        BuiltIn::LocalInvocationIndex => "thread_index_in_threadgroup",
        BuiltIn::Position { .. } => "position",
        BuiltIn::VertexIndex => "vertex_id",
        BuiltIn::InstanceIndex => "instance_id",
        BuiltIn::FrontFacing => "front_facing",
        BuiltIn::FragDepth => "depth",
        BuiltIn::PrimitiveIndex => "primitive_id",
        _ => "builtin",
    }
}
