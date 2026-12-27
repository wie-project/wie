//! `ID3D12PipelineLibrary` — a guest's own pipeline state cache, with a real
//! serialized form.
//!
//! # What a library is
//!
//! A guest builds a pipeline once, stores it under a name, and on the next launch
//! asks the library for it by that name before paying for compilation again.
//! Windows backs this with a blob the guest persists. WIE's library keeps the
//! *description* of every stored pipeline — the bytecode of each stage and the
//! `DXGI_FORMAT`/topology/sample-count fields the Metal pipeline bakes in — and
//! writes it into a byte container a guest can store and hand back to
//! `CreatePipelineLibrary`.
//!
//! ```text
//! StorePipeline(name, pso) ──▶ PipelineLibraryRecord::entries[name] = CachedPipeline
//! Serialize()               ──▶ PPL1 container bytes
//! CreatePipelineLibrary(blob)──▶ parse ──▶ entries
//! LoadGraphicsPipeline(name)──▶ recompile from the cached bytecode ──▶ ID3D12PipelineState
//! ```
//!
//! # Why the bytecode, and not just the descriptor
//!
//! `D3D12_GRAPHICS_PIPELINE_STATE_DESC` carries *pointers* to shader bytecode. Those
//! pointers are guest allocations that do not survive the session a library blob is
//! read back in, so a cached descriptor alone would describe a pipeline whose
//! shaders had gone. The container therefore holds the bytes: a load recompiles
//! exactly the shaders the store saw.
//!
//! # The container
//!
//! Little-endian, word-aligned throughout, and refused rather than guessed at:
//!
//! | field | bytes |
//! |---|---|
//! | magic `PPL1` | 4 |
//! | container version (`1`) | 4 |
//! | entry count | 4 |
//! | per entry: kind, name, description fields, stage lengths and bytes | variable |
//!
//! A blob whose magic, version, lengths or totals disagree with its own bytes is
//! `E_INVALIDARG` — never a partially loaded library, because a guest that then
//! "hits" a half-parsed entry would run a pipeline it never described.
//!
//! # Misses
//!
//! `LoadGraphicsPipeline` and `LoadComputePipeline` answer `E_INVALIDARG` for a name
//! the library does not hold, which is what D3D12 documents: the guest's fallback
//! is to compile, and a silent zero would make it run nothing.

use anyhow::{Context as _, Result};

use crate::d3d12::pso::{self, PipelineKind, PsoShape};
use crate::d3d12::{
    D3D12State, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, IFACE_PIPELINE_LIBRARY,
    IFACE_PIPELINE_STATE, ObjectPayload, PIPELINE_LIBRARY_SLOTS, PIPELINE_STATE_SLOTS, S_OK,
    alloc_object, hand_out,
};
use crate::guest_memory::{read_bytes, write_bytes};
use crate::guest_string::read_utf16_lossy;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

// ── Container layout ───────────────────────────────────────────────────────

/// Container magic: `PPL1`.
pub(crate) const MAGIC: [u8; 4] = *b"PPL1";
/// The container version this module writes and reads.
pub(crate) const VERSION: u32 = 1;
/// Longest pipeline name WIE stores, in UTF-16 units.
const MAX_NAME_UNITS: usize = 256;
/// Largest serialized library WIE will read or write (64 MiB).
pub(crate) const MAX_LIBRARY_BYTES: usize = 64 << 20;
/// Most pipelines one library may hold.
pub(crate) const MAX_ENTRIES: usize = 4096;

/// `PipelineKind` as the container's `u32`.
const fn kind_word(kind: PipelineKind) -> u32 {
    match kind {
        PipelineKind::Graphics => 0,
        PipelineKind::Compute => 1,
    }
}

/// The `PipelineKind` a container word names.
const fn kind_of(word: u32) -> Option<PipelineKind> {
    match word {
        0 => Some(PipelineKind::Graphics),
        1 => Some(PipelineKind::Compute),
        _ => None,
    }
}

// ── Records ────────────────────────────────────────────────────────────────

/// One stored pipeline: everything needed to build it again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CachedPipeline {
    /// Graphics or compute.
    kind: PipelineKind,
    /// The description fields the pipeline state bakes in.
    shape: PsoShape,
    /// The vertex stage's bytecode, for a graphics pipeline.
    vertex: Option<Vec<u8>>,
    /// The pixel stage's bytecode, for a graphics pipeline.
    pixel: Option<Vec<u8>>,
    /// The compute stage's bytecode, for a compute pipeline.
    compute: Option<Vec<u8>>,
}

impl CachedPipeline {
    /// The entry a stored pipeline state describes.
    pub(crate) fn of(kind: PipelineKind, shape: PsoShape, shaders: &pso::PipelineShaders) -> Self {
        Self {
            kind,
            shape,
            vertex: shaders.vertex.clone(),
            pixel: shaders.pixel.clone(),
            compute: shaders.compute.clone(),
        }
    }

    /// Graphics or compute.
    pub(crate) const fn kind(&self) -> PipelineKind {
        self.kind
    }

    /// The description the pipeline state bakes in.
    pub(crate) const fn shape(&self) -> &PsoShape {
        &self.shape
    }

    /// How many bytes the entry occupies in a serialized container.
    fn serialized_len(&self) -> usize {
        let mut len = 4 + 4 + 4 + 4; // kind, name length, shape words
        len += 4 * self.shape.render_targets.len();
        len += 4; // depth format
        len += 4; // sample count
        len += stage_len(self.vertex.as_deref());
        len += stage_len(self.pixel.as_deref());
        len += stage_len(self.compute.as_deref());
        len
    }
}

/// Bytes one `OPTIONAL_STAGE`: a length word and the bytes.
fn stage_len(bytes: Option<&[u8]>) -> usize {
    4 + match bytes {
        Some(bytes) => bytes.len(),
        None => 0,
    }
}

/// One live `ID3D12PipelineLibrary`.
#[derive(Debug, Default)]
pub(crate) struct PipelineLibraryRecord {
    /// The stored pipelines, in insertion order so a serialized container is
    /// byte-identical for the same sequence of stores.
    entries: Vec<(String, CachedPipeline)>,
}

impl PipelineLibraryRecord {
    /// An empty library.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// How many pipelines the library holds.
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// The pipeline stored under `name`.
    pub(crate) fn get(&self, name: &str) -> Option<&CachedPipeline> {
        self.entries
            .iter()
            .find(|(stored, _)| stored == name)
            .map(|(_, pipeline)| pipeline)
    }

    /// Store `pipeline` under `name`, replacing an earlier entry of that name.
    ///
    /// Reports `false` when the library is full — the bound keeps one guest from
    /// growing a library without limit, and the failure is one the store call can
    /// report.
    pub(crate) fn store(&mut self, name: String, pipeline: CachedPipeline) -> bool {
        if let Some(slot) = self.entries.iter_mut().find(|(stored, _)| *stored == name) {
            slot.1 = pipeline;
            return true;
        }
        if self.entries.len() >= MAX_ENTRIES {
            return false;
        }
        self.entries.push((name, pipeline));
        true
    }

    /// The `PPL1` container this library serializes to.
    pub(crate) fn serialize(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(
            16 + self
                .entries
                .iter()
                .map(|(_, p)| p.serialized_len())
                .sum::<usize>(),
        );
        bytes.extend_from_slice(&MAGIC);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        bytes.extend_from_slice(&u32::try_from(self.entries.len()).unwrap_or(0).to_le_bytes());
        for (name, pipeline) in &self.entries {
            push_entry(&mut bytes, name, pipeline);
        }
        bytes
    }

    /// Parse a `PPL1` container.
    ///
    /// # Errors
    ///
    /// The magic or version is not this module's, a length runs past the buffer,
    /// or a count exceeds [`MAX_ENTRIES`] — every one of them a blob a guest
    /// handed in, not a bug in WIE.
    pub(crate) fn deserialize(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 12 {
            anyhow::bail!(
                "a {} -byte library blob is too short to hold a header",
                bytes.len()
            );
        }
        if bytes.get(..4) != Some(&MAGIC[..]) {
            anyhow::bail!("not a PPL1 container");
        }
        let version = read_word(bytes, 4)?;
        if version != VERSION {
            anyhow::bail!("PPL1 container version {version} is not {VERSION}");
        }
        let count = read_word(bytes, 8)?;
        let count = usize::try_from(count).context("entry count")?;
        if count > MAX_ENTRIES {
            anyhow::bail!("{count} entries is past WIE's limit of {MAX_ENTRIES}");
        }
        let mut library = Self {
            entries: Vec::with_capacity(count.min(64)),
        };
        let mut at = 12;
        for _ in 0..count {
            let (name, pipeline, next) = read_entry(bytes, at)?;
            if library.entries.len() >= MAX_ENTRIES {
                anyhow::bail!("more entries than WIE's limit");
            }
            library.entries.push((name, pipeline));
            at = next;
        }
        Ok(library)
    }
}

/// Append one `(name, pipeline)` entry to `bytes`.
fn push_entry(bytes: &mut Vec<u8>, name: &str, pipeline: &CachedPipeline) {
    bytes.extend_from_slice(&kind_word(pipeline.kind).to_le_bytes());
    let units: Vec<u16> = name.encode_utf16().collect();
    let units = units.get(..MAX_NAME_UNITS).unwrap_or(&units);
    bytes.extend_from_slice(&u32::try_from(units.len()).unwrap_or(0).to_le_bytes());
    for unit in units {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes.extend_from_slice(&pipeline.shape.topology.to_le_bytes());
    let targets = u32::try_from(pipeline.shape.render_targets.len()).unwrap_or(0);
    bytes.extend_from_slice(&targets.to_le_bytes());
    for format in &pipeline.shape.render_targets {
        bytes.extend_from_slice(&format.to_le_bytes());
    }
    bytes.extend_from_slice(&pipeline.shape.depth_format.to_le_bytes());
    bytes.extend_from_slice(&pipeline.shape.sample_count.to_le_bytes());
    for stage in [
        pipeline.vertex.as_deref(),
        pipeline.pixel.as_deref(),
        pipeline.compute.as_deref(),
    ] {
        match stage {
            Some(program) => {
                bytes.extend_from_slice(&u32::try_from(program.len()).unwrap_or(0).to_le_bytes());
                bytes.extend_from_slice(program);
            }
            None => bytes.extend_from_slice(&0_u32.to_le_bytes()),
        }
    }
}

/// One little-endian `u32` at `offset`.
fn read_word(bytes: &[u8], offset: usize) -> Result<u32> {
    let slice = bytes
        .get(offset..offset.saturating_add(4))
        .context("a word runs past the library blob")?;
    let word = <[u8; 4]>::try_from(slice).context("one u32")?;
    Ok(u32::from_le_bytes(word))
}

/// One `(name, pipeline)` entry at `offset`, plus the offset after it.
fn read_entry(bytes: &[u8], offset: usize) -> Result<(String, CachedPipeline, usize)> {
    let mut at = offset;
    let kind = kind_of(read_word(bytes, at)?).context("a pipeline kind WIE does not know")?;
    at = at.saturating_add(4);
    let units = usize::try_from(read_word(bytes, at)?).context("name length")?;
    at = at.saturating_add(4);
    if units > MAX_NAME_UNITS {
        anyhow::bail!("a {units}-unit name is past WIE's limit");
    }
    let mut wide = Vec::with_capacity(units);
    for _ in 0..units {
        let slice = bytes
            .get(at..at.saturating_add(2))
            .context("a name unit runs past the library blob")?;
        let unit = <[u8; 2]>::try_from(slice).context("one u16")?;
        wide.push(u16::from_le_bytes(unit));
        at = at.saturating_add(2);
    }
    let name = String::from_utf16(&wide).context("a library name is not valid UTF-16")?;
    let topology = read_word(bytes, at)?;
    at = at.saturating_add(4);
    let targets = usize::try_from(read_word(bytes, at)?).context("render target count")?;
    at = at.saturating_add(4);
    if targets > 8 {
        anyhow::bail!("{targets} render targets is past D3D12's limit of 8");
    }
    let mut render_targets = Vec::with_capacity(targets);
    for _ in 0..targets {
        render_targets.push(read_word(bytes, at)?);
        at = at.saturating_add(4);
    }
    let depth_format = read_word(bytes, at)?;
    at = at.saturating_add(4);
    let sample_count = read_word(bytes, at)?;
    at = at.saturating_add(4);
    let mut stages: [Option<Vec<u8>>; 3] = [None, None, None];
    for slot in &mut stages {
        let len = usize::try_from(read_word(bytes, at)?).context("stage length")?;
        at = at.saturating_add(4);
        if len == 0 {
            continue;
        }
        let program = bytes
            .get(at..at.saturating_add(len))
            .context("a stage's bytecode runs past the library blob")?;
        *slot = Some(program.to_vec());
        at = at.saturating_add(len);
    }
    let [vertex, pixel, compute] = stages;
    Ok((
        name,
        CachedPipeline {
            kind,
            shape: PsoShape {
                topology,
                render_targets,
                depth_format,
                sample_count,
            },
            vertex,
            pixel,
            compute,
        },
        at,
    ))
}

// ── Creation ───────────────────────────────────────────────────────────────

/// `ID3D12Device1::CreatePipelineLibrary(pLibraryBlob, BlobSize, riid,
/// ppPipelineLibrary)`.
///
/// A null blob with a zero size is an empty library; anything else is parsed, and a
/// container this module cannot read is refused rather than half-loaded.
pub(crate) fn create(
    ctx: &mut HandlerContext<'_>,
    blob: u64,
    blob_size: u64,
    riid: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if !crate::d3d12::iid_ok(ctx, riid, crate::d3d12::PIPELINE_LIBRARY_IIDS)? {
        return ctx.finish(crate::d3d12::E_NOINTERFACE);
    }
    let mut library = PipelineLibraryRecord::new();
    if blob != 0 && blob_size != 0 {
        let len = match usize::try_from(blob_size) {
            Ok(len) if len <= MAX_LIBRARY_BYTES => len,
            _ => return ctx.finish(E_INVALIDARG),
        };
        let mut bytes = vec![0_u8; len];
        read_bytes(&mut *ctx.engine, blob, &mut bytes)?;
        library = match PipelineLibraryRecord::deserialize(&bytes) {
            Ok(library) => library,
            Err(error) => {
                tracing::debug!(target: "wied3d12", %error, "pipeline library blob refused");
                return ctx.finish(E_INVALIDARG);
            }
        };
    }
    tracing::trace!(target: "wied3d12", entries = library.len(), "pipeline library created");
    let object = alloc_object(
        ctx,
        IFACE_PIPELINE_LIBRARY,
        PIPELINE_LIBRARY_SLOTS,
        ObjectPayload::PipelineLibrary(Box::new(library)),
    )?;
    hand_out(ctx, object, out)
}

// ── The vtable ─────────────────────────────────────────────────────────────

/// `ID3D12PipelineLibrary` vtable.
pub(crate) fn dispatch(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    if let Some(result) = crate::d3d12::dispatch_twelve_object(ctx, slot)? {
        return Ok(result);
    }
    let this = ctx.engine.read_rcx()?;
    match slot {
        // 7: GetDevice
        7 => crate::d3d12::dispatch_get_device(ctx),
        // 8: GetSerializedSize — a size, not an HRESULT
        8 => {
            let size = match ctx.state.d3d12().pipeline_library(this) {
                Some(library) => library.serialize().len(),
                None => return ctx.finish(E_INVALIDARG),
            };
            ctx.finish(u64::try_from(size).unwrap_or(0))
        }
        // 9: Serialize(void *pData, SIZE_T DataSizeInBytes)
        9 => handle_serialize(ctx, this),
        // 10: StorePipeline(LPCWSTR pName, ID3D12PipelineState *)
        10 => handle_store(ctx, this),
        // 11: LoadGraphicsPipeline(LPCWSTR, const D3D12_GRAPHICS_PIPELINE_STATE_DESC *,
        //     REFIID, void **)
        11 => handle_load(ctx, this, PipelineKind::Graphics),
        // 12: LoadComputePipeline(LPCWSTR, const D3D12_COMPUTE_PIPELINE_STATE_DESC *,
        //     REFIID, void **)
        12 => handle_load(ctx, this, PipelineKind::Compute),
        // 13: ID3D12PipelineLibrary1::LoadPipeline — one name and a stream
        //     description this module does not parse.
        13 => ctx.finish(E_NOTIMPL),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `Serialize`.
fn handle_serialize(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let out = arg(&mut *ctx.engine, 1)?;
    let size = arg(&mut *ctx.engine, 2)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let bytes = match ctx.state.d3d12().pipeline_library(this) {
        Some(library) => library.serialize(),
        None => return ctx.finish(E_INVALIDARG),
    };
    // A destination smaller than the library would be written past, and D3D12
    // documents `GetSerializedSize` as the number to allocate: a short buffer is
    // the guest's mistake, reported rather than overrun.
    if size < u64::try_from(bytes.len()).unwrap_or(u64::MAX) {
        return ctx.finish(E_INVALIDARG);
    }
    write_bytes(&mut *ctx.engine, out, &bytes)?;
    ctx.finish(S_OK)
}

/// `StorePipeline`.
fn handle_store(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let name_pointer = arg(&mut *ctx.engine, 1)?;
    let pipeline_object = arg(&mut *ctx.engine, 2)?;
    if name_pointer == 0 || pipeline_object == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let name = read_utf16_lossy(&mut *ctx.engine, name_pointer, MAX_NAME_UNITS)?;
    let entry = match ctx.state.d3d12().pipeline(pipeline_object) {
        Some(record) => CachedPipeline::of(
            record.kind(),
            record.shaders().shape.clone(),
            record.shaders(),
        ),
        None => return ctx.finish(E_INVALIDARG),
    };
    let stored = match ctx.state.d3d12().pipeline_library_mut(this) {
        Some(library) => library.store(name, entry),
        None => return ctx.finish(E_INVALIDARG),
    };
    if !stored {
        return ctx.finish(E_OUTOFMEMORY);
    }
    ctx.finish(S_OK)
}

/// `LoadGraphicsPipeline` / `LoadComputePipeline`.
fn handle_load(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    kind: PipelineKind,
) -> Result<WinApiHandlerResult> {
    let name_pointer = arg(&mut *ctx.engine, 1)?;
    let riid = arg(&mut *ctx.engine, 3)?;
    let out = arg(&mut *ctx.engine, 4)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    if name_pointer == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let name = read_utf16_lossy(&mut *ctx.engine, name_pointer, MAX_NAME_UNITS)?;
    let entry = match ctx.state.d3d12().pipeline_library(this) {
        Some(library) => library.get(&name).cloned(),
        None => return ctx.finish(E_INVALIDARG),
    };
    // A miss is D3D12's `E_INVALIDARG`: the guest compiles from its own
    // description, which is the fallback the library exists to short-circuit.
    let Some(entry) = entry else {
        tracing::debug!(target: "wied3d12", %name, "pipeline library miss");
        return ctx.finish(E_INVALIDARG);
    };
    if entry.kind() != kind {
        tracing::debug!(
            target: "wied3d12",
            %name,
            "pipeline library entry is not the kind the loader asked for"
        );
        return ctx.finish(E_INVALIDARG);
    }
    if !crate::d3d12::iid_ok(ctx, riid, crate::d3d12::PIPELINE_STATE_IIDS)? {
        return ctx.finish(crate::d3d12::E_NOINTERFACE);
    }
    let record = match kind {
        PipelineKind::Graphics => {
            let Some(vertex) = entry.vertex.as_deref() else {
                return ctx.finish(E_INVALIDARG);
            };
            pso::build_graphics_from_cache(vertex, entry.pixel.as_deref(), entry.shape())
        }
        PipelineKind::Compute => {
            let Some(compute) = entry.compute.as_deref() else {
                return ctx.finish(E_INVALIDARG);
            };
            pso::build_compute_from_cache(compute)
        }
    };
    let object = alloc_object(
        ctx,
        IFACE_PIPELINE_STATE,
        PIPELINE_STATE_SLOTS,
        ObjectPayload::PipelineState(Box::new(record)),
    )?;
    hand_out(ctx, object, out)
}

impl D3D12State {
    /// The pipeline library at `object`, when it is one.
    pub(crate) fn pipeline_library(&self, object: u64) -> Option<&PipelineLibraryRecord> {
        match self.payload(object) {
            Some(ObjectPayload::PipelineLibrary(record)) => Some(record),
            _ => None,
        }
    }

    /// The pipeline library at `object`, for mutation.
    pub(crate) fn pipeline_library_mut(
        &mut self,
        object: u64,
    ) -> Option<&mut PipelineLibraryRecord> {
        match self.payload_mut(object) {
            Some(ObjectPayload::PipelineLibrary(record)) => Some(record),
            _ => None,
        }
    }
}
