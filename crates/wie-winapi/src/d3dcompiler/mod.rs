//! Handles `D3DCOMPILER_33.dll` … `D3DCOMPILER_47.dll` — the HLSL compiler
//! surface (Tier 1).
//!
//! Pure Rust (zero `unsafe`) implementation of all 29 `d3dcompiler_47.dll`
//! exports plus the `ID3DBlob` guest COM object (`IID_ID3D10Blob`) and the
//! `ID3D11ShaderReflection` object graph.
//!
//! # The pipeline
//!
//! ```text
//!   HLSL source ──preprocess──> text ──lex──> tokens ──parse──> ast
//!                                                              │
//!                          ┌───────────────────────────────────┴────────┐
//!                    SM 4.0/5.x codegen                          (SM 2/3)
//!                          │                                            │
//!                          ▼                                            ▼
//!              DXBC: ISGN OSGN RDEF SHEX/SHDR                 d3d9 token stream
//! ```
//!
//! [`preprocess`] is a real preprocessor (`#define` with parameters, `#undef`,
//! `#if`/`#ifdef`/`#ifndef`/`#elif`/`#else`/`#endif`, `#include`, `#error`,
//! `#line`), [`parse`] a real recursive-descent HLSL parser, and [`codegen`] a
//! real code generator: the bytecode it emits is the tokenised program format
//! [`crate::gpu::shader::dxbc`] decodes, so `D3DCompile` output can be handed
//! straight to `ID3D11Device::CreateVertexShader` and reaches Metal.
//!
//! # What is real, and what is honest
//!
//! * Compiler: structs, `cbuffer` blocks with `register(b#)` bindings, vectors,
//!   matrices, `int`/`uint`, semantics (including `SV_*`), `if`/`else`/`for`/
//!   `while`/`do`, `discard`/`clip`, helper functions (inlined), and the
//!   intrinsic set named in [`codegen`]'s docs. Bytecode carries real `ISGN`,
//!   `OSGN`, `RDEF` and `SHEX`/`SHDR` chunks.
//! * Reflection: [`reflect`] reads those chunks back into a real
//!   `ID3D11ShaderReflection` object graph.
//! * Disassembly: [`disasm`] prints a real listing for DXBC *and* for the
//!   shader-model-1–3 token stream a guest brings from an older `d3dcompiler`.
//! * Container surgery: `D3DStripShader`, `D3DGetBlobPart` and `D3DSetBlobPart`
//!   parse and rebuild real chunk tables.
//!
//! What stays `E_NOTIMPL` is named where it is answered: effect disassembly,
//! trace disassembly, module linking, function-linking graphs, shader
//! compression, `D3DAssemble`, and `D3DReflectLibrary` (which reflects `lib_*`
//! targets this compiler does not emit).
//!
//! # Shader model 2 and 3
//!
//! `vs_2_0` … `ps_3_0` compile through [`sm23`] to the D3D9 token stream, which
//! is what a guest hands `IDirect3DDevice9::CreateVertexShader` /
//! `CreatePixelShader` and what [`crate::d3d9`] reads. Microsoft's compiler wraps
//! that stream in a `DXBC` container with an `SHDR` chunk; this one does not,
//! because every reader on this side ([`disasm`] included) takes the bare
//! stream — the container adds a header the guest's own `CreateVertexShader`
//! would have to unwrap first. `D3DReflect` on such a blob reports
//! `E_INVALIDARG`: shader model 1–3 shaders describe their constants with a
//! `CTAB` chunk this front end does not write, and reflection callers of that
//! era use `D3DX`'s constant table rather than `ID3D11ShaderReflection`.
//!
//! # `#include`
//!
//! Includes resolve through the bottle's volume map — the behaviour
//! `D3D_COMPILE_STANDARD_FILE_INCLUDE` asks for. A guest-supplied `ID3DInclude`
//! cannot be called from inside the preprocessor's single pass (a handler cannot
//! re-enter guest code synchronously), so a custom implementation is answered by
//! the standard lookup instead of being invoked.

mod ast;
mod chunks;
mod codegen;
mod container;
mod diag;
mod disasm;
mod expr;
mod kept;
mod lex;
mod native;
mod parse;
mod preprocess;
mod reflect;
mod sm23;
mod sm4;

#[cfg(test)]
mod tests;

use anyhow::{Context as _, Result};
use foldhash::HashMap;

use crate::fake_va::HostComIface;
use crate::guest_memory::{read_bytes, write_bytes, write_u64};
use crate::guest_string::{read_ansi_lossy, read_utf16_lossy};
use crate::host_com::{IID_IUNKNOWN, alloc_host_com_object, parse_com_slot};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

use codegen::Target;
use diag::Diagnostic;
use reflect::{ReflectedObject, Reflection};

pub use kept::keep_in as keep_shaders_in;
pub(crate) use native::is_host_export;

const S_OK: u64 = 0;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_OUTOFMEMORY: u64 = 0x8007_000E;
const E_INVALIDARG: u64 = 0x8007_0057;
/// `E_FAIL`, the `HRESULT` a failed compile answers.
const E_FAIL: u64 = 0x8000_4005;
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

/// Upper bound on a guest file-name read, in UTF-16 units.
const MAX_PATH_UNITS: usize = 32_768;

/// Upper bound on an `LPCSTR` argument read (an entry point, a target profile, a
/// disassembly comment string).
const MAX_ANSI_CHARS: usize = 1024;

/// Zero page used to scrub a recycled guest block handed out by `D3DCreateBlob`.
const ZEROS: [u8; 4096] = [0u8; 4096];

/// `D3DCOMPILER_STRIP_REFLECTION_DATA`.
const STRIP_REFLECTION_DATA: u32 = 0x0000_0001;
/// `D3DCOMPILER_STRIP_DEBUG_INFO`.
const STRIP_DEBUG_INFO: u32 = 0x0000_0002;
/// `D3DCOMPILER_STRIP_TEST_BLOBS`.
const STRIP_TEST_BLOBS: u32 = 0x0000_0004;
/// `D3DCOMPILER_STRIP_PRIVATE_DATA`.
const STRIP_PRIVATE_DATA: u32 = 0x0000_0008;
/// `D3DCOMPILER_STRIP_ROOT_SIGNATURE`.
const STRIP_ROOT_SIGNATURE: u32 = 0x0000_0010;
/// `D3DCOMPILER_STRIP_VALIDATION_DATA`.
const STRIP_VALIDATION_DATA: u32 = 0x0000_0020;

/// `D3D_BLOB_PART` values whose container tag WIE can name.
const BLOB_PART_INPUT_SIGNATURE: u32 = 0;
const BLOB_PART_OUTPUT_SIGNATURE: u32 = 1;
const BLOB_PART_INPUT_AND_OUTPUT_SIGNATURE: u32 = 2;
const BLOB_PART_PATCH_CONSTANT_SIGNATURE: u32 = 3;
const BLOB_PART_ALL_SIGNATURE: u32 = 4;
const BLOB_PART_DEBUG_INFO: u32 = 5;
const BLOB_PART_PDB: u32 = 9;
const BLOB_PART_PRIVATE_DATA: u32 = 10;
const BLOB_PART_ROOT_SIGNATURE: u32 = 11;

/// Input-signature chunk tags: SM4, SM5 and SM5.1.
const TAGS_INPUT_SIGNATURE: &[[u8; 4]] = &[*b"ISGN", *b"ISG1", *b"ISG5"];
/// Output-signature chunk tags: SM4, SM5 and SM5.1.
const TAGS_OUTPUT_SIGNATURE: &[[u8; 4]] = &[*b"OSGN", *b"OSG1", *b"OSG5"];
/// Patch-constant signature chunk tags (tessellation).
const TAGS_PATCH_CONSTANT_SIGNATURE: &[[u8; 4]] = &[*b"PSGN", *b"PSG1"];
/// Debug-info chunk tags: DXBC `ILDB` and its PDB-carrying sibling.
const TAGS_DEBUG_INFO: &[[u8; 4]] = &[*b"ILDB", *b"SPDB"];
/// PDB chunk tag.
const TAGS_PDB: &[[u8; 4]] = &[*b"SPDB"];
/// Private-data chunk tag.
const TAGS_PRIVATE_DATA: &[[u8; 4]] = &[*b"PRIV"];
/// Root-signature chunk tag.
const TAGS_ROOT_SIGNATURE: &[[u8; 4]] = &[*b"RTS0"];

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

/// Live `ID3DBlob` objects (`d3dcompiler_33.dll` … `d3dcompiler_47.dll`), the
/// reflected shaders behind `ID3D11ShaderReflection`, and the guest strings the
/// reflection descriptors point at.
#[derive(Debug, Default)]
pub struct D3dCompilerState {
    blobs: HashMap<u64, D3dBlobRecord>,
    /// One entry per `D3DReflect` call that succeeded.
    reflections: Vec<Reflection>,
    /// Reflection objects by their guest address.
    objects: HashMap<u64, ReflectedObject>,
    /// Reference counts for the reflection objects.
    refcounts: HashMap<u64, u32>,
    /// Guest copies of the names reflection descriptors hand out, by text.
    names: HashMap<String, u64>,
    /// Compiles running in Wine's DLL on a marked source.
    marked: Vec<native::MarkedCompile>,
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

/// Allocate `bytes` (plus a NUL when `terminated`) on the guest heap and write
/// them; 0 when the heap is exhausted.
fn allocate_and_write(ctx: &mut HandlerContext<'_>, bytes: &[u8], terminated: bool) -> Result<u64> {
    let length = bytes.len().saturating_add(usize::from(terminated));
    if length == 0 {
        return Ok(0);
    }
    let size = u64::try_from(length).context("string size does not fit u64")?;
    let address = alloc_guest(ctx, size);
    if address == 0 {
        return Ok(0);
    }
    write_bytes(&mut *ctx.engine, address, bytes)?;
    if terminated {
        let tail = u64::try_from(bytes.len()).context("string length does not fit u64")?;
        write_bytes(&mut *ctx.engine, address.saturating_add(tail), &[0])?;
    }
    Ok(address)
}

/// A guest copy of `text`, allocated once per distinct string.
fn intern_name(ctx: &mut HandlerContext<'_>, text: &str) -> Result<u64> {
    if let Some(address) = ctx.state.d3dcompiler().names.get(text) {
        return Ok(*address);
    }
    let address = allocate_and_write(ctx, text.as_bytes(), true)?;
    if address != 0 {
        ctx.state
            .d3dcompiler()
            .names
            .insert(text.to_string(), address);
    }
    Ok(address)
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

/// Dispatch a `d3dcompiler` export or `ID3DBlob`/reflection vtable slot.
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
    if let Some(result) = native::finish(ctx, name)? {
        return Ok(Some(result));
    }
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

// ── ID3DBlob ───────────────────────────────────────────────────────────────

/// `ID3DBlob` (5 slots), and the reflection interfaces beyond them.
///
/// Reflection objects are allocated under the same interface id, with a slot base
/// per interface, so a slot at or above the blob's own five belongs to
/// [`reflect`].
fn dispatch_blob(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    if slot >= BLOB_SLOTS as u8 {
        let unhandled = WinApiHandlerResult {
            return_address: 0,
            return_value: E_NOTIMPL,
        };
        return Ok(reflect::dispatch(ctx, slot)?.unwrap_or(unhandled));
    }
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

/// Store `text` (NUL-terminated) as a blob through `pp_blob`.
fn text_out(ctx: &mut HandlerContext<'_>, pp_blob: u64, text: &str) -> Result<WinApiHandlerResult> {
    let mut bytes = text.as_bytes().to_vec();
    if bytes.last() != Some(&0) {
        bytes.push(0);
    }
    blob_out(ctx, pp_blob, &bytes)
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

// ── the compile pipeline ───────────────────────────────────────────────────

/// The macros a guest passed in a `D3D_SHADER_MACRO` array.
fn read_defines(ctx: &mut HandlerContext<'_>, address: u64) -> Result<Vec<(String, String)>> {
    let mut defines = Vec::new();
    if address == 0 {
        return Ok(defines);
    }
    // `{ LPCSTR Name; LPCSTR Definition; }` — 16 bytes per entry, and the array
    // is terminated by a NULL Name.
    for index in 0..64u64 {
        let entry = address.saturating_add(index.saturating_mul(16));
        let name_va = crate::guest_memory::read_u64(&mut *ctx.engine, entry)?;
        if name_va == 0 {
            break;
        }
        let definition_va = crate::guest_memory::read_u64(&mut *ctx.engine, entry + 8)?;
        let name = read_ansi_lossy(&mut *ctx.engine, name_va, MAX_ANSI_CHARS)?;
        let definition = if definition_va == 0 {
            String::new()
        } else {
            read_ansi_lossy(&mut *ctx.engine, definition_va, MAX_ANSI_CHARS)?
        };
        defines.push((name, definition));
    }
    Ok(defines)
}

/// `#include` resolved through the bottle's volume map.
struct VolumeInclude<'a, 'b> {
    ctx: &'a mut HandlerContext<'b>,
}

impl preprocess::Include for VolumeInclude<'_, '_> {
    fn open(&mut self, requested: &str, from: Option<&str>) -> Result<String, String> {
        let guest_path = include_path(from, requested);
        let Some(map) = crate::vfs::guest_path_to_host(self.ctx.state.volumes(), &guest_path)
        else {
            return Err(format!("cannot open `{requested}`: no such file"));
        };
        let metadata = std::fs::metadata(&map.host)
            .map_err(|_| format!("cannot open `{requested}`: no such file"))?;
        if !metadata.is_file() || metadata.len() > MAX_BLOB_BYTES {
            return Err(format!("cannot open `{requested}`: not a readable file"));
        }
        let bytes = std::fs::read(&map.host)
            .map_err(|error| format!("cannot open `{requested}`: {error}"))?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

/// Resolve an `#include` request against the including file's directory.
fn include_path(from: Option<&str>, requested: &str) -> String {
    let normalized = requested.replace('/', "\\");
    // An absolute request (a drive letter) stands on its own.
    if normalized.contains(':') {
        return normalized;
    }
    match from.and_then(|path| path.rfind('\\').map(|at| path.get(..at).unwrap_or(path))) {
        Some(directory) if !directory.is_empty() => format!("{directory}\\{normalized}"),
        _ => normalized,
    }
}

/// Preprocess and parse `source`, returning the translation unit.
fn parse_source(
    ctx: &mut HandlerContext<'_>,
    source: &str,
    file: &str,
    defines: &[(String, String)],
) -> Result<ast::TranslationUnit, Diagnostic> {
    let text = {
        let mut include = VolumeInclude { ctx };
        preprocess::preprocess(source, file, defines, Some(&mut include))?
    };
    let tokens = lex::lex(&text)
        .map_err(|error| Diagnostic::new(file, error.line, error.column, error.message))?;
    parse::parse(tokens, file)
}

/// Compile `source` to bytecode.
fn compile_source(
    ctx: &mut HandlerContext<'_>,
    source: &str,
    file: &str,
    entry: &str,
    target: Target,
    flags: u32,
    defines: &[(String, String)],
) -> Result<Vec<u8>, Diagnostic> {
    let unit = parse_source(ctx, source, file, defines)?;
    if target.major >= 4 {
        return codegen::compile(&unit, entry, target, flags);
    }
    sm23::compile(&unit, entry, target, flags)
}

/// The `(pSrcData, SrcDataSize, pSourceName)` triple a compile export receives.
struct Source {
    text: String,
    /// The file name, which diagnostics and `#include` resolve against.
    name: String,
}

/// Read the source argument of `D3DCompile`/`D3DPreprocess`.
fn read_source(ctx: &mut HandlerContext<'_>, data: u64, size: u64) -> Result<Option<Source>> {
    let name_va = arg(&mut *ctx.engine, 2)?;
    let name = if name_va == 0 {
        "<source>".to_string()
    } else {
        read_ansi_opt(ctx, name_va)?.unwrap_or_else(|| "<source>".to_string())
    };
    let Some(bytes) = read_guest_blob(ctx, data, size)? else {
        return Ok(None);
    };
    Ok(Some(Source {
        text: String::from_utf8_lossy(&bytes).into_owned(),
        name,
    }))
}

/// Compile and hand back either the code or an error blob.
fn finish_compile(
    ctx: &mut HandlerContext<'_>,
    pp_code: u64,
    pp_errors: u64,
    outcome: Result<Vec<u8>, Diagnostic>,
) -> Result<WinApiHandlerResult> {
    match outcome {
        Ok(bytecode) => blob_out(ctx, pp_code, &bytecode),
        Err(diagnostic) => {
            if pp_errors != 0 {
                let text = diagnostic.render();
                let blob = blob_from_bytes(ctx, text.as_bytes())?;
                if blob != 0 {
                    write_u64(&mut *ctx.engine, pp_errors, blob)?;
                }
            }
            ctx.finish(E_FAIL)
        }
    }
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
/// `ppCode` / `ppErrorMsgs` sit, so they share this body.
fn compile_like(
    ctx: &mut HandlerContext<'_>,
    pp_code_index: usize,
    pp_errors_index: usize,
) -> Result<WinApiHandlerResult> {
    let data = ctx.engine.read_rcx()?;
    let size = ctx.engine.read_rdx()?;
    let defines_va = arg(&mut *ctx.engine, 3)?;
    let entry_va = arg(&mut *ctx.engine, 5)?;
    let target_va = arg(&mut *ctx.engine, 6)?;
    let flags = crate::kernel32::low_u32(arg(&mut *ctx.engine, 7)?, "compile flags")?;
    let pp_code = arg(&mut *ctx.engine, pp_code_index)?;
    let pp_errors = arg(&mut *ctx.engine, pp_errors_index)?;
    if pp_code == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_code, 0)?;
    if pp_errors != 0 {
        write_u64(&mut *ctx.engine, pp_errors, 0)?;
    }
    let Some(source) = read_source(ctx, data, size)? else {
        return ctx.finish(E_INVALIDARG);
    };
    let entry = read_ansi_opt(ctx, entry_va)?.unwrap_or_else(|| "main".to_string());
    let target_text = read_ansi_opt(ctx, target_va)?.unwrap_or_default();
    let target = match Target::parse(&target_text) {
        Ok(target) => target,
        Err(message) => return failure_with_message(ctx, pp_errors, &message),
    };
    let defines = read_defines(ctx, defines_va)?;
    let outcome = compile_source(
        ctx,
        &source.text,
        &source.name,
        &entry,
        target,
        flags,
        &defines,
    );
    finish_compile(ctx, pp_code, pp_errors, outcome)
}

/// Answer a compile failure with an error blob and `E_FAIL`.
fn failure_with_message(
    ctx: &mut HandlerContext<'_>,
    pp_errors: u64,
    message: &str,
) -> Result<WinApiHandlerResult> {
    if pp_errors != 0 {
        let blob = blob_from_bytes(ctx, message.as_bytes())?;
        if blob != 0 {
            write_u64(&mut *ctx.engine, pp_errors, blob)?;
        }
    }
    ctx.finish(E_FAIL)
}

/// `HRESULT D3DCompile(LPCVOID, SIZE_T, LPCSTR, const D3D_SHADER_MACRO *,
/// ID3DInclude *, LPCSTR, LPCSTR, UINT, UINT, ID3DBlob **, ID3DBlob **)`
fn handle_d3d_compile(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if native::is_loaded(ctx) {
        return native::compile(ctx, "D3DCompile");
    }
    compile_like(ctx, 9, 10)
}

/// `D3DCompile2` — `D3DCompile` plus a secondary-data triple before the outputs.
fn handle_d3d_compile2(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if native::is_loaded(ctx) {
        return native::compile(ctx, "D3DCompile2");
    }
    compile_like(ctx, 12, 13)
}

/// `HRESULT D3DCompileFromFile(LPCWSTR, const D3D_SHADER_MACRO *, ID3DInclude *,
/// LPCSTR, LPCSTR, UINT, UINT, ID3DBlob **, ID3DBlob **)`
fn handle_d3d_compile_from_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_rcx()?;
    let defines_va = ctx.engine.read_rdx()?;
    let entry_va = arg(&mut *ctx.engine, 3)?;
    let target_va = arg(&mut *ctx.engine, 4)?;
    let flags = crate::kernel32::low_u32(arg(&mut *ctx.engine, 5)?, "compile flags")?;
    let pp_code = arg(&mut *ctx.engine, 7)?;
    let pp_errors = arg(&mut *ctx.engine, 8)?;
    if pp_code == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_code, 0)?;
    if pp_errors != 0 {
        write_u64(&mut *ctx.engine, pp_errors, 0)?;
    }
    let guest_path = read_utf16_lossy(&mut *ctx.engine, name_va, MAX_PATH_UNITS)?;
    let Some(map) = crate::vfs::guest_path_to_host(ctx.state.volumes(), &guest_path) else {
        return ctx.finish(HRESULT_FILE_NOT_FOUND);
    };
    let bytes = match std::fs::read(&map.host) {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::debug!(path = %map.host.display(), %error, "D3DCompileFromFile could not read the file");
            return ctx.finish(HRESULT_FILE_NOT_FOUND);
        }
    };
    let source = Source {
        text: String::from_utf8_lossy(&bytes).into_owned(),
        name: guest_path,
    };
    let entry = read_ansi_opt(ctx, entry_va)?.unwrap_or_else(|| "main".to_string());
    let target_text = read_ansi_opt(ctx, target_va)?.unwrap_or_default();
    let target = match Target::parse(&target_text) {
        Ok(target) => target,
        Err(message) => return failure_with_message(ctx, pp_errors, &message),
    };
    let defines = read_defines(ctx, defines_va)?;
    let outcome = compile_source(
        ctx,
        &source.text,
        &source.name,
        &entry,
        target,
        flags,
        &defines,
    );
    finish_compile(ctx, pp_code, pp_errors, outcome)
}

/// `HRESULT D3DPreprocess(LPCVOID, SIZE_T, LPCSTR, const D3D_SHADER_MACRO *,
/// ID3DInclude *, ID3DBlob **ppCodeText, ID3DBlob **ppErrorMsgs)`
fn handle_d3d_preprocess(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let data = ctx.engine.read_rcx()?;
    let size = ctx.engine.read_rdx()?;
    let defines_va = arg(&mut *ctx.engine, 3)?;
    let pp_code_text = arg(&mut *ctx.engine, 5)?;
    let pp_errors = arg(&mut *ctx.engine, 6)?;
    if pp_code_text == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_code_text, 0)?;
    if pp_errors != 0 {
        write_u64(&mut *ctx.engine, pp_errors, 0)?;
    }
    let Some(source) = read_source(ctx, data, size)? else {
        return ctx.finish(E_INVALIDARG);
    };
    let defines = read_defines(ctx, defines_va)?;
    let outcome = {
        let mut include = VolumeInclude { ctx };
        preprocess::preprocess(&source.text, &source.name, &defines, Some(&mut include))
    };
    match outcome {
        Ok(text) => text_out(ctx, pp_code_text, &text),
        Err(diagnostic) => {
            if pp_errors != 0 {
                let blob = blob_from_bytes(ctx, diagnostic.render().as_bytes())?;
                if blob != 0 {
                    write_u64(&mut *ctx.engine, pp_errors, blob)?;
                }
            }
            ctx.finish(E_FAIL)
        }
    }
}

/// `HRESULT D3DDisassemble(LPCVOID, SIZE_T, UINT Flags, LPCSTR szComments,
/// ID3DBlob **ppDisassembly)`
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
    let comments = read_ansi_opt(ctx, comments_va)?;
    match disasm::disassemble(&bytes, comments.as_deref()) {
        Ok(text) => text_out(ctx, pp_disassembly, &text),
        Err(_) => ctx.finish(E_INVALIDARG),
    }
}

/// `HRESULT D3DStripShader(LPCVOID, SIZE_T, UINT uStripFlags,
/// ID3DBlob **ppStrippedBlob)`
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
    let Some(chunks) = container::parse(&bytes) else {
        return ctx.finish(E_INVALIDARG);
    };
    let kept: Vec<([u8; 4], Vec<u8>)> = chunks
        .into_iter()
        .filter(|chunk| !strip_requested(flags, &chunk.fourcc))
        .map(|chunk| (chunk.fourcc, chunk.payload.to_vec()))
        .collect();
    let rebuilt = build(&kept);
    blob_out(ctx, pp_stripped, &rebuilt)
}

/// Whether `flags` asks for the chunk tagged `fourcc` to be stripped.
fn strip_requested(flags: u32, fourcc: &[u8; 4]) -> bool {
    let strip_flag = match *fourcc {
        [b'R', b'D', b'E', b'F'] | [b'R', b'D', b'1', b'1'] => STRIP_REFLECTION_DATA,
        [b'I', b'L', b'D', b'B'] | [b'S', b'P', b'D', b'B'] => STRIP_DEBUG_INFO,
        [b'P', b'R', b'I', b'V'] => STRIP_PRIVATE_DATA,
        [b'R', b'T', b'S', b'0'] => STRIP_ROOT_SIGNATURE,
        [b'V', b'A', b'L', b'D'] => STRIP_VALIDATION_DATA,
        [b'T', b'E', b'S', b'T'] => STRIP_TEST_BLOBS,
        _ => return false,
    };
    flags & strip_flag != 0
}

/// Build a container from owned chunks.
fn build(chunks: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    let borrowed: Vec<([u8; 4], &[u8])> = chunks
        .iter()
        .map(|(tag, payload)| (*tag, payload.as_slice()))
        .collect();
    container::build(&borrowed)
}

/// The container tags that carry `part`.
fn blob_part_tags(part: u32) -> Option<&'static [[u8; 4]]> {
    match part {
        BLOB_PART_INPUT_SIGNATURE => Some(TAGS_INPUT_SIGNATURE),
        BLOB_PART_OUTPUT_SIGNATURE => Some(TAGS_OUTPUT_SIGNATURE),
        BLOB_PART_PATCH_CONSTANT_SIGNATURE => Some(TAGS_PATCH_CONSTANT_SIGNATURE),
        BLOB_PART_DEBUG_INFO => Some(TAGS_DEBUG_INFO),
        BLOB_PART_PDB => Some(TAGS_PDB),
        BLOB_PART_PRIVATE_DATA => Some(TAGS_PRIVATE_DATA),
        BLOB_PART_ROOT_SIGNATURE => Some(TAGS_ROOT_SIGNATURE),
        _ => None,
    }
}

/// `HRESULT D3DGetBlobPart(LPCVOID, SIZE_T, D3D_BLOB_PART Part, UINT Flags,
/// ID3DBlob **ppPart)`
fn handle_d3d_get_blob_part(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let source = ctx.engine.read_rcx()?;
    let size = ctx.engine.read_rdx()?;
    let part = crate::kernel32::low_u32(ctx.engine.read_r8()?, "D3DGetBlobPart part")?;
    let pp_part = arg(&mut *ctx.engine, 4)?;
    if pp_part == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_part, 0)?;
    let Some(bytes) = read_guest_blob(ctx, source, size)? else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(chunks) = container::parse(&bytes) else {
        return ctx.finish(E_INVALIDARG);
    };
    // The two "both signatures" parts return one container holding each.
    if part == BLOB_PART_INPUT_AND_OUTPUT_SIGNATURE || part == BLOB_PART_ALL_SIGNATURE {
        let mut both: Vec<([u8; 4], Vec<u8>)> = Vec::new();
        for tags in [TAGS_INPUT_SIGNATURE, TAGS_OUTPUT_SIGNATURE] {
            if let Some(chunk) = container::find(&chunks, tags) {
                both.push((chunk.fourcc, chunk.payload.to_vec()));
            }
        }
        if both.is_empty() {
            return ctx.finish(E_INVALIDARG);
        }
        let rebuilt = build(&both);
        return blob_out(ctx, pp_part, &rebuilt);
    }
    let Some(tags) = blob_part_tags(part) else {
        return ctx.finish(E_NOTIMPL);
    };
    let Some(chunk) = container::find(&chunks, tags) else {
        return ctx.finish(E_INVALIDARG);
    };
    let rebuilt = build(&[(chunk.fourcc, chunk.payload.to_vec())]);
    blob_out(ctx, pp_part, &rebuilt)
}

/// `HRESULT D3DSetBlobPart(LPCVOID, SIZE_T, D3D_BLOB_PART Part, UINT Flags,
/// LPCVOID pNewPart, SIZE_T NewPartSize, ID3DBlob **ppNewShader)`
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
    let Some(chunks) = container::parse(&bytes) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(new_bytes) = read_guest_blob(ctx, new_part, new_size)? else {
        return ctx.finish(E_INVALIDARG);
    };
    // A part handed back by `D3DGetBlobPart` is a container of its own: unwrap
    // it so the payload, not a nested container, is what lands in the shader.
    let replacement = match container::parse(&new_bytes) {
        Some(inner) => inner
            .first()
            .map_or_else(|| new_bytes.clone(), |chunk| chunk.payload.to_vec()),
        None => new_bytes.clone(),
    };
    let mut rebuilt: Vec<([u8; 4], Vec<u8>)> = Vec::with_capacity(chunks.len().saturating_add(1));
    let mut replaced = false;
    for chunk in chunks {
        if !replaced && tags.contains(&chunk.fourcc) {
            rebuilt.push((chunk.fourcc, replacement.clone()));
            replaced = true;
        } else {
            rebuilt.push((chunk.fourcc, chunk.payload.to_vec()));
        }
    }
    if !replaced {
        rebuilt.push((default_tag, replacement));
    }
    let rebuilt = build(&rebuilt);
    blob_out(ctx, pp_new_shader, &rebuilt)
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
    let Some(chunks) = container::parse(&bytes) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(chunk) = container::find(&chunks, tags) else {
        return ctx.finish(E_INVALIDARG);
    };
    let rebuilt = build(&[(chunk.fourcc, chunk.payload.to_vec())]);
    blob_out(ctx, pp_blob, &rebuilt)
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
    let Some(chunks) = container::parse(&bytes) else {
        return ctx.finish(E_INVALIDARG);
    };
    let mut both: Vec<([u8; 4], Vec<u8>)> = Vec::new();
    for tags in [TAGS_INPUT_SIGNATURE, TAGS_OUTPUT_SIGNATURE] {
        if let Some(chunk) = container::find(&chunks, tags) {
            both.push((chunk.fourcc, chunk.payload.to_vec()));
        }
    }
    if both.is_empty() {
        return ctx.finish(E_INVALIDARG);
    }
    let rebuilt = build(&both);
    blob_out(ctx, pp_blob, &rebuilt)
}

/// `HRESULT D3DReflect(LPCVOID, SIZE_T, REFIID, void **ppReflector)`
fn handle_d3d_reflect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let source = ctx.engine.read_rcx()?;
    let size = ctx.engine.read_rdx()?;
    let iid_ptr = ctx.engine.read_r8()?;
    let pp_reflector = ctx.engine.read_r9()?;
    if pp_reflector == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_reflector, 0)?;
    if iid_ptr == 0 {
        return ctx.finish(E_POINTER);
    }
    let mut iid = [0u8; 16];
    read_bytes(&mut *ctx.engine, iid_ptr, &mut iid)?;
    if iid != reflect::IID_ID3D11SHADERREFLECTION
        && iid != reflect::IID_ID3D10SHADERREFLECTION
        && iid != IID_IUNKNOWN
    {
        return ctx.finish(E_NOINTERFACE);
    }
    let Some(bytes) = read_guest_blob(ctx, source, size)? else {
        return ctx.finish(E_INVALIDARG);
    };
    let Ok(reflection) = reflect::reflect(&bytes) else {
        return ctx.finish(E_INVALIDARG);
    };
    let object = reflect::create_shader_object(ctx, reflection)?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, pp_reflector, object)?;
    ctx.finish(S_OK)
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

// ── exports that need a piece of the stack WIE does not have ───────────────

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
///
/// Assembling the text `D3DDisassemble` prints is not supported; the listed
/// instructions are a diagnostic, not a round-trippable source format.
fn handle_d3d_assemble(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_implemented_outs(ctx, 6, 7)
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

/// `HRESULT D3DReflectLibrary(LPCVOID, SIZE_T, REFIID, LPVOID *ppReflector)`
///
/// A library is a `lib_*` target with several entry points; this compiler emits
/// single-entry shader profiles only.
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
