//! Statement and operation lowering: IR expressions and instructions to Naga.
//!
//! Every value is four 32-bit lanes read as `f32`, so integer operations bitcast
//! their operands in and out (`Expression::As { convert: None }`) and comparisons
//! select between all-ones and zero before the same bitcast.

use naga::{
    BinaryOperator, DerivativeAxis, DerivativeControl, Expression, Handle, ImageQuery, Literal,
    MathFunction, SampleLevel, ScalarKind, UnaryOperator,
};

use super::super::ir::{
    BinOp, ConvertOp, InfoKind, IrExpr, LANES, Level, TerOp, Texture, TextureShape, ThreadSpace,
    UnOp,
};
use super::super::{BuiltinSlot, ComponentType, ShaderError, SignatureSlot};

use super::builder::{Builder, LaneKind, Val};

impl<'a> Builder<'a> {
    // ── values ──────────────────────────────────────────────────────────────

    /// Lower one expression to a four-lane value.
    pub(super) fn value(&mut self, expression: &IrExpr) -> Result<Val, ShaderError> {
        match expression {
            // An integer is written as the float with its bits. Naga refuses the
            // ones that read as NaN, and Metal rounds the tiny ones (1, 2, 3…)
            // and negative zero to zero, so these go in as integers.
            IrExpr::Float(lanes)
                if lanes
                    .iter()
                    .any(|lane| !lane.is_normal() && lane.to_bits() != 0) =>
            {
                self.value(&IrExpr::Uint(lanes.map(f32::to_bits)))
            }
            IrExpr::Float(lanes) => {
                let mut parts = Vec::with_capacity(LANES);
                for lane in lanes {
                    parts.push(self.literal_f32(*lane));
                }
                let handle = self.compose(self.types.vec4f, parts);
                Ok(Val {
                    handle,
                    kind: LaneKind::Float,
                })
            }
            IrExpr::Uint(lanes) => {
                let mut parts = Vec::with_capacity(LANES);
                for lane in lanes {
                    parts.push(self.literal_u32(*lane));
                }
                let bits = self.compose(self.types.vec4u, parts);
                // The IR's values are float lanes holding these bits, so the
                // constant enters the expression tree already bitcast.
                let handle = self.bitcast(bits, ScalarKind::Float);
                Ok(Val {
                    handle,
                    kind: LaneKind::Float,
                })
            }
            IrExpr::Temp(register) => {
                let pointer = self.temp_pointer(*register);
                Ok(Val {
                    handle: self.emit(Expression::Load { pointer }),
                    kind: LaneKind::Float,
                })
            }
            IrExpr::Input { register, vertex } => self.input_value(*register, *vertex),
            IrExpr::ConstRegister {
                buffer,
                space,
                index,
            } => {
                let (data, _) = self.constant_register(*buffer, *space)?;
                let index = self.literal_u32(*index);
                let element = self.emit(Expression::Access { base: data, index });
                Ok(Val {
                    handle: self.emit(Expression::Load { pointer: element }),
                    kind: LaneKind::Float,
                })
            }
            IrExpr::ConstRegisterIndexed {
                buffer,
                space,
                index,
            } => {
                let (data, _) = self.constant_register(*buffer, *space)?;
                let index = self.value(index)?;
                let index = self.scalar_u32(index);
                let element = self.emit(Expression::Access { base: data, index });
                Ok(Val {
                    handle: self.emit(Expression::Load { pointer: element }),
                    kind: LaneKind::Float,
                })
            }
            IrExpr::ImmediateConstantBuffer { index } => self.immediate_constant(index),
            IrExpr::IndexableTemp { row } => {
                let pointer = self.indexable_pointer(row)?;
                Ok(Val {
                    handle: self.emit(Expression::Load { pointer }),
                    kind: LaneKind::Float,
                })
            }
            IrExpr::Swizzle { value, lanes } => {
                let value = self.value(value)?;
                let kind = value.kind;
                let mut parts = Vec::with_capacity(LANES);
                for lane in lanes {
                    parts.push(self.lane(value.handle, u32::from(*lane)));
                }
                let ty = match kind {
                    LaneKind::Float => self.types.vec4f,
                    LaneKind::Uint => self.types.vec4u,
                    LaneKind::Sint => self.types.vec4i,
                };
                let handle = self.compose(ty, parts);
                Ok(Val { handle, kind })
            }
            IrExpr::Unary { op, value } => {
                let value = self.value(value)?;
                self.unary(*op, value)
            }
            IrExpr::Binary { op, lhs, rhs } => {
                let lhs = self.value(lhs)?;
                let rhs = self.value(rhs)?;
                self.binary(*op, lhs, rhs)
            }
            IrExpr::Ternary { op, a, b, c } => {
                let a = self.value(a)?;
                let b = self.value(b)?;
                let c = self.value(c)?;
                self.ternary(*op, a, b, c)
            }
            IrExpr::Dot { lhs, rhs, lanes } => {
                let lhs = self.value(lhs)?;
                let rhs = self.value(rhs)?;
                let lane_count = usize::from(*lanes).min(LANES);
                let left = self.as_float(lhs);
                let right = self.as_float(rhs);
                let mut left_parts = Vec::with_capacity(LANES);
                let mut right_parts = Vec::with_capacity(LANES);
                for lane in 0..LANES {
                    if lane < lane_count {
                        left_parts.push(self.lane(left, lane as u32));
                        right_parts.push(self.lane(right, lane as u32));
                    } else {
                        left_parts.push(self.literal_f32(0.0));
                        right_parts.push(self.literal_f32(0.0));
                    }
                }
                let left = self.compose(self.types.vec4f, left_parts);
                let right = self.compose(self.types.vec4f, right_parts);
                let dot = self.emit(Expression::Math {
                    fun: MathFunction::Dot,
                    arg: left,
                    arg1: Some(right),
                    arg2: None,
                    arg3: None,
                });
                // SM4's `dp*` writes the scalar to every lane of the destination.
                let handle = self.splat(self.types.vec4f, dot);
                Ok(Val {
                    handle,
                    kind: LaneKind::Float,
                })
            }
            IrExpr::Convert { op, value } => {
                let value = self.value(value)?;
                self.conversion(*op, value)
            }
            IrExpr::Sample {
                resource,
                sampler,
                coord,
                level,
                lod,
                offset,
                compare,
            } => {
                if offset.is_some_and(|offset| offset != [0; LANES]) {
                    return Err(ShaderError::Unsupported {
                        what: "an immediate texel offset on `sample`".to_string(),
                    });
                }
                let Some(image_handle) = self.globals.texture(*resource) else {
                    return Err(ShaderError::Lowering {
                        what: format!("texture t{resource} is sampled but not declared"),
                    });
                };
                let Some(sampler_handle) = self.globals.sampler(*sampler) else {
                    return Err(ShaderError::Lowering {
                        what: format!("sampler s{sampler} is used but not declared"),
                    });
                };
                let image = self.global(image_handle);
                let sampler = self.global(sampler_handle);
                let shape = self.texture_shape(*resource);
                let coord = self.value(coord)?;
                let coordinate = self.coordinate(coord, shape);
                let sample_level = match level {
                    Level::Implicit => SampleLevel::Auto,
                    Level::Zero => SampleLevel::Zero,
                    Level::Exact | Level::Bias => {
                        let lod = match lod {
                            Some(lod) => {
                                let value = self.value(lod)?;
                                self.scalar_f32(value)
                            }
                            None => self.literal_f32(0.0),
                        };
                        if *level == Level::Bias {
                            SampleLevel::Bias(lod)
                        } else {
                            SampleLevel::Exact(lod)
                        }
                    }
                };
                let depth_ref = match compare {
                    Some(compare) => {
                        let value = self.value(compare)?;
                        Some(self.scalar_f32(value))
                    }
                    None => None,
                };
                let handle = self.emit(Expression::ImageSample {
                    image,
                    sampler,
                    gather: None,
                    coordinate,
                    array_index: None,
                    offset: None,
                    level: sample_level,
                    depth_ref,
                    clamp_to_edge: false,
                });
                let handle = self.texel(*resource, handle);
                Ok(Val {
                    handle,
                    kind: LaneKind::Float,
                })
            }
            IrExpr::Fetch {
                resource,
                coord,
                lod,
            } => {
                let Some(image_handle) = self.globals.texture(*resource) else {
                    return Err(ShaderError::Lowering {
                        what: format!("texture t{resource} is fetched but not declared"),
                    });
                };
                let image = self.global(image_handle);
                let shape = self.texture_shape(*resource);
                let coord = self.value(coord)?;
                let coordinate = self.integer_coordinate(coord, shape);
                let lod = self.value(lod)?;
                let level = self.scalar_u32(lod);
                let handle = self.emit(Expression::ImageLoad {
                    image,
                    coordinate,
                    array_index: None,
                    sample: None,
                    level: Some(level),
                });
                let handle = self.texel(*resource, handle);
                Ok(Val {
                    handle,
                    kind: LaneKind::Float,
                })
            }
            IrExpr::Info {
                resource,
                kind,
                integer,
            } => self.info(*resource, *kind, *integer),
            IrExpr::ThreadId { space } => self.thread_id(*space),
            IrExpr::BufferRead { register, word } => self.buffer_read(*register, word),
            // A hull shader's register files only exist inside the tessellation
            // pre-pass, which rewrites them into buffer reads before this
            // lowering runs (`crate::gpu::shader::hull`).
            IrExpr::InputControlPoint { .. }
            | IrExpr::OutputControlPoint { .. }
            | IrExpr::PatchConstant { .. }
            | IrExpr::DomainPoint
            | IrExpr::ControlPointId
            | IrExpr::PhaseInstance { .. } => Err(ShaderError::Unsupported {
                what: "a hull or domain register file outside the tessellation pre-pass"
                    .to_string(),
            }),
            // A double operation is a call, and a call is a statement: it is
            // lowered where the block exists, in `Builder::statement`.
            IrExpr::Double { op, .. } => Err(ShaderError::Lowering {
                what: format!("`{}` outside a write", op.name()),
            }),
        }
    }

    /// The pointer to one row of the `x#` arrays.
    pub(super) fn indexable_pointer(
        &mut self,
        row: &IrExpr,
    ) -> Result<Handle<Expression>, ShaderError> {
        let base = self.indexable.ok_or_else(|| ShaderError::Lowering {
            what: "an `x#` register but the module declares none".to_string(),
        })?;
        let index = self.value(row)?;
        let index = self.scalar_u32(index);
        Ok(self.emit(Expression::Access { base, index }))
    }

    /// One vec4 of the `dcl_immediateConstantBuffer` payload, at a possibly
    /// computed index.
    pub(super) fn immediate_constant(&mut self, index: &IrExpr) -> Result<Val, ShaderError> {
        let Some(handle) = self.globals.immediate_constants else {
            return Err(ShaderError::Lowering {
                what: "an `icb` read but the module declares no immediate constant buffer"
                    .to_string(),
            });
        };
        let global = self.global(handle);
        let index = self.value(index)?;
        let index = self.scalar_u32(index);
        // The payload has a fixed row count, and an out-of-range index is
        // D3D-undefined; clamping keeps the read inside the array Metal
        // allocated instead of relying on the index bounds check.
        let rows = self.module.immediate_constants.len();
        let last = self.literal_u32(u32::try_from(rows).unwrap_or(1).saturating_sub(1));
        let index = self.emit(Expression::Math {
            fun: MathFunction::Min,
            arg: index,
            arg1: Some(last),
            arg2: None,
            arg3: None,
        });
        let element = self.emit(Expression::Access {
            base: global,
            index,
        });
        let bits = self.emit(Expression::Load { pointer: element });
        let handle = self.bitcast(bits, ScalarKind::Float);
        Ok(Val {
            handle,
            kind: LaneKind::Float,
        })
    }

    /// The pointer to a constant buffer's register array, plus its declared size.
    pub(super) fn constant_register(
        &mut self,
        buffer: u32,
        space: u32,
    ) -> Result<(Handle<Expression>, u32), ShaderError> {
        let Some(handle) = self.globals.constant_buffer(buffer, space) else {
            return Err(ShaderError::Lowering {
                what: format!("constant buffer b{buffer} is read but not declared"),
            });
        };
        let global = self.global(handle);
        let data = self.emit(Expression::AccessIndex {
            base: global,
            index: 0,
        });
        Ok((data, 0))
    }

    /// A shader input as four float lanes.
    ///
    /// `vertex` names the vertex of an input primitive, which only a geometry
    /// shader reads: no Metal stage has a per-primitive input window, so the
    /// pre-pass that lowers one rewrites those reads into buffer loads before
    /// this point.
    pub(super) fn input_value(&mut self, register: u32, vertex: u32) -> Result<Val, ShaderError> {
        if vertex != 0 {
            return Err(ShaderError::Unsupported {
                what: format!("the geometry input v[{vertex}][{register}] outside the pre-pass"),
            });
        }
        let Some(index) = self
            .input_args
            .iter()
            .find(|(declared, _)| *declared == register)
            .map(|(_, index)| *index)
        else {
            return Err(ShaderError::Lowering {
                what: format!("input register v{register} is read but not declared"),
            });
        };
        let Some(param) = self.module.input(register) else {
            return Err(ShaderError::Lowering {
                what: format!("input register v{register} has no signature entry"),
            });
        };
        let param = self.varying(param, false);
        let argument = self.argument(index)?;
        match param.slot {
            SignatureSlot::Location(_) => {
                // The argument is declared in the type the vertex buffer
                // element delivers (`buffer`); the signature's declared type
                // is what the shader reads, so the fetched value converts to
                // it the way a D3D11 GPU does — numerically, a `uint` 5
                // reaching a `float` input as `5.0` — never by reinterpreting
                // bits.
                let argument = match (param.buffer, param.component) {
                    (ComponentType::Float, ComponentType::Float)
                    | (ComponentType::Uint, ComponentType::Uint)
                    | (ComponentType::Sint, ComponentType::Sint) => argument,
                    (ComponentType::Uint, ComponentType::Sint) => {
                        self.bitcast(argument, ScalarKind::Sint)
                    }
                    (ComponentType::Sint, ComponentType::Uint) => {
                        self.bitcast(argument, ScalarKind::Uint)
                    }
                    (ComponentType::Uint, ComponentType::Float)
                    | (ComponentType::Sint, ComponentType::Float) => {
                        self.convert(argument, ScalarKind::Float)
                    }
                    (ComponentType::Float, ComponentType::Uint) => {
                        self.convert(argument, ScalarKind::Uint)
                    }
                    (ComponentType::Float, ComponentType::Sint) => {
                        self.convert(argument, ScalarKind::Sint)
                    }
                };
                // Widen to four lanes in the signature's own space: D3D pads
                // missing float components with zero and the fourth with one,
                // missing integer components with zero.
                let widened = match param.component {
                    ComponentType::Float => match param.components {
                        1 => {
                            let one = self.literal_f32(1.0);
                            let zero = self.literal_f32(0.0);
                            self.compose(self.types.vec4f, vec![argument, zero, zero, one])
                        }
                        2 => {
                            let one = self.literal_f32(1.0);
                            let zero = self.literal_f32(0.0);
                            let x = self.lane(argument, 0);
                            let y = self.lane(argument, 1);
                            self.compose(self.types.vec4f, vec![x, y, zero, one])
                        }
                        3 => {
                            let one = self.literal_f32(1.0);
                            let x = self.lane(argument, 0);
                            let y = self.lane(argument, 1);
                            let z = self.lane(argument, 2);
                            self.compose(self.types.vec4f, vec![x, y, z, one])
                        }
                        _ => argument,
                    },
                    ComponentType::Uint | ComponentType::Sint => {
                        let signed = param.component == ComponentType::Sint;
                        let vec_ty = if signed {
                            self.types.vec4i
                        } else {
                            self.types.vec4u
                        };
                        let zero = self.emit(Expression::Literal(if signed {
                            Literal::I32(0)
                        } else {
                            Literal::U32(0)
                        }));
                        match param.components {
                            1 => self.compose(vec_ty, vec![argument, zero, zero, zero]),
                            2 => {
                                let x = self.lane(argument, 0);
                                let y = self.lane(argument, 1);
                                self.compose(vec_ty, vec![x, y, zero, zero])
                            }
                            3 => {
                                let x = self.lane(argument, 0);
                                let y = self.lane(argument, 1);
                                let z = self.lane(argument, 2);
                                self.compose(vec_ty, vec![x, y, z, zero])
                            }
                            _ => argument,
                        }
                    }
                };
                // An integer signature value enters the IR the way an
                // `IrExpr::Uint` constant does: bitcast into float lanes
                // holding the same bits, so every later operation reads what
                // the fetch delivered.
                let handle = if param.component.is_integer() {
                    self.bitcast(widened, ScalarKind::Float)
                } else {
                    widened
                };
                Ok(Val {
                    handle,
                    kind: LaneKind::Float,
                })
            }
            SignatureSlot::BuiltIn(BuiltinSlot::Position) => Ok(Val {
                handle: argument,
                kind: LaneKind::Float,
            }),
            SignatureSlot::BuiltIn(BuiltinSlot::Depth) => {
                let zero = self.literal_f32(0.0);
                let handle = self.compose(self.types.vec4f, vec![argument, zero, zero, zero]);
                Ok(Val {
                    handle,
                    kind: LaneKind::Float,
                })
            }
            SignatureSlot::BuiltIn(BuiltinSlot::VertexIndex)
            | SignatureSlot::BuiltIn(BuiltinSlot::InstanceIndex) => {
                let zero = self.literal_u32(0);
                let handle = self.compose(self.types.vec4u, vec![argument, zero, zero, zero]);
                let handle = self.bitcast(handle, ScalarKind::Float);
                Ok(Val {
                    handle,
                    kind: LaneKind::Float,
                })
            }
            SignatureSlot::BuiltIn(BuiltinSlot::FrontFacing) => {
                // D3D's `SV_IsFrontFace` is all-ones or zero in a register.
                let ones = self.splat_u32(u32::MAX);
                let zeros = self.splat_u32(0);
                let mask = self.emit(Expression::Select {
                    condition: argument,
                    accept: ones,
                    reject: zeros,
                });
                let handle = self.bitcast(mask, ScalarKind::Float);
                Ok(Val {
                    handle,
                    kind: LaneKind::Float,
                })
            }
            // `SV_PrimitiveID` has no Metal counterpart. The pre-pass replaces
            // the read with the kernel's thread index, so reaching here means a
            // geometry shader was handed to a stage that cannot run it.
            SignatureSlot::BuiltIn(BuiltinSlot::PrimitiveId) => Err(ShaderError::Unsupported {
                what: format!("`SV_PrimitiveID` on v{register} outside the pre-pass"),
            }),
        }
    }

    /// A texel coordinate as a `vec2<f32>`-style normalized coordinate.
    pub(super) fn coordinate(&mut self, value: Val, shape: TextureShape) -> Handle<Expression> {
        let value = self.as_float(value);
        match shape {
            TextureShape::Tex1d => self.lane(value, 0),
            TextureShape::Tex2d => {
                let x = self.lane(value, 0);
                let y = self.lane(value, 1);
                self.compose(self.types.vec2f, vec![x, y])
            }
            TextureShape::Tex3d | TextureShape::Cube => {
                let x = self.lane(value, 0);
                let y = self.lane(value, 1);
                let z = self.lane(value, 2);
                self.compose(self.types.vec3f, vec![x, y, z])
            }
        }
    }

    /// A texel coordinate as the signed integer vector `ld` takes.
    pub(super) fn integer_coordinate(
        &mut self,
        value: Val,
        shape: TextureShape,
    ) -> Handle<Expression> {
        let bits = self.as_kind(value, LaneKind::Uint);
        let signed = self.convert(bits, ScalarKind::Sint);
        match shape {
            TextureShape::Tex1d => self.lane(signed, 0),
            TextureShape::Tex2d => {
                let x = self.lane(signed, 0);
                let y = self.lane(signed, 1);
                self.compose(self.types.vec2i, vec![x, y])
            }
            TextureShape::Tex3d | TextureShape::Cube => {
                let x = self.lane(signed, 0);
                let y = self.lane(signed, 1);
                let z = self.lane(signed, 2);
                self.compose(self.types.vec3i, vec![x, y, z])
            }
        }
    }

    /// A pixel coordinate as the signed integer vector an image store takes.
    pub(super) fn pixel_coordinate(&mut self, value: Val) -> Handle<Expression> {
        let bits = self.as_kind(value, LaneKind::Uint);
        let signed = self.convert(bits, ScalarKind::Sint);
        let x = self.lane(signed, 0);
        let y = self.lane(signed, 1);
        self.compose(self.types.vec2i, vec![x, y])
    }

    /// What a read of texture `register` gave, as four lanes: a depth texture
    /// gives one value, which D3D's single-channel formats return as `(d, 0, 0, 1)`.
    fn texel(&mut self, register: u32, read: Handle<Expression>) -> Handle<Expression> {
        let depth = |texture: &Texture| texture.register == register && texture.depth;
        if !self.module.textures.iter().any(depth) {
            return read;
        }
        let zero = self.literal_f32(0.0);
        let one = self.literal_f32(1.0);
        self.compose(self.types.vec4f, vec![read, zero, zero, one])
    }

    /// The declared shape of texture `register`.
    pub(super) fn texture_shape(&self, register: u32) -> TextureShape {
        self.module
            .textures
            .iter()
            .find(|texture| texture.register == register)
            .map_or(TextureShape::Tex2d, |texture| texture.shape)
    }

    /// `value` with the lanes `mask` does not cover replaced by zero.
    pub(super) fn masked_value(
        &mut self,
        value: Handle<Expression>,
        mask: u8,
    ) -> Handle<Expression> {
        let mut parts = Vec::with_capacity(LANES);
        for lane in 0..LANES {
            if mask & (1 << lane) != 0 {
                parts.push(self.lane(value, lane as u32));
            } else {
                parts.push(self.literal_f32(0.0));
            }
        }
        self.compose(self.types.vec4f, parts)
    }

    /// A value read from a UAV buffer at a word address.
    pub(super) fn buffer_read(&mut self, register: u32, word: &IrExpr) -> Result<Val, ShaderError> {
        let Some(handle) = self.globals.uav_buffer(register) else {
            return Err(ShaderError::Lowering {
                what: format!("UAV buffer u{register} is read but not declared"),
            });
        };
        let global = self.global(handle);
        let array = self.emit(Expression::AccessIndex {
            base: global,
            index: 0,
        });
        let word = self.value(word)?;
        let base = self.scalar_u32(word);
        let mut parts = Vec::with_capacity(LANES);
        for lane in 0..LANES {
            let offset = self.literal_u32(lane as u32);
            let index = self.emit(Expression::Binary {
                op: BinaryOperator::Add,
                left: base,
                right: offset,
            });
            let element = self.emit(Expression::Access { base: array, index });
            parts.push(self.emit(Expression::Load { pointer: element }));
        }
        let bits = self.compose(self.types.vec4u, parts);
        let handle = self.bitcast(bits, ScalarKind::Float);
        Ok(Val {
            handle,
            kind: LaneKind::Float,
        })
    }

    /// `resinfo`/`bufinfo`.
    pub(super) fn info(
        &mut self,
        register: u32,
        kind: InfoKind,
        integer: bool,
    ) -> Result<Val, ShaderError> {
        let Some(handle) = self.globals.texture(register) else {
            return Err(ShaderError::Lowering {
                what: format!("texture t{register} has its size queried but is not declared"),
            });
        };
        let image = self.global(handle);
        let shape = self.texture_shape(register);
        let query = match kind {
            InfoKind::Levels => ImageQuery::NumLevels,
            InfoKind::Dimensions => ImageQuery::Size { level: None },
        };
        let queried = self.emit(Expression::ImageQuery { image, query });
        let bits = if kind == InfoKind::Levels {
            let width = queried;
            let one = self.literal_u32(1);
            self.compose(self.types.vec4u, vec![width, one, one, one])
        } else {
            let width = self.lane(queried, 0);
            let (height, depth) = match shape {
                TextureShape::Tex1d => (self.literal_u32(1), self.literal_u32(1)),
                _ => (self.lane(queried, 1), self.literal_u32(1)),
            };
            let levels = self.emit(Expression::ImageQuery {
                image,
                query: ImageQuery::NumLevels,
            });
            self.compose(self.types.vec4u, vec![width, height, depth, levels])
        };
        if integer {
            // `resinfo_uint` leaves the dimensions as integer bit patterns.
            let handle = self.bitcast(bits, ScalarKind::Float);
            return Ok(Val {
                handle,
                kind: LaneKind::Float,
            });
        }
        let handle = self.convert(bits, ScalarKind::Float);
        Ok(Val {
            handle,
            kind: LaneKind::Float,
        })
    }

    /// A compute system value, as integer bit patterns.
    pub(super) fn thread_id(&mut self, space: ThreadSpace) -> Result<Val, ShaderError> {
        let Some(index) = self
            .builtin_args
            .iter()
            .find(|(declared, _)| *declared == space)
            .map(|(_, index)| *index)
        else {
            return Err(ShaderError::Lowering {
                what: format!("compute builtin {space:?} is read but not declared"),
            });
        };
        let argument = self.argument(index)?;
        let zero = self.literal_u32(0);
        let bits = match space {
            ThreadSpace::FlattenedThreadIdInGroup => {
                self.compose(self.types.vec4u, vec![argument, zero, zero, zero])
            }
            ThreadSpace::ThreadId | ThreadSpace::GroupId | ThreadSpace::ThreadIdInGroup => {
                let x = self.lane(argument, 0);
                let y = self.lane(argument, 1);
                let z = self.lane(argument, 2);
                self.compose(self.types.vec4u, vec![x, y, z, zero])
            }
        };
        let handle = self.bitcast(bits, ScalarKind::Float);
        Ok(Val {
            handle,
            kind: LaneKind::Float,
        })
    }

    /// The float scalar of lane 0.
    pub(super) fn scalar_f32(&mut self, value: Val) -> Handle<Expression> {
        let bits = self.as_kind(value, LaneKind::Float);
        self.lane(bits, 0)
    }
}

impl<'a> Builder<'a> {
    // ── operations ──────────────────────────────────────────────────────────

    /// A component-wise binary operation.
    pub(super) fn binary(&mut self, op: BinOp, lhs: Val, rhs: Val) -> Result<Val, ShaderError> {
        if op.is_comparison() {
            return Ok(self.compare(op, lhs, rhs));
        }
        // `min`/`max` are `Math` functions, not binary operators; everything else
        // is one, possibly after a bitcast into the integer lane space.
        let float_math = match op {
            BinOp::Min => Some(MathFunction::Min),
            BinOp::Max => Some(MathFunction::Max),
            _ => None,
        };
        if let Some(fun) = float_math {
            let left = self.as_float(lhs);
            let right = self.as_float(rhs);
            let handle = self.emit(Expression::Math {
                fun,
                arg: left,
                arg1: Some(right),
                arg2: None,
                arg3: None,
            });
            return Ok(Val {
                handle,
                kind: LaneKind::Float,
            });
        }
        if !op.is_integer() {
            let left = self.as_float(lhs);
            let right = self.as_float(rhs);
            let handle = self.emit(Expression::Binary {
                op: float_operator(op)?,
                left,
                right,
            });
            return Ok(Val {
                handle,
                kind: LaneKind::Float,
            });
        }
        let kind = integer_lane_kind(op);
        let left = self.as_kind(lhs, kind);
        let right = self.as_kind(rhs, kind);
        let handle = match integer_math(op) {
            Some(fun) => self.emit(Expression::Math {
                fun,
                arg: left,
                arg1: Some(right),
                arg2: None,
                arg3: None,
            }),
            None => self.emit(Expression::Binary {
                op: integer_operator(op)?,
                left,
                right,
            }),
        };
        // The result goes back into the IR's float lanes as a bit pattern.
        let handle = self.bitcast(handle, ScalarKind::Float);
        Ok(Val {
            handle,
            kind: LaneKind::Float,
        })
    }

    /// A comparison: `select(cond, all-ones, zero)` as a lane mask.
    pub(super) fn compare(&mut self, op: BinOp, lhs: Val, rhs: Val) -> Val {
        let (kind, operator) = comparison(op);
        let left = self.as_kind(lhs, kind);
        let right = self.as_kind(rhs, kind);
        let condition = self.emit(Expression::Binary {
            op: operator,
            left,
            right,
        });
        let ones = self.splat_u32(u32::MAX);
        let zeros = self.splat_u32(0);
        let mask = self.emit(Expression::Select {
            condition,
            accept: ones,
            reject: zeros,
        });
        let handle = self.bitcast(mask, ScalarKind::Float);
        Val {
            handle,
            kind: LaneKind::Float,
        }
    }

    /// A one-operand operation.
    pub(super) fn unary(&mut self, op: UnOp, value: Val) -> Result<Val, ShaderError> {
        if let Some(fun) = bit_math(op) {
            let bits = self.as_kind(value, LaneKind::Uint);
            let counted = self.emit(Expression::Math {
                fun,
                arg: bits,
                arg1: None,
                arg2: None,
                arg3: None,
            });
            return Ok(Val {
                handle: self.bitcast(counted, ScalarKind::Float),
                kind: LaneKind::Float,
            });
        }
        if let UnOp::F32ToF16 | UnOp::F16ToF32 = op {
            return Ok(self.halves(op == UnOp::F32ToF16, value));
        }
        let value = self.as_float(value);
        if op == UnOp::Negate {
            let handle = self.emit(Expression::Unary {
                op: UnaryOperator::Negate,
                expr: value,
            });
            return Ok(Val {
                handle,
                kind: LaneKind::Float,
            });
        }
        if let UnOp::DerivX | UnOp::DerivY = op {
            let axis = if op == UnOp::DerivX {
                DerivativeAxis::X
            } else {
                DerivativeAxis::Y
            };
            let handle = self.emit(Expression::Derivative {
                axis,
                ctrl: DerivativeControl::None,
                expr: value,
            });
            return Ok(Val {
                handle,
                kind: LaneKind::Float,
            });
        }
        let fun = match op {
            UnOp::Abs => MathFunction::Abs,
            UnOp::Fract => MathFunction::Fract,
            UnOp::Floor => MathFunction::Floor,
            UnOp::RoundNearest => MathFunction::Round,
            UnOp::Ceil => MathFunction::Ceil,
            UnOp::Trunc => MathFunction::Trunc,
            UnOp::Sqrt => MathFunction::Sqrt,
            UnOp::Rsq => MathFunction::InverseSqrt,
            UnOp::Exp2 => MathFunction::Exp2,
            UnOp::Log2 => MathFunction::Log2,
            UnOp::Saturate => MathFunction::Saturate,
            UnOp::Sin => MathFunction::Sin,
            UnOp::Cos => MathFunction::Cos,
            _ => {
                return Err(ShaderError::Lowering {
                    what: "unhandled unary operation".to_string(),
                });
            }
        };
        let handle = self.emit(Expression::Math {
            fun,
            arg: value,
            arg1: None,
            arg2: None,
            arg3: None,
        });
        Ok(Val {
            handle,
            kind: LaneKind::Float,
        })
    }

    /// Each lane to a half in the low bits of an integer, or back.
    fn halves(&mut self, pack: bool, value: Val) -> Val {
        let source = if pack {
            self.as_float(value)
        } else {
            self.as_kind(value, LaneKind::Uint)
        };
        let mut lanes = Vec::with_capacity(LANES);
        for lane in 0..LANES as u32 {
            let lane = self.lane(source, lane);
            let (fun, arg) = if pack {
                let zero = self.literal_f32(0.0);
                let pair = self.compose(self.types.vec2f, vec![lane, zero]);
                (MathFunction::Pack2x16float, pair)
            } else {
                (MathFunction::Unpack2x16float, lane)
            };
            let result = self.emit(Expression::Math {
                fun,
                arg,
                arg1: None,
                arg2: None,
                arg3: None,
            });
            lanes.push(if pack { result } else { self.lane(result, 0) });
        }
        if pack {
            let bits = self.compose(self.types.vec4u, lanes);
            let handle = self.bitcast(bits, ScalarKind::Float);
            return Val {
                handle,
                kind: LaneKind::Float,
            };
        }
        Val {
            handle: self.compose(self.types.vec4f, lanes),
            kind: LaneKind::Float,
        }
    }

    /// A three-operand operation.
    pub(super) fn ternary(
        &mut self,
        op: TerOp,
        a: Val,
        b: Val,
        c: Val,
    ) -> Result<Val, ShaderError> {
        match op {
            TerOp::IMad => {
                let product = self.binary(BinOp::IMul, a, b)?;
                self.binary(BinOp::IAdd, product, c)
            }
            TerOp::Mad => {
                let (first, second, third) = (self.as_float(a), self.as_float(b), self.as_float(c));
                let fused = self.emit(Expression::Math {
                    fun: MathFunction::Fma,
                    arg: first,
                    arg1: Some(second),
                    arg2: Some(third),
                    arg3: None,
                });
                let handle = self.bitcast(fused, ScalarKind::Float);
                Ok(Val {
                    handle,
                    kind: LaneKind::Float,
                })
            }
            TerOp::Select => {
                // `movc`: a non-zero *lane* of the selector picks `b`.
                let selector = self.as_kind(a, LaneKind::Uint);
                let zero = self.splat_u32(0);
                let condition = self.emit(Expression::Binary {
                    op: BinaryOperator::NotEqual,
                    left: selector,
                    right: zero,
                });
                let accept = self.as_float(b);
                let reject = self.as_float(c);
                let handle = self.emit(Expression::Select {
                    condition,
                    accept,
                    reject,
                });
                Ok(Val {
                    handle,
                    kind: LaneKind::Float,
                })
            }
        }
    }

    /// A numeric conversion or a reinterpretation.
    pub(super) fn conversion(&mut self, op: ConvertOp, value: Val) -> Result<Val, ShaderError> {
        let (handle, kind) = match op {
            // `asfloat`/`asuint`: whichever direction the value is not already.
            ConvertOp::Bitcast => {
                if value.kind == LaneKind::Float {
                    (self.bitcast(value.handle, ScalarKind::Uint), LaneKind::Uint)
                } else {
                    (
                        self.bitcast(value.handle, ScalarKind::Float),
                        LaneKind::Float,
                    )
                }
            }
            ConvertOp::FtoI => {
                let source = self.as_float(value);
                (self.convert(source, ScalarKind::Sint), LaneKind::Sint)
            }
            ConvertOp::FtoU => {
                let source = self.as_float(value);
                (self.convert(source, ScalarKind::Uint), LaneKind::Uint)
            }
            ConvertOp::Itof => {
                let source = self.as_kind(value, LaneKind::Sint);
                (self.convert(source, ScalarKind::Float), LaneKind::Float)
            }
            ConvertOp::Utof => {
                let source = self.as_kind(value, LaneKind::Uint);
                (self.convert(source, ScalarKind::Float), LaneKind::Float)
            }
        };
        Ok(Val { handle, kind })
    }
}

/// The Naga function of an operation on the bits of a lane.
const fn bit_math(op: UnOp) -> Option<MathFunction> {
    match op {
        UnOp::CountBits => Some(MathFunction::CountOneBits),
        UnOp::ReverseBits => Some(MathFunction::ReverseBits),
        UnOp::FirstBitLow => Some(MathFunction::FirstTrailingBit),
        UnOp::LeadingZeros => Some(MathFunction::CountLeadingZeros),
        _ => None,
    }
}

/// The Naga operator for a float binary operation.
pub(super) fn float_operator(op: BinOp) -> Result<BinaryOperator, ShaderError> {
    Ok(match op {
        BinOp::Add => BinaryOperator::Add,
        BinOp::Sub => BinaryOperator::Subtract,
        BinOp::Mul => BinaryOperator::Multiply,
        BinOp::Div => BinaryOperator::Divide,
        other => {
            return Err(ShaderError::Lowering {
                what: format!("{other:?} is not a float binary operation"),
            });
        }
    })
}

/// The interpretation integer operations use.
pub(super) const fn integer_lane_kind(op: BinOp) -> LaneKind {
    match op {
        BinOp::IAdd | BinOp::ISub | BinOp::IMul | BinOp::ShrI | BinOp::IMin | BinOp::IMax => {
            LaneKind::Sint
        }
        _ => LaneKind::Uint,
    }
}

/// `min`/`max` go through Naga's `Math` rather than its binary operators.
pub(super) const fn integer_math(op: BinOp) -> Option<MathFunction> {
    match op {
        BinOp::IMin | BinOp::UMin => Some(MathFunction::Min),
        BinOp::IMax | BinOp::UMax => Some(MathFunction::Max),
        _ => None,
    }
}

/// The Naga operator for an integer binary operation.
pub(super) fn integer_operator(op: BinOp) -> Result<BinaryOperator, ShaderError> {
    Ok(match op {
        BinOp::IAdd => BinaryOperator::Add,
        BinOp::ISub => BinaryOperator::Subtract,
        BinOp::IMul => BinaryOperator::Multiply,
        BinOp::UDiv => BinaryOperator::Divide,
        BinOp::URem => BinaryOperator::Modulo,
        BinOp::And => BinaryOperator::And,
        BinOp::Or => BinaryOperator::InclusiveOr,
        BinOp::Xor => BinaryOperator::ExclusiveOr,
        BinOp::Shl => BinaryOperator::ShiftLeft,
        BinOp::ShrI | BinOp::ShrU => BinaryOperator::ShiftRight,
        other => {
            return Err(ShaderError::Lowering {
                what: format!("{other:?} is not an integer binary operation"),
            });
        }
    })
}

/// The interpretation and operator a comparison uses.
pub(super) fn comparison(op: BinOp) -> (LaneKind, BinaryOperator) {
    let (kind, symmetric) = match op {
        BinOp::Eq | BinOp::Ne => (LaneKind::Float, 0),
        BinOp::Lt | BinOp::Ge => (LaneKind::Float, 0),
        BinOp::IEq | BinOp::INe => (LaneKind::Sint, 0),
        BinOp::ILt | BinOp::IGe => (LaneKind::Sint, 0),
        BinOp::ULt | BinOp::UGe => (LaneKind::Uint, 0),
        _ => (LaneKind::Float, 0),
    };
    let operator = match op {
        BinOp::Eq | BinOp::IEq => BinaryOperator::Equal,
        BinOp::Ne | BinOp::INe => BinaryOperator::NotEqual,
        BinOp::Lt | BinOp::ILt | BinOp::ULt => BinaryOperator::Less,
        BinOp::Ge | BinOp::IGe | BinOp::UGe => BinaryOperator::GreaterEqual,
        _ => BinaryOperator::Equal,
    };
    let _ = symmetric;
    (kind, operator)
}
