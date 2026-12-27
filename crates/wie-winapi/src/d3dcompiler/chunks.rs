//! The chunk payloads `d3dcompiler` writes: signatures, `RDEF`, and the program.
//!
//! # Layouts, stated once
//!
//! Both directions live here — [`signature`] writes what [`parse_signature`]
//! reads, [`resources`] writes what [`parse_resources`] reads — because a chunk
//! format with two definitions drifts. The shapes:
//!
//! ```text
//! signature   count, unknown(8), unknown(1) on *SG1, then elements, then names
//! element     24 bytes: name offset, semantic index, D3D_NAME,
//!             component type, register, mask, read-write mask, stream
//! RDEF        32 bytes: cb count/offset, binding count/offset,
//!             packed version, flags, creator offset, RD11 offset
//! cbuffer     24 bytes: name, variable count, variable offset, size, flags, type
//! binding     32 bytes: name, D3D_SIT, return type, dimension, samples,
//!             bind point, bind count, flags (SM 5.1 adds the space)
//! variable    24 bytes: name, byte offset, size, flags, type offset, default value
//! type        24 bytes: class|type, rows|columns, elements|member count,
//!             offset, type name, member name
//! ```
//!
//! # The type record is WIE's own
//!
//! The variable and type tables are what reflection reads names, offsets and
//! shapes out of. The type record above is WIE's: a flat 24-byte entry with the
//! struct name and the member name as two separate string offsets, and members
//! stored depth-first immediately after their parent (a member that is itself a
//! struct keeps its own members after its siblings). Microsoft's record packs the
//! same fields into a different order and stores members elsewhere; reflection
//! over a container *this* compiler produced therefore reads exactly what it
//! wrote, while reflection over third-party bytecode reports the parts both
//! layouts agree on (cbuffers, bindings, signatures) and leaves a variable's
//! type shape empty rather than inventing one.

use super::container::{cstring, push_cstring, read_u32, write_u32};
use crate::gpu::shader::dxbc::rdef_binding_size;

/// `D3D_SHADER_INPUT_TYPE` values this module names.
pub(crate) mod input_type {
    pub(crate) const CBUFFER: u32 = 0;
    pub(crate) const TBUFFER: u32 = 1;
    pub(crate) const TEXTURE: u32 = 2;
    pub(crate) const SAMPLER: u32 = 3;
    pub(crate) const UAV_RWTYPED: u32 = 4;
    pub(crate) const STRUCTURED: u32 = 5;
    pub(crate) const UAV_RWSTRUCTURED: u32 = 6;
    pub(crate) const BYTEADDRESS: u32 = 7;
    pub(crate) const UAV_RWBYTEADDRESS: u32 = 8;
}

/// `D3D_SRV_DIMENSION` values this module names.
pub(crate) mod dimension {
    pub(crate) const BUFFER: u32 = 1;
    pub(crate) const TEXTURE1D: u32 = 2;
    pub(crate) const TEXTURE2D: u32 = 3;
    pub(crate) const TEXTURE3D: u32 = 4;
    pub(crate) const TEXTURECUBE: u32 = 5;
    pub(crate) const TEXTURE1DARRAY: u32 = 6;
    pub(crate) const TEXTURE2DARRAY: u32 = 7;
    pub(crate) const TEXTURE2DMS: u32 = 8;
    pub(crate) const TEXTURE2DMSARRAY: u32 = 9;
    pub(crate) const TEXTURECUBEARRAY: u32 = 10;
}

/// `D3D_SHADER_VARIABLE_CLASS` values this module names.
pub(crate) mod variable_class {
    pub(crate) const SCALAR: u32 = 0;
    pub(crate) const VECTOR: u32 = 1;
    pub(crate) const MATRIX_COLUMNS: u32 = 3;
    pub(crate) const OBJECT: u32 = 4;
    pub(crate) const STRUCTURE: u32 = 5;
}

/// `D3D_SHADER_VARIABLE_TYPE` values this module names.
pub(crate) mod variable_type {
    pub(crate) const VOID: u32 = 0;
    pub(crate) const BOOL: u32 = 1;
    pub(crate) const INT: u32 = 2;
    pub(crate) const FLOAT: u32 = 3;
    pub(crate) const TEXTURE2D: u32 = 7;
    pub(crate) const UINT: u32 = 19;
    pub(crate) const TEXTURE2DARRAY: u32 = 29;
    pub(crate) const TEXTURECUBEARRAY: u32 = 39;
    pub(crate) const RWBUFFER: u32 = 50;
    pub(crate) const STRUCTURED_BUFFER: u32 = 53;
    pub(crate) const RWSTRUCTURED_BUFFER: u32 = 54;
}

/// One signature element.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SigElement {
    /// Semantic name, as written (`POSITION`, `SV_TARGET`).
    pub(crate) name: String,
    /// The `1` in `TEXCOORD1`.
    pub(crate) index: u32,
    /// `D3D_NAME`.
    pub(crate) system_value: u32,
    /// `D3D_REGISTER_COMPONENT_TYPE`: 1 uint, 2 sint, 3 float.
    pub(crate) component_type: u32,
    /// The `v#`/`o#` register the value lives in.
    pub(crate) register: u32,
    /// Write mask; bit 0 is `.x`.
    pub(crate) mask: u8,
}

/// Render an `ISGN`/`OSGN` payload.
pub(crate) fn signature(elements: &[SigElement]) -> Vec<u8> {
    const HEADER: usize = 8;
    const ELEMENT: usize = 24;
    let names_start = HEADER.saturating_add(elements.len().saturating_mul(ELEMENT));
    let mut payload = vec![0u8; names_start];
    write_u32(
        &mut payload,
        0,
        u32::try_from(elements.len()).unwrap_or(u32::MAX),
    );
    // The second header dword is 8 in every container Microsoft's compiler
    // writes: the size of the header itself.
    write_u32(&mut payload, 4, 8);
    let mut names: Vec<u8> = Vec::new();
    for (index, element) in elements.iter().enumerate() {
        let base = HEADER.saturating_add(index.saturating_mul(ELEMENT));
        let name_offset = u32::try_from(names_start.saturating_add(names.len())).unwrap_or(0);
        write_u32(&mut payload, base, name_offset);
        write_u32(&mut payload, base + 4, element.index);
        write_u32(&mut payload, base + 8, element.system_value);
        write_u32(&mut payload, base + 12, element.component_type);
        write_u32(&mut payload, base + 16, element.register);
        if let Some(slot) = payload.get_mut(base + 20) {
            *slot = element.mask;
        }
        if let Some(slot) = payload.get_mut(base + 21) {
            *slot = element.mask;
        }
        names.extend_from_slice(element.name.as_bytes());
        names.push(0);
    }
    payload.extend_from_slice(&names);
    payload
}

/// Parse an `ISGN`/`OSGN` payload.
///
/// The header size differs between the SM 4 form (two dwords) and the SM 5 `*G1`
/// form (three), so it is derived from the payload rather than assumed.
pub(crate) fn parse_signature(payload: &[u8], sm5: bool) -> Vec<SigElement> {
    const ELEMENT: usize = 24;
    let header: usize = if sm5 { 12 } else { 8 };
    let Some(count) = read_u32(payload, 0) else {
        return Vec::new();
    };
    let mut elements = Vec::new();
    for index in 0..count as usize {
        let base = header.saturating_add(index.saturating_mul(ELEMENT));
        let Some(element) = payload.get(base..base.saturating_add(ELEMENT)) else {
            break;
        };
        elements.push(SigElement {
            name: cstring(payload, read_u32(element, 0).unwrap_or(0) as usize),
            index: read_u32(element, 4).unwrap_or(0),
            system_value: read_u32(element, 8).unwrap_or(0),
            component_type: read_u32(element, 12).unwrap_or(0),
            register: read_u32(element, 16).unwrap_or(0),
            mask: element.get(20).copied().unwrap_or(0),
        });
    }
    elements
}

/// One member of a struct-typed variable.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MemberRecord {
    pub(crate) name: String,
    /// Byte offset inside the enclosing struct.
    pub(crate) offset: u32,
    pub(crate) ty: TypeRecord,
}

/// A `D3D11_SHADER_TYPE_DESC`-shaped type record.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TypeRecord {
    /// `D3D_SHADER_VARIABLE_CLASS`.
    pub(crate) class: u32,
    /// `D3D_SHADER_VARIABLE_TYPE`.
    pub(crate) ty: u32,
    pub(crate) rows: u32,
    pub(crate) columns: u32,
    pub(crate) elements: u32,
    /// Byte offset inside the enclosing struct, or inside the constant buffer.
    pub(crate) offset: u32,
    /// The struct's name, empty for a built-in type.
    pub(crate) name: String,
    pub(crate) members: Vec<MemberRecord>,
}

impl TypeRecord {
    /// A scalar of type `ty`.
    pub(crate) fn scalar(ty: u32) -> Self {
        Self {
            class: variable_class::SCALAR,
            ty,
            rows: 1,
            columns: 1,
            ..Self::default()
        }
    }

    /// A vector of `lanes` of type `ty`.
    pub(crate) fn vector(ty: u32, lanes: u32) -> Self {
        Self {
            class: variable_class::VECTOR,
            ty,
            rows: 1,
            columns: lanes,
            ..Self::default()
        }
    }

    /// A column-major matrix of `rows` × `columns`.
    pub(crate) fn matrix(ty: u32, rows: u32, columns: u32) -> Self {
        Self {
            class: variable_class::MATRIX_COLUMNS,
            ty,
            rows,
            columns,
            ..Self::default()
        }
    }
}

/// One constant-buffer variable.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct VariableRecord {
    pub(crate) name: String,
    /// Byte offset inside the buffer.
    pub(crate) offset: u32,
    /// Size in bytes.
    pub(crate) size: u32,
    pub(crate) ty: TypeRecord,
}

/// One `RDEF` constant buffer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CBufferRecord {
    pub(crate) name: String,
    /// Size in bytes, rounded up to whole registers.
    pub(crate) size: u32,
    pub(crate) variables: Vec<VariableRecord>,
}

/// One `RDEF` resource binding.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BindingRecord {
    pub(crate) name: String,
    /// `D3D_SHADER_INPUT_TYPE`.
    pub(crate) kind: u32,
    /// `D3D_RESOURCE_RETURN_TYPE`: 1 for a UNORM float fetch.
    pub(crate) return_type: u32,
    /// `D3D_SRV_DIMENSION`.
    pub(crate) dimension: u32,
    pub(crate) samples: u32,
    pub(crate) bind_point: u32,
    pub(crate) bind_count: u32,
    pub(crate) flags: u32,
    pub(crate) space: u32,
}

/// The `RDEF` payload: what the shader binds and how the constants are laid out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ResourceRecord {
    /// `D3D11_SHADER_VERSION_TYPE`: 0 pixel, 1 vertex, 5 compute.
    pub(crate) program_type: u32,
    pub(crate) major: u8,
    pub(crate) minor: u8,
    /// `D3DCOMPILE_*` flags the compiled shader records.
    pub(crate) flags: u32,
    pub(crate) cbuffers: Vec<CBufferRecord>,
    pub(crate) bindings: Vec<BindingRecord>,
}

/// Render an `RDEF` payload.
pub(crate) fn resources(record: &ResourceRecord) -> Vec<u8> {
    const HEADER: usize = 32;
    const CBUFFER: usize = 24;
    const BINDING: usize = 32;
    const VARIABLE: usize = 24;

    let cb_offset = HEADER;
    let bind_offset = cb_offset.saturating_add(record.cbuffers.len().saturating_mul(CBUFFER));
    let variable_offset = bind_offset.saturating_add(record.bindings.len().saturating_mul(BINDING));
    let variable_count: usize = record
        .cbuffers
        .iter()
        .map(|buffer| buffer.variables.len())
        .sum();
    let type_offset = variable_offset.saturating_add(variable_count.saturating_mul(VARIABLE));

    let mut payload = vec![0u8; type_offset];
    // Fixed size, and known: every string goes after every record.
    let mut names: Vec<u8> = Vec::new();
    // Fields that hold a string offset, to be patched once the name section's
    // position is known.
    let mut patches: Vec<(usize, u32)> = Vec::new();

    write_u32(
        &mut payload,
        0,
        u32::try_from(record.cbuffers.len()).unwrap_or(u32::MAX),
    );
    write_u32(&mut payload, 4, u32::try_from(cb_offset).unwrap_or(0));
    write_u32(
        &mut payload,
        8,
        u32::try_from(record.bindings.len()).unwrap_or(u32::MAX),
    );
    write_u32(&mut payload, 12, u32::try_from(bind_offset).unwrap_or(0));
    // `minor`, `major`, program type.
    let packed =
        u32::from(record.minor) | (u32::from(record.major) << 8) | (record.program_type << 16);
    write_u32(&mut payload, 16, packed);
    write_u32(&mut payload, 20, record.flags);
    // No creator string and no RD11 table: the fields stay zero, which is what a
    // consumer reads as "absent".
    write_u32(&mut payload, 24, 0);
    write_u32(&mut payload, 28, 0);

    let mut variables_written = 0usize;
    for (index, buffer) in record.cbuffers.iter().enumerate() {
        let base = cb_offset.saturating_add(index.saturating_mul(CBUFFER));
        patches.push((base, push_cstring(&mut names, &buffer.name)));
        write_u32(
            &mut payload,
            base + 4,
            u32::try_from(buffer.variables.len()).unwrap_or(0),
        );
        let variables_at =
            variable_offset.saturating_add(variables_written.saturating_mul(VARIABLE));
        write_u32(
            &mut payload,
            base + 8,
            u32::try_from(variables_at).unwrap_or(0),
        );
        write_u32(&mut payload, base + 12, buffer.size);
        write_u32(&mut payload, base + 16, 0);
        write_u32(&mut payload, base + 20, input_type::CBUFFER);
        variables_written = variables_written.saturating_add(buffer.variables.len());
    }

    for (index, binding) in record.bindings.iter().enumerate() {
        let base = bind_offset.saturating_add(index.saturating_mul(BINDING));
        patches.push((base, push_cstring(&mut names, &binding.name)));
        write_u32(&mut payload, base + 4, binding.kind);
        write_u32(&mut payload, base + 8, binding.return_type);
        write_u32(&mut payload, base + 12, binding.dimension);
        write_u32(&mut payload, base + 16, binding.samples);
        write_u32(&mut payload, base + 20, binding.bind_point);
        write_u32(&mut payload, base + 24, binding.bind_count);
        write_u32(&mut payload, base + 28, binding.flags);
    }

    let mut variable_index = 0usize;
    let mut type_cursor = type_offset;
    for buffer in &record.cbuffers {
        for variable in &buffer.variables {
            let base = variable_offset.saturating_add(variable_index.saturating_mul(VARIABLE));
            patches.push((base, push_cstring(&mut names, &variable.name)));
            write_u32(&mut payload, base + 4, variable.offset);
            write_u32(&mut payload, base + 8, variable.size);
            write_u32(&mut payload, base + 12, 0);
            write_u32(
                &mut payload,
                base + 16,
                u32::try_from(type_cursor).unwrap_or(0),
            );
            write_u32(&mut payload, base + 20, 0);
            type_cursor = write_type(
                &mut payload,
                &mut names,
                &mut patches,
                &variable.ty,
                type_cursor,
            );
            variable_index = variable_index.saturating_add(1);
        }
    }
    debug_assert_eq!(type_cursor, payload.len());

    let names_start = payload.len();
    payload.extend_from_slice(&names);
    for (position, offset) in patches {
        let absolute = names_start.saturating_add(usize::try_from(offset).unwrap_or(0));
        let value = u32::try_from(absolute).unwrap_or(u32::MAX);
        write_u32(&mut payload, position, value);
    }
    payload
}

/// Write one type record and its members at `cursor`, returning the next free
/// offset.
fn write_type(
    payload: &mut Vec<u8>,
    names: &mut Vec<u8>,
    patches: &mut Vec<(usize, u32)>,
    ty: &TypeRecord,
    cursor: usize,
) -> usize {
    const TYPE: usize = 24;
    let end = cursor.saturating_add(TYPE);
    if payload.len() < end {
        payload.resize(end, 0);
    }
    write_u32(payload, cursor, ty.class | (ty.ty << 16));
    write_u32(payload, cursor + 4, ty.rows | (ty.columns << 16));
    write_u32(
        payload,
        cursor + 8,
        ty.elements | (u32::try_from(ty.members.len()).unwrap_or(0) << 16),
    );
    write_u32(payload, cursor + 12, ty.offset);
    if ty.name.is_empty() {
        write_u32(payload, cursor + 16, 0);
    } else {
        let index = push_cstring(names, &ty.name);
        patches.push((cursor + 16, index));
    }
    // The member-name field belongs to the *member* record, and is filled by the
    // caller below.
    write_u32(payload, cursor + 20, 0);
    let mut next = end;
    for member in &ty.members {
        let member_at = next;
        next = write_type(payload, names, patches, &member.ty, member_at);
        write_u32(payload, member_at + 12, member.offset);
        let index = push_cstring(names, &member.name);
        patches.push((member_at + 20, index));
    }
    next
}

/// Parse an `RDEF` payload into [`ResourceRecord`].
pub(crate) fn parse_resources(payload: &[u8]) -> ResourceRecord {
    let packed = read_u32(payload, 16).unwrap_or(0);
    let mut record = ResourceRecord {
        program_type: (packed >> 16) & 0xFFFF,
        major: u8::try_from((packed >> 8) & 0xFF).unwrap_or(0),
        minor: u8::try_from(packed & 0xFF).unwrap_or(0),
        flags: read_u32(payload, 20).unwrap_or(0),
        cbuffers: Vec::new(),
        bindings: Vec::new(),
    };
    let cb_count = read_u32(payload, 0).unwrap_or(0) as usize;
    let cb_offset = read_u32(payload, 4).unwrap_or(0) as usize;
    let bind_count = read_u32(payload, 8).unwrap_or(0) as usize;
    let bind_offset = read_u32(payload, 12).unwrap_or(0) as usize;
    let bind_size = rdef_binding_size(payload);

    for index in 0..cb_count {
        let base = cb_offset.saturating_add(index.saturating_mul(24));
        let Some(entry) = payload.get(base..base.saturating_add(24)) else {
            break;
        };
        let variable_count = read_u32(entry, 4).unwrap_or(0) as usize;
        let variable_offset = read_u32(entry, 8).unwrap_or(0) as usize;
        let mut buffer = CBufferRecord {
            name: cstring(payload, read_u32(entry, 0).unwrap_or(0) as usize),
            size: read_u32(entry, 12).unwrap_or(0),
            variables: Vec::new(),
        };
        for variable_index in 0..variable_count {
            let at = variable_offset.saturating_add(variable_index.saturating_mul(24));
            let Some(variable) = payload.get(at..at.saturating_add(24)) else {
                break;
            };
            let type_offset = read_u32(variable, 16).unwrap_or(0) as usize;
            buffer.variables.push(VariableRecord {
                name: cstring(payload, read_u32(variable, 0).unwrap_or(0) as usize),
                offset: read_u32(variable, 4).unwrap_or(0),
                size: read_u32(variable, 8).unwrap_or(0),
                ty: read_type(payload, type_offset).0,
            });
        }
        record.cbuffers.push(buffer);
    }

    for index in 0..bind_count {
        let base = bind_offset.saturating_add(index.saturating_mul(bind_size));
        let Some(entry) = payload.get(base..base.saturating_add(bind_size)) else {
            break;
        };
        record.bindings.push(BindingRecord {
            name: cstring(payload, read_u32(entry, 0).unwrap_or(0) as usize),
            kind: read_u32(entry, 4).unwrap_or(0),
            return_type: read_u32(entry, 8).unwrap_or(0),
            dimension: read_u32(entry, 12).unwrap_or(0),
            samples: read_u32(entry, 16).unwrap_or(1),
            bind_point: read_u32(entry, 20).unwrap_or(0),
            bind_count: read_u32(entry, 24).unwrap_or(1),
            flags: read_u32(entry, 28).unwrap_or(0),
            space: read_u32(entry, 32).unwrap_or(0),
        });
    }
    record
}

/// Read one type record and its members, returning it and the offset just past
/// its subtree.
fn read_type(payload: &[u8], offset: usize) -> (TypeRecord, usize) {
    const TYPE: usize = 24;
    let Some(record) = payload.get(offset..offset.saturating_add(TYPE)) else {
        return (TypeRecord::default(), offset.saturating_add(TYPE));
    };
    let packed = read_u32(record, 0).unwrap_or(0);
    let shape = read_u32(record, 4).unwrap_or(0);
    let counts = read_u32(record, 8).unwrap_or(0);
    let member_count = (counts >> 16) as usize;
    let mut ty = TypeRecord {
        class: packed & 0xFFFF,
        ty: (packed >> 16) & 0xFFFF,
        rows: shape & 0xFFFF,
        columns: (shape >> 16) & 0xFFFF,
        elements: counts & 0xFFFF,
        offset: read_u32(record, 12).unwrap_or(0),
        name: cstring(payload, read_u32(record, 16).unwrap_or(0) as usize),
        members: Vec::new(),
    };
    let mut next = offset.saturating_add(TYPE);
    for _ in 0..member_count {
        let (member, after) = read_type(payload, next);
        let member_name = cstring(payload, read_u32(payload, next + 20).unwrap_or(0) as usize);
        ty.members.push(MemberRecord {
            name: member_name,
            offset: member.offset,
            ty: member,
        });
        next = after;
    }
    (ty, next)
}

/// Render a `SHDR`/`SHEX` payload: the version token, the length in dwords, the
/// instructions, and the zero dword that ends the stream.
pub(crate) fn program(version: u32, words: &[u32]) -> Vec<u8> {
    let length = u32::try_from(words.len().saturating_add(2)).unwrap_or(u32::MAX);
    let mut payload = Vec::with_capacity(words.len().saturating_mul(4).saturating_add(12));
    for word in [version, length] {
        payload.extend_from_slice(&word.to_le_bytes());
    }
    for word in words {
        payload.extend_from_slice(&word.to_le_bytes());
    }
    payload.extend_from_slice(&0u32.to_le_bytes());
    payload
}
