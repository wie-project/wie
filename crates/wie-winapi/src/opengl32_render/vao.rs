// ── Vertex array objects, instancing, uniform buffers (GL 3.0) ──────────
//
// A VAO captures the client-array state (which arrays are enabled, their
// sizes/types/strides/sources, the per-attribute divisor) plus the
// `GL_ELEMENT_ARRAY_BUFFER` binding — GL 3.0 core makes that state part of
// the VAO, so switching VAOs switches the whole vertex fetch. Drawing
// without a bound VAO keeps working on the current state (the legacy path),
// which is what a GL 1.x app does; `glBindVertexArray(0)` resets to that
// empty state rather than erroring.
//
// Uniform buffers: `glBindBufferBase`/`glBindBufferRange` record a binding
// point → buffer mapping, a program's uniform block names one binding point
// (`glUniformBlockBinding`), and the block's members are the program's
// uniforms. Before each draw the bound buffer is decoded into those member
// uniforms using the std140 layout ([`glsl::std140_layout`]); a block whose
// binding point has no buffer keeps whatever `glUniform*` last set.

use super::arrays::{BufferObject, ClientArray};
use super::glsl::{GlslType, GlslVal, std140_layout};
use super::*;

/// `GL_UNIFORM_BUFFER`.
pub(crate) const GL_UNIFORM_BUFFER: u32 = 0x8A11;
/// `GL_UNIFORM_BUFFER_BINDING`.
pub(crate) const GL_UNIFORM_BUFFER_BINDING: u32 = 0x8A28;
/// `GL_VERTEX_ARRAY_BINDING`.
pub(crate) const GL_VERTEX_ARRAY_BINDING: u32 = 0x85B5;
/// `GL_MAX_VERTEX_ATTRIBS` (the fixed-function array mapping below).
pub(crate) const MAX_VERTEX_ATTRIBS: u32 = 4;
/// `GL_MAX_UNIFORM_BUFFER_BINDINGS`.
pub(crate) const MAX_UNIFORM_BUFFER_BINDINGS: u32 = 24;
/// `GL_MAX_UNIFORM_BUFFER_BINDINGS` (glGetIntegerv).
pub(crate) const GL_MAX_UNIFORM_BUFFER_BINDINGS_PNAME: u32 = 0x8A2F;
/// `GL_MAX_UNIFORM_BLOCK_SIZE` (bytes).
pub(crate) const MAX_UNIFORM_BLOCK_SIZE: u32 = 65_536;

/// A `glGenVertexArrays` object: the vertex-fetch state GL 3.0 stores there.
#[derive(Debug, Clone)]
pub(crate) struct VertexArrayObject {
    /// GL VAO name (never 0).
    pub id: u32,
    /// Position array (`gl_Vertex` / attribute 0).
    pub vertex_array: ClientArray,
    /// Normal array (attribute 1).
    pub normal_array: ClientArray,
    /// Colour array (attribute 2).
    pub color_array: ClientArray,
    /// Texture-coordinate array (attribute 3).
    pub texcoord_array: ClientArray,
    /// `GL_ELEMENT_ARRAY_BUFFER` binding captured by the VAO.
    pub element_buffer: u32,
}

impl VertexArrayObject {
    /// A fresh VAO: no arrays enabled, no index buffer.
    #[must_use]
    fn new(id: u32) -> Self {
        Self {
            id,
            vertex_array: ClientArray::default(),
            normal_array: ClientArray::default(),
            color_array: ClientArray::default(),
            texcoord_array: ClientArray::default(),
            element_buffer: 0,
        }
    }
}

/// One uniform-buffer binding point (`glBindBufferBase` / `glBindBufferRange`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct UniformBufferBinding {
    /// Binding point index.
    pub index: u32,
    /// Bound buffer object (0 = unbound).
    pub buffer: u32,
    /// Byte offset of the buffer range.
    pub offset: u32,
    /// Range size in bytes (0 = the whole buffer).
    pub size: u32,
}

/// `glGenVertexArrays(n, arrays)` — allocate `n` names + objects.
pub(crate) fn gl_gen_vertex_arrays(ctx: &mut GlCtx, count: u32) -> Vec<u32> {
    let mut names = Vec::new();
    for _ in 0..count {
        let mut name = ctx.next_vertex_array_id;
        while name == 0 || ctx.vertex_arrays.iter().any(|v| v.id == name) {
            name = name.wrapping_add(1);
        }
        ctx.next_vertex_array_id = name.wrapping_add(1);
        ctx.vertex_arrays.push(VertexArrayObject::new(name));
        names.push(name);
    }
    names
}

/// `glDeleteVertexArrays(n, arrays)` — unbind a deleted VAO first.
pub(crate) fn gl_delete_vertex_arrays(ctx: &mut GlCtx, names: &[u32]) {
    for name in names {
        if ctx.bound_vertex_array == *name {
            gl_bind_vertex_array(ctx, 0);
        }
        ctx.vertex_arrays.retain(|v| v.id != *name);
    }
}

/// `glBindVertexArray(array)` — save the current fetch state into the bound
/// VAO, then install the new one.
pub(crate) fn gl_bind_vertex_array(ctx: &mut GlCtx, name: u32) {
    if name != 0 && !ctx.vertex_arrays.iter().any(|v| v.id == name) {
        // Binding an unknown name creates the object (GL's name-first rule).
        ctx.vertex_arrays.push(VertexArrayObject::new(name));
    }
    save_vertex_array_state(ctx);
    if name == 0 {
        // GL 3.0 core has no VAO 0; the renderer treats it as the empty
        // vertex-fetch state so a legacy app that unbinds keeps drawing from
        // the current state it set AFTER the unbind.
        ctx.vertex_array = ClientArray::default();
        ctx.normal_array = ClientArray::default();
        ctx.color_array = ClientArray::default();
        ctx.texcoord_array = ClientArray::default();
        ctx.bound_element_buffer = 0;
    } else if let Some(vao) = ctx.vertex_arrays.iter().find(|v| v.id == name) {
        let installed = vao.clone();
        ctx.vertex_array = installed.vertex_array;
        ctx.normal_array = installed.normal_array;
        ctx.color_array = installed.color_array;
        ctx.texcoord_array = installed.texcoord_array;
        ctx.bound_element_buffer = installed.element_buffer;
    }
    ctx.bound_vertex_array = name;
}

/// Copy the live vertex-fetch state back into the currently bound VAO.
fn save_vertex_array_state(ctx: &mut GlCtx) {
    let name = ctx.bound_vertex_array;
    if name == 0 {
        return;
    }
    let (vertex_array, normal_array, color_array, texcoord_array, element_buffer) = (
        ctx.vertex_array,
        ctx.normal_array,
        ctx.color_array,
        ctx.texcoord_array,
        ctx.bound_element_buffer,
    );
    if let Some(vao) = ctx.vertex_arrays.iter_mut().find(|v| v.id == name) {
        vao.vertex_array = vertex_array;
        vao.normal_array = normal_array;
        vao.color_array = color_array;
        vao.texcoord_array = texcoord_array;
        vao.element_buffer = element_buffer;
    }
}

/// `glVertexAttribDivisor(index, divisor)` — the fixed-function attribute
/// mapping is 0 = position, 1 = normal, 2 = colour, 3 = texcoord.
pub(crate) fn gl_vertex_attrib_divisor(ctx: &mut GlCtx, index: u32, divisor: u32) {
    if index >= MAX_VERTEX_ATTRIBS {
        ctx.set_error(GL_INVALID_VALUE);
        return;
    }
    match index {
        0 => ctx.vertex_array.divisor = divisor,
        1 => ctx.normal_array.divisor = divisor,
        2 => ctx.color_array.divisor = divisor,
        3 => ctx.texcoord_array.divisor = divisor,
        _ => ctx.set_error(GL_INVALID_VALUE),
    }
}

/// `glBindBufferBase(target, index, buffer)`.
pub(crate) fn gl_bind_buffer_base(ctx: &mut GlCtx, target: u32, index: u32, buffer: u32) {
    gl_bind_buffer_range(ctx, target, index, buffer, 0, 0);
}

/// `glBindBufferRange(target, index, buffer, offset, size)`.
pub(crate) fn gl_bind_buffer_range(
    ctx: &mut GlCtx,
    target: u32,
    index: u32,
    buffer: u32,
    offset: u64,
    size: u64,
) {
    if target != GL_UNIFORM_BUFFER {
        // Only uniform buffers have indexed bindings in this subset.
        ctx.set_error(GL_INVALID_ENUM);
        return;
    }
    if index >= MAX_UNIFORM_BUFFER_BINDINGS {
        ctx.set_error(GL_INVALID_VALUE);
        return;
    }
    if buffer != 0 && !ctx.buffers.iter().any(|b| b.id == buffer) {
        ctx.buffers.push(BufferObject {
            id: buffer,
            data: Vec::new(),
        });
    }
    let offset = u32::try_from(offset).unwrap_or(u32::MAX);
    let size = u32::try_from(size).unwrap_or(u32::MAX);
    if size != 0
        && (size > MAX_UNIFORM_BLOCK_SIZE || offset.saturating_add(size) > MAX_UNIFORM_BLOCK_SIZE)
    {
        ctx.set_error(GL_INVALID_VALUE);
        return;
    }
    if let Some(entry) = ctx
        .uniform_buffer_bindings
        .iter_mut()
        .find(|b| b.index == index)
    {
        *entry = UniformBufferBinding {
            index,
            buffer,
            offset,
            size,
        };
        return;
    }
    ctx.uniform_buffer_bindings.push(UniformBufferBinding {
        index,
        buffer,
        offset,
        size,
    });
}

/// `glGetUniformBlockIndex(program, name)` — `GL_INVALID_INDEX` when absent.
#[must_use]
pub(crate) fn gl_get_uniform_block_index(ctx: &GlCtx, program: u32, name: &str) -> u32 {
    let Some(prog) = ctx.programs.iter().find(|p| p.id == program) else {
        return fbo::GL_INVALID_INDEX;
    };
    match prog.uniform_blocks.iter().position(|b| b.name == name) {
        Some(index) => u32::try_from(index).unwrap_or(fbo::GL_INVALID_INDEX),
        None => fbo::GL_INVALID_INDEX,
    }
}

/// `glUniformBlockBinding(program, block_index, block_binding)`.
pub(crate) fn gl_uniform_block_binding(
    ctx: &mut GlCtx,
    program: u32,
    block_index: u32,
    binding: u32,
) {
    let Some(prog) = ctx.programs.iter_mut().find(|p| p.id == program) else {
        return;
    };
    let Ok(index) = usize::try_from(block_index) else {
        ctx.set_error(GL_INVALID_VALUE);
        return;
    };
    let Some(block) = prog.uniform_blocks.get_mut(index) else {
        ctx.set_error(GL_INVALID_VALUE);
        return;
    };
    block.binding = binding;
}

impl GlCtx {
    /// Decode the active program's uniform blocks from their bound buffers
    /// into the member uniforms — run before every draw so a UBO upload
    /// (`glBufferData`/`glBufferSubData`) shows up without a re-link.
    pub(crate) fn sync_uniform_blocks(&mut self) {
        let Some(program_index) = self.active_program_idx else {
            return;
        };
        let blocks: Vec<(u32, Vec<(String, GlslType)>)> = match self.programs.get(program_index) {
            Some(program) => program
                .uniform_blocks
                .iter()
                .map(|block| (block.binding, block.members.clone()))
                .collect(),
            None => return,
        };
        if blocks.is_empty() {
            return;
        }
        for (binding, members) in blocks {
            // The read borrows end with this block, before the uniform write.
            let values: Option<Vec<(String, GlslVal)>> = {
                let Some(entry) = self
                    .uniform_buffer_bindings
                    .iter()
                    .find(|b| b.index == binding && b.buffer != 0)
                else {
                    continue;
                };
                let base = usize::try_from(entry.offset).unwrap_or(0);
                let end = match entry.size {
                    0 => usize::MAX,
                    size => base.saturating_add(usize::try_from(size).unwrap_or(usize::MAX)),
                };
                let Some(buffer) = self.buffers.iter().find(|b| b.id == entry.buffer) else {
                    continue;
                };
                let data = buffer.data.get(..end).unwrap_or(buffer.data.as_slice());
                let mut decoded = Vec::with_capacity(members.len());
                let mut offset = 0_usize;
                for (name, ty) in &members {
                    let (align, size) = std140_layout(*ty);
                    offset = round_up(offset, align);
                    decoded.push((
                        name.clone(),
                        read_std140_member(data, base.saturating_add(offset), *ty),
                    ));
                    offset = offset.saturating_add(size);
                }
                Some(decoded)
            };
            let Some(values) = values else {
                continue;
            };
            let Some(program) = self.programs.get_mut(program_index) else {
                return;
            };
            for (name, value) in values {
                if let Some(location) = program.uniform_index.get(&name).copied()
                    && let Some(slot) = program.uniforms.get_mut(location)
                {
                    *slot = value;
                }
            }
        }
    }
}

/// Round `offset` up to the next multiple of `align`.
#[must_use]
fn round_up(offset: usize, align: usize) -> usize {
    if align == 0 {
        return offset;
    }
    offset.div_ceil(align).saturating_mul(align)
}

/// Read one std140 member of type `ty` at `offset` from the block bytes.
#[must_use]
fn read_std140_member(data: &[u8], offset: usize, ty: GlslType) -> GlslVal {
    match ty {
        GlslType::Scalar(_) => GlslVal::F32(read_block_f32(data, offset)),
        GlslType::Vec(_, 2) => GlslVal::V2([
            read_block_f32(data, offset),
            read_block_f32(data, offset.saturating_add(4)),
        ]),
        GlslType::Vec(_, 3) => GlslVal::V3([
            read_block_f32(data, offset),
            read_block_f32(data, offset.saturating_add(4)),
            read_block_f32(data, offset.saturating_add(8)),
        ]),
        GlslType::Vec(_, _) => GlslVal::V4([
            read_block_f32(data, offset),
            read_block_f32(data, offset.saturating_add(4)),
            read_block_f32(data, offset.saturating_add(8)),
            read_block_f32(data, offset.saturating_add(12)),
        ]),
        GlslType::Mat(dim) => {
            let dim = usize::try_from(dim).unwrap_or(0).min(4);
            let mut floats = [0.0_f32; 16];
            // A matN column is vec4-aligned in std140, so each column starts
            // on a 16-byte boundary regardless of the row count.
            for column in 0..dim {
                for row in 0..dim {
                    let index = column.saturating_mul(dim).saturating_add(row);
                    let byte = offset
                        .saturating_add(column.saturating_mul(16))
                        .saturating_add(row.saturating_mul(4));
                    if let Some(slot) = floats.get_mut(index) {
                        *slot = read_block_f32(data, byte);
                    }
                }
            }
            match dim {
                2 => GlslVal::Mat2([floats[0], floats[1], floats[4], floats[5]]),
                3 => GlslVal::Mat3([
                    floats[0], floats[1], floats[2], floats[4], floats[5], floats[6], floats[8],
                    floats[9], floats[10],
                ]),
                _ => GlslVal::Mat4(floats),
            }
        }
    }
}

/// Little-endian `f32` at `offset` (0 outside the block).
#[must_use]
fn read_block_f32(data: &[u8], offset: usize) -> f32 {
    let end = offset.saturating_add(4);
    let Some(bytes) = data.get(offset..end) else {
        return 0.0;
    };
    let Ok(raw) = <[u8; 4]>::try_from(bytes) else {
        return 0.0;
    };
    f32::from_le_bytes(raw)
}
