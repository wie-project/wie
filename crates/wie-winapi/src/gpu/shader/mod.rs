//! DXBC (SM 4.0–5.1) and DXIL (SM 6.x) shader front ends, and the Metal
//! shading language they compile to.
//!
//! # What this module is for
//!
//! D3D10, D3D11 and D3D12 hand the emulator *bytecode*: a DXBC container for
//! shader model 4.0 through 5.1, or a `DXIL` chunk holding LLVM 3.7 bitcode for
//! shader model 6.x. Metal has neither format, so the pipeline that binds a
//! shader (`ID3D11Device::CreateVertexShader`, `CreatePixelShader`,
//! `CreateComputeShader`) needs one translation, up front, into the source
//! `safe_metal`'s `Library::from_source` compiles. A geometry shader is the one
//! stage whose *bytecode* is not what gets translated: [`geometry`] lowers it,
//! with the vertex shader it pairs with, into the compute kernels and
//! pass-through stage that stand in for Metal's missing geometry stage.
//!
//! The route is the one the D3D9 renderer already takes
//! ([`crate::gpu::d3d9::msl`]): decode the guest format here, lower it into a
//! Naga module, and let `naga::back::msl` write the Metal source. `naga` is
//! pure Rust, so the host keeps its no-C-dependency property
//! (`cargo tree --workspace -i cc` stays empty) and every Metal call stays
//! inside `safe-metal`. Writing a Metal text generator instead would be a
//! second place for the bounds-check and binding rules to drift.
//!
//! # The shape of a translation
//!
//! ```text
//!   DXBC container ──dxbc::decode──┐
//!                                  ├──> ir::ShaderModule ──to_naga──> naga::Module ──> MSL
//!   DXIL bitcode ────dxil::decode──┘
//! ```
//!
//! Both front ends produce the same [`ir::ShaderModule`], so an instruction is
//! lowered once: `dxbc` decodes `add r0.x, cb0[0].x, v0.x` and `dxil` decodes
//! `fadd float %a, %b`, and both reach Naga as the same IR node.
//!
//! # Bindings
//!
//! D3D addresses resources by *register* plus a *register space*; Metal has one
//! flat argument namespace per stage. [`ResourceBindingMap`] is the answer,
//! computed once per module and returned with the source, because the caller
//! that binds the buffers (`SetConstantBuffers`, `PSSetShaderResources`, …)
//! needs exactly this mapping and must not recompute it differently:
//!
//! | D3D resource       | Metal argument                        |
//! |--------------------|---------------------------------------|
//! | CBV `b#`           | `[[buffer(8 + n)]]`, by `(space, reg)` |
//! | UAV buffer `u#`    | `[[buffer(8 + n_cbv + n)]]`            |
//! | SRV buffer `t#`    | `[[buffer(8 + n_cbv + n_uav + n)]]`    |
//! | atomic view of `u#`| after those                            |
//! | SRV `t#`           | `[[texture(n)]]`, by `(space, reg)`    |
//! | typed UAV `u#`     | `[[texture(n_srv + n)]]`               |
//! | Sampler `s#`       | `[[sampler(n)]]`                       |
//!
//! Slot 0 of the buffer space belongs to the vertex stream
//! (`safe_metal::pipeline::VertexBufferLayout`), which is why constant buffers
//! start at [`CBV_BUFFER_BASE`] rather than at zero.
//!
//! # Bounds checks
//!
//! Every access kind asks Naga for `ReadZeroSkipWrite`, for the reason the D3D9
//! path does: a shader that indexes a constant buffer with a value it computed
//! is a GPU fault the CPU never sees if the index is out of range, and D3D's own
//! answer for an unbound register is zero. See [`to_naga`] for the exact
//! policies and why `Restrict` would be wrong.
//!
//! # Atomics, `switch` and double precision
//!
//! `switch`/`case`/`default` lower straight onto Metal's `switch`: an arm falls
//! through into the next unless it `break`s, and a shader with no `default` gets
//! an empty one because Naga requires an arm for every value.
//!
//! A `u#` the body updates atomically is declared to Metal as an array of
//! `atomic<…>` *in addition to* its plain `u32` view, and the read-modify-write
//! becomes an `atomic_*_explicit`. The two views take separate buffer slots, so
//! the caller binds the same `MTLBuffer` at each; [`ResourceBindingMap::uav_atomic`]
//! is where it reads them. A register whose atomics need both `i32` ordering
//! (`imin`/`imax`) and `u32` (`umin`/`umax`) gets one view per interpretation.
//!
//! # Double precision
//!
//! Naga's Metal backend advertises no `f64` (see `msl::supported_capabilities`),
//! and Apple GPUs have none, so a `double` is emulated in 32-bit integer
//! arithmetic instead of being dropped to `float`. [`double`] is the model: two
//! `u32` lanes per double, IEEE-754 binary64 unpacked into sign, unbiased
//! exponent and 53-bit significand, 64-bit mantissa arithmetic from 32×32
//! partial products, and one rounding stage — round to nearest, ties to even —
//! that every operation ends in. Denormals are *preserved*, as D3D11 requires,
//! so the smallest subnormal round-trips instead of flushing to zero; a NaN
//! result is the canonical quiet NaN `0x7FF8_0000_0000_0000`.
//!
//! `dadd`, `dmul`, `ddiv`, `drcp`, `dmin`, `dmax`, `deq`, `dne`, `dlt`, `dge`,
//! `dmov`, `dmovc`, `dtof`, `ftod`, `dtoi`, `dtou`, `itod` and `utod` lower this
//! way. Each is a Metal function emitted once per module that uses doubles
//! (`wie_dadd`, `wie_ddiv`, …, in [`to_naga::double`]), called once per use, and
//! the two implementations are deliberately the same steps in the same order so
//! that reading them side by side is reviewable — the reference model's tests
//! and the GPU probe test in `tests` pin one to the other.
//!
//! The cost is real and is the reason this is not the default for `float`
//! arithmetic: an addition is tens of integer instructions, and `ddiv` is a
//! 55-step restoring division plus rounding, so a shader that divides doubles
//! per pixel will be slower than the same shader in `float`. Only shaders that
//! actually mention a double pay anything: a module with no double operation
//! carries none of the helpers.
//!
//! `dfma` is still refused by name. An exact fused multiply-add needs the
//! 106-bit product aligned against a third operand, so a cancellation spans
//! more bits than the 128-bit exact frame the division and multiplication are
//! built on; rounding the product first would disagree with D3D11 hardware on
//! those inputs, and the emulator does not answer approximately.
//!
//! # Geometry shaders, and what is still not translated
//!
//! macOS Metal has neither a geometry nor a tessellation stage. A geometry
//! shader is emulated: [`geometry`] lowers the stage into two compute kernels
//! and a pass-through vertex stage, so `emit` becomes an append to a vertex
//! buffer, `cut` a strip restart, and the draw becomes two dispatches plus one
//! indexed draw. What that emulation cannot express — a second output stream, a
//! geometry shader with its own UAVs, a strip input topology — is refused by
//! name rather than approximated.
//!
//! Hull and domain shaders (tessellation) have no counterpart at all: the front
//! ends refuse them, and [`ShaderStage::naga`] names why. Each refusal is a
//! [`ShaderError`] variant, so the caller can log one line and draw nothing
//! rather than emit something that would paint the wrong picture.

// Its consumers — `CreateVertexShader`/`CreatePixelShader`/
// `CreateComputeShader` in the D3D10/11/12 front ends — are wired in a separate
// change, so until then a non-test build has no caller for most of this surface.
#![cfg_attr(not(test), allow(dead_code))]

use thiserror::Error;

pub(crate) mod double;
pub(crate) mod dxbc;
pub(crate) mod dxil;
pub(crate) mod geometry;
pub(crate) mod hull;
pub(crate) mod ir;
pub(crate) mod tessellator;
pub(crate) mod to_naga;

#[cfg(test)]
mod tests;

/// The Metal buffer slot the first constant buffer is bound to.
///
/// Above Metal's vertex-buffer slots: `safe_metal`'s
/// `VertexBufferLayout::new(0, stride)` owns slot 0, and a vertex shader's
/// constant buffer landing there would be shadowed by the vertex stream.
pub(crate) const CBV_BUFFER_BASE: u32 = 8;

/// The Metal texture slot the first shader resource view is bound to.
pub(crate) const SRV_TEXTURE_BASE: u32 = 0;
/// The Metal buffer slot of the buffer-length table.
///
/// Metal allows 31 buffer arguments per function (0–30) and the plan hands
/// resources out from [`CBV_BUFFER_BASE`] upward, so the last index is reserved
/// for the lengths Naga's backend needs for runtime-sized arrays: one `u32` of
/// bytes per buffer view, in slot order. Unbound, every bounds check fails and
/// every read answers zero. A shader with no such array never mentions it.
pub(crate) const SIZES_BUFFER_SLOT: u32 = 30;

/// The Metal sampler slot the first sampler is bound to.
pub(crate) const SAMPLER_BASE: u32 = 0;

/// The Metal shading language version this module emits.
///
/// MSL 3.0 is the floor the D3D12 path needs (`[[primitive_id]]`, argument
/// buffers are 2.0+; 3.0 is what macOS 13 ships) and naga's Metal backend emits
/// it from the same IR that 1.2 would.
pub(crate) const MSL_VERSION: (u8, u8) = (3, 0);

/// The shader stage a module is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ShaderStage {
    Vertex,
    Pixel,
    Compute,
    Geometry,
    Hull,
    Domain,
}

impl ShaderStage {
    /// The stage name a diagnostic uses.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Vertex => "vertex",
            Self::Pixel => "pixel",
            Self::Compute => "compute",
            Self::Geometry => "geometry",
            Self::Hull => "hull",
            Self::Domain => "domain",
        }
    }

    /// The Naga stage, for the three Metal has.
    ///
    /// # Errors
    ///
    /// Geometry, hull and domain shaders: macOS Metal exposes none of them, and
    /// the D3D11 layer emulates tessellation on the CPU.
    pub(crate) fn naga(self) -> Result<naga::ShaderStage, ShaderError> {
        match self {
            Self::Vertex => Ok(naga::ShaderStage::Vertex),
            Self::Pixel => Ok(naga::ShaderStage::Fragment),
            Self::Compute => Ok(naga::ShaderStage::Compute),
            Self::Geometry | Self::Hull | Self::Domain => {
                Err(ShaderError::UnsupportedStage { stage: self })
            }
        }
    }
}

/// A shader input or output, decoded from a signature chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SignatureParam {
    /// The semantic name, upper-cased as the compiler wrote it (`SV_POSITION`,
    /// `TEXCOORD`).
    pub semantic: String,
    /// The semantic index: the `1` in `TEXCOORD1`.
    pub semantic_index: u32,
    /// The `v#`/`o#` register the value lives in.
    pub register: u32,
    /// Components declared (1–4).
    pub components: u8,
    /// The declared write mask, bit 0 being `.x`.
    pub mask: u8,
    /// The component type the signature element declares.
    pub component: ComponentType,
    /// The component type the data the input is fetched from delivers.
    ///
    /// D3D11 builds the Metal vertex descriptor from the input layout alone,
    /// so the MSL input must be declared in the type a fetch produces and
    /// converted to `component`'s type in-shader — the numeric conversion a
    /// D3D11 GPU does when a `uint` element feeds a `float` input. Equal to
    /// `component` everywhere but a vertex input re-lowered for its layout.
    pub buffer: ComponentType,
    /// Where the value is bound on the Metal side.
    pub slot: SignatureSlot,
}

/// The component type a signature element declares (`D3D10_SB_COMPONENT_TYPE`).
///
/// The D3D11 layer derives a Metal vertex descriptor's attribute formats from
/// the input layout alone, so the shader's input types must match what the
/// signature says, or the pipeline validation pairs a `UInt` descriptor format
/// with a `float` shader input and refuses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ComponentType {
    /// `float` lanes.
    Float,
    /// `uint` lanes.
    Uint,
    /// `int` lanes.
    Sint,
}

impl ComponentType {
    /// Whether the lanes are integers, which Metal varyings must flag as flat.
    pub(crate) const fn is_integer(self) -> bool {
        !matches!(self, Self::Float)
    }
}

/// Whether `semantic` is `SV_ClipDistance`, also as `d3dcompiler` renames it.
///
/// It stays a varying as well: the pixel shader can read it.
// shortcut: `SV_CullDistance` culls nothing, only more is drawn; add it when a
// program relies on it (Metal has no such output).
pub(crate) fn is_clip_distance(semantic: &str) -> bool {
    semantic.eq_ignore_ascii_case("SV_ClipDistance")
        || semantic.eq_ignore_ascii_case("WI_ClipDistance")
}

/// How a signature parameter is bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SignatureSlot {
    /// `[[user(locnN)]]` or `[[color(N)]]`: the register number, so the caller's
    /// input layout and render target indices match the guest's.
    Location(u32),
    /// A Metal builtin.
    BuiltIn(BuiltinSlot),
}

/// A Metal builtin a signature semantic maps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuiltinSlot {
    /// `SV_Position`.
    Position,
    /// `SV_VertexID`.
    VertexIndex,
    /// `SV_InstanceID`.
    InstanceIndex,
    /// `SV_IsFrontFace`.
    FrontFacing,
    /// `SV_Depth`.
    Depth,
    /// `SV_PrimitiveID`. No Metal stage has one; the geometry pre-pass lowers it
    /// to the compute kernel's thread index, which *is* the primitive.
    PrimitiveId,
}

/// One resource binding: a D3D register and the Metal slot it became.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BindingEntry {
    /// `b#`, `t#`, `u#` or `s#`.
    pub register: u32,
    /// The register space (SM 5.1's `register(t0, space1)`).
    pub space: u32,
    /// The flat Metal argument index, in the category's namespace.
    pub metal_index: u32,
}

/// An atomic view of a UAV buffer and the Metal slot it became.
///
/// A `u#` the shader atomically updates is declared to Metal as an array of
/// `atomic<…>`, and one buffer can need two such views (`i32` for `imin`/`imax`
/// and `u32` for `umin`/`umax`). Each view takes its own Metal buffer slot, and
/// the caller binds the same `MTLBuffer` at every slot the register maps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AtomicBindingEntry {
    /// The `u#` register.
    pub register: u32,
    /// The register space.
    pub space: u32,
    /// Whether the view reads the words as `i32`; `false` is `u32`.
    pub signed: bool,
    /// The Metal buffer slot.
    pub metal_index: u32,
}

/// The D3D register → Metal slot map for one translated shader.
///
/// Computed from the shader's declarations in `(space, register)` order, so the
/// answer is stable across runs and a caller that binds by walking the map gets
/// the same slots the shader was compiled with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ResourceBindingMap {
    /// CBV `b#` → `[[buffer(8 + n)]]`.
    pub constant_buffers: Vec<BindingEntry>,
    /// SRV `t#` → `[[texture(n)]]`.
    pub textures: Vec<BindingEntry>,
    /// Typed UAV `u#` → `[[texture(n)]]`.
    pub uav_textures: Vec<BindingEntry>,
    /// Buffer UAV `u#` → `[[buffer(n)]]`.
    pub uav_buffers: Vec<BindingEntry>,
    /// Buffer SRV `t#` → `[[buffer(n)]]`, after the UAVs.
    pub srv_buffers: Vec<BindingEntry>,
    /// Atomic views of buffer UAVs → `[[buffer(n)]]`.
    pub uav_atomics: Vec<AtomicBindingEntry>,
    /// Sampler `s#` → `[[sampler(n)]]`.
    pub samplers: Vec<BindingEntry>,
}

impl ResourceBindingMap {
    /// The Metal buffer slot for constant buffer `register` in `space`.
    pub(crate) fn constant_buffer(&self, register: u32, space: u32) -> Option<u32> {
        lookup(&self.constant_buffers, register, space)
    }

    /// The Metal texture slot for shader resource `register` in `space`.
    pub(crate) fn texture(&self, register: u32, space: u32) -> Option<u32> {
        lookup(&self.textures, register, space)
    }

    /// The Metal buffer slot for UAV buffer `register` in `space`.
    pub(crate) fn uav_buffer(&self, register: u32, space: u32) -> Option<u32> {
        lookup(&self.uav_buffers, register, space)
    }

    /// The Metal sampler slot for `register` in `space`.
    pub(crate) fn sampler(&self, register: u32, space: u32) -> Option<u32> {
        lookup(&self.samplers, register, space)
    }

    /// The Metal buffer slot of the atomic view of UAV `register` in `space`,
    /// read as `i32` when `signed`.
    pub(crate) fn uav_atomic(&self, register: u32, space: u32, signed: bool) -> Option<u32> {
        self.uav_atomics
            .iter()
            .find(|entry| {
                entry.register == register && entry.space == space && entry.signed == signed
            })
            .map(|entry| entry.metal_index)
    }

    /// Every plain `(register, space, slot)` binding, in the order the map was
    /// built.
    pub(crate) fn entries(&self) -> impl Iterator<Item = &BindingEntry> {
        self.constant_buffers
            .iter()
            .chain(&self.textures)
            .chain(&self.uav_textures)
            .chain(&self.uav_buffers)
            .chain(&self.srv_buffers)
            .chain(&self.samplers)
    }
}

/// Find `register`/`space` among `entries`.
fn lookup(entries: &[BindingEntry], register: u32, space: u32) -> Option<u32> {
    entries
        .iter()
        .find(|entry| entry.register == register && entry.space == space)
        .map(|entry| entry.metal_index)
}

/// How to translate.
#[derive(Debug, Clone)]
pub(crate) struct TranslateOptions {
    /// The Metal shading language version to emit.
    pub msl_version: (u8, u8),
    /// The entry point name to report back. D3D's bytecode has one entry point
    /// and no name, so this is the name Metal will see; `None` means
    /// `"main"`.
    pub entry_point: Option<String>,
}

impl Default for TranslateOptions {
    fn default() -> Self {
        Self {
            msl_version: MSL_VERSION,
            entry_point: None,
        }
    }
}

/// One translated shader: the source, its signature, and its binding map.
#[derive(Debug, Clone)]
pub(crate) struct TranslatedShader {
    /// Metal shading language source.
    pub msl_source: String,
    /// The name of the entry point in `msl_source`.
    pub entry_point: String,
    pub stage: ShaderStage,
    pub inputs: Vec<SignatureParam>,
    pub outputs: Vec<SignatureParam>,
    pub bindings: ResourceBindingMap,
    /// The IR the source was lowered from.
    ///
    /// Kept only for the geometry pre-pass, which lowers a vertex and a geometry
    /// module *again*, into compute kernels that pass their stage's values
    /// through buffers ([`geometry`]).
    pub module: ir::ShaderModule,
}

/// Why a shader could not be translated.
///
/// Every variant is a *refusal*: the caller logs it and falls back, so a
/// message has to be readable by someone reading one `WARN` line.
#[derive(Debug, Error)]
pub(crate) enum ShaderError {
    /// Not a DXBC container.
    #[error("not a DXBC container: no `DXBC` magic")]
    NotDxbc,
    /// Not an LLVM bitcode stream.
    #[error("not a DXIL bitcode stream: no `BC C0 DE` magic")]
    NotBitcode,
    /// The container has no chunk of this kind.
    #[error("the DXBC container has no {kind} chunk")]
    MissingChunk {
        /// The FourCC that was required.
        kind: &'static str,
    },
    /// A shader model outside 4.0–5.1 (DXBC) or 6.x (DXIL).
    #[error("shader model {major}.{minor} is outside the supported range")]
    UnsupportedModel {
        /// Major version.
        major: u8,
        /// Minor version.
        minor: u8,
    },
    /// A stage Metal cannot run.
    #[error("{} shaders are not translated to Metal", stage.name())]
    UnsupportedStage {
        /// The stage that was asked for.
        stage: ShaderStage,
    },
    /// An instruction, register or declaration this front end does not decode.
    #[error("not decoded by this front end: {what}")]
    Unsupported {
        /// What was found, in shader-assembly terms.
        what: String,
    },
    /// The bytecode is structurally broken: a truncated token stream, an
    /// out-of-range offset, an unterminated block.
    #[error("malformed shader bytecode: {what}")]
    Malformed {
        /// What did not add up.
        what: String,
    },
    /// The IR did not lower to a valid Naga module, or Naga refused to write it.
    #[error("shader lowering failed: {what}")]
    Lowering {
        /// The Naga error, as text.
        what: String,
    },
}

/// Translate a DXBC container (SM 4.0–5.1) to Metal shading language.
///
/// # Errors
///
/// See [`ShaderError`]: a container without a `SHDR`/`SHEX` chunk, a shader
/// model outside 4.0–5.1, an instruction this front end does not decode, or a
/// module Naga will not validate.
pub(crate) fn translate_dxbc_to_msl(
    bytecode: &[u8],
    options: &TranslateOptions,
) -> Result<TranslatedShader, ShaderError> {
    let module = dxbc::decode(bytecode)?;
    to_naga::translate(&module, options)
}

/// Translate a DXIL chunk (SM 6.x, LLVM 3.7 bitcode) to Metal shading language.
///
/// # Errors
///
/// As [`translate_dxbc_to_msl`], plus `NotBitcode` when `bytecode` is not an
/// LLVM bitstream.
pub(crate) fn translate_dxil_to_msl(
    bytecode: &[u8],
    options: &TranslateOptions,
) -> Result<TranslatedShader, ShaderError> {
    let module = dxil::decode(bytecode)?;
    to_naga::translate(&module, options)
}

/// Translate either format, recognised by its magic.
///
/// A DXBC container whose `DXIL` chunk holds the bitcode is the SM 6.x case a
/// D3D12 guest brings, so a container is inspected rather than assumed: the
/// container is parsed first, and if its code chunk is `DXIL` the bitcode goes
/// to the DXIL front end.
///
/// # Errors
///
/// Neither magic matched, or the decoded shader failed as described in
/// [`translate_dxbc_to_msl`].
pub(crate) fn translate_shader_to_msl(
    bytecode: &[u8],
    options: &TranslateOptions,
) -> Result<TranslatedShader, ShaderError> {
    if bytecode.starts_with(dxbc::MAGIC) {
        // SM 6.x ships the bitcode inside a container; the container's code
        // chunk decides which front end reads it.
        if dxbc::prepare(bytecode)?.kind() == dxbc::ContainerKind::Dxil {
            return translate_dxil_to_msl(bytecode, options);
        }
        return translate_dxbc_to_msl(bytecode, options);
    }
    if bytecode.starts_with(dxil::MAGIC) {
        return translate_dxil_to_msl(bytecode, options);
    }
    Err(ShaderError::NotDxbc)
}
