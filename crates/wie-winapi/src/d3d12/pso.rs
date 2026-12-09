//! `ID3D12PipelineState`, `ID3D12RootSignature`, `ID3D12CommandSignature` and
//! `ID3D12QueryHeap` — the immutable objects a pipeline is built from.
//!
//! # How a pipeline becomes a Metal pipeline
//!
//! ```text
//! D3D12_GRAPHICS_PIPELINE_STATE_DESC.VS/PS ──translate_shader_to_msl──> MSL source
//!   ──Library::from_source──> MTLFunction ──RenderPipelineState::new──> MTLRenderPipelineState
//! ```
//!
//! [`crate::gpu::shader`] owns the first arrow (DXBC → Naga → MSL); this module
//! owns the other two, exactly as the D3D9 renderer does, so a shader bug has one
//! place to be and both APIs get the fix.
//!
//! # A pipeline that exists but cannot draw
//!
//! Bytecode WIE's front ends refuse — a geometry or hull shader, an instruction
//! they do not decode — does not fail `CreateGraphicsPipelineState`. The object is
//! created with a record of what was asked for and no Metal pipeline, and the
//! command list skips the draws that would use it, logging once. The alternative,
//! `E_INVALIDARG`, would abort a guest that has a perfectly good fallback path it
//! never gets to take; a *structurally* broken description (null descriptor, a
//! bytecode length with no pointer) is still refused, because the guest asked for
//! something that cannot be interpreted at all.
//!
//! # Fixed-function state
//!
//! `D3D12_GRAPHICS_PIPELINE_STATE_DESC` carries the blend, rasterizer and
//! depth/stencil state inline. WIE reads the fields it can honour — the render
//! target formats, the depth format, the sample count, the primitive topology —
//! and leaves Metal's defaults for the rest, which are D3D12's defaults for an
//! unbound pipeline. Reading every field of a 650-byte struct only to pass it
//! through a translation that Metal cannot express (D3D12's per-target blend, its
//! stencil reference model) would be a second, unverifiable copy of the header.
//!
//! # Root signature and query heap
//!
//! A root signature is the parsed [`crate::d3d12::root_sig::RootSignatureDesc`] and
//! nothing else: Metal has no root signature, so the object exists to be bound and
//! queried. A query heap is its slots plus the Metal visibility-result buffer an
//! occlusion query counts samples into, so `ResolveQueryData` copies a measurement
//! the GPU actually took rather than a zero. What each heap type measures:
//!
//! | `D3D12_QUERY_HEAP_TYPE` | answer |
//! |---|---|
//! | `OCCLUSION` | samples that passed the depth and stencil tests, from Metal's visibility counter |
//! | `TIMESTAMP` | the GPU clock at `EndQuery`, in the nanoseconds `GetTimestampFrequency` reports |
//! | `PIPELINE_STATISTICS` | the vertices, primitives and invocations the recorded stream asked for |
//! | `SO_STATISTICS` | zeroes: WIE lowers no stream-out, so there is no overflow to report |

use anyhow::{Context as _, Result};
use safe_metal::buffer::{Buffer, StorageMode as BufferStorage};
use safe_metal::compute::ComputePipeline;
use safe_metal::library::{CompileOptions, Library};
use safe_metal::pipeline::{
    ColorAttachment, PrimitiveTopology, RenderPipelineDescriptor, RenderPipelineState,
};
use safe_metal::texture::PixelFormat as ColorFormat;

use crate::d3d12::root_sig::RootSignatureDesc;
use crate::d3d12::{
    COMMAND_SIGNATURE_SLOTS, D3D12State, E_INVALIDARG, E_NOTIMPL, E_POINTER,
    IFACE_COMMAND_SIGNATURE, IFACE_PIPELINE_STATE, IFACE_QUERY_HEAP, IFACE_ROOT_SIGNATURE,
    ObjectPayload, PIPELINE_STATE_SLOTS, QUERY_HEAP_IIDS, QUERY_HEAP_SLOTS, ROOT_SIGNATURE_SLOTS,
    S_OK, alloc_object, hand_out, iid_ok,
};
use crate::gpu::shader::{ShaderStage, TranslateOptions, translate_shader_to_msl};
use crate::guest_memory::{read_bytes, read_u32, read_u64, write_bytes};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

// ── Records ────────────────────────────────────────────────────────────────

/// One live `ID3D12RootSignature`.
pub(crate) struct RootSignatureRecord {
    /// The parsed description the blob carried.
    pub(crate) desc: RootSignatureDesc,
}

impl std::fmt::Debug for RootSignatureRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RootSignatureRecord")
            .field("version", &self.desc.version)
            .field("parameters", &self.desc.parameters.len())
            .field("static_samplers", &self.desc.static_samplers.len())
            .finish()
    }
}

/// What kind of pipeline a state object was created as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PipelineKind {
    /// `CreateGraphicsPipelineState`.
    Graphics,
    /// `CreateComputePipelineState`.
    Compute,
}

/// The fields of a pipeline-state description the Metal pipeline is built from,
/// in the guest's own enum values.
///
/// Kept as the guest's numbers rather than as Metal enums because a
/// [`PipelineStateRecord`] is also what an `ID3D12PipelineLibrary` stores: a
/// cached pipeline has to survive a round trip through a byte container, and a
/// `DXGI_FORMAT` is a `u32` at both ends of it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct PsoShape {
    /// `D3D12_PRIMITIVE_TOPOLOGY_TYPE`.
    pub(crate) topology: u32,
    /// `DXGI_FORMAT` of every colour attachment, in slot order.
    pub(crate) render_targets: Vec<u32>,
    /// `DXGI_FORMAT` of the depth-stencil attachment, or 0 for none.
    pub(crate) depth_format: u32,
    /// `DXGI_SAMPLE_DESC::Count`.
    pub(crate) sample_count: u32,
}

/// The guest bytecode a pipeline state was built from.
///
/// A PSO is created from bytecode and then has no way to hand it back; keeping
/// the bytes is what makes `ID3D12PipelineLibrary::StorePipeline` able to
/// serialize a pipeline at all, and what lets a library reload one in a session
/// where the guest's original allocation is long gone.
#[derive(Debug, Clone, Default)]
pub(crate) struct PipelineShaders {
    /// The vertex stage, for a graphics pipeline.
    pub(crate) vertex: Option<Vec<u8>>,
    /// The pixel stage, for a graphics pipeline.
    pub(crate) pixel: Option<Vec<u8>>,
    /// The compute stage, for a compute pipeline.
    pub(crate) compute: Option<Vec<u8>>,
    /// The description fields the pipeline state bakes in.
    pub(crate) shape: PsoShape,
}

/// One live `ID3D12PipelineState`.
pub(crate) struct PipelineStateRecord {
    /// Graphics or compute.
    kind: PipelineKind,
    /// The Metal render pipeline, when the shaders translated and Metal accepted
    /// them.
    graphics: Option<RenderPipelineState>,
    /// The Metal compute pipeline, under the same conditions.
    compute: Option<ComputePipeline>,
    /// Whether the guest's bytecode translated at all — a pipeline whose shaders
    /// WIE refused is still a valid object, but its draws are skipped.
    translated: bool,
    /// The bytecode and description the object was built from.
    shaders: PipelineShaders,
}

impl PipelineStateRecord {
    /// The Metal render pipeline, when this object has one.
    pub(crate) const fn graphics(&self) -> Option<&RenderPipelineState> {
        self.graphics.as_ref()
    }

    /// The Metal compute pipeline, when this object has one.
    pub(crate) const fn compute(&self) -> Option<&ComputePipeline> {
        self.compute.as_ref()
    }

    /// Whether the guest's shaders translated.
    pub(crate) const fn translated(&self) -> bool {
        self.translated
    }

    /// Graphics or compute.
    pub(crate) const fn kind(&self) -> PipelineKind {
        self.kind
    }

    /// The bytecode and description this object was built from.
    pub(crate) const fn shaders(&self) -> &PipelineShaders {
        &self.shaders
    }
}

impl std::fmt::Debug for PipelineStateRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipelineStateRecord")
            .field("kind", &self.kind)
            .field("graphics", &self.graphics.is_some())
            .field("compute", &self.compute.is_some())
            .field("translated", &self.translated)
            .finish()
    }
}

/// One live `ID3D12CommandSignature`.
pub(crate) struct CommandSignatureRecord {
    /// The guest's `D3D12_COMMAND_SIGNATURE_DESC` bytes, echoed by `GetDesc`.
    pub(crate) desc: [u8; COMMAND_SIGNATURE_DESC_BYTES],
}

impl std::fmt::Debug for CommandSignatureRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandSignatureRecord").finish()
    }
}

/// Guest bytes of `D3D12_COMMAND_SIGNATURE_DESC`: `ByteStride`,
/// `NumArgumentDescs`, `pArgumentDescs`, `NodeMask`.
pub(crate) const COMMAND_SIGNATURE_DESC_BYTES: usize = 24;
/// Guest bytes of `D3D12_QUERY_HEAP_DESC`: `Type`, `Count`, `NodeMask`.
pub(crate) const QUERY_HEAP_DESC_BYTES: usize = 16;

// ── Query heaps ────────────────────────────────────────────────────────────

/// `D3D12_QUERY_HEAP_TYPE_OCCLUSION`.
pub(crate) const QUERY_HEAP_OCCLUSION: u32 = 0;
/// `D3D12_QUERY_HEAP_TYPE_TIMESTAMP`.
pub(crate) const QUERY_HEAP_TIMESTAMP: u32 = 1;
/// `D3D12_QUERY_HEAP_TYPE_PIPELINE_STATISTICS`.
pub(crate) const QUERY_HEAP_PIPELINE_STATISTICS: u32 = 2;
/// `D3D12_QUERY_HEAP_TYPE_SO_STATISTICS`.
pub(crate) const QUERY_HEAP_SO_STATISTICS: u32 = 3;

/// `D3D12_QUERY_TYPE_OCCLUSION`.
pub(crate) const QUERY_TYPE_OCCLUSION: u32 = 0;
/// `D3D12_QUERY_TYPE_BINARY_OCCLUSION`.
pub(crate) const QUERY_TYPE_BINARY_OCCLUSION: u32 = 1;
/// `D3D12_QUERY_TYPE_TIMESTAMP`.
pub(crate) const QUERY_TYPE_TIMESTAMP: u32 = 2;
/// `D3D12_QUERY_TYPE_PIPELINE_STATISTICS`.
pub(crate) const QUERY_TYPE_PIPELINE_STATISTICS: u32 = 3;

/// Words in `D3D12_QUERY_DATA_PIPELINE_STATISTICS` (eleven `UINT64`s).
pub(crate) const PIPELINE_STATISTICS_WORDS: usize = 11;
/// Bytes one resolved `D3D12_QUERY_DATA_PIPELINE_STATISTICS` occupies.
pub(crate) const PIPELINE_STATISTICS_BYTES: usize = PIPELINE_STATISTICS_WORDS * 8;
/// Bytes one occlusion or timestamp result occupies.
pub(crate) const QUERY_RESULT_BYTES: usize = 8;
/// Bytes one `D3D12_QUERY_DATA_SO_STATISTICS` occupies: two `UINT64`s.
pub(crate) const SO_STATISTICS_BYTES: usize = 16;

/// The byte size one resolved result of `resolution` occupies, or `None` for a
/// `D3D12_QUERY_TYPE` WIE does not model.
///
/// The size is what `ResolveQueryData` advances by per query, so it has to be
/// the API's own number: a guest sizes its readback buffer from it.
pub(crate) const fn query_result_bytes(resolution: u32) -> Option<usize> {
    Some(match resolution {
        QUERY_TYPE_OCCLUSION | QUERY_TYPE_BINARY_OCCLUSION | QUERY_TYPE_TIMESTAMP => {
            QUERY_RESULT_BYTES
        }
        QUERY_TYPE_PIPELINE_STATISTICS => PIPELINE_STATISTICS_BYTES,
        // SO_STATISTICS_STREAM0 … STREAM3 and SO_OVERFLOW.
        4..=7 => SO_STATISTICS_BYTES,
        _ => return None,
    })
}

/// Whether `resolution` may be recorded against a heap of `kind`.
///
/// D3D12 fixes one query type per heap type, and a guest that crosses them reads
/// a result its heap never measured — so the mismatch is refused at the call.
pub(crate) const fn query_fits_heap(kind: u32, resolution: u32) -> bool {
    match resolution {
        QUERY_TYPE_OCCLUSION | QUERY_TYPE_BINARY_OCCLUSION => kind == QUERY_HEAP_OCCLUSION,
        QUERY_TYPE_TIMESTAMP => kind == QUERY_HEAP_TIMESTAMP,
        QUERY_TYPE_PIPELINE_STATISTICS => kind == QUERY_HEAP_PIPELINE_STATISTICS,
        4..=7 => kind == QUERY_HEAP_SO_STATISTICS,
        _ => false,
    }
}

/// One slot of a query heap: what was asked, and what it answered.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct QuerySlot {
    /// The host tick `BeginQuery` recorded, while the query is open.
    begun: Option<u64>,
    /// The `D3D12_QUERY_TYPE` the slot was last written with.
    resolution: u32,
    /// The 64-bit answer: a GPU timestamp, or the samples that passed.
    value: u64,
    /// The pipeline-statistics answer, in `D3D12_QUERY_DATA_PIPELINE_STATISTICS`
    /// field order.
    stats: [u64; PIPELINE_STATISTICS_WORDS],
}

/// One live `ID3D12QueryHeap`.
///
/// The slots are the whole state: `BeginQuery` opens one, `EndQuery` fills it,
/// and `ResolveQueryData` copies the results into the destination buffer. An
/// occlusion slot is filled *after* the submission that counted it completes,
/// because Metal writes the visibility counter when the draw reaches it.
pub(crate) struct QueryHeapRecord {
    /// `D3D12_QUERY_HEAP_TYPE`.
    kind: u32,
    /// `D3D12_QUERY_HEAP_DESC::Count`.
    count: u32,
    /// One slot per query.
    slots: Vec<QuerySlot>,
    /// The Metal buffer Metal counts occlusion samples into, when there is a
    /// device to count on.
    visibility: Option<Buffer>,
}

impl QueryHeapRecord {
    /// A heap of `count` slots of `kind`, with a visibility buffer when the kind
    /// counts samples and a Metal device exists to count them.
    pub(crate) fn new(kind: u32, count: u32) -> Self {
        let slots = vec![QuerySlot::default(); usize::try_from(count).unwrap_or(0)];
        Self {
            kind,
            count,
            slots,
            visibility: visibility_buffer(kind, count),
        }
    }

    /// `D3D12_QUERY_HEAP_TYPE`.
    pub(crate) const fn kind(&self) -> u32 {
        self.kind
    }

    /// `D3D12_QUERY_HEAP_DESC::Count`.
    pub(crate) const fn count(&self) -> u32 {
        self.count
    }

    /// The Metal visibility-result buffer, when this heap counts samples.
    pub(crate) const fn visibility(&self) -> Option<&Buffer> {
        self.visibility.as_ref()
    }

    /// One slot, when `index` is inside the heap.
    pub(crate) fn slot(&self, index: u32) -> Option<&QuerySlot> {
        self.slots.get(usize::try_from(index).ok()?)
    }

    /// One slot, mutably, when `index` is inside the heap.
    pub(crate) fn slot_mut(&mut self, index: u32) -> Option<&mut QuerySlot> {
        self.slots.get_mut(usize::try_from(index).ok()?)
    }

    /// Open slot `index` for `resolution`, returning whether it exists.
    ///
    /// The result a previous pass wrote is cleared: D3D12 leaves the value
    /// undefined until the query closes, and stale bytes read as a measurement
    /// nobody made.
    pub(crate) fn begin(&mut self, index: u32, resolution: u32, ticks: u64) -> bool {
        match self.slot_mut(index) {
            Some(slot) => {
                slot.begun = Some(ticks);
                slot.resolution = resolution;
                slot.value = 0;
                slot.stats = [0; PIPELINE_STATISTICS_WORDS];
                true
            }
            None => false,
        }
    }

    /// Close slot `index` with the 64-bit `value` a timestamp query measured.
    pub(crate) fn end_value(&mut self, index: u32, value: u64) -> bool {
        match self.slot_mut(index) {
            Some(slot) => {
                slot.begun = None;
                slot.value = value;
                true
            }
            None => false,
        }
    }

    /// Close slot `index` with the pipeline statistics the stream asked for.
    pub(crate) fn end_stats(
        &mut self,
        index: u32,
        stats: [u64; PIPELINE_STATISTICS_WORDS],
    ) -> bool {
        match self.slot_mut(index) {
            Some(slot) => {
                slot.begun = None;
                slot.stats = stats;
                true
            }
            None => false,
        }
    }

    /// Take `values` — the samples Metal counted — into the open slots.
    ///
    /// Called after the submission that counted them completes, since that is
    /// when Metal publishes the counter.
    pub(crate) fn absorb_visibility(&mut self, values: &[u64]) {
        for (slot, value) in self.slots.iter_mut().zip(values) {
            if matches!(
                slot.resolution,
                QUERY_TYPE_OCCLUSION | QUERY_TYPE_BINARY_OCCLUSION
            ) {
                slot.value = if slot.resolution == QUERY_TYPE_BINARY_OCCLUSION {
                    u64::from(*value != 0)
                } else {
                    *value
                };
            }
        }
    }

    /// The bytes one resolved result of `resolution` occupies in a destination
    /// buffer, or `None` when the slot was never written.
    pub(crate) fn resolved_bytes(&self, index: u32, resolution: u32) -> Option<Vec<u8>> {
        let slot = self.slot(index)?;
        Some(match resolution {
            QUERY_TYPE_OCCLUSION | QUERY_TYPE_BINARY_OCCLUSION | QUERY_TYPE_TIMESTAMP => {
                slot.value.to_le_bytes().to_vec()
            }
            QUERY_TYPE_PIPELINE_STATISTICS => {
                let mut bytes = Vec::with_capacity(PIPELINE_STATISTICS_BYTES);
                for word in slot.stats {
                    bytes.extend_from_slice(&word.to_le_bytes());
                }
                bytes
            }
            4..=7 => vec![0_u8; SO_STATISTICS_BYTES],
            _ => return None,
        })
    }
}

impl std::fmt::Debug for QueryHeapRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueryHeapRecord")
            .field("kind", &self.kind)
            .field("count", &self.count)
            .field("visibility", &self.visibility.is_some())
            .finish()
    }
}

/// A shared-storage buffer Metal writes one `u64` per sample into.
///
/// `None` without a Metal device, or for a heap that measures something other
/// than samples: a timestamp query reads the GPU clock, not this buffer.
fn visibility_buffer(kind: u32, count: u32) -> Option<Buffer> {
    if kind != QUERY_HEAP_OCCLUSION || count == 0 {
        return None;
    }
    let gpu = crate::gpu::shared_gpu()?;
    let len = u64::from(count).checked_mul(safe_metal::query::VISIBILITY_SLOT_LEN)?;
    match Buffer::new(gpu.device(), len, BufferStorage::Shared) {
        Ok(buffer) => Some(buffer),
        Err(error) => {
            tracing::debug!(target: "wied3d12", %error, "visibility buffer creation failed");
            None
        }
    }
}

// ── `D3D12_GRAPHICS_PIPELINE_STATE_DESC` field offsets ─────────────────────
//
// Taken from the Windows SDK's `d3d12.h`, in declaration order. The layout is
// asserted against the struct's own size at the bottom of this block: a field
// added or reordered upstream breaks the `assert!` rather than silently shifting
// every offset past it.

/// `ID3D12RootSignature *pRootSignature`.
const PSO_ROOT_SIGNATURE: u64 = 0;
/// `D3D12_SHADER_BYTECODE VS`.
const PSO_VS: u64 = 8;
/// `D3D12_SHADER_BYTECODE PS`.
const PSO_PS: u64 = 24;
/// `D3D12_STREAM_OUTPUT_DESC` is 32 bytes and has no field WIE reads.
const PSO_STREAM_OUTPUT_BYTES: u64 = 32;
/// `D3D12_BLEND_DESC`: two `BOOL`s plus eight 40-byte render-target blocks.
const PSO_BLEND_STATE_BYTES: u64 = 328;
/// `D3D12_RASTERIZER_DESC` is 44 bytes and is not read past `CullMode` here.
const PSO_RASTERIZER_BYTES: u64 = 44;
/// `D3D12_DEPTH_STENCIL_DESC` is 60 bytes.
const PSO_DEPTH_STENCIL_BYTES: u64 = 60;
/// `D3D12_INPUT_LAYOUT_DESC`: a pointer and a count.
const PSO_INPUT_LAYOUT_BYTES: u64 = 16;
/// `UINT SampleMask`.
const PSO_SAMPLE_MASK: u64 = PSO_VS + 5 * 16 + PSO_STREAM_OUTPUT_BYTES + PSO_BLEND_STATE_BYTES;
/// `D3D12_RASTERIZER_DESC`.
const PSO_RASTERIZER: u64 = PSO_SAMPLE_MASK + 4;
/// `D3D12_DEPTH_STENCIL_DESC`.
const PSO_DEPTH_STENCIL: u64 = PSO_RASTERIZER + PSO_RASTERIZER_BYTES;
/// `D3D12_INPUT_LAYOUT_DESC`.
const PSO_INPUT_LAYOUT: u64 = PSO_DEPTH_STENCIL + PSO_DEPTH_STENCIL_BYTES;
/// `D3D12_INDEX_BUFFER_STRIP_CUT_VALUE IBStripCutValue`.
const PSO_IB_STRIP_CUT: u64 = PSO_INPUT_LAYOUT + PSO_INPUT_LAYOUT_BYTES;
/// `D3D12_PRIMITIVE_TOPOLOGY_TYPE PrimitiveTopologyType`.
const PSO_TOPOLOGY_TYPE: u64 = PSO_IB_STRIP_CUT + 4;
/// `UINT NumRenderTargets`.
const PSO_NUM_RENDER_TARGETS: u64 = PSO_TOPOLOGY_TYPE + 4;
/// `DXGI_FORMAT RTVFormats[8]`.
const PSO_RTV_FORMATS: u64 = PSO_NUM_RENDER_TARGETS + 4;
/// `DXGI_FORMAT DSVFormat`.
const PSO_DSV_FORMAT: u64 = PSO_RTV_FORMATS + 8 * 4;
/// `DXGI_SAMPLE_DESC SampleDesc`.
const PSO_SAMPLE_DESC: u64 = PSO_DSV_FORMAT + 4;
/// `UINT NodeMask`.
const PSO_NODE_MASK: u64 = PSO_SAMPLE_DESC + 8;
/// `D3D12_CACHED_PIPELINE_STATE CachedPSO`.
const PSO_CACHED_PSO: u64 = PSO_NODE_MASK + 4;
/// `D3D12_PIPELINE_STATE_FLAGS Flags`.
const PSO_FLAGS: u64 = PSO_CACHED_PSO + 16;
/// The struct's own size — the anchor for every offset above.
pub(crate) const GRAPHICS_PSO_DESC_BYTES: u64 = PSO_FLAGS + 4;

// ── `D3D12_COMPUTE_PIPELINE_STATE_DESC` ────────────────────────────────────

/// `ID3D12RootSignature *pRootSignature`.
const CPSO_ROOT_SIGNATURE: u64 = 0;
/// `D3D12_SHADER_BYTECODE CS`.
const CPSO_CS: u64 = 8;
/// `UINT NodeMask`.
const CPSO_NODE_MASK: u64 = 24;
/// `D3D12_CACHED_PIPELINE_STATE CachedPSO`.
const CPSO_CACHED_PSO: u64 = 32;
/// The struct's own size.
pub(crate) const COMPUTE_PSO_DESC_BYTES: u64 = 52;

// The layout above is pinned: a field added or reordered upstream breaks these
// assertions instead of silently shifting every offset past it.
const _: () = {
    assert!(GRAPHICS_PSO_DESC_BYTES == 652);
    assert!(PSO_NODE_MASK == 628);
    assert!(PSO_CACHED_PSO == 632);
    assert!(PSO_FLAGS == 648);
    assert!(COMPUTE_PSO_DESC_BYTES == 52);
    assert!(CPSO_NODE_MASK == 24);
    assert!(CPSO_CACHED_PSO == 32);
};

// ── Shader compilation ─────────────────────────────────────────────────────

/// One shader's translated source, or the reason it was refused.
struct Compiled {
    /// The Metal library the shader compiled into.
    library: Library,
    /// The entry point inside it.
    entry_point: String,
}

/// Translate `bytecode` for `stage` and compile it into a Metal library.
///
/// # Errors
///
/// The front end refused the bytecode, or Metal refused the MSL it produced.
/// The entry-point name the generated MSL carries.
///
/// D3D's bytecode names no entry point, and the front end's default `main` is a
/// reserved identifier in MSL: Naga's Metal back end writes it as `main_`, so the
/// name the front end reports and the name the library exports would differ. Asking
/// for a name Naga keeps verbatim makes the two the same string.
const ENTRY_POINT: &str = "wie_main";

fn compile_stage(bytecode: &[u8], stage: ShaderStage) -> Result<Compiled> {
    let options = TranslateOptions {
        msl_version: crate::gpu::shader::MSL_VERSION,
        entry_point: Some(ENTRY_POINT.to_owned()),
    };
    let translated = translate_shader_to_msl(bytecode, &options)
        .map_err(|error| anyhow::anyhow!("{} shader: {error}", stage.name()))?;
    let gpu = crate::gpu::shared_gpu().context("no Metal device")?;
    let library = Library::from_source(
        gpu.device(),
        &translated.msl_source,
        &CompileOptions::default(),
    )
    .map_err(|error| anyhow::anyhow!("Metal refused the {} MSL: {error}", stage.name()))?;
    Ok(Compiled {
        library,
        entry_point: translated.entry_point,
    })
}

/// The guest bytecode behind a `D3D12_SHADER_BYTECODE` field at `offset`.
///
/// Returns `None` for an absent shader (a zero length, which is how D3D12 says
/// "this stage is unused") and an error for a length with no pointer.
fn read_bytecode(ctx: &mut HandlerContext<'_>, base: u64, offset: u64) -> Result<Option<Vec<u8>>> {
    let pointer = read_u64(&mut *ctx.engine, base + offset)?;
    let length = read_u64(&mut *ctx.engine, base + offset + 8)?;
    if length == 0 {
        return Ok(None);
    }
    if pointer == 0 {
        anyhow::bail!("a {length}-byte shader with a null pointer");
    }
    let len = usize::try_from(length).context("shader bytecode length")?;
    if len > MAX_SHADER_BYTES {
        anyhow::bail!("{len}-byte shader is past WIE's limit");
    }
    let mut bytes = vec![0_u8; len];
    read_bytes(&mut *ctx.engine, pointer, &mut bytes)?;
    Ok(Some(bytes))
}

/// Largest shader bytecode WIE will read (16 MiB).
const MAX_SHADER_BYTES: usize = 16 << 20;

// ── Pipeline creation ──────────────────────────────────────────────────────

/// `ID3D12Device::CreateGraphicsPipelineState`.
pub(crate) fn create_graphics(
    ctx: &mut HandlerContext<'_>,
    descriptor: u64,
    riid: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if descriptor == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    if !crate::d3d12::iid_ok(ctx, riid, crate::d3d12::PIPELINE_STATE_IIDS)? {
        return ctx.finish(crate::d3d12::E_NOINTERFACE);
    }
    // The PSO names the root signature its shaders were compiled against; a
    // pointer WIE never handed out means the guest built the description wrong, and
    // creating a pipeline around it would fail at the first draw instead.
    let root_signature = read_u64(&mut *ctx.engine, descriptor + PSO_ROOT_SIGNATURE)?;
    if root_signature != 0
        && !matches!(
            ctx.state.d3d12().payload(root_signature),
            Some(ObjectPayload::RootSignature(_))
        )
    {
        return ctx.finish(E_INVALIDARG);
    }
    let vertex = read_bytecode(ctx, descriptor, PSO_VS)?;
    let pixel = read_bytecode(ctx, descriptor, PSO_PS)?;
    let Some(vertex) = vertex else {
        return ctx.finish(E_INVALIDARG);
    };
    let shape = shape_of(&mut *ctx.engine, descriptor);
    let record = build_graphics_record(&vertex, pixel.as_deref(), &shape);
    let object = alloc_object(
        ctx,
        IFACE_PIPELINE_STATE,
        PIPELINE_STATE_SLOTS,
        ObjectPayload::PipelineState(Box::new(record)),
    )?;
    hand_out(ctx, object, out)
}

/// `ID3D12Device::CreateComputePipelineState`.
pub(crate) fn create_compute(
    ctx: &mut HandlerContext<'_>,
    descriptor: u64,
    riid: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if descriptor == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    if !crate::d3d12::iid_ok(ctx, riid, crate::d3d12::PIPELINE_STATE_IIDS)? {
        return ctx.finish(crate::d3d12::E_NOINTERFACE);
    }
    // As for a graphics PSO: a root signature pointer WIE never handed out is a
    // description the guest built wrong.
    let root_signature = read_u64(&mut *ctx.engine, descriptor + CPSO_ROOT_SIGNATURE)?;
    if root_signature != 0
        && !matches!(
            ctx.state.d3d12().payload(root_signature),
            Some(ObjectPayload::RootSignature(_))
        )
    {
        return ctx.finish(E_INVALIDARG);
    }
    let Some(compute) = read_bytecode(ctx, descriptor, CPSO_CS)? else {
        return ctx.finish(E_INVALIDARG);
    };
    let record = build_compute_record(&compute);
    let object = alloc_object(
        ctx,
        IFACE_PIPELINE_STATE,
        PIPELINE_STATE_SLOTS,
        ObjectPayload::PipelineState(Box::new(record)),
    )?;
    hand_out(ctx, object, out)
}

/// Compile a graphics pipeline's shaders and build its record.
///
/// A refused shader is logged and recorded as [`PipelineStateRecord::translated`]
/// `false`; the record still answers `GetCachedBlob` and can be bound, and the
/// command list skips the draws.
fn build_graphics_record(
    vertex: &[u8],
    pixel: Option<&[u8]>,
    shape: &PsoShape,
) -> PipelineStateRecord {
    let mut record = PipelineStateRecord {
        kind: PipelineKind::Graphics,
        graphics: None,
        compute: None,
        translated: false,
        shaders: PipelineShaders {
            vertex: Some(vertex.to_vec()),
            pixel: pixel.map(<[u8]>::to_vec),
            compute: None,
            shape: shape.clone(),
        },
    };
    let vertex_compiled = match compile_stage(vertex, ShaderStage::Vertex) {
        Ok(compiled) => compiled,
        Err(error) => {
            tracing::debug!(target: "wied3d12", %error, "graphics pipeline vertex stage refused");
            return record;
        }
    };
    let pixel_compiled = match pixel {
        Some(bytecode) => match compile_stage(bytecode, ShaderStage::Pixel) {
            Ok(compiled) => Some(compiled),
            Err(error) => {
                tracing::debug!(target: "wied3d12", %error, "graphics pipeline pixel stage refused");
                return record;
            }
        },
        None => None,
    };
    record.translated = true;
    let Ok(vertex_function) = vertex_compiled
        .library
        .function(&vertex_compiled.entry_point)
    else {
        return record;
    };
    let mut description = RenderPipelineDescriptor::new(vertex_function)
        .with_primitive_topology(topology_of(shape.topology))
        .with_sample_count(sample_count_of(shape.sample_count));
    if let Some(pixel_compiled) = pixel_compiled.as_ref() {
        let Ok(fragment_function) = pixel_compiled.library.function(&pixel_compiled.entry_point)
        else {
            return record;
        };
        description = description.with_fragment_function(fragment_function);
    }
    for (index, format) in render_target_formats(shape).into_iter().enumerate() {
        description = description.with_color_attachment(index, ColorAttachment::new(format));
    }
    if let Some(depth) = depth_format_of(shape.depth_format) {
        description = description.with_depth_format(depth);
    }
    let Some(gpu) = crate::gpu::shared_gpu() else {
        return record;
    };
    match RenderPipelineState::new(gpu.device(), &description) {
        Ok(pipeline) => record.graphics = Some(pipeline),
        Err(error) => {
            tracing::debug!(target: "wied3d12", %error, "Metal refused the render pipeline");
        }
    }
    record
}

/// Compile a compute pipeline's shader and build its record.
fn build_compute_record(compute: &[u8]) -> PipelineStateRecord {
    let mut record = PipelineStateRecord {
        kind: PipelineKind::Compute,
        graphics: None,
        compute: None,
        translated: false,
        shaders: PipelineShaders {
            vertex: None,
            pixel: None,
            compute: Some(compute.to_vec()),
            shape: PsoShape::default(),
        },
    };
    let compiled = match compile_stage(compute, ShaderStage::Compute) {
        Ok(compiled) => compiled,
        Err(error) => {
            tracing::debug!(target: "wied3d12", %error, "compute pipeline shader refused");
            return record;
        }
    };
    record.translated = true;
    let Ok(function) = compiled.library.function(&compiled.entry_point) else {
        return record;
    };
    let Some(gpu) = crate::gpu::shared_gpu() else {
        return record;
    };
    match ComputePipeline::new(gpu.device(), &function) {
        Ok(pipeline) => record.compute = Some(pipeline),
        Err(error) => {
            tracing::debug!(target: "wied3d12", %error, "Metal refused the compute pipeline");
        }
    }
    record
}

/// Build a graphics pipeline state from cached bytecode, for
/// `ID3D12PipelineLibrary::LoadGraphicsPipeline`.
pub(crate) fn build_graphics_from_cache(
    vertex: &[u8],
    pixel: Option<&[u8]>,
    shape: &PsoShape,
) -> PipelineStateRecord {
    build_graphics_record(vertex, pixel, shape)
}

/// Build a compute pipeline state from cached bytecode, for
/// `ID3D12PipelineLibrary::LoadComputePipeline`.
pub(crate) fn build_compute_from_cache(compute: &[u8]) -> PipelineStateRecord {
    build_compute_record(compute)
}

/// The `PsoShape` a `D3D12_GRAPHICS_PIPELINE_STATE_DESC` at `descriptor`
/// declares.
pub(crate) fn shape_of(engine: &mut dyn wie_cpu::CpuEngine, descriptor: u64) -> PsoShape {
    let count = match read_u32(engine, descriptor + PSO_NUM_RENDER_TARGETS) {
        Ok(count) if count <= 8 => count,
        _ => 1,
    };
    let mut render_targets = Vec::with_capacity(usize::try_from(count).unwrap_or(1));
    for index in 0..count {
        let offset = PSO_RTV_FORMATS + u64::from(index) * 4;
        render_targets.push(read_u32(engine, descriptor + offset).unwrap_or(0));
    }
    PsoShape {
        topology: read_u32(engine, descriptor + PSO_TOPOLOGY_TYPE).unwrap_or(3),
        render_targets,
        depth_format: read_u32(engine, descriptor + PSO_DSV_FORMAT).unwrap_or(0),
        sample_count: read_u32(engine, descriptor + PSO_SAMPLE_DESC).unwrap_or(1),
    }
}

/// The colour attachment formats a graphics PSO declares.
///
/// An unmapped `DXGI_FORMAT` becomes `Bgra8Unorm`, which is what WIE's own render
/// targets use; a wrong-but-plausible format is far better here than no attachment
/// at all, because Metal refuses a pipeline with zero attachments.
fn render_target_formats(shape: &PsoShape) -> Vec<ColorFormat> {
    let mut formats: Vec<ColorFormat> = shape
        .render_targets
        .iter()
        .map(|format| color_format(*format).unwrap_or(ColorFormat::Bgra8Unorm))
        .collect();
    if formats.is_empty() {
        formats.push(ColorFormat::Bgra8Unorm);
    }
    formats
}

/// `DXGI_FORMAT` → Metal colour attachment format.
pub(crate) fn color_format(format: u32) -> Option<ColorFormat> {
    Some(match format {
        // DXGI_FORMAT_R32G32B32A32_FLOAT
        2 => ColorFormat::Rgba32Float,
        // DXGI_FORMAT_R16G16B16A16_FLOAT
        10 => ColorFormat::Rgba16Float,
        // DXGI_FORMAT_R8G8B8A8_UNORM
        28 => ColorFormat::Rgba8Unorm,
        // DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
        29 => ColorFormat::Rgba8UnormSrgb,
        // DXGI_FORMAT_R32_FLOAT
        41 => ColorFormat::R32Float,
        // DXGI_FORMAT_R8_UNORM
        61 => ColorFormat::R8Unorm,
        // DXGI_FORMAT_B8G8R8A8_UNORM
        87 => ColorFormat::Bgra8Unorm,
        // DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        91 => ColorFormat::Bgra8UnormSrgb,
        // DXGI_FORMAT_R10G10B10A2_UNORM
        24 => ColorFormat::Rgb10a2Unorm,
        _ => return None,
    })
}

/// The depth attachment format, when the PSO declares one.
fn depth_format_of(format: u32) -> Option<ColorFormat> {
    Some(match format {
        // DXGI_FORMAT_D32_FLOAT
        40 => ColorFormat::Depth32Float,
        // DXGI_FORMAT_D24_UNORM_S8_UINT
        45 => ColorFormat::Depth32FloatStencil8,
        // DXGI_FORMAT_D16_UNORM
        55 => ColorFormat::Depth16Unorm,
        _ => return None,
    })
}

/// The PSO's sample count, clamped to what Metal supports.
///
/// Metal accepts 1, 2, 4 and 8 samples; any other count is a description WIE
/// cannot build, and one sample is the honest floor rather than a pipeline whose
/// attachment mismatch would fail at the first draw.
pub(crate) fn sample_count_of(count: u32) -> u32 {
    if matches!(count, 1 | 2 | 4 | 8) {
        count
    } else {
        1
    }
}

/// `D3D12_PRIMITIVE_TOPOLOGY_TYPE` → Metal topology.
pub(crate) fn topology_of(topology: u32) -> PrimitiveTopology {
    match topology {
        // D3D12_PRIMITIVE_TOPOLOGY_TYPE_POINT
        1 => PrimitiveTopology::Point,
        // D3D12_PRIMITIVE_TOPOLOGY_TYPE_LINE
        2 => PrimitiveTopology::Line,
        _ => PrimitiveTopology::Triangle,
    }
}

// ── `ID3D12PipelineState` ──────────────────────────────────────────────────

/// `ID3D12PipelineState` vtable.
pub(crate) fn dispatch_pipeline_state(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = crate::d3d12::dispatch_twelve_object(ctx, slot)? {
        return Ok(result);
    }
    match slot {
        // 7: GetDevice
        7 => crate::d3d12::dispatch_get_device(ctx),
        // 8: GetCachedBlob(this, ID3DBlob **ppBlob). WIE keeps no cache: the blob
        // is the guest's own input, and inventing one would claim a cache hit
        // that never happened.
        8 => {
            let out = arg(&mut *ctx.engine, 1)?;
            if out != 0 {
                write_u64_zero(ctx, out)?;
            }
            ctx.finish(E_NOTIMPL)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// Write a zero `u64` to a guest out-pointer.
fn write_u64_zero(ctx: &mut HandlerContext<'_>, address: u64) -> Result<()> {
    crate::guest_memory::write_u64(&mut *ctx.engine, address, 0)
}

// ── `ID3D12RootSignature` ──────────────────────────────────────────────────

/// `ID3D12RootSignature` vtable: `ID3D12DeviceChild` and nothing more.
pub(crate) fn dispatch_root_signature(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = crate::d3d12::dispatch_twelve_object(ctx, slot)? {
        return Ok(result);
    }
    match slot {
        // 7: GetDevice
        7 => crate::d3d12::dispatch_get_device(ctx),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `ID3D12Device::CreateRootSignature(nodeMask, pBlob, blobLength, riid, ppv)`.
pub(crate) fn create_root_signature(
    ctx: &mut HandlerContext<'_>,
    descriptor: u64,
    length: u64,
    riid: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if descriptor == 0 || length == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    if !crate::d3d12::iid_ok(ctx, riid, crate::d3d12::ROOT_SIGNATURE_IIDS)? {
        return ctx.finish(crate::d3d12::E_NOINTERFACE);
    }
    let len = match usize::try_from(length) {
        Ok(len) if len <= MAX_DESERIALIZE_BYTES => len,
        _ => return ctx.finish(E_INVALIDARG),
    };
    let mut bytes = vec![0_u8; len];
    read_bytes(&mut *ctx.engine, descriptor, &mut bytes)?;
    let desc = match RootSignatureDesc::deserialize(&bytes) {
        Ok(desc) => desc,
        Err(error) => {
            tracing::debug!(target: "wied3d12", %error, "root signature blob refused");
            return ctx.finish(E_INVALIDARG);
        }
    };
    let object = alloc_object(
        ctx,
        IFACE_ROOT_SIGNATURE,
        ROOT_SIGNATURE_SLOTS,
        ObjectPayload::RootSignature(Box::new(RootSignatureRecord { desc })),
    )?;
    hand_out(ctx, object, out)
}

/// Largest root-signature blob `CreateRootSignature` will read.
const MAX_DESERIALIZE_BYTES: usize = 1 << 20;

// ── `ID3D12CommandSignature` ───────────────────────────────────────────────

/// `ID3D12Device::CreateCommandSignature`.
pub(crate) fn create_command_signature(
    ctx: &mut HandlerContext<'_>,
    descriptor: u64,
    _root_signature: u64,
    riid: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if descriptor == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    if !crate::d3d12::iid_ok(ctx, riid, crate::d3d12::COMMAND_SIGNATURE_IIDS)? {
        return ctx.finish(crate::d3d12::E_NOINTERFACE);
    }
    let mut desc = [0_u8; COMMAND_SIGNATURE_DESC_BYTES];
    read_bytes(&mut *ctx.engine, descriptor, &mut desc)?;
    let object = alloc_object(
        ctx,
        IFACE_COMMAND_SIGNATURE,
        COMMAND_SIGNATURE_SLOTS,
        ObjectPayload::CommandSignature(CommandSignatureRecord { desc }),
    )?;
    hand_out(ctx, object, out)
}

/// `ID3D12CommandSignature` vtable.
pub(crate) fn dispatch_command_signature(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = crate::d3d12::dispatch_twelve_object(ctx, slot)? {
        return Ok(result);
    }
    let this = ctx.engine.read_rcx()?;
    match slot {
        // 7: GetDevice
        7 => crate::d3d12::dispatch_get_device(ctx),
        // 8: GetDesc(this, D3D12_COMMAND_SIGNATURE_DESC *pDesc)
        8 => {
            let out = arg(&mut *ctx.engine, 1)?;
            let desc = match ctx.state.d3d12().payload(this) {
                Some(ObjectPayload::CommandSignature(record)) => record.desc,
                _ => return ctx.finish(E_INVALIDARG),
            };
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_bytes(&mut *ctx.engine, out, &desc)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── `ID3D12QueryHeap` ──────────────────────────────────────────────────────

/// `ID3D12Device::CreateQueryHeap`.
pub(crate) fn create_query_heap(
    ctx: &mut HandlerContext<'_>,
    descriptor: u64,
    riid: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if descriptor == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    if !iid_ok(ctx, riid, QUERY_HEAP_IIDS)? {
        return ctx.finish(crate::d3d12::E_NOINTERFACE);
    }
    let mut desc = [0_u8; QUERY_HEAP_DESC_BYTES];
    read_bytes(&mut *ctx.engine, descriptor, &mut desc)?;
    let kind = read_u32(&mut *ctx.engine, descriptor)?;
    let count = read_u32(&mut *ctx.engine, descriptor + 4)?;
    if count == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    // The four heap types WIE measures. Anything else — a video-decode statics
    // heap, a type a newer SDK added — has no counter WIE can read, so the object
    // is refused rather than handed out with every query answering zero.
    if !matches!(
        kind,
        QUERY_HEAP_OCCLUSION
            | QUERY_HEAP_TIMESTAMP
            | QUERY_HEAP_PIPELINE_STATISTICS
            | QUERY_HEAP_SO_STATISTICS
    ) {
        return ctx.finish(E_INVALIDARG);
    }
    tracing::trace!(target: "wied3d12", kind, count, "query heap created");
    let object = alloc_object(
        ctx,
        IFACE_QUERY_HEAP,
        QUERY_HEAP_SLOTS,
        ObjectPayload::QueryHeap(Box::new(QueryHeapRecord::new(kind, count))),
    )?;
    hand_out(ctx, object, out)
}

/// `ID3D12QueryHeap` vtable: `ID3D12DeviceChild` and `GetDevice`.
pub(crate) fn dispatch_query_heap(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = crate::d3d12::dispatch_twelve_object(ctx, slot)? {
        return Ok(result);
    }
    match slot {
        7 => crate::d3d12::dispatch_get_device(ctx),
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── State helpers ──────────────────────────────────────────────────────────

impl D3D12State {
    /// The pipeline state object at `object`, when it is one.
    pub(crate) fn pipeline(&self, object: u64) -> Option<&PipelineStateRecord> {
        match self.payload(object) {
            Some(ObjectPayload::PipelineState(record)) => Some(record),
            _ => None,
        }
    }

    /// The query heap at `object`, when it is one.
    pub(crate) fn query_heap(&self, object: u64) -> Option<&QueryHeapRecord> {
        match self.payload(object) {
            Some(ObjectPayload::QueryHeap(record)) => Some(record),
            _ => None,
        }
    }

    /// The query heap at `object`, for mutation.
    pub(crate) fn query_heap_mut(&mut self, object: u64) -> Option<&mut QueryHeapRecord> {
        match self.payload_mut(object) {
            Some(ObjectPayload::QueryHeap(record)) => Some(record),
            _ => None,
        }
    }

    /// The root signature at `object`, when it is one.
    pub(crate) fn root_signature(&self, object: u64) -> Option<&RootSignatureRecord> {
        match self.payload(object) {
            Some(ObjectPayload::RootSignature(record)) => Some(record),
            _ => None,
        }
    }
}
