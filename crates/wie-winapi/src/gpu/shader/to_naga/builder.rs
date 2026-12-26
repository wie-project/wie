//! The entry point: its arguments, its output structure, and the block builder.
//!
//! [`Builder`] owns the function being assembled. Expressions are appended to the
//! function's arena and closed with `Emit` statements in source order, so a value
//! is evaluated where the guest's instruction sat rather than where a later
//! branch would evaluate it.

use naga::{
    Arena, Barrier, BinaryOperator, Binding, Block, BuiltIn, Expression, Function,
    FunctionArgument, FunctionResult, GlobalVariable, Handle, Interpolation, Literal, Scalar,
    ScalarKind, Statement, Type, TypeInner, UniqueArena, VectorSize,
};

use super::super::ir::{AtomicOp, ComputeBuiltins, Dest, IrStmt, LANES, ShaderModule, ThreadSpace};
use super::super::{
    BuiltinSlot, ComponentType, ShaderError, SignatureParam, SignatureSlot, is_clip_distance,
};

use super::double::Helpers;
use super::types::{Globals, Types, align_up, builtin_name, sanitize};

// ── Entry point ──────────────────────────────────────────────────────────────

/// A lowered value: an expression handle plus the interpretation of its lanes.
#[derive(Clone, Copy)]
pub(super) struct Val {
    pub(super) handle: Handle<Expression>,
    pub(super) kind: LaneKind,
}

/// How a value's lanes are to be read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LaneKind {
    Float,
    Uint,
    Sint,
}

impl LaneKind {
    /// The Naga scalar kind these lanes are read as.
    pub(super) const fn scalar(self) -> ScalarKind {
        match self {
            Self::Float => ScalarKind::Float,
            Self::Uint => ScalarKind::Uint,
            Self::Sint => ScalarKind::Sint,
        }
    }
}

/// How many lanes a vector size names.
pub(super) const fn vector_lanes(size: VectorSize) -> u32 {
    match size {
        VectorSize::Bi => 2,
        VectorSize::Tri => 3,
        VectorSize::Quad => 4,
    }
}

/// One member of the entry point's output structure.
pub(super) struct Member {
    pub(super) register: u32,
    pub(super) components: u8,
    pub(super) component: ComponentType,
    pub(super) slot: SignatureSlot,
    pub(super) ty: Handle<Type>,
}

/// Build the entry point: its arguments, its output structure, and its body.
pub(super) fn build_entry_point(
    module: &ShaderModule,
    types: &Types,
    globals: &Globals,
    naga_types: &mut UniqueArena<Type>,
    functions: &mut Arena<Function>,
    stage: naga::ShaderStage,
) -> Result<Function, ShaderError> {
    let mut builder = Builder {
        module,
        types,
        globals,
        naga_types,
        functions,
        soft_float: None,
        stage,
        function: Function::default(),
        emitted: 0,
        returned: false,
        temps: Vec::new(),
        indexable: None,
        outputs: Vec::new(),
        input_args: Vec::new(),
        builtin_args: Vec::new(),
        members: Vec::new(),
        clip_lanes: Vec::new(),
        global_exprs: Vec::new(),
        argument_exprs: Vec::new(),
    };
    builder.function.name = Some("main".to_string());
    builder.declare_arguments()?;
    builder.declare_outputs()?;
    builder.prelude();

    let mut block = Block::new();
    builder.block(&module.body, &mut block)?;
    if !builder.returned {
        let value = builder.compose_result()?;
        builder.flush(&mut block);
        block.push(Statement::Return { value }, naga::Span::UNDEFINED);
    }
    let mut function = std::mem::take(&mut builder.function);
    function.body = block;
    Ok(function)
}

/// Builds one function body, and the output structure it returns.
pub(super) struct Builder<'a> {
    pub(super) module: &'a ShaderModule,
    pub(super) types: &'a Types,
    pub(super) globals: &'a Globals,
    pub(super) naga_types: &'a mut UniqueArena<Type>,
    /// The module's function arena, where the soft-float helpers live.
    pub(super) functions: &'a mut Arena<Function>,
    /// The double helpers, built the first time a double operation needs them.
    pub(super) soft_float: Option<Helpers>,
    pub(super) stage: naga::ShaderStage,
    pub(super) function: Function,
    /// Expressions already covered by an `Emit`.
    pub(super) emitted: usize,
    /// Whether the body already ended with a `Return`.
    pub(super) returned: bool,
    /// One local variable expression per temp register, created on first use.
    pub(super) temps: Vec<Option<Handle<Expression>>>,
    /// The array that holds every `x#`, when the shader declares one.
    pub(super) indexable: Option<Handle<Expression>>,
    /// One local variable expression per output register.
    pub(super) outputs: Vec<(u32, Handle<Expression>)>,
    /// `v#` → argument index.
    pub(super) input_args: Vec<(u32, u32)>,
    /// Compute builtins → argument index.
    pub(super) builtin_args: Vec<(ThreadSpace, u32)>,
    pub(super) members: Vec<Member>,
    /// `(o#, lane)` of each clip distance a vertex shader writes.
    pub(super) clip_lanes: Vec<(u32, u32)>,
    /// `GlobalVariable` expressions, created in the prelude because Naga treats
    /// them as evaluated on entry and refuses to see one inside an `Emit`.
    pub(super) global_exprs: Vec<(Handle<GlobalVariable>, Handle<Expression>)>,
    /// One `FunctionArgument` expression per argument, for the same reason.
    pub(super) argument_exprs: Vec<Handle<Expression>>,
}

impl<'a> Builder<'a> {
    // ── declarations ────────────────────────────────────────────────────────

    /// Declare one argument per input the shader reads and per compute builtin.
    pub(super) fn declare_arguments(&mut self) -> Result<(), ShaderError> {
        let mut seen: Vec<u32> = Vec::new();
        for param in &self.module.inputs {
            if seen.contains(&param.register) {
                continue;
            }
            seen.push(param.register);
            let ty = self.signature_type(&self.varying(param, false))?;
            let flat = param.component.is_integer() || self.module.is_flat_input(param.register);
            let binding = self.signature_binding(param.slot, flat, false);
            let index = self.function.arguments.len() as u32;
            self.function.arguments.push(FunctionArgument {
                name: Some(sanitize(&param.semantic, param.semantic_index)),
                ty,
                binding: Some(binding),
            });
            self.input_args.push((param.register, index));
        }
        // Compute system values: only the ones the body reads are declared.
        let candidates: [(u8, ThreadSpace, BuiltIn, Handle<Type>); 4] = [
            (
                ComputeBuiltins::THREAD_ID,
                ThreadSpace::ThreadId,
                BuiltIn::GlobalInvocationId,
                self.types.vec3u,
            ),
            (
                ComputeBuiltins::GROUP_ID,
                ThreadSpace::GroupId,
                BuiltIn::WorkGroupId,
                self.types.vec3u,
            ),
            (
                ComputeBuiltins::THREAD_ID_IN_GROUP,
                ThreadSpace::ThreadIdInGroup,
                BuiltIn::LocalInvocationId,
                self.types.vec3u,
            ),
            (
                ComputeBuiltins::FLATTENED_THREAD_ID,
                ThreadSpace::FlattenedThreadIdInGroup,
                BuiltIn::LocalInvocationIndex,
                self.types.u32,
            ),
        ];
        for (flag, space, builtin, ty) in candidates {
            if !self.module.builtins.contains(flag) {
                continue;
            }
            let index = self.function.arguments.len() as u32;
            self.function.arguments.push(FunctionArgument {
                name: Some(builtin_name(builtin).to_string()),
                ty,
                binding: Some(Binding::BuiltIn(builtin)),
            });
            self.builtin_args.push((space, index));
        }
        Ok(())
    }

    /// Declare the output structure and its members.
    pub(super) fn declare_outputs(&mut self) -> Result<(), ShaderError> {
        let mut seen: Vec<u32> = Vec::new();
        for param in &self.module.outputs {
            if seen.contains(&param.register) {
                continue;
            }
            seen.push(param.register);
            let param = self.varying(param, true);
            let ty = self.signature_type(&param)?;
            self.members.push(Member {
                register: param.register,
                components: param.components,
                component: param.component,
                slot: param.slot,
                ty,
            });
        }
        if self.stage == naga::ShaderStage::Vertex {
            let mut clip: Vec<_> = self.module.outputs.iter().collect();
            clip.retain(|param| is_clip_distance(&param.semantic));
            clip.sort_by_key(|param| param.semantic_index);
            for param in clip {
                let lanes = (0..4).filter(|lane| param.mask & (1 << lane) != 0);
                self.clip_lanes
                    .extend(lanes.map(|lane| (param.register, lane)));
            }
            // As many as Direct3D and Metal have.
            self.clip_lanes.truncate(8);
        }
        let members = std::mem::take(&mut self.members);
        if members.len() == 1 {
            // A single output needs no structure: Naga accepts a plain result
            // with a binding, and Metal emits the same thing either way.
            let member = members.first().ok_or(ShaderError::Lowering {
                what: "output signature disappeared".to_string(),
            })?;
            self.function.result = Some(FunctionResult {
                ty: member.ty,
                binding: Some(self.signature_binding(
                    member.slot,
                    member.component.is_integer(),
                    true,
                )),
            });
            self.members = members;
            return Ok(());
        }
        if members.is_empty() {
            return Ok(());
        }
        let mut offset = 0u32;
        let mut naga_members = Vec::with_capacity(members.len());
        for member in &members {
            let size = self.type_size(member.ty);
            let align = self.type_alignment(member.ty);
            offset = align_up(offset, align);
            naga_members.push(naga::StructMember {
                name: Some(format!("out{}", member.register)),
                ty: member.ty,
                binding: Some(self.signature_binding(
                    member.slot,
                    member.component.is_integer(),
                    true,
                )),
                offset,
            });
            offset = offset.saturating_add(size);
        }
        if let Some((ty, count)) = self.clip_array() {
            naga_members.push(naga::StructMember {
                name: Some("clip".to_string()),
                ty,
                binding: Some(Binding::BuiltIn(BuiltIn::ClipDistances)),
                offset,
            });
            offset = offset.saturating_add(count.saturating_mul(4));
        }
        let handle = self.naga_types.insert(
            Type {
                name: Some("Output".to_string()),
                inner: TypeInner::Struct {
                    members: naga_members,
                    span: offset,
                },
            },
            naga::Span::UNDEFINED,
        );
        self.function.result = Some(FunctionResult {
            ty: handle,
            binding: None,
        });
        self.members = members;
        Ok(())
    }

    /// The type of the clip distances and their number, if there are any.
    fn clip_array(&mut self) -> Option<(Handle<Type>, u32)> {
        let count = u32::try_from(self.clip_lanes.len()).ok()?;
        let size = naga::ArraySize::Constant(std::num::NonZeroU32::new(count)?);
        let inner = TypeInner::Array {
            base: self.types.f32,
            size,
            stride: 4,
        };
        let ty = self
            .naga_types
            .insert(Type { name: None, inner }, naga::Span::UNDEFINED);
        Some((ty, count))
    }

    /// `param` as it travels between the vertex and the pixel stage.
    ///
    /// The HLSL compilers pack several small values into one register, and each
    /// has a signature entry of its own. The register crosses whole, in the type
    /// of its first entry: both stages list that one, even when the pixel shader
    /// leaves out the rest.
    pub(super) fn varying(&self, param: &SignatureParam, output: bool) -> SignatureParam {
        let mut param = param.clone();
        let crosses = match self.stage {
            naga::ShaderStage::Vertex => output,
            naga::ShaderStage::Fragment => !output,
            _ => false,
        };
        if crosses && matches!(param.slot, SignatureSlot::Location(_)) {
            param.components = 4;
        }
        param
    }

    /// The Naga type a signature parameter gets.
    ///
    /// A vertex input is declared in the type its buffer element delivers
    /// (`buffer`): the D3D11 layer builds the Metal vertex descriptor's
    /// formats from the input layout alone, so a `uint` buffer element must
    /// reach the shader as a `uint` input, and the value is converted to the
    /// signature's declared type in-shader ([`Builder::input_value`]). Every
    /// other parameter keeps its signature type.
    pub(super) fn signature_type(
        &mut self,
        param: &SignatureParam,
    ) -> Result<Handle<Type>, ShaderError> {
        let component = match param.slot {
            SignatureSlot::Location(_) => param.buffer,
            SignatureSlot::BuiltIn(_) => param.component,
        };
        Ok(match param.slot {
            SignatureSlot::Location(_) => match component {
                ComponentType::Uint => match param.components {
                    1 => self.types.u32,
                    2 => self.types.vec2u,
                    3 => self.types.vec3u,
                    _ => self.types.vec4u,
                },
                ComponentType::Sint => match param.components {
                    1 => self.types.i32,
                    2 => self.types.vec2i,
                    3 => self.types.vec3i,
                    _ => self.types.vec4i,
                },
                ComponentType::Float => match param.components {
                    1 => self.types.f32,
                    2 => self.types.vec2f,
                    3 => self.types.vec3f,
                    _ => self.types.vec4f,
                },
            },
            SignatureSlot::BuiltIn(slot) => match slot {
                BuiltinSlot::Position => self.types.vec4f,
                BuiltinSlot::Depth => self.types.f32,
                BuiltinSlot::VertexIndex | BuiltinSlot::InstanceIndex => self.types.u32,
                BuiltinSlot::PrimitiveId => self.types.u32,
                BuiltinSlot::FrontFacing => self.bool_type(),
            },
        })
    }

    /// The binding for one slot; `output` says which side of the stage it is on.
    ///
    /// A `flat` varying is never interpolated, which has to be said.
    pub(super) fn signature_binding(
        &mut self,
        slot: SignatureSlot,
        flat: bool,
        output: bool,
    ) -> Binding {
        let source = output && self.module.dual_source;
        match slot {
            SignatureSlot::Location(location) => Binding::Location {
                location: if source { 0 } else { location },
                // Varyings (vertex outputs, fragment inputs) must name their
                // interpolation; vertex inputs and render targets must not.
                interpolation: if (self.stage == naga::ShaderStage::Vertex && output)
                    || (self.stage == naga::ShaderStage::Fragment && !output)
                {
                    Some(if flat {
                        Interpolation::Flat
                    } else {
                        Interpolation::Perspective
                    })
                } else {
                    None
                },
                sampling: None,
                blend_src: source.then_some(location),
                per_primitive: false,
            },
            SignatureSlot::BuiltIn(builtin) => Binding::BuiltIn(match builtin {
                BuiltinSlot::Position => BuiltIn::Position { invariant: false },
                BuiltinSlot::VertexIndex => BuiltIn::VertexIndex,
                BuiltinSlot::InstanceIndex => BuiltIn::InstanceIndex,
                BuiltinSlot::FrontFacing => BuiltIn::FrontFacing,
                BuiltinSlot::Depth => BuiltIn::FragDepth,
                BuiltinSlot::PrimitiveId => BuiltIn::PrimitiveIndex,
            }),
        }
    }

    /// The bool scalar type, inserted once.
    pub(super) fn bool_type(&mut self) -> Handle<Type> {
        self.naga_types.insert(
            Type {
                name: None,
                inner: TypeInner::Scalar(Scalar {
                    kind: ScalarKind::Bool,
                    width: 1,
                }),
            },
            naga::Span::UNDEFINED,
        )
    }

    /// The byte size of a type this builder created.
    pub(super) fn type_size(&self, ty: Handle<Type>) -> u32 {
        match self.naga_types.get_handle(ty).ok().map(|ty| &ty.inner) {
            Some(TypeInner::Vector { size, scalar }) => {
                vector_lanes(*size) * u32::from(scalar.width)
            }
            Some(TypeInner::Scalar(scalar)) => u32::from(scalar.width),
            _ => 16,
        }
    }

    /// The alignment of a type this builder created.
    pub(super) fn type_alignment(&self, ty: Handle<Type>) -> u32 {
        match self.naga_types.get_handle(ty).ok().map(|ty| &ty.inner) {
            Some(TypeInner::Vector {
                size: VectorSize::Bi,
                ..
            }) => 8,
            Some(TypeInner::Scalar(scalar)) => u32::from(scalar.width),
            _ => 16,
        }
    }

    // ── expression helpers ──────────────────────────────────────────────────

    /// Append an expression.
    pub(super) fn emit(&mut self, expression: Expression) -> Handle<Expression> {
        self.function
            .expressions
            .append(expression, naga::Span::UNDEFINED)
    }

    /// Close the current run of expressions with `Emit` statements.
    ///
    /// Naga's `Emit` marks the expressions evaluated at this point in the block;
    /// every statement this builder pushes is preceded by one covering exactly
    /// the expressions it introduced, which is also what makes a value evaluate
    /// where the guest's instruction sat rather than where a later branch would.
    ///
    /// The exceptions are the expressions Naga puts in scope before the body is
    /// walked (`needs_pre_emit`: literals, constants, variables). An `Emit` that
    /// covers one is rejected as an already visible handle, so the pending region
    /// is cut into the runs between them; those handles need no `Emit`.
    pub(super) fn flush(&mut self, block: &mut Block) {
        let total = self.function.expressions.len();
        if total <= self.emitted {
            return;
        }
        let mut runs: Vec<(Handle<Expression>, Handle<Expression>)> = Vec::new();
        let mut open: Option<(Handle<Expression>, Handle<Expression>)> = None;
        for handle in self.function.expressions.range_from(self.emitted) {
            let pre_emitted = match self.function.expressions.try_get(handle) {
                Ok(expression) => expression.needs_pre_emit(),
                Err(_) => false,
            };
            match (pre_emitted, open) {
                (true, Some(run)) => {
                    runs.push(run);
                    open = None;
                }
                (true, None) => {}
                (false, Some((first, _))) => open = Some((first, handle)),
                (false, None) => open = Some((handle, handle)),
            }
        }
        if let Some(run) = open {
            runs.push(run);
        }
        self.emitted = total;
        for (first, last) in runs {
            block.push(
                Statement::Emit(naga::Range::new_from_bounds(first, last)),
                naga::Span::UNDEFINED,
            );
        }
    }

    pub(super) fn literal_f32(&mut self, value: f32) -> Handle<Expression> {
        self.emit(Expression::Literal(Literal::F32(value)))
    }

    pub(super) fn literal_u32(&mut self, value: u32) -> Handle<Expression> {
        self.emit(Expression::Literal(Literal::U32(value)))
    }

    /// A four-lane constant from one scalar.
    pub(super) fn splat(
        &mut self,
        ty: Handle<Type>,
        value: Handle<Expression>,
    ) -> Handle<Expression> {
        self.emit(Expression::Compose {
            ty,
            components: vec![value; LANES],
        })
    }

    pub(super) fn splat_u32(&mut self, value: u32) -> Handle<Expression> {
        let scalar = self.literal_u32(value);
        self.splat(self.types.vec4u, scalar)
    }

    pub(super) fn compose(
        &mut self,
        ty: Handle<Type>,
        components: Vec<Handle<Expression>>,
    ) -> Handle<Expression> {
        self.emit(Expression::Compose { ty, components })
    }

    /// Lane `index` of a value.
    pub(super) fn lane(&mut self, value: Handle<Expression>, index: u32) -> Handle<Expression> {
        self.emit(Expression::AccessIndex { base: value, index })
    }

    /// `as_type<…>`: the same bits, a different interpretation.
    pub(super) fn bitcast(
        &mut self,
        value: Handle<Expression>,
        kind: ScalarKind,
    ) -> Handle<Expression> {
        self.emit(Expression::As {
            expr: value,
            kind,
            convert: None,
        })
    }

    /// A numeric conversion between scalar kinds.
    pub(super) fn convert(
        &mut self,
        value: Handle<Expression>,
        kind: ScalarKind,
    ) -> Handle<Expression> {
        self.emit(Expression::As {
            expr: value,
            kind,
            convert: Some(4),
        })
    }

    /// The same value, its lanes read as `kind`.
    pub(super) fn as_kind(&mut self, val: Val, kind: LaneKind) -> Handle<Expression> {
        if val.kind == kind {
            return val.handle;
        }
        self.bitcast(val.handle, kind.scalar())
    }

    /// The same value, its lanes read as floats.
    pub(super) fn as_float(&mut self, val: Val) -> Handle<Expression> {
        self.as_kind(val, LaneKind::Float)
    }

    /// `value`, read as an unsigned integer scalar (lane 0).
    pub(super) fn scalar_u32(&mut self, val: Val) -> Handle<Expression> {
        let bits = self.as_kind(val, LaneKind::Uint);
        self.lane(bits, 0)
    }

    /// Create every expression Naga evaluates implicitly — the resource
    /// `GlobalVariable`s, one `LocalVariable` per temp and per output — before
    /// the body starts.
    ///
    /// This is not an optimisation: `Expression::GlobalVariable` and
    /// `Expression::LocalVariable` are in scope for the whole function, and
    /// validation rejects an `Emit` range that covers one ("already in scope").
    /// Creating them up front keeps every `Emit` range over ordinary
    /// value-producing expressions only.
    pub(super) fn prelude(&mut self) {
        for index in 0..self.function.arguments.len() {
            let argument = self.emit(Expression::FunctionArgument(
                u32::try_from(index).unwrap_or(0),
            ));
            self.argument_exprs.push(argument);
        }
        for handle in self.globals.all_handles() {
            let expression = self.emit(Expression::GlobalVariable(handle));
            self.global_exprs.push((handle, expression));
        }
        self.temps = (0..self.module.temps).map(|_| None).collect();
        for register in 0..self.module.temps {
            let pointer = self.make_local(format!("r{register}"), self.types.vec4f);
            if let Some(slot) = self.temps.get_mut(register as usize) {
                *slot = Some(pointer);
            }
        }
        if let Some(rows) = std::num::NonZeroU32::new(self.module.indexable_rows) {
            let array = self.naga_types.insert(
                Type {
                    name: None,
                    inner: TypeInner::Array {
                        base: self.types.vec4f,
                        size: naga::ArraySize::Constant(rows),
                        stride: 16,
                    },
                },
                naga::Span::UNDEFINED,
            );
            self.indexable = Some(self.make_local("x".to_string(), array));
        }
        let members = std::mem::take(&mut self.members);
        for member in &members {
            let pointer = self.make_local(format!("o{}", member.register), self.types.vec4f);
            self.outputs.push((member.register, pointer));
        }
        self.members = members;
        // Everything above is implicitly evaluated, so the first `Emit` starts
        // after it.
        self.emitted = self.function.expressions.len();
    }

    /// One local variable, and the expression that names it.
    pub(super) fn make_local(&mut self, name: String, ty: Handle<Type>) -> Handle<Expression> {
        let local = self.function.local_variables.append(
            naga::LocalVariable {
                name: Some(name),
                ty,
                init: None,
            },
            naga::Span::UNDEFINED,
        );
        self.emit(Expression::LocalVariable(local))
    }

    /// The local variable expression for temp `register`, creating it on first
    /// use.
    pub(super) fn temp_pointer(&mut self, register: u32) -> Handle<Expression> {
        let index = register as usize;
        if index >= self.temps.len() {
            self.temps.resize(index.saturating_add(1), None);
        }
        if let Some(Some(existing)) = self.temps.get(index) {
            return *existing;
        }
        let expression = self.make_local(format!("r{register}"), self.types.vec4f);
        if let Some(slot) = self.temps.get_mut(index) {
            *slot = Some(expression);
        }
        expression
    }

    /// The local variable expression for output `register`, creating it on first
    /// use.
    pub(super) fn output_pointer(&mut self, register: u32) -> Handle<Expression> {
        if let Some((_, existing)) = self
            .outputs
            .iter()
            .find(|(declared, _)| *declared == register)
        {
            return *existing;
        }
        let expression = self.make_local(format!("o{register}"), self.types.vec4f);
        self.outputs.push((register, expression));
        expression
    }

    /// The prelude expression for argument `index`.
    pub(super) fn argument(&mut self, index: u32) -> Result<Handle<Expression>, ShaderError> {
        usize::try_from(index)
            .ok()
            .and_then(|index| self.argument_exprs.get(index).copied())
            .ok_or_else(|| ShaderError::Lowering {
                what: format!("argument {index} has no prelude expression"),
            })
    }

    /// The prelude expression for a resource.
    pub(super) fn global(&mut self, handle: Handle<GlobalVariable>) -> Handle<Expression> {
        if let Some((_, expression)) = self
            .global_exprs
            .iter()
            .find(|(declared, _)| *declared == handle)
        {
            return *expression;
        }
        // Every resource is declared before the body, so this is unreachable; a
        // fresh expression keeps a mis-planned module valid rather than panicking.
        let expression = self.emit(Expression::GlobalVariable(handle));
        self.global_exprs.push((handle, expression));
        expression
    }
}

/// Round `value` up to a multiple of `align`.
impl<'a> Builder<'a> {
    // ── statements ──────────────────────────────────────────────────────────

    /// Lower a list of statements into `block`.
    pub(super) fn block(
        &mut self,
        statements: &[IrStmt],
        block: &mut Block,
    ) -> Result<(), ShaderError> {
        for statement in statements {
            self.statement(statement, block)?;
        }
        Ok(())
    }

    /// Lower one statement.
    pub(super) fn statement(
        &mut self,
        statement: &IrStmt,
        block: &mut Block,
    ) -> Result<(), ShaderError> {
        match statement {
            IrStmt::Write { dest, mask, value } => {
                // A double operation is a call, which needs a block to sit in,
                // so it is lowered here rather than through `value`.
                let loaded = if matches!(value, super::super::ir::IrExpr::Double { .. }) {
                    self.double_operation(value, block)?
                } else {
                    self.value(value)?
                };
                let bits = self.as_float(loaded);
                let Some(pointer) = self.destination_pointer(dest)? else {
                    return Ok(());
                };
                self.store_masked(pointer, *mask, bits, block);
            }
            IrStmt::If {
                test,
                then_body,
                else_body,
            } => {
                let condition = self.condition(test)?;
                self.flush(block);
                let mut accept = Block::new();
                self.block(then_body, &mut accept)?;
                let mut reject = Block::new();
                self.block(else_body, &mut reject)?;
                block.push(
                    Statement::If {
                        condition,
                        accept,
                        reject,
                    },
                    naga::Span::UNDEFINED,
                );
            }
            IrStmt::Loop { body } => {
                self.flush(block);
                let mut loop_body = Block::new();
                self.block(body, &mut loop_body)?;
                block.push(
                    Statement::Loop {
                        body: loop_body,
                        continuing: Block::new(),
                        break_if: None,
                    },
                    naga::Span::UNDEFINED,
                );
            }
            IrStmt::Switch { selector, cases } => {
                let selector = self.switch_selector(selector)?;
                self.flush(block);
                let mut naga_cases = Vec::with_capacity(cases.len().saturating_add(1));
                let mut has_default = false;
                for (index, case) in cases.iter().enumerate() {
                    let mut body = Block::new();
                    self.block(&case.body, &mut body)?;
                    let value = match case.value {
                        Some(value) => naga::SwitchValue::U32(value),
                        None => {
                            has_default = true;
                            naga::SwitchValue::Default
                        }
                    };
                    // A DXBC arm runs into the next one unless it breaks, which
                    // is C's fall-through. Naga rejects a falling last arm, so
                    // that one is closed whatever its body does.
                    let last = index.saturating_add(1) == cases.len();
                    let fall_through = !last && !ends_control_flow(&case.body);
                    naga_cases.push(naga::SwitchCase {
                        value,
                        body,
                        fall_through,
                    });
                }
                if !has_default {
                    // Naga requires a default arm; an empty one is what a
                    // selector that matches no label must do.
                    naga_cases.push(naga::SwitchCase {
                        value: naga::SwitchValue::Default,
                        body: Block::new(),
                        fall_through: false,
                    });
                }
                block.push(
                    Statement::Switch {
                        selector,
                        cases: naga_cases,
                    },
                    naga::Span::UNDEFINED,
                );
            }
            IrStmt::Atomic { .. } => self.atomic(statement, block)?,
            IrStmt::Break => {
                self.flush(block);
                block.push(Statement::Break, naga::Span::UNDEFINED);
            }
            IrStmt::Continue => {
                self.flush(block);
                block.push(Statement::Continue, naga::Span::UNDEFINED);
            }
            IrStmt::Discard => {
                self.flush(block);
                block.push(Statement::Kill, naga::Span::UNDEFINED);
            }
            IrStmt::Barrier => {
                self.flush(block);
                // A thread-group barrier that orders both execution and the
                // UAV writes the group made visible to each other.
                block.push(
                    Statement::ControlBarrier(Barrier::WORK_GROUP | Barrier::STORAGE),
                    naga::Span::UNDEFINED,
                );
            }
            IrStmt::StoreTexture {
                register,
                coord,
                mask,
                value,
            } => {
                let Some(handle) = self
                    .globals
                    .uav_textures
                    .iter()
                    .find(|(declared, _, _)| declared == register)
                    .map(|(_, _, handle)| *handle)
                else {
                    return Err(ShaderError::Lowering {
                        what: format!("typed UAV u{register} is stored but not declared"),
                    });
                };
                let image = self.global(handle);
                let coord = self.value(coord)?;
                let coordinate = self.pixel_coordinate(coord);
                let value = self.value(value)?;
                let bits = self.as_float(value);
                let stored = self.masked_value(bits, *mask);
                self.flush(block);
                block.push(
                    Statement::ImageStore {
                        image,
                        coordinate,
                        array_index: None,
                        value: stored,
                    },
                    naga::Span::UNDEFINED,
                );
            }
            IrStmt::StoreBuffer {
                register,
                word,
                mask,
                value,
            } => {
                let Some(pointer) = self
                    .globals
                    .uav_buffer(*register)
                    .map(|handle| self.global(handle))
                else {
                    return Err(ShaderError::Lowering {
                        what: format!("UAV buffer u{register} is stored but not declared"),
                    });
                };
                let array = self.emit(Expression::AccessIndex {
                    base: pointer,
                    index: 0,
                });
                let value = self.value(value)?;
                let bits = self.as_kind(value, LaneKind::Uint);
                let word = self.value(word)?;
                let base = self.scalar_u32(word);
                let mut stores = Vec::new();
                for lane in 0..LANES {
                    if mask & (1 << lane) == 0 {
                        continue;
                    }
                    let offset = self.literal_u32(lane as u32);
                    let index = self.emit(Expression::Binary {
                        op: BinaryOperator::Add,
                        left: base,
                        right: offset,
                    });
                    let element = self.emit(Expression::Access { base: array, index });
                    let lane_value = self.lane(bits, lane as u32);
                    stores.push(Statement::Store {
                        pointer: element,
                        value: lane_value,
                    });
                }
                self.flush(block);
                for store in stores {
                    block.push(store, naga::Span::UNDEFINED);
                }
            }
            IrStmt::Emit | IrStmt::Cut => {
                // A geometry shader never reaches the Naga lowering as one: the
                // D3D11 layer runs it through the pre-pass, which turns both
                // statements into buffer stores first. Landing here means a
                // geometry module was handed to a stage Metal cannot run.
                return Err(ShaderError::Unsupported {
                    what: "`emit`/`cut` outside the geometry pre-pass".to_string(),
                });
            }
            IrStmt::Return => {
                // The result is built first: its expressions have to be covered
                // by the `Emit` that precedes the `Return`.
                let value = self.compose_result()?;
                self.flush(block);
                block.push(Statement::Return { value }, naga::Span::UNDEFINED);
                self.returned = true;
            }
        }
        Ok(())
    }

    /// Store `value` into `pointer`, keeping the lanes `mask` does not cover.
    pub(super) fn store_masked(
        &mut self,
        pointer: Handle<Expression>,
        mask: u8,
        value: Handle<Expression>,
        block: &mut Block,
    ) {
        if mask & 0xF == 0xF {
            self.flush(block);
            block.push(Statement::Store { pointer, value }, naga::Span::UNDEFINED);
            return;
        }
        let current = self.emit(Expression::Load { pointer });
        let mut parts = Vec::with_capacity(LANES);
        for lane in 0..LANES {
            let component = if mask & (1 << lane) != 0 {
                self.lane(value, lane as u32)
            } else {
                self.lane(current, lane as u32)
            };
            parts.push(component);
        }
        let composed = self.compose(self.types.vec4f, parts);
        self.flush(block);
        block.push(
            Statement::Store {
                pointer,
                value: composed,
            },
            naga::Span::UNDEFINED,
        );
    }

    /// A flow-control condition as a `bool` scalar.
    pub(super) fn condition(
        &mut self,
        test: &super::super::ir::Condition,
    ) -> Result<Handle<Expression>, ShaderError> {
        let value = self.value(&test.value)?;
        let bits = self.as_kind(value, LaneKind::Uint);
        let lane = self.lane(bits, 0);
        let zero = self.literal_u32(0);
        let op = if test.nonzero {
            BinaryOperator::NotEqual
        } else {
            BinaryOperator::Equal
        };
        Ok(self.emit(Expression::Binary {
            op,
            left: lane,
            right: zero,
        }))
    }

    /// The scalar a `switch` selects on: DXBC tests one 32-bit integer
    /// component, `x` of the selector.
    pub(super) fn switch_selector(
        &mut self,
        selector: &super::super::ir::IrExpr,
    ) -> Result<Handle<Expression>, ShaderError> {
        let value = self.value(selector)?;
        let bits = self.as_kind(value, LaneKind::Uint);
        Ok(self.lane(bits, 0))
    }

    /// Lower a UAV read-modify-write to Naga's `Atomic` statement.
    ///
    /// The atomic view of the buffer is picked by interpretation: `imin`/`imax`
    /// need the `i32` view for the ordering to be signed, and every other
    /// operation uses the `u32` one. When a register only ever needs one view,
    /// the other falls back to it, which is the same bits.
    pub(super) fn atomic(
        &mut self,
        statement: &IrStmt,
        block: &mut Block,
    ) -> Result<(), ShaderError> {
        let IrStmt::Atomic {
            register,
            word,
            op,
            value,
            compare,
            result,
        } = statement
        else {
            return Err(ShaderError::Lowering {
                what: "atomic lowering was handed a statement that is not an atomic".to_string(),
            });
        };
        let (register, op, result) = (*register, *op, result.clone());
        let signed = op.is_signed();
        let handle = match self.globals.uav_atomic(register, 0, signed) {
            Some(handle) => handle,
            None => self
                .globals
                .uav_atomic(register, 0, !signed)
                .ok_or_else(|| ShaderError::Lowering {
                    what: format!("UAV u{register} has no atomic view"),
                })?,
        };
        let kind = if signed {
            LaneKind::Sint
        } else {
            LaneKind::Uint
        };
        let global = self.global(handle);
        let array = self.emit(Expression::AccessIndex {
            base: global,
            index: 0,
        });
        let word = self.value(word)?;
        let index = self.scalar_u32(word);
        let pointer = self.emit(Expression::Access { base: array, index });
        let operand = self.value(value)?;
        let bits = self.as_kind(operand, kind);
        let operand = self.lane(bits, 0);
        let comparison = match compare {
            Some(compare) => {
                let value = self.value(compare)?;
                let bits = self.as_kind(value, kind);
                Some(self.lane(bits, 0))
            }
            None => None,
        };
        let fun = match op {
            AtomicOp::Add => naga::AtomicFunction::Add,
            AtomicOp::And => naga::AtomicFunction::And,
            AtomicOp::Or => naga::AtomicFunction::InclusiveOr,
            AtomicOp::Xor => naga::AtomicFunction::ExclusiveOr,
            AtomicOp::IMin | AtomicOp::UMin => naga::AtomicFunction::Min,
            AtomicOp::IMax | AtomicOp::UMax => naga::AtomicFunction::Max,
            AtomicOp::Exchange => naga::AtomicFunction::Exchange { compare: None },
            AtomicOp::CompareExchange => naga::AtomicFunction::Exchange {
                compare: comparison,
            },
        };
        if result.is_none() && op == AtomicOp::Exchange {
            return Err(ShaderError::Lowering {
                what: format!("{} without a destination register", op.name()),
            });
        }
        let scalar = if signed {
            self.types.i32
        } else {
            self.types.u32
        };
        self.flush(block);
        let atomic_result = result.as_ref().map(|_| {
            let ty = if op == AtomicOp::CompareExchange {
                self.compare_exchange_type(scalar)
            } else {
                scalar
            };
            self.emit(Expression::AtomicResult {
                ty,
                comparison: op == AtomicOp::CompareExchange,
            })
        });
        // An `AtomicResult` is evaluated by its statement, so it must not fall
        // inside an `Emit` range.
        self.emitted = self.function.expressions.len();
        block.push(
            Statement::Atomic {
                pointer,
                fun,
                value: operand,
                result: atomic_result,
            },
            naga::Span::UNDEFINED,
        );
        let Some((dest, mask)) = result else {
            return Ok(());
        };
        let Some(atomic_result) = atomic_result else {
            return Ok(());
        };
        // A compare-exchange hands back its `old_value` member; every other
        // atomic's result is the pre-operation value itself.
        let old = if op == AtomicOp::CompareExchange {
            self.emit(Expression::AccessIndex {
                base: atomic_result,
                index: 0,
            })
        } else {
            atomic_result
        };
        let old = self.bitcast(old, ScalarKind::Uint);
        let lanes = self.splat(self.types.vec4u, old);
        let value = self.bitcast(lanes, ScalarKind::Float);
        let Some(pointer) = self.destination_pointer(&dest)? else {
            return Ok(());
        };
        self.store_masked(pointer, mask, value, block);
        Ok(())
    }

    /// The pointer a write target resolves to.
    ///
    /// `None` for a destination this lowering does not own: a computed output
    /// register is a hull patch-constant construct, and the tessellation
    /// pre-pass rewrites those into buffer stores before a module reaches Naga.
    fn destination_pointer(
        &mut self,
        dest: &Dest,
    ) -> Result<Option<Handle<Expression>>, ShaderError> {
        Ok(Some(match dest {
            Dest::Temp(register) => self.temp_pointer(*register),
            Dest::Output(register) => self.output_pointer(*register),
            Dest::IndexableTemp { row } => self.indexable_pointer(row)?,
            Dest::OutputIndexed { .. } => return Ok(None),
        }))
    }

    /// The struct a compare-exchange result has, as Naga spells it: an
    /// `old_value` member of the storage's scalar type and an `exchanged` flag.
    pub(super) fn compare_exchange_type(&mut self, scalar: Handle<Type>) -> Handle<Type> {
        let bool_ty = self.bool_type();
        let span = naga::Span::UNDEFINED;
        self.naga_types.insert(
            Type {
                name: Some("atomic_compare_exchange_result".to_string()),
                inner: TypeInner::Struct {
                    members: vec![
                        naga::StructMember {
                            name: Some("old_value".to_string()),
                            ty: scalar,
                            binding: None,
                            offset: 0,
                        },
                        naga::StructMember {
                            name: Some("exchanged".to_string()),
                            ty: bool_ty,
                            binding: None,
                            offset: 4,
                        },
                    ],
                    span: 8,
                },
            },
            span,
        )
    }

    /// Assemble the entry point's result from the output accumulators.
    pub(super) fn compose_result(&mut self) -> Result<Option<Handle<Expression>>, ShaderError> {
        let Some(result) = self.function.result.clone() else {
            return Ok(None);
        };
        let members = std::mem::take(&mut self.members);
        let mut values = Vec::with_capacity(members.len());
        for member in &members {
            let value = self.output_value(member.register);
            // The output locals hold the IR's float lanes; an integer output
            // carries its bits back out the same way it carried them in.
            let value = match member.component {
                ComponentType::Uint => self.bitcast(value, ScalarKind::Uint),
                ComponentType::Sint => self.bitcast(value, ScalarKind::Sint),
                ComponentType::Float => value,
            };
            let narrowed = self.narrow(value, member.components, member.ty);
            values.push(narrowed);
        }
        self.members = members;
        if self.members.len() <= 1 {
            return Ok(values.into_iter().next());
        }
        if let Some((ty, _)) = self.clip_array() {
            let mut distances = Vec::new();
            for (register, lane) in self.clip_lanes.clone() {
                let value = self.output_value(register);
                distances.push(self.lane(value, lane));
            }
            values.push(self.compose(ty, distances));
        }
        let composed = self.compose(result.ty, values);
        Ok(Some(composed))
    }

    /// The four-lane value of an output register, zero when the shader never
    /// wrote it.
    pub(super) fn output_value(&mut self, register: u32) -> Handle<Expression> {
        match self
            .outputs
            .iter()
            .find(|(declared, _)| *declared == register)
            .map(|(_, pointer)| *pointer)
        {
            Some(pointer) => self.emit(Expression::Load { pointer }),
            None => self.emit(Expression::ZeroValue(self.types.vec4f)),
        }
    }

    /// Trim a four-lane value to the lanes a signature declared.
    pub(super) fn narrow(
        &mut self,
        value: Handle<Expression>,
        components: u8,
        ty: Handle<Type>,
    ) -> Handle<Expression> {
        match components {
            1 => self.lane(value, 0),
            2 | 3 => {
                let lanes = (0..u32::from(components)).map(|lane| self.lane(value, lane));
                let parts: Vec<_> = lanes.collect();
                self.compose(ty, parts)
            }
            _ => value,
        }
    }
}

/// Whether a block's statements always leave the enclosing `switch` arm.
///
/// A DXBC arm falls through into the next one unless it ends in `break` (or
/// leaves the shader outright, which makes the fall-through unreachable).
fn ends_control_flow(body: &[IrStmt]) -> bool {
    matches!(body.last(), Some(IrStmt::Break | IrStmt::Return))
}
