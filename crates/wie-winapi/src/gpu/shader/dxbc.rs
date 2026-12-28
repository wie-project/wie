//! The DXBC container and the SM 4.0–5.1 token stream inside it.
//!
//! # The container
//!
//! ```text
//!   0  "DXBC"
//!   4  checksum[4]
//!  20  version (1)
//!  24  total size
//!  28  chunk count N
//!  32  chunk offset[N]        →  each chunk: FourCC, size, payload
//! ```
//!
//! The chunks this front end reads:
//!
//! - `SHDR` (SM 4.0) / `SHEX` (SM 5.0+): the program, starting with the version
//!   token and its length.
//! - `ISGN`/`ISG1`, `OSGN`/`OSG5`/`OSG1`: the input and output signatures. Their
//!   elements differ in size: see [`SignatureLayout`].
//! - `RDEF`/`RD11`: the resource definitions — which constant buffers, textures,
//!   UAVs and samplers the shader binds, with their register, space and size.
//! - `DXIL`: SM 6.x LLVM bitcode, handed to [`super::dxil`].
//!
//! # The token stream
//!
//! Every DWORD of the program is either an opcode token or an operand token, and
//! the opcode token says how many DWORDs the whole instruction spans
//! ([`INSTRUCTION_LENGTH_SHIFT`]), so a stream can be skipped even when one
//! instruction is not decoded. That property is what lets this decoder support a
//! subset of opcodes without losing sync: an unknown opcode is an error, not a
//! desynchronised parse.
//!
//! Operand tokens are self-describing: component-selection mode and mask, the
//! register kind, the number of index dimensions and, per dimension, whether the
//! index is immediate or relative (in which case a nested operand defines it).
//! The layout used here is the D3D11 tokenized program format's, and the
//! constants below name the field masks so a reader can check them against the
//! header rather than against this comment.

use std::fmt::Write as _;

use super::ir::{
    ConstantBuffer, LANES, PatchConstant, SRV_BUFFER, Sampler, ShaderModule, Texture, TextureShape,
    Uav, UavKind,
};
use super::{BuiltinSlot, ComponentType, ShaderError, ShaderStage, SignatureParam, SignatureSlot};

mod opcodes;
mod operand;
mod stream;

/// The container magic.
pub(crate) const MAGIC: &[u8] = b"DXBC";

/// The chunk tags this front end looks for.
const CHUNK_SHDR: &[u8; 4] = b"SHDR";
const CHUNK_SHEX: &[u8; 4] = b"SHEX";
const CHUNK_ISGN: &[u8; 4] = b"ISGN";
const CHUNK_ISG1: &[u8; 4] = b"ISG1";
const CHUNK_OSGN: &[u8; 4] = b"OSGN";
const CHUNK_OSG1: &[u8; 4] = b"OSG1";
const CHUNK_OSG5: &[u8; 4] = b"OSG5";
const CHUNK_PCSG: &[u8; 4] = b"PCSG";
const CHUNK_RDEF: &[u8; 4] = b"RDEF";
const CHUNK_RD11: &[u8; 4] = b"RD11";
const CHUNK_DXIL: &[u8; 4] = b"DXIL";
/// Which front end a container's code chunk belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContainerKind {
    /// `SHDR`/`SHEX`: SM 4.0–5.1 tokens.
    Shader,
    /// `DXIL`: SM 6.x bitcode.
    Dxil,
}

/// One chunk of a container: its FourCC and where its payload starts and ends.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Chunk<'a> {
    pub tag: [u8; 4],
    pub payload: &'a [u8],
}

/// A parsed container, borrowing the guest's bytes.
#[derive(Debug, Clone)]
pub(crate) struct Container<'a> {
    chunks: Vec<Chunk<'a>>,
}

impl<'a> Container<'a> {
    /// The payload of the first chunk tagged `tag`.
    pub(crate) fn chunk(&self, tag: &[u8; 4]) -> Option<&'a [u8]> {
        self.chunks
            .iter()
            .find(|chunk| &chunk.tag == tag)
            .map(|chunk| chunk.payload)
    }

    /// Whether the container's code is SM 4–5 tokens or SM 6 bitcode.
    pub(crate) fn kind(&self) -> ContainerKind {
        if self.chunk(CHUNK_DXIL).is_some() {
            ContainerKind::Dxil
        } else {
            ContainerKind::Shader
        }
    }

    /// The program chunk, whichever of `SHDR`/`SHEX` is present.
    fn program(&self) -> Option<&'a [u8]> {
        self.chunk(CHUNK_SHEX).or_else(|| self.chunk(CHUNK_SHDR))
    }

    /// The input signature, `ISG1` or `ISGN`.
    fn inputs(&self) -> Option<(&'a [u8], SignatureLayout)> {
        self.signature(&[(CHUNK_ISG1, SG1_LAYOUT), (CHUNK_ISGN, SGN_LAYOUT)])
    }

    /// The output signature, `OSG1`, `OSG5` or `OSGN`.
    fn outputs(&self) -> Option<(&'a [u8], SignatureLayout)> {
        self.signature(&[
            (CHUNK_OSG1, SG1_LAYOUT),
            (CHUNK_OSG5, SG5_LAYOUT),
            (CHUNK_OSGN, SGN_LAYOUT),
        ])
    }

    /// The first of `forms` this container holds.
    fn signature(
        &self,
        forms: &[(&[u8; 4], SignatureLayout)],
    ) -> Option<(&'a [u8], SignatureLayout)> {
        forms
            .iter()
            .find_map(|(tag, layout)| Some((self.chunk(tag)?, *layout)))
    }

    /// A hull shader's patch-constant signature.
    fn patch_constant_signature(&self) -> Option<&'a [u8]> {
        self.chunk(CHUNK_PCSG)
    }

    /// The resource definitions, `RD11` or `RDEF`.
    fn resources(&self) -> Option<&'a [u8]> {
        self.chunk(CHUNK_RD11).or_else(|| self.chunk(CHUNK_RDEF))
    }

    /// The tags this container holds, for a diagnostic.
    pub(crate) fn tags(&self) -> String {
        let mut out = String::new();
        for chunk in &self.chunks {
            if !out.is_empty() {
                out.push(' ');
            }
            let _ = write!(out, "{}", String::from_utf8_lossy(&chunk.tag));
        }
        out
    }
}

/// Split a container into its chunks, without decoding the program.
///
/// # Errors
///
/// Not a `DXBC` container, or a chunk table that points outside the buffer.
pub(crate) fn prepare(bytes: &[u8]) -> Result<Container<'_>, ShaderError> {
    if !bytes.starts_with(MAGIC) {
        return Err(ShaderError::NotDxbc);
    }
    let count = u32_at(bytes, 28).ok_or_else(|| malformed("container header truncated"))?;
    let mut chunks = Vec::new();
    for index in 0..count {
        let slot = 32 + (index as usize) * 4;
        let offset =
            u32_at(bytes, slot).ok_or_else(|| malformed("chunk offset table truncated"))?;
        let start = offset as usize;
        let tag = bytes
            .get(start..start + 4)
            .ok_or_else(|| malformed("chunk tag outside the container"))?;
        let size = u32_at(bytes, start + 4)
            .ok_or_else(|| malformed("chunk size outside the container"))?;
        let payload_start = start + 8;
        let payload_end = payload_start.saturating_add(size as usize);
        let payload = bytes
            .get(payload_start..payload_end)
            .ok_or_else(|| malformed("chunk payload outside the container"))?;
        let mut fourcc = [0u8; 4];
        fourcc.copy_from_slice(tag);
        chunks.push(Chunk {
            tag: fourcc,
            payload,
        });
    }
    Ok(Container { chunks })
}

/// Decode a DXBC container into the shader IR.
///
/// # Errors
///
/// Not a container, no program chunk, a shader model outside 4.0–5.1, a stage
/// Metal cannot run, an undecodable instruction, or a malformed token stream.
pub(crate) fn decode(bytes: &[u8]) -> Result<ShaderModule, ShaderError> {
    let container = prepare(bytes)?;
    if container.kind() == ContainerKind::Dxil {
        return Err(ShaderError::Unsupported {
            what: format!(
                "SM 6.x container (chunks: {}); use the DXIL front end",
                container.tags()
            ),
        });
    }
    let program = container
        .program()
        .ok_or(ShaderError::MissingChunk { kind: "SHDR/SHEX" })?;
    let version = u32_at(program, 0).ok_or_else(|| malformed("program version token truncated"))?;
    let length = u32_at(program, 4).ok_or_else(|| malformed("program length token truncated"))?;
    let major = ((version >> 4) & 0xF) as u8;
    let minor = (version & 0xF) as u8;
    if !(4..=5).contains(&major) {
        return Err(ShaderError::UnsupportedModel { major, minor });
    }
    // The stage comes from the version token's program type, which SM 4 and 5
    // both carry; `RDEF` repeats it and is preferred when present below.
    let mut stage = program_type_stage(version >> 16)?;

    // `dcl_*` declarations usually repeat what `RDEF` says, and the token stream
    // is the more authoritative of the two when they disagree (a stripped
    // container can lose `RDEF`'s name table), so the tokenizer runs first and
    // the resource table is merged into what it found.
    let declaration = SignatureParams::decode(&container)?;
    let mut module = stream::decode_program(program, length, major, minor, stage)?;
    if let Some(rdef) = container.resources() {
        let rdef = ResourceDefinitions::decode(rdef)?;
        stage = rdef.stage.unwrap_or(stage);
        rdef.merge_into(&mut module);
    }
    module.stage = stage;
    // The signature chunks carry the *register* each semantic lives in, which is
    // what binds it; the tokenizer only knows which registers the code touched,
    // so its synthesized entries are kept only when a chunk is missing.
    if !declaration.inputs.is_empty() {
        module.inputs = declaration.inputs;
    }
    if !declaration.outputs.is_empty() {
        module.outputs = declaration.outputs;
    }
    // The patch-constant system values are the one thing the instruction stream
    // and the signature must agree on: a `dcl_output_siv` is where the shader
    // states them, and a container that lost its code declarations still has
    // them in `PCSG`.
    if module.patch_constants.is_empty()
        && let Some(payload) = container.patch_constant_signature()
    {
        module.patch_constants = decode_patch_constants(payload)?;
    }
    Ok(module)
}

/// A malformed-bytecode error.
fn malformed(what: impl Into<String>) -> ShaderError {
    ShaderError::Malformed { what: what.into() }
}

/// Not decoded by this front end.
fn unsupported(what: impl Into<String>) -> ShaderError {
    ShaderError::Unsupported { what: what.into() }
}

/// Read a little-endian `u32` at `offset`, or `None` past the end.
fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let slice = bytes.get(offset..end)?;
    let mut word = [0u8; 4];
    word.copy_from_slice(slice);
    Some(u32::from_le_bytes(word))
}

/// Read a NUL-terminated string at `offset`, empty when the offset is junk.
///
/// A name is a diagnostic aid, never control flow: a bad offset must not fail a
/// translation, so it yields `""` and the caller reports a register instead.
fn cstring(bytes: &[u8], offset: usize) -> String {
    let Some(rest) = bytes.get(offset..) else {
        return String::new();
    };
    let end = rest
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(rest.len());
    String::from_utf8_lossy(&rest[..end]).into_owned()
}

/// The stage a version token's program type names.
fn program_type_stage(program_type: u32) -> Result<ShaderStage, ShaderError> {
    match program_type & 0xFFFF {
        0 => Ok(ShaderStage::Pixel),
        1 => Ok(ShaderStage::Vertex),
        2 => Ok(ShaderStage::Geometry),
        3 => Ok(ShaderStage::Hull),
        4 => Ok(ShaderStage::Domain),
        5 => Ok(ShaderStage::Compute),
        other => Err(unsupported(format!(
            "program type {other} in the version token"
        ))),
    }
}

// ── Signatures ───────────────────────────────────────────────────────────────

/// The decoded `ISGN`/`OSGN` chunks.
#[derive(Debug, Default)]
struct SignatureParams {
    inputs: Vec<SignatureParam>,
    outputs: Vec<SignatureParam>,
}

impl SignatureParams {
    /// Decode both signature chunks, if the container has them.
    fn decode(container: &Container<'_>) -> Result<Self, ShaderError> {
        let mut params = Self::default();
        if let Some((payload, layout)) = container.inputs() {
            params.inputs = decode_signature(payload, layout)?;
        }
        if let Some((payload, layout)) = container.outputs() {
            params.outputs = decode_signature(payload, layout)?;
        }
        Ok(params)
    }
}

/// How a signature chunk lays out one element.
#[derive(Clone, Copy)]
struct SignatureLayout {
    /// Bytes before the fields every form shares: the output stream's number.
    lead: usize,
    /// Bytes from one element to the next.
    stride: usize,
}

const SGN_LAYOUT: SignatureLayout = SignatureLayout {
    lead: 0,
    stride: 24,
};
/// The SM 5 geometry shader's outputs.
const SG5_LAYOUT: SignatureLayout = SignatureLayout {
    lead: 4,
    stride: 28,
};
/// The form with a minimum precision after the shared fields.
const SG1_LAYOUT: SignatureLayout = SignatureLayout {
    lead: 4,
    stride: 32,
};

/// One signature chunk: `count`, `unknown`, then elements.
fn decode_signature(
    payload: &[u8],
    layout: SignatureLayout,
) -> Result<Vec<SignatureParam>, ShaderError> {
    let count = u32_at(payload, 0).ok_or_else(|| malformed("signature chunk truncated"))?;
    let mut params = Vec::new();
    for index in 0..count as usize {
        // The shared fields: five DWORDs, then the mask and read-write mask.
        let base = 8 + index * layout.stride + layout.lead;
        let element = payload
            .get(base..base + 24)
            .ok_or_else(|| malformed("signature element outside the chunk"))?;
        let name_offset = u32_at(element, 0).unwrap_or(0) as usize;
        let semantic_index = u32_at(element, 4).unwrap_or(0);
        let component = component_type(u32_at(element, 12).unwrap_or(0));
        let register = u32_at(element, 16).unwrap_or(0);
        let mask = element.get(20).copied().unwrap_or(0);
        let semantic = cstring(payload, name_offset);
        let components = component_count(mask);
        let slot = signature_slot(&semantic, semantic_index, register);
        params.push(SignatureParam {
            semantic,
            semantic_index,
            register,
            components,
            mask,
            component,
            buffer: component,
            slot,
        });
    }
    Ok(params)
}

/// The `D3D10_SB_COMPONENT_TYPE` token a signature element carries.
///
/// The MIN16 variants (4–6) step up to their 32-bit base: Metal's vertex
/// formats already widen the buffer element, and a shader reading a
/// `min16uint` input behaves like one reading `uint`.
fn component_type(token: u32) -> ComponentType {
    match token {
        1 | 4 => ComponentType::Uint,
        2 | 5 => ComponentType::Sint,
        _ => ComponentType::Float,
    }
}

/// Decode a `PCSG` chunk into patch-constant entries.
///
/// The element layout is the SM 5 signature element's (24 bytes, as in `ISGN`),
/// and only two fields matter: the register the value lands in and the
/// `D3D_NAME` system value beside it.
fn decode_patch_constants(payload: &[u8]) -> Result<Vec<PatchConstant>, ShaderError> {
    let count =
        u32_at(payload, 0).ok_or_else(|| malformed("patch-constant signature truncated"))?;
    let mut entries = Vec::new();
    for index in 0..count as usize {
        let header = 8;
        let base = header + index * 24;
        let element = payload
            .get(base..base + 24)
            .ok_or_else(|| malformed("patch-constant element outside the chunk"))?;
        let system_value = u32_at(element, 8).unwrap_or(0);
        let register = u32_at(element, 16).unwrap_or(0);
        let semantic_index = u32_at(element, 4).unwrap_or(0);
        let mask = element.get(20).copied().unwrap_or(0x1);
        entries.push(PatchConstant {
            register,
            index: semantic_index,
            system_value,
            mask: mask.max(1),
        });
    }
    Ok(entries)
}

/// How many lanes a write mask covers.
fn component_count(mask: u8) -> u8 {
    let mut count = 0;
    for bit in 0..LANES {
        if mask & (1 << bit) != 0 {
            count += 1;
        }
    }
    count.max(1)
}

/// Map a signature element onto a Metal binding.
///
/// The register number is the location for everything that is not a builtin,
/// which is the convention the D3D11/D3D12 layers' input layouts and render
/// targets are built on: `SV_Target2` is `[[color(2)]]`, `v3` is
/// `[[user(locn3)]]`.
fn signature_slot(semantic: &str, semantic_index: u32, register: u32) -> SignatureSlot {
    match semantic.to_ascii_uppercase().as_str() {
        "SV_POSITION" => SignatureSlot::BuiltIn(BuiltinSlot::Position),
        "SV_VERTEXID" => SignatureSlot::BuiltIn(BuiltinSlot::VertexIndex),
        "SV_INSTANCEID" => SignatureSlot::BuiltIn(BuiltinSlot::InstanceIndex),
        "SV_ISFRONTFACE" => SignatureSlot::BuiltIn(BuiltinSlot::FrontFacing),
        "SV_DEPTH" => SignatureSlot::BuiltIn(BuiltinSlot::Depth),
        "SV_PRIMITIVEID" => SignatureSlot::BuiltIn(BuiltinSlot::PrimitiveId),
        "SV_TARGET" => SignatureSlot::Location(if semantic_index == 0 {
            register
        } else {
            semantic_index
        }),
        // Every semantic the table above does not name is a plain location: the
        // element's `D3D_NAME` repeats what the semantic string already says, and
        // `SV_Target` is the only output whose location comes from the index.
        _ => SignatureSlot::Location(register),
    }
}

// ── RDEF ─────────────────────────────────────────────────────────────────────

/// The `RDEF` resource table.
#[derive(Debug, Default)]
struct ResourceDefinitions {
    stage: Option<ShaderStage>,
    constant_buffers: Vec<ConstantBuffer>,
    textures: Vec<Texture>,
    uavs: Vec<Uav>,
    samplers: Vec<Sampler>,
}

/// The size of one `RDEF` binding record.
///
/// SM 5 tables state it after their `RD11` tag: 32, or 40 in SM 5.1, whose
/// records end with the register space. SM 4 tables have no tag.
pub(crate) fn rdef_binding_size(payload: &[u8]) -> usize {
    const SM4: usize = 32;
    if payload.get(28..32) != Some(CHUNK_RD11.as_slice()) {
        return SM4;
    }
    u32_at(payload, 40).map_or(SM4, |size| (size as usize).max(SM4))
}

/// One `RDEF` resource binding.
struct Binding {
    name: String,
    /// `D3D_SHADER_INPUT_TYPE`.
    kind: u32,
    /// `D3D_SRV_DIMENSION`.
    dimension: u32,
    bind_point: u32,
    space: u32,
}

impl ResourceDefinitions {
    /// `D3D_SIT_CBUFFER` and friends.
    const SIT_CBUFFER: u32 = 0;
    const SIT_TBUFFER: u32 = 1;
    const SIT_TEXTURE: u32 = 2;
    const SIT_SAMPLER: u32 = 3;
    const SIT_UAV_RWTYPED: u32 = 4;
    const SIT_STRUCTURED: u32 = 5;
    const SIT_UAV_RWSTRUCTURED: u32 = 6;
    const SIT_BYTEADDRESS: u32 = 7;
    const SIT_UAV_RWBYTEADDRESS: u32 = 8;
    const SIT_UAV_WITH_COUNTER: u32 = 9;
    const SIT_UAV_APPEND_CONSUME: u32 = 10;

    /// Decode the table.
    fn decode(payload: &[u8]) -> Result<Self, ShaderError> {
        let mut definitions = Self::default();
        // The header's fifth DWORD packs `minor`, `major` and the program type,
        // the last of which is a `D3D11_SHADER_VERSION_TYPE`.
        let packed = u32_at(payload, 16).unwrap_or(0);
        definitions.stage = program_type_stage(packed >> 16).ok();

        let cb_count = u32_at(payload, 0).unwrap_or(0) as usize;
        let cb_offset = u32_at(payload, 4).unwrap_or(0) as usize;
        let bind_count = u32_at(payload, 8).unwrap_or(0) as usize;
        let bind_offset = u32_at(payload, 12).unwrap_or(0) as usize;

        let bind_size = rdef_binding_size(payload);

        // Constant buffer sizes come from the cbuffer table, keyed by name.
        let mut sizes: Vec<(String, u32)> = Vec::new();
        for index in 0..cb_count {
            let base = cb_offset.saturating_add(index.saturating_mul(24));
            let Some(entry) = payload.get(base..base.saturating_add(24)) else {
                break;
            };
            let name = cstring(payload, u32_at(entry, 0).unwrap_or(0) as usize);
            let size = u32_at(entry, 12).unwrap_or(0);
            sizes.push((name, size));
        }

        for index in 0..bind_count {
            let base = bind_offset.saturating_add(index.saturating_mul(bind_size));
            let Some(entry) = payload.get(base..base.saturating_add(bind_size)) else {
                break;
            };
            let binding = Binding {
                name: cstring(payload, u32_at(entry, 0).unwrap_or(0) as usize),
                kind: u32_at(entry, 4).unwrap_or(0),
                dimension: u32_at(entry, 12).unwrap_or(0),
                bind_point: u32_at(entry, 20).unwrap_or(0),
                space: u32_at(entry, 32).unwrap_or(0),
            };
            definitions.push(binding, &sizes);
        }
        Ok(definitions)
    }

    /// Turn one binding into a declaration.
    fn push(&mut self, binding: Binding, sizes: &[(String, u32)]) {
        let shape = texture_shape(binding.dimension);
        match binding.kind {
            Self::SIT_CBUFFER => {
                let bytes = sizes
                    .iter()
                    .find(|(name, _)| name == &binding.name)
                    .map(|(_, size)| *size)
                    .unwrap_or(0);
                self.constant_buffers.push(ConstantBuffer {
                    register: binding.bind_point,
                    space: binding.space,
                    // Rounded up: a shader reads a whole 16-byte register even
                    // when the guest declared a byte size that is not a
                    // multiple of 16.
                    registers: bytes.div_ceil(16),
                    name: binding.name,
                });
            }
            Self::SIT_SAMPLER => self.samplers.push(Sampler {
                register: binding.bind_point,
                space: binding.space,
                comparison: false,
            }),
            Self::SIT_STRUCTURED => self.uavs.push(Uav {
                register: binding.bind_point | SRV_BUFFER,
                space: binding.space,
                kind: UavKind::Structured { stride: 16 },
            }),
            Self::SIT_BYTEADDRESS => self.uavs.push(Uav {
                register: binding.bind_point | SRV_BUFFER,
                space: binding.space,
                kind: UavKind::Raw { stride: 4 },
            }),
            Self::SIT_TEXTURE | Self::SIT_TBUFFER => {
                self.textures.push(Texture {
                    register: binding.bind_point,
                    space: binding.space,
                    shape: shape.unwrap_or(TextureShape::Tex2d),
                    arrayed: matches!(binding.dimension, 6 | 7 | 9 | 10),
                    depth: false,
                });
            }
            Self::SIT_UAV_RWTYPED => self.uavs.push(Uav {
                register: binding.bind_point,
                space: binding.space,
                kind: UavKind::Texture(shape.unwrap_or(TextureShape::Tex2d)),
            }),
            Self::SIT_UAV_RWSTRUCTURED | Self::SIT_UAV_WITH_COUNTER => self.uavs.push(Uav {
                register: binding.bind_point,
                space: binding.space,
                // The `dcl_uav_structured` token carries the stride, which is
                // twice as authoritative as a guess; 4 bytes means "read one
                // word per element", the raw-buffer case.
                kind: UavKind::Structured { stride: 16 },
            }),
            Self::SIT_UAV_RWBYTEADDRESS => self.uavs.push(Uav {
                register: binding.bind_point,
                space: binding.space,
                kind: UavKind::Raw { stride: 4 },
            }),
            Self::SIT_UAV_APPEND_CONSUME => self.uavs.push(Uav {
                register: binding.bind_point,
                space: binding.space,
                kind: UavKind::Structured { stride: 4 },
            }),
            other => {
                // A tbuffer is a cbuffer read as a texture; the token stream
                // declares it too, so silently ignoring the RDEF entry is safe.
                let _ = other;
            }
        }
    }

    /// Merge the table into `module`, keeping what the token stream declared.
    fn merge_into(self, module: &mut ShaderModule) {
        for buffer in self.constant_buffers {
            if module
                .constant_buffer(buffer.register, buffer.space)
                .is_none()
            {
                module.constant_buffers.push(buffer);
            } else if let Some(existing) = module
                .constant_buffers
                .iter_mut()
                .find(|decl| decl.register == buffer.register && decl.space == buffer.space)
            {
                if existing.registers == 0 {
                    existing.registers = buffer.registers;
                }
                if existing.name.is_empty() {
                    existing.name = buffer.name;
                }
            }
        }
        for texture in self.textures {
            if !module
                .textures
                .iter()
                .any(|decl| decl.register == texture.register && decl.space == texture.space)
            {
                module.textures.push(texture);
            }
        }
        for uav in self.uavs {
            if !module
                .uavs
                .iter()
                .any(|decl| decl.register == uav.register && decl.space == uav.space)
            {
                module.uavs.push(uav);
            }
        }
        for sampler in self.samplers {
            if !module
                .samplers
                .iter()
                .any(|decl| decl.register == sampler.register && decl.space == sampler.space)
            {
                module.samplers.push(sampler);
            }
        }
    }
}

/// The texture shape a `D3D_SRV_DIMENSION` names.
fn texture_shape(dimension: u32) -> Option<TextureShape> {
    match dimension {
        2 | 6 => Some(TextureShape::Tex1d),
        3 | 7 | 8 | 9 => Some(TextureShape::Tex2d),
        4 => Some(TextureShape::Tex3d),
        5 | 10 => Some(TextureShape::Cube),
        _ => None,
    }
}
