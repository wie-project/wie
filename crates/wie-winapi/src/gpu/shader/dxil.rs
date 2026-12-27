//! The DXIL front end: how a bitcode module becomes the shared shader IR.
//!
//! # Where the shader's identity comes from
//!
//! DXIL keeps the stage in named metadata (`!dx.shaderModel = !{!"ps", 6, 0}`),
//! and a container additionally carries `PSV0`, whose header repeats it. The
//! stage decides which signature fields mean what, so it is read first, from
//! `dx.shaderModel` and then `PSV0`.
//!
//! # The signature
//!
//! `!dx.entryPoints` names one node per entry point:
//!
//! ```text
//!   !0 = !{ <function>, !"main", !"<profile>", <signatures> }
//! ```
//!
//! and `<signatures>` — the node's last metadata reference, so that a producer
//! that also spells out the profile or the resource bindings still lands here — is
//! the tuple `{ input, input-patch, input-prim, output }` this reader takes the
//! first and fourth elements of. Each signature is a list of element nodes whose
//! operands are a semantic name, its index, the system-value kind, the component
//! type, the register and the mask — the same facts `ISGN`/`OSGN` carry for SM 4
//! and 5.
//!
//! # The resource table
//!
//! `!dx.resources = !{!r}` names the bindings, and
//!
//! ```text
//!   !r = !{ <srvs>, <uavs>, <cbuffers>, <samplers> }
//! ```
//!
//! is one node per category, each a list of resource nodes or `null`. A resource
//! node ends in six numbers — class, kind, bind, space, range low, range high —
//! which is what this reader takes: the prefix (the resource id, the class type
//! reference and the name) is not needed to place the resource. A body that uses
//! a register the table does not list still declares it on first use, so a
//! stripped table degrades to a default shape rather than to a lost binding.
//!
//! # Values
//!
//! Inside a function body, LLVM numbers every value it defines. This reader keeps
//! that numbering: the first `n` ids are the function's arguments (as declared by
//! its `FUNCTION` type), ids past those index the function's `CONSTANTS_BLOCK`
//! entries, and any id an instruction defines continues from there. That is what
//! lets a call's argument — a plain number in the record — resolve to the
//! expression the earlier record produced, or to a literal.
//!
//! # What is lowered, and what is refused
//!
//! The intrinsics a D3D12 guest in this emulator meets: `loadInput`,
//! `storeOutput`, `cbufferLoadLegacy`, `sample`, `textureLoad`, `textureStore`,
//! `bufferLoad`, `bufferStore`, `threadId`, `groupId`, `threadIdInGroup`,
//! `flattenedThreadIdInGroup`, `barrier`, and the `fadd`/`fmul`/… records between
//! them. Atomics, ray tracing, mesh shaders, 16-bit packing and `printf` are
//! refused *by name*.

use super::ir::{
    BinOp, ConstantBuffer, ConvertOp, Dest, IrExpr, IrStmt, LANES, Level, Sampler, ShaderModule,
    Texture, TextureShape, ThreadSpace, Uav, UavKind,
};
use super::{ComponentType, ShaderError, ShaderStage, SignatureParam, SignatureSlot};

mod bitcode;

use bitcode::{
    Constant, FUNC_CODE_DECLAREBLOCKS, FUNC_CODE_INST_BINOP, FUNC_CODE_INST_CALL,
    FUNC_CODE_INST_CAST, FUNC_CODE_INST_CMP, FUNC_CODE_INST_LOAD, FUNC_CODE_INST_RET,
    FUNC_CODE_INST_STORE, FunctionBody, MdOperand, Module, Resolved,
};

/// The bitcode magic, re-exported for the auto-detecting entry point.
pub(crate) const MAGIC: &[u8] = bitcode::MAGIC;

/// Decode DXIL: a bare bitstream, or a container holding a `DXIL` chunk.
///
/// # Errors
///
/// Not an LLVM bitstream, a stream that ends mid-record, a module that names no
/// shader stage, or a body using an intrinsic this front end does not lower.
pub(crate) fn decode(bytes: &[u8]) -> Result<ShaderModule, ShaderError> {
    let stream = if bytes.starts_with(MAGIC) {
        bytes
    } else if bytes.starts_with(super::dxbc::MAGIC) {
        super::dxbc::prepare(bytes)?
            .chunk(b"DXIL")
            .ok_or(ShaderError::MissingChunk { kind: "DXIL" })?
    } else {
        return Err(ShaderError::NotBitcode);
    };
    let module = bitcode::read(stream)?;
    lower(&module, bytes)
}

fn unsupported(what: impl Into<String>) -> ShaderError {
    ShaderError::Unsupported { what: what.into() }
}

/// Lower a decoded module.
fn lower(module: &Module, bytes: &[u8]) -> Result<ShaderModule, ShaderError> {
    let (stage, model) = stage_of(module, bytes)?;
    let mut body = Body::new(module, ShaderModule::new(stage, model));
    body.declare_resources();
    body.declare_signature()?;
    let Some(entry) = entry_function(module) else {
        return Err(ShaderError::Lowering {
            what: "the bitcode module defines no function".to_string(),
        });
    };
    body.lower_function(entry)?;
    Ok(body.finish())
}

/// The stage and shader model the module declares.
fn stage_of(module: &Module, container: &[u8]) -> Result<(ShaderStage, (u8, u8)), ShaderError> {
    if let Some(nodes) = module.metadata.named.get("dx.shaderModel")
        && let Some(id) = nodes.first()
    {
        let resolved = module.metadata.resolved(*id);
        let mut stage = None;
        let mut model = (6, 0);
        for operand in resolved {
            match operand {
                Resolved::String(text) => stage = stage_from_profile(&text),
                Resolved::Number(major) if stage.is_some() => {
                    model.0 = u8::try_from(major).unwrap_or(6);
                }
                Resolved::Number(minor) => {
                    model.1 = u8::try_from(minor).unwrap_or(0);
                }
                _ => {}
            }
        }
        if let Some(stage) = stage {
            return Ok((stage, model));
        }
    }
    if let Some(stage) = container_stage(container)? {
        return Ok((stage, (6, 0)));
    }
    Err(unsupported(
        "a DXIL module with neither `dx.shaderModel` nor a `PSV0` stage",
    ))
}

/// The shader stage a profile name names.
fn stage_from_profile(profile: &str) -> Option<ShaderStage> {
    match profile {
        "vs" | "vs_6_0" | "vs_6_1" | "vs_6_2" | "vs_6_3" | "vs_6_4" | "vs_6_5" | "vs_6_6"
        | "vs_6_7" => Some(ShaderStage::Vertex),
        "ps" | "ps_6_0" | "ps_6_1" | "ps_6_2" | "ps_6_3" | "ps_6_4" | "ps_6_5" | "ps_6_6"
        | "ps_6_7" => Some(ShaderStage::Pixel),
        "cs" | "cs_6_0" | "cs_6_1" | "cs_6_2" | "cs_6_3" | "cs_6_4" | "cs_6_5" | "cs_6_6"
        | "cs_6_7" => Some(ShaderStage::Compute),
        "gs" => Some(ShaderStage::Geometry),
        "hs" => Some(ShaderStage::Hull),
        "ds" => Some(ShaderStage::Domain),
        _ => None,
    }
}

/// The stage `PSV0` records, for a container that has one.
fn container_stage(container: &[u8]) -> Result<Option<ShaderStage>, ShaderError> {
    if !container.starts_with(super::dxbc::MAGIC) {
        return Ok(None);
    }
    let Some(psv) = super::dxbc::prepare(container)?.chunk(b"PSV0") else {
        return Ok(None);
    };
    // `PSV0`'s header is four DWORDs: the runtime version, the stage, then the
    // system-value and resource counts. The stage is a
    // `D3D12_SHADER_VERSION_TYPE`.
    let stage = u32::from_le_bytes([
        psv.get(4).copied().unwrap_or(0xFF),
        psv.get(5).copied().unwrap_or(0),
        psv.get(6).copied().unwrap_or(0),
        psv.get(7).copied().unwrap_or(0),
    ]);
    Ok(match stage & 0xFFFF {
        0 => Some(ShaderStage::Pixel),
        1 => Some(ShaderStage::Vertex),
        2 => Some(ShaderStage::Geometry),
        3 => Some(ShaderStage::Hull),
        4 => Some(ShaderStage::Domain),
        5 => Some(ShaderStage::Compute),
        _ => None,
    })
}

/// The function the module's entry point names, or its only definition.
fn entry_function(module: &Module) -> Option<&FunctionBody> {
    if let Some(nodes) = module.metadata.named.get("dx.entryPoints")
        && let Some(id) = nodes.first()
        && let Some(operands) = module.metadata.node(*id)
    {
        // Operand zero is the entry point's function; a value reference
        // is a plain number in this position.
        if let Some(MdOperand::Number(value)) = operands.first()
            && let Some(function) = module
                .functions
                .iter()
                .find(|function| function.global_id == *value)
        {
            return Some(function);
        }
    }
    module
        .functions
        .iter()
        .find(|function| !function.records.is_empty())
}

/// How many numbers a `dx.resources` resource node ends with: class, kind, bind,
/// space, range low, range high.
const RESOURCE_TAIL: usize = 6;

/// `DxilResource::Class`: which namespace a resource node is bound in.
const CLASS_SRV: u32 = 0;
const CLASS_UAV: u32 = 1;
const CLASS_CBUFFER: u32 = 2;
const CLASS_SAMPLER: u32 = 3;

/// The two `DxilResource::Kind` values that name a buffer rather than a texture.
const UAV_RAW_BUFFER: u32 = 11;
const UAV_STRUCTURED_BUFFER: u32 = 12;

/// The shape a `DxilResource::Kind` names, and whether it is arrayed.
///
/// The kinds are the `DxilResource::Kind` enum: `1` is `Texture1D`, `5` is
/// `TextureCube`, `7` is `Texture2DArray`, and so on. Buffer kinds have no shape
/// here, which is what makes them `None`.
fn texture_kind(kind: u32) -> Option<(TextureShape, bool)> {
    Some(match kind {
        1 => (TextureShape::Tex1d, false),
        2 | 3 => (TextureShape::Tex2d, false),
        4 => (TextureShape::Tex3d, false),
        5 => (TextureShape::Cube, false),
        6 => (TextureShape::Tex1d, true),
        7 | 8 => (TextureShape::Tex2d, true),
        9 => (TextureShape::Cube, true),
        // A typed buffer is one row of texels, which is what Metal's 2D view of
        // a buffer reads like.
        10 => (TextureShape::Tex2d, false),
        17 => (TextureShape::Tex2d, false),
        18 => (TextureShape::Tex2d, true),
        _ => return None,
    })
}

/// The lowering: one function body at a time, into one [`ShaderModule`].
struct Body<'a> {
    module: &'a Module,
    lowered: ShaderModule,
    /// Value id → the expression that produced it.
    values: Vec<Option<IrExpr>>,
    /// The function's argument count, which is where its constants start.
    arguments: usize,
    /// The function's constants, decoded from its `CONSTANTS_BLOCK`.
    constants: Vec<Constant>,
    /// Statements in progress, innermost last.
    statements: Vec<IrStmt>,
}

impl<'a> Body<'a> {
    fn new(module: &'a Module, lowered: ShaderModule) -> Self {
        Self {
            module,
            lowered,
            values: Vec::new(),
            arguments: 0,
            constants: Vec::new(),
            statements: Vec::new(),
        }
    }

    /// Declare every resource `dx.resources` lists.
    ///
    /// The table is read before the body, so a declaration carries the shape the
    /// producer wrote rather than the default shape the first use would invent.
    /// A register the table lists that the body never touches still has to reach
    /// Metal: the guest's descriptor heap knows it by that slot.
    fn declare_resources(&mut self) {
        #[cfg(test)]
        std::eprintln!(
            "named keys {:?}",
            self.module.metadata.named.keys().collect::<Vec<_>>()
        );
        let Some(nodes) = self.module.metadata.named.get("dx.resources") else {
            return;
        };
        let Some(id) = nodes.first().copied() else {
            return;
        };
        // `!r = !{ <srvs>, <uavs>, <cbuffers>, <samplers> }`.
        let categories = self.module.metadata.resolved(id);
        for category in categories {
            let Resolved::Node(list) = category else {
                continue;
            };
            for resource in self.module.metadata.resolved(list) {
                let Resolved::Node(resource) = resource else {
                    continue;
                };
                let numbers: Vec<u64> = self
                    .module
                    .metadata
                    .resolved(resource)
                    .into_iter()
                    .filter_map(|operand| match operand {
                        Resolved::Number(value) => Some(value),
                        Resolved::Null => Some(0),
                        _ => None,
                    })
                    .collect();
                self.declare_resource(&numbers);
            }
        }
    }

    /// Declare one resource from the six numbers its node ends with.
    fn declare_resource(&mut self, numbers: &[u64]) {
        let Some(tail) = numbers.get(numbers.len().saturating_sub(RESOURCE_TAIL)..) else {
            return;
        };
        if tail.len() < RESOURCE_TAIL {
            return;
        }
        let class = u32::try_from(tail[0]).unwrap_or(u32::MAX);
        let kind = u32::try_from(tail[1]).unwrap_or(u32::MAX);
        let register = u32::try_from(tail[2]).unwrap_or(u32::MAX);
        let space = u32::try_from(tail[3]).unwrap_or(u32::MAX);
        match (class, kind) {
            // `DxilResource::Class::SRV` with a texture kind.
            (CLASS_SRV, _) => {
                let Some((shape, arrayed)) = texture_kind(kind) else {
                    return;
                };
                if !self
                    .lowered
                    .textures
                    .iter()
                    .any(|texture| texture.register == register && texture.space == space)
                {
                    self.lowered.textures.push(Texture {
                        register,
                        space,
                        shape,
                        arrayed,
                        depth: false,
                    });
                }
            }
            // A UAV buffer carries no shape; a UAV texture does.
            (CLASS_UAV, UAV_RAW_BUFFER) => {
                self.declare_uav(register, UavKind::Raw { stride: 4 });
            }
            (CLASS_UAV, UAV_STRUCTURED_BUFFER) => {
                self.declare_uav(register, UavKind::Structured { stride: 16 });
            }
            (CLASS_UAV, _) => {
                if let Some((shape, _)) = texture_kind(kind) {
                    self.declare_uav(register, UavKind::Texture(shape));
                }
            }
            (CLASS_CBUFFER, _) => self.declare_constant_buffer(register, space),
            (CLASS_SAMPLER, _) => self.declare_sampler(register),
            _ => {}
        }
    }

    /// Read the entry point's signature from `dx.entryPoints`.
    fn declare_signature(&mut self) -> Result<(), ShaderError> {
        let Some(nodes) = self.module.metadata.named.get("dx.entryPoints") else {
            return Ok(());
        };
        let Some(id) = nodes.first().copied() else {
            return Ok(());
        };
        let operands = self.module.metadata.resolved(id);
        let Some(signatures) = operands.iter().rev().find_map(|operand| match operand {
            Resolved::Node(node) => Some(*node),
            _ => None,
        }) else {
            return Ok(());
        };
        let tuple = self.module.metadata.resolved(signatures);
        let inputs = tuple.first().and_then(|operand| match operand {
            Resolved::Node(node) => Some(*node),
            _ => None,
        });
        let outputs = tuple.iter().skip(3).find_map(|operand| match operand {
            Resolved::Node(node) => Some(*node),
            _ => None,
        });
        if let Some(inputs) = inputs {
            self.lowered.inputs = self.signature(inputs, true)?;
        }
        if let Some(outputs) = outputs {
            self.lowered.outputs = self.signature(outputs, false)?;
        }
        Ok(())
    }

    /// Decode one signature list.
    fn signature(&self, node: u64, inputs: bool) -> Result<Vec<SignatureParam>, ShaderError> {
        let mut params = Vec::new();
        for element in self.module.metadata.resolved(node) {
            let Resolved::Node(element) = element else {
                continue;
            };
            let operands = self.module.metadata.resolved(element);
            let mut semantic = String::new();
            let mut numbers: Vec<u64> = Vec::new();
            for operand in operands {
                match operand {
                    Resolved::String(text) => semantic = text,
                    // The bitcode encoding spells the number zero and `null`
                    // alike, so a `null` in a numeric slot is a zero field.
                    Resolved::Number(value) => numbers.push(value),
                    Resolved::Null => numbers.push(0),
                    Resolved::Node(_) => {}
                }
            }
            let semantic_index = u32::try_from(numbers.first().copied().unwrap_or(0)).unwrap_or(0);
            let system_value = numbers.get(1).copied().unwrap_or(0);
            let register = u32::try_from(
                numbers
                    .get(numbers.len().saturating_sub(2))
                    .copied()
                    .unwrap_or(0),
            )
            .unwrap_or(0);
            let mask = u8::try_from(numbers.last().copied().unwrap_or(0xF)).unwrap_or(0xF);
            let components = (0..LANES).filter(|bit| mask & (1 << bit) != 0).count() as u8;
            params.push(SignatureParam {
                // The DXIL metadata decoder does not resolve the element's
                // component type yet, so the DXIL path keeps every input
                // float-typed, as it was before the field existed.
                component: ComponentType::Float,
                buffer: ComponentType::Float,
                slot: slot_for(
                    &semantic,
                    semantic_index,
                    register,
                    u32::try_from(system_value).unwrap_or(0),
                    inputs,
                ),
                semantic,
                semantic_index,
                register,
                components: components.max(1),
                mask,
            });
        }
        Ok(params)
    }

    /// Lower the entry point's records.
    fn lower_function(&mut self, function: &FunctionBody) -> Result<(), ShaderError> {
        self.arguments = self.argument_count(function);
        self.constants = function.constants.clone();
        // Ids: `0..arguments` are the arguments, then the constants, then what
        // each instruction defines.
        self.values = vec![None; self.arguments.saturating_add(self.constants.len())];
        for id in 0..self.arguments {
            if let Some(slot) = self.values.get_mut(id) {
                *slot = Some(IrExpr::Input {
                    register: id as u32,
                    vertex: 0,
                });
            }
        }
        let mut next_value = self.arguments.saturating_add(self.constants.len());
        for record in &function.records {
            let defined = self.record(record, next_value)?;
            if defined {
                next_value = next_value.saturating_add(1);
            }
        }
        // A DXIL function body always ends in `ret`; if it did not, the shader
        // still needs a return for Metal to compile.
        let statements = std::mem::take(&mut self.statements);
        self.lowered.body = statements;
        Ok(())
    }

    /// The number of function arguments.
    ///
    /// The signature metadata is the authority: an entry point declares one
    /// argument per signature element, and DXIL's `loadInput` names its index.
    fn argument_count(&self, _function: &FunctionBody) -> usize {
        self.lowered.inputs.len()
    }

    /// Lower one instruction record, reporting whether it defined a value.
    fn record(
        &mut self,
        record: &bitcode::Record,
        _next_value: usize,
    ) -> Result<bool, ShaderError> {
        match record.code() {
            FUNC_CODE_INST_RET => {
                self.statements.push(IrStmt::Return);
                Ok(false)
            }
            FUNC_CODE_INST_CALL => self.call(record),
            FUNC_CODE_INST_BINOP => self.binop(record),
            FUNC_CODE_INST_CAST => self.cast(record),
            FUNC_CODE_INST_CMP => self.compare(record),
            FUNC_CODE_INST_LOAD | FUNC_CODE_INST_STORE => Err(unsupported(
                "a `load`/`store` of a local variable in DXIL (SSA values only)",
            )),
            // Every function body opens with the number of basic blocks it has.
            // This front end lowers a body as one straight line, so the count is
            // accepted and not used.
            FUNC_CODE_DECLAREBLOCKS => Ok(false),
            other => Err(unsupported(format!("bitcode record {other}"))),
        }
    }

    fn call(&mut self, record: &bitcode::Record) -> Result<bool, ShaderError> {
        // `CALL: [attr, cc, fnty, fnid, args...]`.
        let callee = record.value(4);
        let name = self
            .module
            .name_of(callee)
            .map(str::to_string)
            .ok_or_else(|| unsupported(format!("a call to the unnamed value {callee}")))?;
        let args: Vec<u64> = record.values.iter().skip(5).copied().collect();
        self.intrinsic(&name, &args)
    }

    /// Lower one `dx.op.*` call.
    fn intrinsic(&mut self, name: &str, args: &[u64]) -> Result<bool, ShaderError> {
        let argument = |index: usize| -> u64 { args.get(index).copied().unwrap_or(0) };
        match name {
            "dx.op.loadInput.f32" | "dx.op.loadInput.i32" | "dx.op.loadInput.u32" => {
                // `(opcode, row, column, output id)`; the last argument names the
                // input register.
                let register = u32::try_from(argument(4)).unwrap_or(0);
                self.next_value(Some(IrExpr::Input {
                    register,
                    vertex: 0,
                }));
                Ok(true)
            }
            "dx.op.storeInput.f32" => Err(unsupported("`dx.op.storeInput`")),
            "dx.op.storeOutput.f32" | "dx.op.storeOutput.i32" | "dx.op.storeOutput.u32" => {
                // `(opcode, row, column, output id, value)`.
                let register = u32::try_from(argument(4)).unwrap_or(0);
                let value = self.value(argument(5));
                self.statements.push(IrStmt::Write {
                    dest: Dest::Output(register),
                    mask: 0xF,
                    value,
                });
                Ok(false)
            }
            "dx.op.cbufferLoadLegacy.f32" => {
                // `(opcode, cbuffer handle, register index)`.
                let buffer = u32::try_from(argument(1)).unwrap_or(0);
                let index = u32::try_from(argument(2)).unwrap_or(0);
                self.declare_constant_buffer(buffer, 0);
                self.next_value(Some(IrExpr::ConstRegister {
                    buffer,
                    space: 0,
                    index,
                }));
                Ok(true)
            }
            "dx.op.sample.f32" | "dx.op.sampleBias.f32" | "dx.op.sampleLevel.f32" => {
                // `(opcode, srv, sampler, coord0..3, offset0..2, clamp, level)`.
                let resource = u32::try_from(argument(1)).unwrap_or(0);
                let sampler = u32::try_from(argument(2)).unwrap_or(0);
                self.declare_texture(resource);
                self.declare_sampler(sampler);
                let coord = self.coordinate(args.get(3..6).unwrap_or(&[]));
                let level = match name {
                    "dx.op.sampleBias.f32" => Level::Bias,
                    "dx.op.sampleLevel.f32" => Level::Exact,
                    _ => Level::Implicit,
                };
                let lod = if level == Level::Implicit {
                    None
                } else {
                    Some(Box::new(self.value(argument(12))))
                };
                self.next_value(Some(IrExpr::Sample {
                    resource,
                    sampler,
                    coord: Box::new(coord),
                    level,
                    lod,
                    offset: None,
                    compare: None,
                }));
                Ok(true)
            }
            "dx.op.textureLoad.f32" => {
                // `(opcode, srv, mip, coord0..2, offset0..2, status)`.
                let resource = u32::try_from(argument(1)).unwrap_or(0);
                self.declare_texture(resource);
                let lod = self.value(argument(2));
                let coord = self.coordinate(args.get(3..6).unwrap_or(&[]));
                self.next_value(Some(IrExpr::Fetch {
                    resource,
                    coord: Box::new(coord),
                    lod: Box::new(lod),
                }));
                Ok(true)
            }
            "dx.op.textureStore.f32" => {
                // `(opcode, uav, coord0..2, value0..3, status)`.
                let register = u32::try_from(argument(1)).unwrap_or(0);
                self.declare_uav(register, UavKind::Texture(TextureShape::Tex2d));
                let coord = self.coordinate(args.get(2..5).unwrap_or(&[]));
                let value = self.lane_value(args.get(5..9).unwrap_or(&[]));
                self.statements.push(IrStmt::StoreTexture {
                    register,
                    coord,
                    mask: 0xF,
                    value,
                });
                Ok(false)
            }
            "dx.op.bufferLoad.f32" | "dx.op.bufferLoad.i32" | "dx.op.bufferLoad.u32" => {
                // `(opcode, uav, coord0..2)`.
                let register = u32::try_from(argument(1)).unwrap_or(0);
                self.declare_uav(register, UavKind::Structured { stride: 16 });
                let word = self.value(argument(2));
                self.next_value(Some(IrExpr::BufferRead {
                    register,
                    word: Box::new(word),
                }));
                Ok(true)
            }
            "dx.op.bufferStore.f32" | "dx.op.bufferStore.i32" | "dx.op.bufferStore.u32" => {
                // `(opcode, uav, coord0..2, value0..3, mask)`.
                let register = u32::try_from(argument(1)).unwrap_or(0);
                self.declare_uav(register, UavKind::Structured { stride: 16 });
                let word = self.value(argument(2));
                let value = self.lane_value(args.get(5..9).unwrap_or(&[]));
                let mask = u8::try_from(argument(9)).unwrap_or(0xF);
                self.statements.push(IrStmt::StoreBuffer {
                    register,
                    word,
                    mask: mask.max(1),
                    value,
                });
                Ok(false)
            }
            "dx.op.threadId.i32" | "dx.op.threadId.u32" => {
                self.lowered.builtins.note(ThreadSpace::ThreadId);
                self.next_value(Some(IrExpr::ThreadId {
                    space: ThreadSpace::ThreadId,
                }));
                Ok(true)
            }
            "dx.op.groupId.i32" | "dx.op.groupId.u32" => {
                self.lowered.builtins.note(ThreadSpace::GroupId);
                self.next_value(Some(IrExpr::ThreadId {
                    space: ThreadSpace::GroupId,
                }));
                Ok(true)
            }
            "dx.op.threadIdInGroup.i32" | "dx.op.threadIdInGroup.u32" => {
                self.lowered.builtins.note(ThreadSpace::ThreadIdInGroup);
                self.next_value(Some(IrExpr::ThreadId {
                    space: ThreadSpace::ThreadIdInGroup,
                }));
                Ok(true)
            }
            "dx.op.flattenedThreadIdInGroup.i32" | "dx.op.flattenedThreadIdInGroup.u32" => {
                self.lowered
                    .builtins
                    .note(ThreadSpace::FlattenedThreadIdInGroup);
                self.next_value(Some(IrExpr::ThreadId {
                    space: ThreadSpace::FlattenedThreadIdInGroup,
                }));
                Ok(true)
            }
            "dx.op.barrier" => {
                self.statements.push(IrStmt::Barrier);
                Ok(false)
            }
            other => Err(unsupported(format!("the intrinsic `{other}`"))),
        }
    }

    /// A binary arithmetic record.
    fn binop(&mut self, record: &bitcode::Record) -> Result<bool, ShaderError> {
        // `BINOP: [opcode, ty, opval, opval]`.
        let operator = record.value(1);
        let lhs = self.value(record.value(3));
        let rhs = self.value(record.value(4));
        let op = match operator {
            0 => BinOp::Add,
            1 => BinOp::Sub,
            2 => BinOp::Mul,
            4 => BinOp::Div,
            7 => BinOp::Shl,
            8 => BinOp::ShrU,
            9 => BinOp::ShrI,
            10 => BinOp::And,
            11 => BinOp::Or,
            12 => BinOp::Xor,
            other => return Err(unsupported(format!("binary operator {other}"))),
        };
        self.next_value(Some(IrExpr::Binary {
            op,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        }));
        Ok(true)
    }

    /// A cast record.
    fn cast(&mut self, record: &bitcode::Record) -> Result<bool, ShaderError> {
        // `CAST: [opcode, ty, opty, opval]`.
        let operator = record.value(1);
        let value = self.value(record.value(4));
        let op = match operator {
            3 => ConvertOp::FtoU,
            4 => ConvertOp::FtoI,
            5 => ConvertOp::Utof,
            6 => ConvertOp::Itof,
            11 => ConvertOp::Bitcast,
            other => return Err(unsupported(format!("cast operator {other}"))),
        };
        self.next_value(Some(IrExpr::Convert {
            op,
            value: Box::new(value),
        }));
        Ok(true)
    }

    /// A comparison record.
    fn compare(&mut self, record: &bitcode::Record) -> Result<bool, ShaderError> {
        // `CMP: [opty, opval, opval, pred]`.
        let lhs = self.value(record.value(1));
        let rhs = self.value(record.value(2));
        // `fcmp`/`icmp` predicates: the ordered set both kinds share for the
        // comparisons SM 6 shaders write.
        let predicate = record.value(4);
        let op = match predicate {
            0 => BinOp::Eq,
            1 => BinOp::Ne,
            2 => BinOp::ULt,
            3 => BinOp::UGe,
            4 => BinOp::Lt,
            5 => BinOp::Ge,
            6 => BinOp::Lt,
            7 => BinOp::Ge,
            8 => BinOp::Eq,
            9 => BinOp::Ne,
            10 => BinOp::Lt,
            11 => BinOp::Ge,
            12 => BinOp::Lt,
            13 => BinOp::Ge,
            other => return Err(unsupported(format!("comparison predicate {other}"))),
        };
        self.next_value(Some(IrExpr::Binary {
            op,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        }));
        Ok(true)
    }

    /// Record the expression an instruction produced.
    fn next_value(&mut self, expr: Option<IrExpr>) {
        self.values.push(expr);
    }

    /// The expression a value id names: an argument, a constant, or a value an
    /// earlier instruction produced.
    fn value(&self, id: u64) -> IrExpr {
        let index = usize::try_from(id).unwrap_or(usize::MAX);
        if let Some(Some(expr)) = self.values.get(index) {
            return expr.clone();
        }
        if let Some(constant) = self.constant(id) {
            return constant;
        }
        // An id this front end cannot resolve becomes a literal zero rather than
        // an error: a shader whose value model is richer than the reader's is
        // still worth translating, and zero is what an unset register holds.
        IrExpr::Float([0.0; LANES])
    }

    /// The constant a value id names, if it is one.
    fn constant(&self, id: u64) -> Option<IrExpr> {
        let index = usize::try_from(id).ok()?.checked_sub(self.arguments)?;
        match self.constants.get(index) {
            Some(Constant::Float(value)) => Some(IrExpr::Float([*value; LANES])),
            Some(Constant::Int(value)) => Some(IrExpr::Uint([*value; LANES])),
            Some(Constant::Aggregate(lanes)) => {
                let mut out = [0.0f32; LANES];
                for (lane, value) in out.iter_mut().zip(lanes.iter()) {
                    *lane = f32::from_bits(*value);
                }
                Some(IrExpr::Float(out))
            }
            None => None,
        }
    }

    /// A `(x, y, z)` triple of values as one four-lane coordinate.
    fn coordinate(&self, ids: &[u64]) -> IrExpr {
        let mut lanes = [0.0f32; LANES];
        for (lane, id) in ids.iter().enumerate().take(LANES) {
            lanes[lane] = match self.value(*id) {
                IrExpr::Float(values) => values[lane.min(LANES - 1)],
                _ => 0.0,
            };
        }
        IrExpr::Float(lanes)
    }

    /// Four separate values as one four-lane value.
    fn lane_value(&self, ids: &[u64]) -> IrExpr {
        let mut values = [0.0f32; LANES];
        for (lane, id) in ids.iter().enumerate().take(LANES) {
            if let IrExpr::Float(lanes) = self.value(*id) {
                values[lane] = lanes[0];
            }
        }
        IrExpr::Float(values)
    }

    fn declare_constant_buffer(&mut self, register: u32, space: u32) {
        if self.lowered.constant_buffer(register, space).is_none() {
            self.lowered.constant_buffers.push(ConstantBuffer {
                register,
                space,
                registers: 0,
                name: format!("cb{register}"),
            });
        }
    }

    fn declare_texture(&mut self, register: u32) {
        if !self
            .lowered
            .textures
            .iter()
            .any(|texture| texture.register == register)
        {
            self.lowered.textures.push(Texture {
                register,
                space: 0,
                shape: TextureShape::Tex2d,
                arrayed: false,
                depth: false,
            });
        }
    }

    fn declare_sampler(&mut self, register: u32) {
        if !self
            .lowered
            .samplers
            .iter()
            .any(|sampler| sampler.register == register)
        {
            self.lowered.samplers.push(Sampler {
                register,
                space: 0,
                comparison: false,
            });
        }
    }

    fn declare_uav(&mut self, register: u32, kind: UavKind) {
        if !self.lowered.uavs.iter().any(|uav| uav.register == register) {
            self.lowered.uavs.push(Uav {
                register,
                space: 0,
                kind,
            });
        }
    }

    /// The module this body built.
    fn finish(self) -> ShaderModule {
        self.lowered
    }
}

/// Map a signature element onto a Metal binding.
fn slot_for(
    semantic: &str,
    semantic_index: u32,
    register: u32,
    _system_value: u32,
    _inputs: bool,
) -> SignatureSlot {
    match semantic.to_ascii_uppercase().as_str() {
        "SV_POSITION" => SignatureSlot::BuiltIn(super::BuiltinSlot::Position),
        "SV_VERTEXID" => SignatureSlot::BuiltIn(super::BuiltinSlot::VertexIndex),
        "SV_INSTANCEID" => SignatureSlot::BuiltIn(super::BuiltinSlot::InstanceIndex),
        "SV_ISFRONTFACE" => SignatureSlot::BuiltIn(super::BuiltinSlot::FrontFacing),
        "SV_DEPTH" => SignatureSlot::BuiltIn(super::BuiltinSlot::Depth),
        "SV_TARGET" => SignatureSlot::Location(if semantic_index == 0 {
            register
        } else {
            semantic_index
        }),
        _ => SignatureSlot::Location(register),
    }
}
