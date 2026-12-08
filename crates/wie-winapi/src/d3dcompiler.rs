//! Handles `D3DCOMPILER_33.dll` … `D3DCOMPILER_47.dll` — the HLSL compiler
//! surface (Tier 1).
//!
//! Pure Rust (zero `unsafe`) implementation of all 29 `d3dcompiler_47.dll`
//! exports plus the `ID3DBlob` guest COM object (`IID_ID3D10Blob`).
//!
//! ## What is real, and what is honest
//!
//! WIE has no HLSL front end, so `D3DCompile` cannot produce shader code. It
//! answers `S_OK` with a well-formed DXBC container holding no shader chunks —
//! only a `"WMTL"` custom chunk describing the Metal device the GPU layer
//! (`crate::gpu::shared_gpu`) would compile against, and nothing but the bare
//! header on a host with no Metal device. That is the shape a caller probes
//! (`ID3DBlob` handle, `GetBufferPointer`, `GetBufferSize`) without the
//! emulator claiming it compiled anything. The container-level
//! exports that need no compiler (`D3DStripShader`, `D3DGetBlobPart`,
//! `D3DSetBlobPart`, the three signature getters, `D3DGetDebugInfo`) parse and
//! rebuild real DXBC chunk tables, so they work on bytecode a guest brings with
//! it. `D3DReadFileToBlob` / `D3DWriteBlobToFile` move bytes through the
//! bottle. Everything that would need a shader compiler — reflection,
//! assembling, module linking, shader compression — answers `E_NOTIMPL` with a
//! nulled out-pointer.

use ahash::HashMap;
use anyhow::{Context as _, Result};

use crate::fake_va::HostComIface;
use crate::guest_memory::{read_bytes, write_bytes, write_u64};
use crate::guest_string::{read_ansi_lossy, read_utf16_lossy};
use crate::host_com::{IID_IUNKNOWN, alloc_host_com_object, parse_com_slot};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const S_OK: u64 = 0;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_OUTOFMEMORY: u64 = 0x8007_000E;
const E_INVALIDARG: u64 = 0x8007_0057;
/// `HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND)`.
const HRESULT_FILE_NOT_FOUND: u64 = 0x8007_0002;
/// `HRESULT_FROM_WIN32(ERROR_PATH_NOT_FOUND)`.
const HRESULT_PATH_NOT_FOUND: u64 = 0x8007_0003;
/// `HRESULT_FROM_WIN32(ERROR_FILE_EXISTS)`.
const HRESULT_FILE_EXISTS: u64 = 0x8007_0050;

/// `IID_ID3D10Blob` = `{8BA5FB08-5195-40E2-AC58-0D989C3A0102}` (`ID3DBlob` is
/// the same interface under its `d3dcompiler` typedef name).
const IID_ID3D10BLOB: [u8; 16] = [
    0x08, 0xFB, 0xA5, 0x8B, 0x95, 0x51, 0xE2, 0x40, 0xAC, 0x58, 0x0D, 0x98, 0x9C, 0x3A, 0x01, 0x02,
];

/// `IUnknown` (3) + `GetBufferPointer` + `GetBufferSize`.
const BLOB_SLOTS: usize = 5;

/// Cap on a blob WIE materialises on the host: 16 MiB is far above any shader
/// bytecode or HLSL source, and stops a bogus guest `SIZE_T` from turning into a
/// host allocation.
const MAX_BLOB_BYTES: u64 = 16 * 1024 * 1024;

/// Upper bound on a guest file-name read, in UTF-16 units — the same 32 Ki
/// window every other W-path reader in this crate uses.
const MAX_PATH_UNITS: usize = 32_768;

/// Zero page used to scrub a recycled guest block handed out by `D3DCreateBlob`.
const ZEROS: [u8; 4096] = [0u8; 4096];

/// DXBC container magic (offset 0).
const DXBC_MAGIC: [u8; 4] = *b"DXBC";
/// FourCC (4) + checksum (16) + version (4) + total size (4) + chunk count (4).
const DXBC_HEADER_SIZE: usize = 32;
/// The container version `d3dcompiler_47` writes into the dword at offset 20.
const DXBC_VERSION: u32 = 1;
/// Every chunk starts on a dword boundary.
const CHUNK_ALIGN: usize = 4;
/// Each chunk is a 4-byte FourCC followed by a 4-byte payload length.
const CHUNK_HEADER_SIZE: usize = 8;

/// WIE's own chunk tag: the Metal metadata a real back end would need. Not a
/// Microsoft tag, so a guest container parser skips it the way it skips any
/// unrecognised chunk.
const TAG_WMTL: [u8; 4] = *b"WMTL";

/// Upper bound on an `LPCSTR` argument read (an entry point, a target profile,
/// a disassembly comment string).
const MAX_ANSI_CHARS: usize = 1024;

/// `D3DCOMPILER_STRIP_REFLECTION_DATA`.
const STRIP_REFLECTION_DATA: u32 = 0x0000_0001;
/// `D3DCOMPILER_STRIP_DEBUG_INFO`.
const STRIP_DEBUG_INFO: u32 = 0x0000_0002;
/// `D3DCOMPILER_STRIP_PRIVATE_DATA`.
const STRIP_PRIVATE_DATA: u32 = 0x0000_0008;
/// `D3DCOMPILER_STRIP_ROOT_SIGNATURE`.
const STRIP_ROOT_SIGNATURE: u32 = 0x0000_0010;

// `D3D_BLOB_PART` values whose container tag WIE can name. The public header
// names the parts but not the tags, so everything else answers `E_NOTIMPL`
// rather than guessing a FourCC.
/// `D3D_BLOB_INPUT_SIGNATURE_BLOB`.
const BLOB_PART_INPUT_SIGNATURE: u32 = 0;
/// `D3D_BLOB_OUTPUT_SIGNATURE_BLOB`.
const BLOB_PART_OUTPUT_SIGNATURE: u32 = 1;
/// `D3D_BLOB_DEBUG_INFO`.
const BLOB_PART_DEBUG_INFO: u32 = 5;

/// Input-signature chunk tags: SM4, SM5 and SM5.1.
const TAGS_INPUT_SIGNATURE: &[[u8; 4]] = &[*b"ISGN", *b"ISG1", *b"ISG5"];
/// Output-signature chunk tags: SM4, SM5 and SM5.1.
const TAGS_OUTPUT_SIGNATURE: &[[u8; 4]] = &[*b"OSGN", *b"OSG1", *b"OSG5"];
/// Debug-info chunk tags: DXBC `ILDB` and its PDB-carrying sibling.
const TAGS_DEBUG_INFO: &[[u8; 4]] = &[*b"ILDB", *b"SPDB"];

/// One live `ID3DBlob` guest COM object.
#[derive(Debug, Clone, Copy)]
pub struct D3dBlobRecord {
    /// COM reference count.
    pub refcount: u32,
    /// Guest VA of the payload, or 0 for a zero-length blob.
    ///
    /// A zero-length blob carries a NULL buffer, matching `d3dcompiler`'s own
    /// `d3d_blob_create`, which only allocates when `size` is non-zero.
    pub data_va: u64,
    /// Payload length in bytes.
    pub size: usize,
}

/// Live `ID3DBlob` objects (`d3dcompiler_33.dll` … `d3dcompiler_47.dll`).
#[derive(Debug, Default)]
pub struct D3dCompilerState {
    blobs: HashMap<u64, D3dBlobRecord>,
}

/// Outcome of one `ID3DBlob::Release`.
enum BlobRelease {
    /// References remain; the guest sees this count.
    Live(u32),
    /// The last reference is gone; the caller frees the payload it names.
    Dead(D3dBlobRecord),
}

impl D3dCompilerState {
    /// One `AddRef`; an untracked handle reports itself live rather than
    /// resurrecting a record with an invented payload.
    fn add_ref(&mut self, blob: u64) -> u32 {
        let Some(record) = self.blobs.get_mut(&blob) else {
            return 1;
        };
        record.refcount = record.refcount.saturating_add(1);
        record.refcount
    }

    /// One `Release`.
    fn release(&mut self, blob: u64) -> BlobRelease {
        let refcount = {
            let Some(record) = self.blobs.get_mut(&blob) else {
                return BlobRelease::Live(0);
            };
            record.refcount = record.refcount.saturating_sub(1);
            record.refcount
        };
        if refcount > 0 {
            return BlobRelease::Live(refcount);
        }
        self.blobs
            .remove(&blob)
            .map_or(BlobRelease::Live(0), BlobRelease::Dead)
    }

    /// The record behind a guest blob VA, for the handlers that read a payload
    /// back out (`D3DWriteBlobToFile`).
    fn blob(&self, blob: u64) -> Option<D3dBlobRecord> {
        self.blobs.get(&blob).copied()
    }
}

crate::soft_dispatch::soft_exports! {
    ("d3dassemble", handle_d3d_assemble),
    ("d3dcompile", handle_d3d_compile),
    ("d3dcompile2", handle_d3d_compile2),
    ("d3dcompilefromfile", handle_d3d_compile_from_file),
    ("d3dcompressshaders", handle_d3d_compress_shaders),
    ("d3dcreateblob", handle_d3d_create_blob),
    ("d3dcreatefunctionlinkinggraph", handle_d3d_create_function_linking_graph),
    ("d3dcreatelinker", handle_d3d_create_linker),
    ("d3ddecompressshaders", handle_d3d_decompress_shaders),
    ("d3ddisassemble", handle_d3d_disassemble),
    ("d3ddisassemble10effect", handle_d3d_disassemble10_effect),
    ("d3ddisassemble11trace", handle_d3d_disassemble11_trace),
    ("d3ddisassembleregion", handle_d3d_disassemble_region),
    ("d3dgetblobpart", handle_d3d_get_blob_part),
    ("d3dgetdebuginfo", handle_d3d_get_debug_info),
    ("d3dgetinputandoutputsignatureblob", handle_d3d_get_input_and_output_signature_blob),
    ("d3dgetinputsignatureblob", handle_d3d_get_input_signature_blob),
    ("d3dgetoutputsignatureblob", handle_d3d_get_output_signature_blob),
    ("d3dgettraceinstructionoffsets", handle_d3d_get_trace_instruction_offsets),
    ("d3dloadmodule", handle_d3d_load_module),
    ("d3dpreprocess", handle_d3d_preprocess),
    ("d3dreadfiletoblob", handle_d3d_read_file_to_blob),
    ("d3dreflect", handle_d3d_reflect),
    ("d3dreflectlibrary", handle_d3d_reflect_library),
    ("d3dreturnfailure1", handle_d3d_return_failure1),
    ("d3dsetblobpart", handle_d3d_set_blob_part),
    ("d3dstripshader", handle_d3d_strip_shader),
    ("d3dwriteblobtofile", handle_d3d_write_blob_to_file),
    ("debugsetmute", handle_debug_set_mute),
}

/// Dispatch a `d3dcompiler` export or `ID3DBlob` vtable slot.
pub fn dispatch_d3dcompiler(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    if let Some((prefix, slot)) = parse_com_slot(name) {
        let res = match prefix {
            "ID3DBlob" => dispatch_blob(ctx, slot)?,
            _ => return Ok(None),
        };
        return Ok(Some(res));
    }
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

// ── ID3DBlob ───────────────────────────────────────────────────────────────

/// `ID3DBlob` (5 slots).
fn dispatch_blob(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    match slot {
        // 0: QueryInterface(this, riid, ppvObject)
        0 => blob_query_interface(ctx, this),
        // 1: AddRef
        1 => {
            let refcount = ctx.state.d3dcompiler().add_ref(this);
            ctx.finish(u64::from(refcount))
        }
        // 2: Release
        2 => match ctx.state.d3dcompiler().release(this) {
            BlobRelease::Live(refcount) => ctx.finish(u64::from(refcount)),
            BlobRelease::Dead(record) => {
                if record.data_va != 0 {
                    free_guest(ctx, record.data_va);
                }
                ctx.finish(0)
            }
        },
        // 3: GetBufferPointer
        3 => {
            let Some(record) = ctx.state.d3dcompiler().blob(this) else {
                return ctx.finish(0);
            };
            ctx.finish(record.data_va)
        }
        // 4: GetBufferSize
        4 => {
            let Some(record) = ctx.state.d3dcompiler().blob(this) else {
                return ctx.finish(0);
            };
            let size = u64::try_from(record.size).context("blob size does not fit u64")?;
            ctx.finish(size)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `ID3DBlob::QueryInterface` — `IID_IUnknown` and `IID_ID3D10Blob` are the same
/// object, so both hand back `this`.
fn blob_query_interface(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let riid_ptr = ctx.engine.read_rdx()?;
    let ppv = ctx.engine.read_r8()?;
    if ppv == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, ppv, 0)?;
    if riid_ptr != 0 {
        let mut iid = [0u8; 16];
        read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
        if iid == IID_IUNKNOWN || iid == IID_ID3D10BLOB {
            ctx.state.d3dcompiler().add_ref(this);
            write_u64(&mut *ctx.engine, ppv, this)?;
            return ctx.finish(S_OK);
        }
    }
    ctx.finish(E_NOINTERFACE)
}

// ── blob plumbing ──────────────────────────────────────────────────────────

/// Allocate `size` bytes of guest heap. 0 means the heap is exhausted.
fn alloc_guest(ctx: &mut HandlerContext<'_>, size: u64) -> u64 {
    ctx.heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .alloc_coherent(&mut *ctx.engine, size)
}

/// Free a guest-heap payload. Reports whether the block was live.
fn free_guest(ctx: &mut HandlerContext<'_>, address: u64) -> bool {
    ctx.heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .free_coherent(&mut *ctx.engine, address)
}

/// Wrap an already-allocated guest payload in an `ID3DBlob` COM object.
///
/// Returns `Ok(0)` when the COM allocation fails, having released the payload.
fn wrap_blob(ctx: &mut HandlerContext<'_>, data_va: u64, size: usize) -> Result<u64> {
    let blob = alloc_host_com_object(
        &mut *ctx.engine,
        ctx.state,
        HostComIface::D3dBlob,
        BLOB_SLOTS,
    )?;
    if blob == 0 {
        if data_va != 0 {
            free_guest(ctx, data_va);
        }
        return Ok(0);
    }
    ctx.state.d3dcompiler().blobs.insert(
        blob,
        D3dBlobRecord {
            refcount: 1,
            data_va,
            size,
        },
    );
    Ok(blob)
}

/// Create an `ID3DBlob` holding a copy of `bytes`.
///
/// Returns `Ok(0)` when the guest heap is exhausted.
fn blob_from_bytes(ctx: &mut HandlerContext<'_>, bytes: &[u8]) -> Result<u64> {
    if bytes.is_empty() {
        return wrap_blob(ctx, 0, 0);
    }
    let size = u64::try_from(bytes.len()).context("blob size does not fit u64")?;
    let data_va = alloc_guest(ctx, size);
    if data_va == 0 {
        return Ok(0);
    }
    write_bytes(&mut *ctx.engine, data_va, bytes)?;
    wrap_blob(ctx, data_va, bytes.len())
}

/// `D3DCreateBlob`: an `ID3DBlob` whose payload is `size` zeroed bytes.
///
/// The block only needs scrubbing when the heap recycled it; a block straight
/// off the bump cursor is already zero, and the heap reports which is which.
fn blob_zeroed(ctx: &mut HandlerContext<'_>, size: u64) -> Result<u64> {
    if size == 0 {
        return wrap_blob(ctx, 0, 0);
    }
    if size > MAX_BLOB_BYTES {
        return Ok(0);
    }
    let len = usize::try_from(size).context("D3DCreateBlob size does not fit usize")?;
    let (data_va, virgin) = ctx
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .alloc_coherent_virgin(&mut *ctx.engine, size);
    if data_va == 0 {
        return Ok(0);
    }
    if !virgin {
        let mut written = 0usize;
        while written < len {
            let take = (len - written).min(ZEROS.len());
            let chunk = ZEROS.get(..take).context("zero-fill chunk")?;
            let at = u64::try_from(written)
                .context("zero-fill offset does not fit u64")?
                .saturating_add(data_va);
            write_bytes(&mut *ctx.engine, at, chunk)?;
            written += take;
        }
    }
    wrap_blob(ctx, data_va, len)
}

/// Store `blob` through `pp_blob`, or report the exhausted heap.
fn write_blob_out(
    ctx: &mut HandlerContext<'_>,
    pp_blob: u64,
    blob: u64,
) -> Result<WinApiHandlerResult> {
    if blob == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, pp_blob, blob)?;
    ctx.finish(S_OK)
}

/// Create a blob from `bytes` and store it through `pp_blob`.
fn blob_out(
    ctx: &mut HandlerContext<'_>,
    pp_blob: u64,
    bytes: &[u8],
) -> Result<WinApiHandlerResult> {
    let blob = blob_from_bytes(ctx, bytes)?;
    write_blob_out(ctx, pp_blob, blob)
}

/// Read `size` guest bytes at `address` into host memory.
///
/// `Ok(None)` when `size` exceeds [`MAX_BLOB_BYTES`]: a bogus guest `SIZE_T`
/// must not become a host allocation.
fn read_guest_blob(
    ctx: &mut HandlerContext<'_>,
    address: u64,
    size: u64,
) -> Result<Option<Vec<u8>>> {
    if size == 0 || address == 0 {
        return Ok(Some(Vec::new()));
    }
    if size > MAX_BLOB_BYTES {
        return Ok(None);
    }
    let len = usize::try_from(size).context("guest blob size does not fit usize")?;
    let mut bytes = vec![0u8; len];
    read_bytes(&mut *ctx.engine, address, &mut bytes)?;
    Ok(Some(bytes))
}

/// Read an optional `LPCSTR` argument; `None` for a NULL pointer.
fn read_ansi_opt(ctx: &mut HandlerContext<'_>, address: u64) -> Result<Option<String>> {
    if address == 0 {
        return Ok(None);
    }
    read_ansi_lossy(&mut *ctx.engine, address, MAX_ANSI_CHARS).map(Some)
}

/// Append a NUL when `bytes` does not already end in one. The preprocessor and
/// disassembly outputs are C strings, and callers `strlen` them.
fn nul_terminated(mut bytes: Vec<u8>) -> Vec<u8> {
    if bytes.last() != Some(&0) {
        bytes.push(0);
    }
    bytes
}

// ── DXBC container ─────────────────────────────────────────────────────────

/// One chunk of a DXBC container: its FourCC tag and its payload, borrowing the
/// container buffer it was parsed from.
#[derive(Debug, Clone, Copy)]
struct DxbcChunk<'a> {
    fourcc: [u8; 4],
    payload: &'a [u8],
}

/// Read a little-endian dword inside `bytes`, or `None` when it is out of range.
fn read_le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slot = bytes.get(offset..offset.checked_add(4)?)?;
    let mut raw = [0u8; 4];
    raw.copy_from_slice(slot);
    Some(u32::from_le_bytes(raw))
}

/// Write a little-endian dword inside `bytes`, ignoring an out-of-range offset
/// (every caller writes into a header it just built).
fn write_le_u32(bytes: &mut [u8], offset: usize, value: u32) {
    if let Some(slot) = bytes.get_mut(offset..offset.saturating_add(4)) {
        slot.copy_from_slice(&value.to_le_bytes());
    }
}

/// Split a DXBC container into its chunks.
///
/// `None` when the buffer carries no `DXBC` magic, or when a chunk header or
/// payload runs past the end of it — the same rejection `d3dcompiler` applies
/// before it touches a guest-supplied container.
fn parse_dxbc(bytes: &[u8]) -> Option<Vec<DxbcChunk<'_>>> {
    if !bytes.starts_with(&DXBC_MAGIC) {
        return None;
    }
    let count = usize::try_from(read_le_u32(bytes, 28)?).ok()?;
    // The offsets table must fit inside the container; the cap keeps a bogus
    // count from reserving host memory before the first probe fails.
    let mut chunks = Vec::with_capacity(count.min(16));
    for index in 0..count {
        let slot = DXBC_HEADER_SIZE.checked_add(index.checked_mul(4)?)?;
        let offset = usize::try_from(read_le_u32(bytes, slot)?).ok()?;
        let fourcc_slot = bytes.get(offset..offset.checked_add(4)?)?;
        let mut fourcc = [0u8; 4];
        fourcc.copy_from_slice(fourcc_slot);
        let len = usize::try_from(read_le_u32(bytes, offset.checked_add(4)?)?).ok()?;
        let start = offset.checked_add(CHUNK_HEADER_SIZE)?;
        let payload = bytes.get(start..start.checked_add(len)?)?;
        chunks.push(DxbcChunk { fourcc, payload });
    }
    Some(chunks)
}

/// Render a DXBC container from `chunks`: header, offsets table, then each
/// chunk padded to a dword boundary.
///
/// The checksum field stays zero. It is an MD5 of the container, no MD5 is in
/// this crate's dependency set, and nothing on the guest path validates it —
/// `d3dcompiler` recomputes it rather than comparing.
fn build_dxbc(chunks: &[DxbcChunk<'_>]) -> Vec<u8> {
    let table = chunks.len().saturating_mul(4);
    let mut out = vec![0u8; DXBC_HEADER_SIZE.saturating_add(table)];
    let mut offsets = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        offsets.push(u32::try_from(out.len()).unwrap_or(u32::MAX));
        let len = u32::try_from(chunk.payload.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&chunk.fourcc);
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(chunk.payload);
        while !out.len().is_multiple_of(CHUNK_ALIGN) {
            out.push(0);
        }
    }
    if let Some(magic) = out.get_mut(..DXBC_MAGIC.len()) {
        magic.copy_from_slice(&DXBC_MAGIC);
    }
    write_le_u32(&mut out, 20, DXBC_VERSION);
    let total = u32::try_from(out.len()).unwrap_or(u32::MAX);
    write_le_u32(&mut out, 24, total);
    let count = u32::try_from(chunks.len()).unwrap_or(u32::MAX);
    write_le_u32(&mut out, 28, count);
    for (index, offset) in offsets.iter().enumerate() {
        let slot = DXBC_HEADER_SIZE.saturating_add(index.saturating_mul(4));
        write_le_u32(&mut out, slot, *offset);
    }
    out
}

/// The first chunk whose tag is in `tags`.
fn find_chunk<'a>(chunks: &[DxbcChunk<'a>], tags: &[[u8; 4]]) -> Option<DxbcChunk<'a>> {
    chunks
        .iter()
        .copied()
        .find(|chunk| tags.contains(&chunk.fourcc))
}

/// A chunk FourCC as the four characters `d3dcompiler` echoes in its comment
/// header, with unprintable bytes shown as `?`.
fn fourcc_text(fourcc: &[u8; 4]) -> String {
    fourcc
        .iter()
        .map(|&byte| char::from(if byte.is_ascii_graphic() { byte } else { b'?' }))
        .collect()
}

/// The container tags that carry `part`, or `None` when the part has no
/// publicly documented tag.
fn blob_part_tags(part: u32) -> Option<&'static [[u8; 4]]> {
    match part {
        BLOB_PART_INPUT_SIGNATURE => Some(TAGS_INPUT_SIGNATURE),
        BLOB_PART_OUTPUT_SIGNATURE => Some(TAGS_OUTPUT_SIGNATURE),
        BLOB_PART_DEBUG_INFO => Some(TAGS_DEBUG_INFO),
        _ => None,
    }
}

/// Whether `flags` asks for the chunk tagged `fourcc` to be stripped.
///
/// `D3DCOMPILER_STRIP_TEST_BLOBS` and `.._VALIDATION_DATA` name no chunk WIE
/// writes, so they remove nothing rather than removing something guessed.
fn strip_requested(flags: u32, fourcc: &[u8; 4]) -> bool {
    let strip_flag = match *fourcc {
        [b'R', b'D', b'E', b'F'] => STRIP_REFLECTION_DATA,
        [b'I', b'L', b'D', b'B'] | [b'S', b'P', b'D', b'B'] => STRIP_DEBUG_INFO,
        [b'P', b'R', b'I', b'V'] => STRIP_PRIVATE_DATA,
        [b'R', b'D', b'A', b'T'] => STRIP_ROOT_SIGNATURE,
        _ => return false,
    };
    flags & strip_flag != 0
}

// ── compiler exports ───────────────────────────────────────────────────────

/// `HRESULT D3DCreateBlob(SIZE_T Size, ID3DBlob **ppBlob)`
fn handle_d3d_create_blob(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let size = ctx.engine.read_rcx()?;
    let pp_blob = ctx.engine.read_rdx()?;
    if pp_blob == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_blob, 0)?;
    let blob = blob_zeroed(ctx, size)?;
    write_blob_out(ctx, pp_blob, blob)
}

/// `D3DCompile` (11 arguments) and `D3DCompile2` (14) differ only in where
/// `ppCode` / `ppErrorMsgs` sit, so they share this body; `pEntrypoint` (5) and
/// `pTarget` (6) are at the same slots in both.
fn compile_like(
    ctx: &mut HandlerContext<'_>,
    pp_code_index: usize,
    pp_errors_index: usize,
) -> Result<WinApiHandlerResult> {
    let pp_code = arg(&mut *ctx.engine, pp_code_index)?;
    let pp_errors = arg(&mut *ctx.engine, pp_errors_index)?;
    let entry_va = arg(&mut *ctx.engine, 5)?;
    let target_va = arg(&mut *ctx.engine, 6)?;
    if pp_code == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_code, 0)?;
    if pp_errors != 0 {
        write_u64(&mut *ctx.engine, pp_errors, 0)?;
    }
    let entry = read_ansi_opt(ctx, entry_va)?;
    let target = read_ansi_opt(ctx, target_va)?;
    // No shader chunks: the container describes the GPU it would have been
    // built for and nothing else, so no DXBC consumer can mistake WIE's stub
    // for compiled bytecode.
    let container = match msl_metadata_chunk(target.as_deref(), entry.as_deref()) {
        Some(payload) => build_dxbc(&[DxbcChunk {
            fourcc: TAG_WMTL,
            payload: &payload,
        }]),
        None => build_dxbc(&[]),
    };
    blob_out(ctx, pp_code, &container)
}

/// The `"WMTL"` chunk payload for the process's Metal device, or `None` when
/// this host has no device (`crate::gpu::shared_gpu` caches that answer).
fn msl_metadata_chunk(target: Option<&str>, entry: Option<&str>) -> Option<Vec<u8>> {
    #[cfg(target_os = "macos")]
    if let Some(gpu) = crate::gpu::shared_gpu() {
        let device = gpu.device();
        let text = format!(
            "WIE-MSL 1\nstage=metal\ndevice={}\nmax_buffer_length={}\nmax_texture_size_2d={}\n\
             hlsl_target={}\nhlsl_entrypoint={}\n",
            device.name(),
            device.max_buffer_length(),
            gpu.max_texture_size_2d(),
            target.unwrap_or("-"),
            entry.unwrap_or("-"),
        );
        return Some(text.into_bytes());
    }
    tracing::debug!(
        ?target,
        ?entry,
        "D3DCompile: no Metal device, container carries no WMTL chunk"
    );
    None
}

/// `HRESULT D3DCompile(LPCVOID, SIZE_T, LPCSTR, const D3D_SHADER_MACRO *,
/// ID3DInclude *, LPCSTR, LPCSTR, UINT, UINT, ID3DBlob **, ID3DBlob **)`
fn handle_d3d_compile(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    compile_like(ctx, 9, 10)
}

/// `D3DCompile2` — `D3DCompile` plus a secondary-data pair before the outputs.
fn handle_d3d_compile2(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    compile_like(ctx, 12, 13)
}

/// `HRESULT D3DPreprocess(LPCVOID pSrcData, SIZE_T SrcDataSize, LPCSTR,
/// const D3D_SHADER_MACRO *, ID3DInclude *, ID3DBlob **ppCodeText,
/// ID3DBlob **ppErrorMsgs)`
///
/// No preprocessor runs, so the source text is what comes back — macros
/// unexpanded, which is the one answer that stays true to the input.
fn handle_d3d_preprocess(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let source = ctx.engine.read_rcx()?;
    let size = ctx.engine.read_rdx()?;
    let pp_code_text = arg(&mut *ctx.engine, 5)?;
    let pp_errors = arg(&mut *ctx.engine, 6)?;
    if pp_code_text == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_code_text, 0)?;
    if pp_errors != 0 {
        write_u64(&mut *ctx.engine, pp_errors, 0)?;
    }
    let Some(bytes) = read_guest_blob(ctx, source, size)? else {
        return ctx.finish(E_INVALIDARG);
    };
    blob_out(ctx, pp_code_text, &nul_terminated(bytes))
}

/// `HRESULT D3DDisassemble(LPCVOID pSrcData, SIZE_T SrcDataSize, UINT Flags,
/// LPCSTR szComments, ID3DBlob **ppDisassembly)`
fn handle_d3d_disassemble(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let source = ctx.engine.read_rcx()?;
    let size = ctx.engine.read_rdx()?;
    let comments_va = ctx.engine.read_r9()?;
    let pp_disassembly = arg(&mut *ctx.engine, 4)?;
    if pp_disassembly == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_disassembly, 0)?;
    let Some(bytes) = read_guest_blob(ctx, source, size)? else {
        return ctx.finish(E_INVALIDARG);
    };
    let comments = if comments_va == 0 {
        None
    } else {
        Some(read_ansi_lossy(&mut *ctx.engine, comments_va, 1024)?)
    };
    let text = disassembly_stub(&bytes, comments.as_deref());
    blob_out(ctx, pp_disassembly, &text)
}

/// The disassembly WIE hands back: a comment block naming the container and the
/// chunks in it.
///
/// Stub output is stated as such in its own first line — a reader that parses
/// it gets the truth (there are no instructions), not an empty listing that
/// looks like a decode failure.
fn disassembly_stub(bytes: &[u8], comments: Option<&str>) -> Vec<u8> {
    let mut text = String::from(
        ";\n; WIE d3dcompiler disassembly stub\n; no HLSL back end: the container is described, not decoded\n",
    );
    if let Some(comments) = comments {
        for line in comments.lines() {
            text.push_str("; ");
            text.push_str(line);
            text.push('\n');
        }
    }
    text.push_str(&format!("; bytecode: {} bytes\n", bytes.len()));
    match parse_dxbc(bytes) {
        Some(chunks) => {
            for chunk in &chunks {
                text.push_str(&format!(
                    ";   chunk '{}' {} bytes\n",
                    fourcc_text(&chunk.fourcc),
                    chunk.payload.len()
                ));
            }
        }
        None => text.push_str(";   not a DXBC container\n"),
    }
    text.push_str(";\n");
    nul_terminated(text.into_bytes())
}

/// `HRESULT D3DStripShader(LPCVOID pShaderBytecode, SIZE_T BytecodeLength,
/// UINT uStripFlags, ID3DBlob **ppStrippedBlob)`
fn handle_d3d_strip_shader(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let source = ctx.engine.read_rcx()?;
    let size = ctx.engine.read_rdx()?;
    let flags = crate::kernel32::low_u32(ctx.engine.read_r8()?, "D3DStripShader flags")?;
    let pp_stripped = ctx.engine.read_r9()?;
    if pp_stripped == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_stripped, 0)?;
    let Some(bytes) = read_guest_blob(ctx, source, size)? else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(chunks) = parse_dxbc(&bytes) else {
        return ctx.finish(E_INVALIDARG);
    };
    let kept: Vec<DxbcChunk<'_>> = chunks
        .into_iter()
        .filter(|chunk| !strip_requested(flags, &chunk.fourcc))
        .collect();
    let stripped = build_dxbc(&kept);
    blob_out(ctx, pp_stripped, &stripped)
}

/// `HRESULT D3DGetBlobPart(LPCVOID pSrcData, SIZE_T SrcDataSize,
/// D3D_BLOB_PART Part, UINT Flags, ID3DBlob **ppPart)`
fn handle_d3d_get_blob_part(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let source = ctx.engine.read_rcx()?;
    let size = ctx.engine.read_rdx()?;
    let part = crate::kernel32::low_u32(ctx.engine.read_r8()?, "D3DGetBlobPart part")?;
    let pp_part = arg(&mut *ctx.engine, 4)?;
    if pp_part == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_part, 0)?;
    let Some(tags) = blob_part_tags(part) else {
        return ctx.finish(E_NOTIMPL);
    };
    let Some(bytes) = read_guest_blob(ctx, source, size)? else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(chunks) = parse_dxbc(&bytes) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(chunk) = find_chunk(&chunks, tags) else {
        return ctx.finish(E_INVALIDARG);
    };
    let container = build_dxbc(std::slice::from_ref(&chunk));
    blob_out(ctx, pp_part, &container)
}

/// `HRESULT D3DSetBlobPart(LPCVOID pSrcData, SIZE_T SrcDataSize,
/// D3D_BLOB_PART Part, UINT Flags, LPCVOID pNewPart, SIZE_T NewPartSize,
/// ID3DBlob **ppNewShader)`
///
/// Replaces the part's chunk in place, keeping its tag, and appends one when the
/// container had no such part.
fn handle_d3d_set_blob_part(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let source = ctx.engine.read_rcx()?;
    let size = ctx.engine.read_rdx()?;
    let part = crate::kernel32::low_u32(ctx.engine.read_r8()?, "D3DSetBlobPart part")?;
    let new_part = arg(&mut *ctx.engine, 4)?;
    let new_size = arg(&mut *ctx.engine, 5)?;
    let pp_new_shader = arg(&mut *ctx.engine, 6)?;
    if pp_new_shader == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_new_shader, 0)?;
    let Some(tags) = blob_part_tags(part) else {
        return ctx.finish(E_NOTIMPL);
    };
    let Some(&default_tag) = tags.first() else {
        return ctx.finish(E_NOTIMPL);
    };
    let Some(bytes) = read_guest_blob(ctx, source, size)? else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(chunks) = parse_dxbc(&bytes) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(new_bytes) = read_guest_blob(ctx, new_part, new_size)? else {
        return ctx.finish(E_INVALIDARG);
    };
    let mut rebuilt: Vec<DxbcChunk<'_>> = Vec::with_capacity(chunks.len().saturating_add(1));
    let mut replaced = false;
    for chunk in chunks {
        if !replaced && tags.contains(&chunk.fourcc) {
            rebuilt.push(DxbcChunk {
                fourcc: chunk.fourcc,
                payload: &new_bytes,
            });
            replaced = true;
        } else {
            rebuilt.push(chunk);
        }
    }
    if !replaced {
        rebuilt.push(DxbcChunk {
            fourcc: default_tag,
            payload: &new_bytes,
        });
    }
    let container = build_dxbc(&rebuilt);
    blob_out(ctx, pp_new_shader, &container)
}

/// `D3DGetInputSignatureBlob` / `D3DGetOutputSignatureBlob` / `D3DGetDebugInfo`
/// — the same `(LPCVOID, SIZE_T, ID3DBlob **)` shape over a tag set.
fn signature_blob_out(
    ctx: &mut HandlerContext<'_>,
    tags: &[[u8; 4]],
) -> Result<WinApiHandlerResult> {
    let source = ctx.engine.read_rcx()?;
    let size = ctx.engine.read_rdx()?;
    let pp_blob = ctx.engine.read_r8()?;
    if pp_blob == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_blob, 0)?;
    let Some(bytes) = read_guest_blob(ctx, source, size)? else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(chunks) = parse_dxbc(&bytes) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(chunk) = find_chunk(&chunks, tags) else {
        return ctx.finish(E_INVALIDARG);
    };
    let container = build_dxbc(std::slice::from_ref(&chunk));
    blob_out(ctx, pp_blob, &container)
}

/// `HRESULT D3DGetInputSignatureBlob(LPCVOID, SIZE_T, ID3DBlob **)`
fn handle_d3d_get_input_signature_blob(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    signature_blob_out(ctx, TAGS_INPUT_SIGNATURE)
}

/// `HRESULT D3DGetOutputSignatureBlob(LPCVOID, SIZE_T, ID3DBlob **)`
fn handle_d3d_get_output_signature_blob(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    signature_blob_out(ctx, TAGS_OUTPUT_SIGNATURE)
}

/// `HRESULT D3DGetDebugInfo(LPCVOID, SIZE_T, ID3DBlob **)`
fn handle_d3d_get_debug_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    signature_blob_out(ctx, TAGS_DEBUG_INFO)
}

/// `HRESULT D3DGetInputAndOutputSignatureBlob(LPCVOID, SIZE_T, ID3DBlob **)`
///
/// Both signature chunks go into one container, which is what the export
/// promises; a container carrying only one of them yields that one.
fn handle_d3d_get_input_and_output_signature_blob(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let source = ctx.engine.read_rcx()?;
    let size = ctx.engine.read_rdx()?;
    let pp_blob = ctx.engine.read_r8()?;
    if pp_blob == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_blob, 0)?;
    let Some(bytes) = read_guest_blob(ctx, source, size)? else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(chunks) = parse_dxbc(&bytes) else {
        return ctx.finish(E_INVALIDARG);
    };
    let mut both = Vec::new();
    if let Some(input) = find_chunk(&chunks, TAGS_INPUT_SIGNATURE) {
        both.push(input);
    }
    if let Some(output) = find_chunk(&chunks, TAGS_OUTPUT_SIGNATURE) {
        both.push(output);
    }
    if both.is_empty() {
        return ctx.finish(E_INVALIDARG);
    }
    let container = build_dxbc(&both);
    blob_out(ctx, pp_blob, &container)
}

/// `HRESULT D3DReadFileToBlob(LPCWSTR pFileName, ID3DBlob **ppContents)`
fn handle_d3d_read_file_to_blob(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_rcx()?;
    let pp_contents = ctx.engine.read_rdx()?;
    if pp_contents == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_contents, 0)?;
    let Some(bytes) = read_bottle_file(ctx, name_va)? else {
        return ctx.finish(HRESULT_FILE_NOT_FOUND);
    };
    blob_out(ctx, pp_contents, &bytes)
}

/// Read a guest file named by an `LPCWSTR` through the session's volume map.
///
/// `Ok(None)` when the name is unreadable, the path is outside every mapped
/// volume, the host file is missing, or it exceeds [`MAX_BLOB_BYTES`].
fn read_bottle_file(ctx: &mut HandlerContext<'_>, name_va: u64) -> Result<Option<Vec<u8>>> {
    if name_va == 0 {
        return Ok(None);
    }
    let guest_path = read_utf16_lossy(&mut *ctx.engine, name_va, MAX_PATH_UNITS)?;
    if guest_path.is_empty() {
        return Ok(None);
    }
    let Some(map) = crate::vfs::guest_path_to_host(ctx.state.volumes(), &guest_path) else {
        return Ok(None);
    };
    let Ok(metadata) = std::fs::metadata(&map.host) else {
        return Ok(None);
    };
    if !metadata.is_file() || metadata.len() > MAX_BLOB_BYTES {
        return Ok(None);
    }
    match std::fs::read(&map.host) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) => {
            tracing::debug!(path = %map.host.display(), %error, "D3DReadFileToBlob could not read the file");
            Ok(None)
        }
    }
}

/// `HRESULT D3DWriteBlobToFile(ID3DBlob *pBlob, LPCWSTR pFileName, BOOL bOverwrite)`
fn handle_d3d_write_blob_to_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let blob_va = ctx.engine.read_rcx()?;
    let name_va = ctx.engine.read_rdx()?;
    let overwrite = ctx.engine.read_r8()? != 0;
    let Some(record) = ctx.state.d3dcompiler().blob(blob_va) else {
        return ctx.finish(E_INVALIDARG);
    };
    if name_va == 0 {
        return ctx.finish(E_POINTER);
    }
    let guest_path = read_utf16_lossy(&mut *ctx.engine, name_va, MAX_PATH_UNITS)?;
    let Some(map) = crate::vfs::guest_path_to_host(ctx.state.volumes(), &guest_path) else {
        return ctx.finish(HRESULT_PATH_NOT_FOUND);
    };
    if !overwrite && map.host.exists() {
        return ctx.finish(HRESULT_FILE_EXISTS);
    }
    let mut bytes = vec![0u8; record.size];
    if record.size > 0 {
        read_bytes(&mut *ctx.engine, record.data_va, &mut bytes)?;
    }
    let written = map.host.parent().map_or_else(
        || std::fs::write(&map.host, &bytes),
        |parent| std::fs::create_dir_all(parent).and_then(|()| std::fs::write(&map.host, &bytes)),
    );
    match written {
        Ok(()) => ctx.finish(S_OK),
        Err(error) => {
            tracing::debug!(path = %map.host.display(), %error, "D3DWriteBlobToFile could not write the file");
            ctx.finish(HRESULT_PATH_NOT_FOUND)
        }
    }
}

/// `HRESULT D3DReturnFailure1(HRESULT hr, LPCSTR pFileName, int pLine)`
///
/// The helper behind `D3D_COMPILE_FAILED`; returning the `hr` it was handed is
/// the whole of its contract.
fn handle_d3d_return_failure1(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let hr = ctx.engine.read_rcx()?;
    ctx.finish(hr & 0xFFFF_FFFF)
}

/// `void DebugSetMute(void)` — mutes D3D debug output, of which WIE emits none.
fn handle_debug_set_mute(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(S_OK)
}

// ── exports that need a shader compiler ────────────────────────────────────

/// Clear the output pointer at `pp_out_index` and answer `E_NOTIMPL`.
fn not_implemented_out(
    ctx: &mut HandlerContext<'_>,
    pp_out_index: usize,
) -> Result<WinApiHandlerResult> {
    let pp_out = arg(&mut *ctx.engine, pp_out_index)?;
    if pp_out != 0 {
        write_u64(&mut *ctx.engine, pp_out, 0)?;
    }
    ctx.finish(E_NOTIMPL)
}

/// [`not_implemented_out`] for the exports with two out-parameters (a code blob
/// plus an error blob).
fn not_implemented_outs(
    ctx: &mut HandlerContext<'_>,
    first_index: usize,
    second_index: usize,
) -> Result<WinApiHandlerResult> {
    let first = arg(&mut *ctx.engine, first_index)?;
    let second = arg(&mut *ctx.engine, second_index)?;
    for pp_out in [first, second] {
        if pp_out != 0 {
            write_u64(&mut *ctx.engine, pp_out, 0)?;
        }
    }
    ctx.finish(E_NOTIMPL)
}

/// `HRESULT D3DAssemble(LPCVOID, SIZE_T, LPCSTR, const void *, ID3DInclude *,
/// UINT, ID3DBlob **ppObject, ID3DBlob **ppErrors)`
fn handle_d3d_assemble(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_implemented_outs(ctx, 6, 7)
}

/// `HRESULT D3DCompileFromFile(LPCWSTR, const D3D_SHADER_MACRO *, ID3DInclude *,
/// LPCSTR, LPCSTR, UINT, UINT, ID3DBlob **ppCode, ID3DBlob **ppErrorMsgs)`
fn handle_d3d_compile_from_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_implemented_outs(ctx, 7, 8)
}

/// `HRESULT D3DCompressShaders(UINT, D3D_SHADER_DATA *, UINT,
/// ID3DBlob **ppCompressedData)`
fn handle_d3d_compress_shaders(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_implemented_out(ctx, 3)
}

/// `HRESULT D3DDecompressShaders(LPCVOID, SIZE_T, UINT, UINT, UINT *,
/// UINT, ID3DBlob **ppShaders, UINT *pTotalShaders)`
fn handle_d3d_decompress_shaders(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_implemented_outs(ctx, 6, 7)
}

/// `HRESULT D3DCreateFunctionLinkingGraph(UINT uCreationFlags,
/// ID3D11FunctionLinkingGraph **ppFunctionLinkingGraph)`
fn handle_d3d_create_function_linking_graph(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    not_implemented_out(ctx, 1)
}

/// `HRESULT D3DCreateLinker(ID3D11Linker **ppLinker)`
fn handle_d3d_create_linker(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_implemented_out(ctx, 0)
}

/// `HRESULT D3DLoadModule(LPCVOID, SIZE_T, ID3D11Module **ppModule)`
fn handle_d3d_load_module(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_implemented_out(ctx, 2)
}

/// `HRESULT D3DReflect(LPCVOID, SIZE_T, REFIID pInterface, void **ppReflector)`
fn handle_d3d_reflect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_implemented_out(ctx, 3)
}

/// `HRESULT D3DReflectLibrary(LPCVOID, SIZE_T, REFIID, LPVOID *ppReflector)`
fn handle_d3d_reflect_library(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_implemented_out(ctx, 3)
}

/// `HRESULT D3DDisassemble10Effect(ID3D10Effect *, UINT, ID3DBlob **ppDisassembly)`
fn handle_d3d_disassemble10_effect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_implemented_out(ctx, 2)
}

/// `HRESULT D3DDisassemble11Trace(LPCVOID, SIZE_T, ID3D11ShaderTrace *, UINT,
/// UINT, UINT, ID3DBlob **ppDisassembly)`
fn handle_d3d_disassemble11_trace(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_implemented_out(ctx, 6)
}

/// `HRESULT D3DDisassembleRegion(LPCVOID, SIZE_T, UINT, LPCSTR, UINT, UINT,
/// size_t *pFinishByteOffset, ID3DBlob **ppDisassembly)`
fn handle_d3d_disassemble_region(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_implemented_out(ctx, 7)
}

/// `HRESULT D3DGetTraceInstructionOffsets(LPCVOID, SIZE_T, UINT, UINT, UINT,
/// size_t *pOffsets, UINT *pTotalInsts)`
fn handle_d3d_get_trace_instruction_offsets(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    not_implemented_outs(ctx, 5, 6)
}
