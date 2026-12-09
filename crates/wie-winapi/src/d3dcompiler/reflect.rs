//! `D3DReflect` and the `ID3D11ShaderReflection` object graph.
//!
//! # What reflection reads
//!
//! Everything comes out of the container: `RDEF` for the constant buffers, their
//! variables and the resource bindings; `ISGN`/`OSGN` for the signature
//! parameters; the program chunk for the shader model, the instruction count and
//! (for compute) the thread-group size.
//!
//! # Why the objects share one interface id
//!
//! A vtable slot's dispatch name is derived from the interface byte the object
//! was allocated under, and `d3dcompiler`'s only interface id in that table is
//! `ID3DBlob`'s. Reflection objects are therefore allocated under it too, with a
//! *slot base* per interface — the shader reflection at 0, constant buffers at
//! 32, variables at 40, types at 48 — and the dispatcher identifies the object by
//! its `this` pointer in [`crate::d3dcompiler::D3dCompilerState`]. A guest that
//! calls a slot the object does not have gets `E_NOTIMPL`, never another object's
//! method.
//!
//! # The descriptor structs
//!
//! The guest's `D3D11_SHADER_DESC` and friends are written field by field at
//! their documented offsets, zero-filled first. Fields this compiler has no
//! notion of (geometry/tessellation counters, which are zero for every shader it
//! emits) stay zero rather than being guessed at.

use anyhow::{Context as _, Result};

use super::chunks::{self, BindingRecord, SigElement, TypeRecord};
use super::container;
use super::container::write_u32 as write_field;
use super::diag::Diagnostic;
use crate::fake_va::{HostComIface, encode_com_host};
use crate::guest_memory::{read_bytes, write_bytes, write_u32, write_u64};
use crate::guest_string::read_ansi_lossy;
use crate::{HandlerContext, WinApiHandlerResult};

/// `IID_ID3D11ShaderReflection` = `{8D536CA1-0CCA-4956-A837-786963755584}`.
pub(super) const IID_ID3D11SHADERREFLECTION: [u8; 16] = [
    0xA1, 0x6C, 0x53, 0x8D, 0xCA, 0x0C, 0x56, 0x49, 0xA8, 0x37, 0x78, 0x69, 0x63, 0x75, 0x55, 0x84,
];
/// `IID_ID3D10ShaderReflection` = `{D40E20B6-F8F7-42AD-AB20-4BD9566B8CF7}`, which
/// `D3D10ReflectShader` callers pass and which names the same object.
pub(super) const IID_ID3D10SHADERREFLECTION: [u8; 16] = [
    0xB6, 0x20, 0x0E, 0xD4, 0xF7, 0xF8, 0xAD, 0x42, 0xAB, 0x20, 0x4B, 0xD9, 0x56, 0x6B, 0x8C, 0xF7,
];

/// The vtable slot base each reflection interface's methods start at.
pub(super) const SHADER_SLOTS: u8 = 0;
pub(super) const CONSTANT_BUFFER_SLOTS: u8 = 32;
pub(super) const VARIABLE_SLOTS: u8 = 40;
pub(super) const TYPE_SLOTS: u8 = 48;

/// The slot bases' upper bounds, exclusive.
const SHADER_SLOT_END: u8 = 32;
const TYPE_SLOT_END: u8 = 64;

/// `S_OK`.
const S_OK: u64 = 0;
/// `E_NOTIMPL`.
const E_NOTIMPL: u64 = 0x8000_4001;
/// `E_NOINTERFACE`.
const E_NOINTERFACE: u64 = 0x8000_4002;
/// `E_POINTER`.
const E_POINTER: u64 = 0x8000_4003;
/// `E_OUTOFMEMORY`.
const E_OUTOFMEMORY: u64 = 0x8007_000E;
/// `E_INVALIDARG`.
const E_INVALIDARG: u64 = 0x8007_0057;

/// Cap on a guest string read (a constant buffer or variable name).
const MAX_NAME_CHARS: usize = 1024;

/// A reflected shader.
#[derive(Debug, Clone, Default)]
pub(super) struct Reflection {
    /// The shader version token (`(kind << 16) | (major << 4) | minor`).
    pub version: u32,
    /// The `D3DCOMPILE_*` flags the container recorded.
    pub flags: u32,
    pub constant_buffers: Vec<ReflectedBuffer>,
    pub bindings: Vec<BindingRecord>,
    pub inputs: Vec<SigElement>,
    pub outputs: Vec<SigElement>,
    /// Instructions in the program, for `GetDesc`'s `InstructionCount`.
    pub instruction_count: u32,
    /// `dcl_temps`.
    pub temp_registers: u32,
    /// `dcl_thread_group` for a compute shader.
    pub thread_group: [u32; 3],
    /// The creator string's guest address, filled in when the object is built.
    pub creator_va: u64,
}

/// A reflected constant buffer.
#[derive(Debug, Clone, Default)]
pub(super) struct ReflectedBuffer {
    pub name: String,
    pub size: u32,
    pub variables: Vec<ReflectedVariable>,
}

/// A reflected constant-buffer variable.
#[derive(Debug, Clone, Default)]
pub(super) struct ReflectedVariable {
    pub name: String,
    pub offset: u32,
    pub size: u32,
    pub ty: TypeRecord,
}

/// One reflection object: which interface it is, and what it points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReflectedObject {
    Shader(usize),
    ConstantBuffer {
        shader: usize,
        buffer: usize,
    },
    Variable {
        shader: usize,
        buffer: usize,
        variable: usize,
    },
    Type {
        shader: usize,
        buffer: usize,
        variable: usize,
        /// The member path below the variable's own type.
        path: [usize; 2],
        depth: u8,
    },
}

/// Reflect `bytecode`.
///
/// # Errors
///
/// Not a DXBC container, or a container with no `RDEF` chunk (shader model 1–3
/// bytecode has a `CTAB` instead, which this front end does not read).
pub(super) fn reflect(bytecode: &[u8]) -> Result<Reflection, Diagnostic> {
    let chunks = container::parse(bytecode)
        .ok_or_else(|| Diagnostic::new("<bytecode>", 0, 0, "the blob is not a DXBC container"))?;
    let program = container::find(&chunks, &[container::TAG_SHEX, container::TAG_SHDR])
        .map(|chunk| chunk.payload);
    let Some(program) = program else {
        return Err(Diagnostic::new(
            "<bytecode>",
            0,
            0,
            "the container has no SHDR/SHEX program chunk",
        ));
    };
    let version = container::read_u32(program, 0).unwrap_or(0);
    let mut reflection = Reflection {
        version,
        ..Reflection::default()
    };
    if let Some(rdef) = container::find(&chunks, &[container::TAG_RDEF]) {
        let record = chunks::parse_resources(rdef.payload);
        reflection.flags = record.flags;
        reflection.bindings = record.bindings;
        reflection.constant_buffers = record
            .cbuffers
            .into_iter()
            .map(|buffer| ReflectedBuffer {
                name: buffer.name,
                size: buffer.size,
                variables: buffer
                    .variables
                    .into_iter()
                    .map(|variable| ReflectedVariable {
                        name: variable.name,
                        offset: variable.offset,
                        size: variable.size,
                        ty: variable.ty,
                    })
                    .collect(),
            })
            .collect();
    }
    if let Some(isgn) = container::find(&chunks, &[container::TAG_ISGN]) {
        reflection.inputs = chunks::parse_signature(isgn.payload, false);
    }
    if let Some(osgn) = container::find(&chunks, &[container::TAG_OSGN]) {
        reflection.outputs = chunks::parse_signature(osgn.payload, false);
    }
    let (instructions, temps, thread_group) = scan_program(program);
    reflection.instruction_count = instructions;
    reflection.temp_registers = temps;
    reflection.thread_group = thread_group;
    Ok(reflection)
}

/// Walk the program for the instruction count, `dcl_temps` and
/// `dcl_thread_group`.
fn scan_program(payload: &[u8]) -> (u32, u32, [u32; 3]) {
    let length = container::read_u32(payload, 4).unwrap_or(0) as usize;
    let count = length.min(payload.len() / 4);
    let words: Vec<u32> = (0..count)
        .filter_map(|index| container::read_u32(payload, index * 4))
        .collect();
    let mut instructions = 0u32;
    let mut temps = 0u32;
    let mut thread_group = [1u32; 3];
    let mut cursor = 2usize;
    while let Some(&token) = words.get(cursor) {
        if token == 0 {
            break;
        }
        let op = token & 0x7FF;
        let length = ((token & 0x7F00_0000) >> 24) as usize;
        if length == 0 {
            break;
        }
        if op == 104 {
            temps = (token & 0x001F_F800) >> 11;
        }
        if op == 155 {
            // `dcl_thread_group` takes three `imm32` operands, each one token
            // plus one dword.
            let mut group = [1u32; 3];
            for (dimension, slot) in group.iter_mut().enumerate() {
                let at = cursor
                    .saturating_add(2)
                    .saturating_add(dimension.saturating_mul(2));
                if let Some(&value) = words.get(at) {
                    *slot = value.max(1);
                }
            }
            thread_group = group;
        }
        instructions = instructions.saturating_add(1);
        cursor = cursor.saturating_add(length);
    }
    (instructions, temps, thread_group)
}

// ── object allocation ───────────────────────────────────────────────────────

/// Allocate a guest COM object whose vtable slots start at `base`.
pub(super) fn allocate_object(ctx: &mut HandlerContext<'_>, base: u8, slots: u8) -> Result<u64> {
    let vtable_bytes = u64::from(slots)
        .checked_mul(8)
        .context("reflection vtable size overflow")?;
    let total = vtable_bytes
        .checked_add(16)
        .context("reflection object size overflow")?;
    let vtable_va = ctx
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .alloc_coherent(&mut *ctx.engine, total);
    if vtable_va == 0 {
        return Ok(0);
    }
    for slot in 0..slots {
        let address = vtable_va
            .checked_add(u64::from(slot).saturating_mul(8))
            .context("reflection vtable slot overflow")?;
        let encoded = encode_com_host(HostComIface::D3dBlob, base.saturating_add(slot));
        write_u64(&mut *ctx.engine, address, encoded)?;
    }
    let object = vtable_va
        .checked_add(vtable_bytes)
        .context("reflection object address overflow")?;
    write_u64(&mut *ctx.engine, object, vtable_va)?;
    write_u64(&mut *ctx.engine, object.saturating_add(8), 1)?;
    Ok(object)
}

/// The creator string every reflected shader reports.
fn creator_string(version: u32) -> String {
    let major = (version >> 4) & 0xF;
    let minor = version & 0xF;
    format!("WIE HLSL compiler ({major}.{minor})")
}

/// Publish `reflection` and return the shader-reflection object.
///
/// # Errors
///
/// The guest heap is exhausted, or the creator string cannot be written.
pub(super) fn create_shader_object(
    ctx: &mut HandlerContext<'_>,
    mut reflection: Reflection,
) -> Result<u64> {
    // `d3dcompiler` reports its own version here; the string is interned once
    // per distinct version.
    let creator_va = intern_name(ctx, &creator_string(reflection.version))?;
    reflection.creator_va = creator_va;
    let index = {
        let state = ctx.state.d3dcompiler();
        state.reflections.push(reflection);
        state.reflections.len().saturating_sub(1)
    };
    let object = allocate_object(ctx, SHADER_SLOTS, SHADER_SLOT_END - SHADER_SLOTS)?;
    if object == 0 {
        return Ok(0);
    }
    ctx.state
        .d3dcompiler()
        .objects
        .insert(object, ReflectedObject::Shader(index));
    Ok(object)
}

/// The reflection behind a guest object, if it is one.
fn object_of(ctx: &mut HandlerContext<'_>, address: u64) -> Option<ReflectedObject> {
    ctx.state.d3dcompiler().objects.get(&address).copied()
}

fn reflection(ctx: &mut HandlerContext<'_>, index: usize) -> Option<Reflection> {
    ctx.state.d3dcompiler().reflections.get(index).cloned()
}

// ── dispatch ────────────────────────────────────────────────────────────────

/// Dispatch one reflection vtable slot, or `None` when the slot names no
/// reflection method at all.
///
/// # Errors
///
/// A guest-memory fault while writing a descriptor.
pub(super) fn dispatch(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<Option<WinApiHandlerResult>> {
    let this = ctx.engine.read_rcx()?;
    let Some(object) = object_of(ctx, this) else {
        // Not an object this module built: a name/prefix mismatch, which is a
        // missing method rather than a reflection call.
        return Ok(None);
    };
    // `IUnknown` is the same three slots on every interface.
    if slot < 3 {
        return unknown_slot(ctx, this, slot).map(Some);
    }
    let result = match object {
        ReflectedObject::Shader(index) => shader_slot(ctx, index, slot)?,
        ReflectedObject::ConstantBuffer { shader, buffer } => {
            buffer_slot(ctx, shader, buffer, slot)?
        }
        ReflectedObject::Variable {
            shader,
            buffer,
            variable,
        } => variable_slot(ctx, shader, buffer, variable, slot)?,
        ReflectedObject::Type {
            shader,
            buffer,
            variable,
            path,
            depth,
        } => type_slot(ctx, shader, buffer, variable, &path, depth, slot)?,
    };
    Ok(Some(result))
}

/// `QueryInterface`/`AddRef`/`Release` for a reflection object.
fn unknown_slot(ctx: &mut HandlerContext<'_>, this: u64, slot: u8) -> Result<WinApiHandlerResult> {
    match slot {
        0 => {
            let iid_ptr = ctx.engine.read_rdx()?;
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            if iid_ptr != 0 {
                let mut iid = [0u8; 16];
                read_bytes(&mut *ctx.engine, iid_ptr, &mut iid)?;
                let matches = iid == IID_ID3D11SHADERREFLECTION
                    || iid == IID_ID3D10SHADERREFLECTION
                    || iid == crate::host_com::IID_IUNKNOWN;
                if matches {
                    bump(ctx, this, 1);
                    write_u64(&mut *ctx.engine, ppv, this)?;
                    return ctx.finish(S_OK);
                }
            }
            ctx.finish(E_NOINTERFACE)
        }
        1 => {
            let count = bump(ctx, this, 1);
            ctx.finish(u64::from(count))
        }
        2 => {
            let count = bump(ctx, this, -1);
            ctx.finish(u64::from(count))
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// Adjust a reflection object's reference count, dropping it at zero.
fn bump(ctx: &mut HandlerContext<'_>, this: u64, delta: i32) -> u32 {
    let state = ctx.state.d3dcompiler();
    let entry = state.refcounts.entry(this).or_insert(1);
    if delta >= 0 {
        *entry = entry.saturating_add(1);
        return *entry;
    }
    *entry = entry.saturating_sub(1);
    let value = *entry;
    if value == 0 {
        state.objects.remove(&this);
        state.refcounts.remove(&this);
    }
    value
}

// ── ID3D11ShaderReflection ──────────────────────────────────────────────────

/// One shader-reflection method.
fn shader_slot(
    ctx: &mut HandlerContext<'_>,
    index: usize,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let Some(desc) = reflection(ctx, index) else {
        return ctx.finish(E_INVALIDARG);
    };
    match slot {
        3 => {
            // GetDesc(D3D11_SHADER_DESC *pDesc)
            let address = ctx.engine.read_rdx()?;
            if address == 0 {
                return ctx.finish(E_POINTER);
            }
            let mut bytes = vec![0u8; SHADER_DESC_SIZE];
            write_field(&mut bytes, 0, desc.version);
            for (offset, value) in [
                (16u32, desc.flags),
                (20, u32::try_from(desc.constant_buffers.len()).unwrap_or(0)),
                (24, u32::try_from(desc.bindings.len()).unwrap_or(0)),
                (28, u32::try_from(desc.inputs.len()).unwrap_or(0)),
                (32, u32::try_from(desc.outputs.len()).unwrap_or(0)),
                (36, desc.instruction_count),
                (40, desc.temp_registers),
                (124, u32::try_from(desc.outputs.len()).unwrap_or(0)),
            ] {
                write_field(&mut bytes, offset as usize, value);
            }
            // `Creator` is a pointer at offset 8.
            if let Some(slot) = bytes.get_mut(8..16) {
                slot.copy_from_slice(&desc.creator_va.to_le_bytes());
            }
            write_bytes(&mut *ctx.engine, address, &bytes)?;
            ctx.finish(S_OK)
        }
        4 => {
            // GetConstantBufferByIndex(UINT Index)
            let requested = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "buffer index")?;
            let position = usize::try_from(requested).unwrap_or(usize::MAX);
            if position >= desc.constant_buffers.len() {
                return ctx.finish(0);
            }
            let object = allocate_object(ctx, CONSTANT_BUFFER_SLOTS, 8)?;
            if object == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.d3dcompiler().objects.insert(
                object,
                ReflectedObject::ConstantBuffer {
                    shader: index,
                    buffer: position,
                },
            );
            ctx.finish(object)
        }
        5 => {
            // GetConstantBufferByName(LPCSTR Name)
            let name_va = ctx.engine.read_rdx()?;
            let name = if name_va == 0 {
                String::new()
            } else {
                read_ansi_lossy(&mut *ctx.engine, name_va, MAX_NAME_CHARS)?
            };
            let position = desc
                .constant_buffers
                .iter()
                .position(|buffer| buffer.name == name);
            let Some(position) = position else {
                return ctx.finish(0);
            };
            let object = allocate_object(ctx, CONSTANT_BUFFER_SLOTS, 8)?;
            if object == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.d3dcompiler().objects.insert(
                object,
                ReflectedObject::ConstantBuffer {
                    shader: index,
                    buffer: position,
                },
            );
            ctx.finish(object)
        }
        6 => {
            // GetResourceBindingDesc(UINT ResourceIndex, D3D11_SHADER_INPUT_BIND_DESC *)
            let requested = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "binding index")?;
            let address = ctx.engine.read_r8()?;
            if address == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(binding) = desc
                .bindings
                .get(usize::try_from(requested).unwrap_or(usize::MAX))
                .cloned()
            else {
                return ctx.finish(E_INVALIDARG);
            };
            write_binding_desc(ctx, address, &binding)?;
            ctx.finish(S_OK)
        }
        7 | 8 => {
            // GetInputParameterDesc / GetOutputParameterDesc
            let requested = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "parameter index")?;
            let address = ctx.engine.read_r8()?;
            if address == 0 {
                return ctx.finish(E_POINTER);
            }
            let elements = if slot == 7 {
                &desc.inputs
            } else {
                &desc.outputs
            };
            let Some(element) = elements
                .get(usize::try_from(requested).unwrap_or(usize::MAX))
                .cloned()
            else {
                return ctx.finish(E_INVALIDARG);
            };
            write_signature_desc(ctx, address, &element)?;
            ctx.finish(S_OK)
        }
        9 => {
            // GetPatchConstantParameterDesc: no tessellation anywhere in this
            // compiler's output.
            let address = ctx.engine.read_r8()?;
            if address == 0 {
                return ctx.finish(E_POINTER);
            }
            write_bytes(&mut *ctx.engine, address, &[0u8; SIGNATURE_DESC_SIZE])?;
            ctx.finish(E_INVALIDARG)
        }
        10 | 11 => {
            // GetVariableByName / GetResourceBindingDescByName
            let name_va = ctx.engine.read_rdx()?;
            let name = if name_va == 0 {
                String::new()
            } else {
                read_ansi_lossy(&mut *ctx.engine, name_va, MAX_NAME_CHARS)?
            };
            if slot == 11 {
                let address = ctx.engine.read_r8()?;
                if address == 0 {
                    return ctx.finish(E_POINTER);
                }
                let Some(binding) = desc
                    .bindings
                    .iter()
                    .find(|binding| binding.name == name)
                    .cloned()
                else {
                    return ctx.finish(E_INVALIDARG);
                };
                write_binding_desc(ctx, address, &binding)?;
                return ctx.finish(S_OK);
            }
            let found = desc
                .constant_buffers
                .iter()
                .enumerate()
                .find_map(|(b, buffer)| {
                    buffer
                        .variables
                        .iter()
                        .position(|variable| variable.name == name)
                        .map(|variable| (b, variable))
                });
            let Some((buffer, variable)) = found else {
                return ctx.finish(0);
            };
            let object = allocate_object(ctx, VARIABLE_SLOTS, 8)?;
            if object == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.d3dcompiler().objects.insert(
                object,
                ReflectedObject::Variable {
                    shader: index,
                    buffer,
                    variable,
                },
            );
            ctx.finish(object)
        }
        12..=15 => ctx.finish(0),
        16 => {
            // GetGSInputPrimitive: no geometry shaders.
            let address = ctx.engine.read_rdx()?;
            if address != 0 {
                write_u32(&mut *ctx.engine, address, 0)?;
            }
            ctx.finish(S_OK)
        }
        17 => {
            // IsLevel9Shader(BOOL *)
            let address = ctx.engine.read_rdx()?;
            if address != 0 {
                write_u32(&mut *ctx.engine, address, 0)?;
            }
            ctx.finish(S_OK)
        }
        18 => {
            // GetThreadGroupSize(UINT *x, UINT *y, UINT *z)
            let x = ctx.engine.read_rdx()?;
            let y = ctx.engine.read_r8()?;
            let z = ctx.engine.read_r9()?;
            for (address, value) in [
                (x, desc.thread_group[0]),
                (y, desc.thread_group[1]),
                (z, desc.thread_group[2]),
            ] {
                if address != 0 {
                    write_u32(&mut *ctx.engine, address, value)?;
                }
            }
            ctx.finish(S_OK)
        }
        19 => {
            // GetRequiresFlags: a UINT64 in RAX, and no wave intrinsics.
            ctx.finish(0)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `D3D11_SHADER_DESC`'s size; the tail fields stay zero.
const SHADER_DESC_SIZE: usize = 160;
/// `D3D11_SHADER_INPUT_BIND_DESC`'s size.
const BINDING_DESC_SIZE: usize = 40;
/// `D3D11_SIGNATURE_PARAMETER_DESC`'s size.
const SIGNATURE_DESC_SIZE: usize = 36;

/// Write a `D3D11_SHADER_INPUT_BIND_DESC`.
fn write_binding_desc(
    ctx: &mut HandlerContext<'_>,
    address: u64,
    binding: &BindingRecord,
) -> Result<()> {
    let mut bytes = vec![0u8; BINDING_DESC_SIZE];
    for (offset, value) in [
        (8u32, binding.kind),
        (12, binding.bind_point),
        (16, binding.bind_count),
        (20, binding.flags),
        (24, binding.return_type),
        (28, binding.dimension),
        (32, binding.samples),
        (36, binding.space),
    ] {
        write_field(&mut bytes, offset as usize, value);
    }
    write_bytes(&mut *ctx.engine, address, &bytes)?;
    // The name is a pointer, and the guest's own string is not the container's;
    // point at this module's copy.
    let name_va = intern_name(ctx, &binding.name)?;
    write_u64(&mut *ctx.engine, address, name_va)?;
    Ok(())
}

/// Write a `D3D11_SIGNATURE_PARAMETER_DESC`.
fn write_signature_desc(
    ctx: &mut HandlerContext<'_>,
    address: u64,
    element: &SigElement,
) -> Result<()> {
    let mut bytes = vec![0u8; SIGNATURE_DESC_SIZE];
    for (offset, value) in [
        (8u32, element.index),
        (12, element.register),
        (16, element.system_value),
        (20, element.component_type),
    ] {
        write_field(&mut bytes, offset as usize, value);
    }
    if let Some(slot) = bytes.get_mut(24) {
        *slot = element.mask;
    }
    if let Some(slot) = bytes.get_mut(25) {
        *slot = element.mask;
    }
    write_bytes(&mut *ctx.engine, address, &bytes)?;
    let name_va = intern_name(ctx, &element.name)?;
    write_u64(&mut *ctx.engine, address, name_va)?;
    Ok(())
}

/// A guest copy of `text`, allocated once per distinct string.
fn intern_name(ctx: &mut HandlerContext<'_>, text: &str) -> Result<u64> {
    super::intern_name(ctx, text)
}

// ── ID3D11ShaderReflectionConstantBuffer ────────────────────────────────────

/// One constant-buffer reflection method.
fn buffer_slot(
    ctx: &mut HandlerContext<'_>,
    shader: usize,
    buffer: usize,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let Some(desc) = reflection(ctx, shader) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(entry) = desc.constant_buffers.get(buffer).cloned() else {
        return ctx.finish(E_INVALIDARG);
    };
    match slot {
        3 => {
            // GetDesc(D3D11_SHADER_BUFFER_DESC *)
            let address = ctx.engine.read_rdx()?;
            if address == 0 {
                return ctx.finish(E_POINTER);
            }
            let mut bytes = vec![0u8; 24];
            write_field(&mut bytes, 8, chunks::input_type::CBUFFER);
            write_field(
                &mut bytes,
                12,
                u32::try_from(entry.variables.len()).unwrap_or(0),
            );
            write_field(&mut bytes, 16, entry.size);
            write_bytes(&mut *ctx.engine, address, &bytes)?;
            let name_va = intern_name(ctx, &entry.name)?;
            write_u64(&mut *ctx.engine, address, name_va)?;
            ctx.finish(S_OK)
        }
        4 => {
            // GetVariableByIndex(UINT Index)
            let requested = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "variable index")?;
            let position = usize::try_from(requested).unwrap_or(usize::MAX);
            if position >= entry.variables.len() {
                return ctx.finish(0);
            }
            let object = allocate_object(ctx, VARIABLE_SLOTS, 8)?;
            if object == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.d3dcompiler().objects.insert(
                object,
                ReflectedObject::Variable {
                    shader,
                    buffer,
                    variable: position,
                },
            );
            ctx.finish(object)
        }
        5 => {
            // GetVariableByName(LPCSTR Name)
            let name_va = ctx.engine.read_rdx()?;
            let name = if name_va == 0 {
                String::new()
            } else {
                read_ansi_lossy(&mut *ctx.engine, name_va, MAX_NAME_CHARS)?
            };
            let Some(position) = entry
                .variables
                .iter()
                .position(|variable| variable.name == name)
            else {
                return ctx.finish(0);
            };
            let object = allocate_object(ctx, VARIABLE_SLOTS, 8)?;
            if object == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.d3dcompiler().objects.insert(
                object,
                ReflectedObject::Variable {
                    shader,
                    buffer,
                    variable: position,
                },
            );
            ctx.finish(object)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── ID3D11ShaderReflectionVariable ──────────────────────────────────────────

/// One variable reflection method.
fn variable_slot(
    ctx: &mut HandlerContext<'_>,
    shader: usize,
    buffer: usize,
    variable: usize,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let Some(desc) = reflection(ctx, shader) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(entry) = desc
        .constant_buffers
        .get(buffer)
        .and_then(|buffer| buffer.variables.get(variable))
        .cloned()
    else {
        return ctx.finish(E_INVALIDARG);
    };
    match slot {
        3 => {
            // GetDesc(D3D11_SHADER_VARIABLE_DESC *)
            let address = ctx.engine.read_rdx()?;
            if address == 0 {
                return ctx.finish(E_POINTER);
            }
            let mut bytes = vec![0u8; 48];
            write_field(&mut bytes, 8, entry.offset);
            write_field(&mut bytes, 12, entry.size);
            write_bytes(&mut *ctx.engine, address, &bytes)?;
            let name_va = intern_name(ctx, &entry.name)?;
            write_u64(&mut *ctx.engine, address, name_va)?;
            ctx.finish(S_OK)
        }
        4 => {
            // GetType()
            let object = allocate_object(ctx, TYPE_SLOTS, TYPE_SLOT_END - TYPE_SLOTS)?;
            if object == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.d3dcompiler().objects.insert(
                object,
                ReflectedObject::Type {
                    shader,
                    buffer,
                    variable,
                    path: [0; 2],
                    depth: 0,
                },
            );
            ctx.finish(object)
        }
        5 => {
            // GetBuffer()
            let object = allocate_object(ctx, CONSTANT_BUFFER_SLOTS, 8)?;
            if object == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state
                .d3dcompiler()
                .objects
                .insert(object, ReflectedObject::ConstantBuffer { shader, buffer });
            ctx.finish(object)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── ID3D11ShaderReflectionType ──────────────────────────────────────────────

/// The type record a type object names, following its member path.
fn resolve_type(
    reflection: &Reflection,
    buffer: usize,
    variable: usize,
    path: &[usize; 2],
    depth: u8,
) -> Option<TypeRecord> {
    let mut record = reflection
        .constant_buffers
        .get(buffer)?
        .variables
        .get(variable)?
        .ty
        .clone();
    for step in 0..usize::from(depth).min(2) {
        let index = *path.get(step)?;
        record = record.members.get(index)?.ty.clone();
    }
    Some(record)
}

/// One type reflection method.
fn type_slot(
    ctx: &mut HandlerContext<'_>,
    index: usize,
    buffer: usize,
    variable: usize,
    path: &[usize; 2],
    depth: u8,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let Some(desc) = reflection(ctx, index) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(record) = resolve_type(&desc, buffer, variable, path, depth) else {
        return ctx.finish(E_INVALIDARG);
    };
    match slot {
        3 => {
            // GetDesc(D3D11_SHADER_TYPE_DESC *)
            let address = ctx.engine.read_rdx()?;
            if address == 0 {
                return ctx.finish(E_POINTER);
            }
            let mut bytes = vec![0u8; 40];
            for (offset, value) in [
                (0u32, record.class),
                (4, record.ty),
                (8, record.rows.max(1)),
                (12, record.columns.max(1)),
                (16, record.elements.max(1)),
                (20, u32::try_from(record.members.len()).unwrap_or(0)),
                (24, record.offset),
            ] {
                write_field(&mut bytes, offset as usize, value);
            }
            write_bytes(&mut *ctx.engine, address, &bytes)?;
            let name_va = if record.name.is_empty() {
                0
            } else {
                intern_name(ctx, &record.name)?
            };
            write_u64(&mut *ctx.engine, address + 32, name_va)?;
            ctx.finish(S_OK)
        }
        4 | 5 => {
            // GetMemberTypeByIndex / GetMemberTypeByName
            let member = if slot == 4 {
                let requested = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "member index")?;
                usize::try_from(requested).ok()
            } else {
                let name_va = ctx.engine.read_rdx()?;
                let name = if name_va == 0 {
                    String::new()
                } else {
                    read_ansi_lossy(&mut *ctx.engine, name_va, MAX_NAME_CHARS)?
                };
                record.members.iter().position(|member| member.name == name)
            };
            let Some(member) = member.filter(|member| *member < record.members.len()) else {
                return ctx.finish(0);
            };
            let mut next_path = *path;
            if let Some(slot) = next_path.get_mut(usize::from(depth).min(1)) {
                *slot = member;
            }
            let object = allocate_object(ctx, TYPE_SLOTS, TYPE_SLOT_END - TYPE_SLOTS)?;
            if object == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.d3dcompiler().objects.insert(
                object,
                ReflectedObject::Type {
                    shader: index,
                    buffer,
                    variable,
                    path: next_path,
                    depth: depth.saturating_add(1),
                },
            );
            ctx.finish(object)
        }
        6 => {
            // GetMemberTypeName(UINT Index): an LPCSTR return, not an out-param.
            let requested = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "member index")?;
            let Some(member) = record
                .members
                .get(usize::try_from(requested).unwrap_or(usize::MAX))
            else {
                return ctx.finish(0);
            };
            let name_va = intern_name(ctx, &member.name)?;
            ctx.finish(name_va)
        }
        7 => {
            // IsEqual(const ID3D11ShaderReflectionType *pOther)
            let other = ctx.engine.read_rdx()?;
            let equal = match object_of(ctx, other) {
                Some(ReflectedObject::Type {
                    shader,
                    buffer,
                    variable,
                    path: other_path,
                    depth: other_depth,
                }) => {
                    let other_record = reflection(ctx, shader).and_then(|desc| {
                        resolve_type(&desc, buffer, variable, &other_path, other_depth)
                    });
                    match other_record {
                        Some(other_record) => {
                            other_record.class == record.class
                                && other_record.ty == record.ty
                                && other_record.rows == record.rows
                                && other_record.columns == record.columns
                        }
                        None => false,
                    }
                }
                _ => false,
            };
            ctx.finish(u64::from(equal))
        }
        // GetSubType, GetBaseClass, GetNumInterfaces, GetInterfaceByIndex,
        // ImplementsInterface: matrix and array element types, class hierarchies
        // and interfaces are not modeled, and each answers NULL/zero rather than
        // an invented object.
        9 | 10 | 11 | 13 => ctx.finish(0),
        12 => {
            // IsOfType(D3D_SHADER_VARIABLE_TYPE Type): a scalar of that type.
            let requested = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "variable type")?;
            let matches = record.class == chunks::variable_class::SCALAR && record.ty == requested;
            ctx.finish(u64::from(matches))
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}
