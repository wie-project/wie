//! The functions of shaders, programs and uniforms.

use std::sync::Arc;

use anyhow::Result;
use naga::ShaderStage;

use super::Call;
use super::program::{Linked, Shader, link};
use super::state::{INVALID_ENUM, INVALID_OPERATION, INVALID_VALUE, ProgramObject, ShaderObject};
use super::texture::narrow;
use crate::{HandlerContext, WinApiHandlerResult};

const GL_VERTEX_SHADER: u32 = 0x8B31;
const GL_FRAGMENT_SHADER: u32 = 0x8B30;
/// Longer sources and names are no shader's.
const LONGEST_SOURCE: u64 = 0x100_0000;
const LONGEST_NAME: usize = 1024;

/// The length of a text with its end, as the `*_LENGTH` queries count it.
fn length_of(text: &str) -> u32 {
    let length = u32::try_from(text.len()).unwrap_or(0);
    if length == 0 { 0 } else { length + 1 }
}

impl Call<'_> {
    fn text(&mut self, index: usize) -> Result<String> {
        let address = self.ptr(index)?;
        crate::guest_string::read_ansi_lossy(self.engine, address, LONGEST_NAME)
    }

    /// Write a text into a buffer of `capacity`, and its length without the end.
    fn write_text(&mut self, text: &str, capacity: u32, length: u64, out: u64) -> Result<()> {
        let room = usize::try_from(capacity)?;
        let bytes = text.as_bytes();
        let kept = bytes.get(..room.saturating_sub(1)).unwrap_or(bytes);
        if room > 0 && out != 0 {
            let mut ended = kept.to_vec();
            ended.push(0);
            self.write(out, &ended)?;
        }
        if length != 0 {
            let kept = if room == 0 {
                0
            } else {
                u32::try_from(kept.len())?
            };
            self.write_words(length, &[kept])?;
        }
        Ok(())
    }

    /// The linked program a call names first.
    fn linked(&mut self) -> Result<Option<&mut Linked>> {
        let name = self.u32(0)?;
        let Some(program) = self.objects.programs.get_mut(&name) else {
            self.context.fail(INVALID_VALUE);
            return Ok(None);
        };
        if program.linked.is_none() {
            self.context.fail(INVALID_OPERATION);
        }
        Ok(program.linked.as_mut())
    }
}

// ── Shaders ────────────────────────────────────────────────────────────────

pub(super) fn create_shader(call: &mut Call<'_>) -> Result<u64> {
    let kind = call.u32(0)?;
    let name = call.objects.name();
    let shader = ShaderObject {
        kind,
        ..ShaderObject::default()
    };
    let _new = call.objects.shaders.insert(name, shader);
    Ok(name.into())
}

pub(super) fn delete_shader(call: &mut Call<'_>) -> Result<u64> {
    let name = call.u32(0)?;
    if let Some(shader) = call.objects.shaders.get_mut(&name) {
        shader.doomed = true;
        call.objects.release_shader(name);
    }
    Ok(0)
}

pub(super) fn is_shader(call: &mut Call<'_>) -> Result<u64> {
    let name = call.u32(0)?;
    Ok(call.objects.shaders.contains_key(&name).into())
}

pub(super) fn shader_source(call: &mut Call<'_>) -> Result<u64> {
    let (name, count) = (call.u32(0)?, u64::from(call.u32(1)?).min(4096));
    let (strings, lengths) = (call.ptr(2)?, call.ptr(3)?);
    let strings = call.read(strings, count * 8)?;
    let lengths = if lengths == 0 {
        Vec::new()
    } else {
        call.words(lengths, count)?
    };
    let mut source = Vec::new();
    for (index, string) in strings.chunks_exact(8).enumerate() {
        let string = u64::from_le_bytes(string.try_into()?);
        match lengths.get(index).map(|length| length.cast_signed()) {
            Some(length @ 0..) => {
                let length = u64::from(length.cast_unsigned()).min(LONGEST_SOURCE);
                source.extend(call.read(string, length)?);
            }
            _ => {
                let most = usize::try_from(LONGEST_SOURCE)?;
                source.extend(crate::guest_string::read_ansi_bytes(
                    call.engine,
                    string,
                    most,
                )?);
            }
        }
    }
    match call.objects.shaders.get_mut(&name) {
        Some(shader) => shader.source = String::from_utf8_lossy(&source).into_owned(),
        None => call.context.fail(INVALID_VALUE),
    }
    Ok(0)
}

pub(super) fn compile_shader(call: &mut Call<'_>) -> Result<u64> {
    let name = call.u32(0)?;
    let Some(shader) = call.objects.shaders.get_mut(&name) else {
        call.context.fail(INVALID_VALUE);
        return Ok(0);
    };
    let compiled = match shader.kind {
        GL_VERTEX_SHADER => Shader::compile(ShaderStage::Vertex, &shader.source),
        GL_FRAGMENT_SHADER => Shader::compile(ShaderStage::Fragment, &shader.source),
        _ => Err("error: geometry shaders are not supported".to_owned()),
    };
    (shader.compiled, shader.log) = match compiled {
        Ok(compiled) => (Some(Arc::new(compiled)), String::new()),
        Err(error) => {
            tracing::warn!(target: "wiegui", %error, source = %shader.source, "OpenGL: shader");
            (None, error)
        }
    };
    Ok(0)
}

pub(super) fn get_shader(call: &mut Call<'_>) -> Result<u64> {
    let (name, what, out) = (call.u32(0)?, call.u32(1)?, call.ptr(2)?);
    let Some(shader) = call.objects.shaders.get(&name) else {
        call.context.fail(INVALID_VALUE);
        return Ok(0);
    };
    let value = match what {
        0x8B4F => shader.kind,
        0x8B80 => shader.doomed.into(),
        0x8B81 => shader.compiled.is_some().into(),
        0x8B84 => length_of(&shader.log),
        0x8B88 => length_of(&shader.source),
        _ => {
            call.context.fail(INVALID_ENUM);
            return Ok(0);
        }
    };
    call.write_words(out, &[value])?;
    Ok(0)
}

/// `glGetShaderInfoLog`, or `glGetShaderSource`.
pub(super) fn get_shader_text<const SOURCE: bool>(call: &mut Call<'_>) -> Result<u64> {
    let (name, room, length) = (call.u32(0)?, call.u32(1)?, call.ptr(2)?);
    let shader = call.objects.shaders.get(&name);
    let text = shader.map(|shader| if SOURCE { &shader.source } else { &shader.log });
    let text = text.cloned().unwrap_or_default();
    let out = call.ptr(3)?;
    call.write_text(&text, room, length, out)?;
    Ok(0)
}

// ── Programs ───────────────────────────────────────────────────────────────

pub(super) fn create_program(call: &mut Call<'_>) -> Result<u64> {
    let name = call.objects.name();
    let _new = call.objects.programs.insert(name, ProgramObject::default());
    Ok(name.into())
}

pub(super) fn delete_program(call: &mut Call<'_>) -> Result<u64> {
    let name = call.u32(0)?;
    if call.context.program == name {
        if let Some(program) = call.objects.programs.get_mut(&name) {
            program.doomed = true;
        }
    } else {
        call.objects.delete_program(name);
    }
    Ok(0)
}

pub(super) fn is_program(call: &mut Call<'_>) -> Result<u64> {
    let name = call.u32(0)?;
    Ok(call.objects.programs.contains_key(&name).into())
}

pub(super) fn attach_shader(call: &mut Call<'_>) -> Result<u64> {
    let (program, shader) = (call.u32(0)?, call.u32(1)?);
    match call.objects.programs.get_mut(&program) {
        Some(program) if !program.shaders.contains(&shader) => program.shaders.push(shader),
        _ => call.context.fail(INVALID_OPERATION),
    }
    Ok(0)
}

pub(super) fn detach_shader(call: &mut Call<'_>) -> Result<u64> {
    let (program, shader) = (call.u32(0)?, call.u32(1)?);
    if let Some(program) = call.objects.programs.get_mut(&program) {
        program.shaders.retain(|attached| *attached != shader);
        call.objects.release_shader(shader);
    }
    Ok(0)
}

/// `glLinkProgram`. It ends in Metal's compiler, so the program's other threads
/// go on meanwhile.
pub(super) fn link_program(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let Some(mut call) = Call::of(ctx, "gllinkprogram") else {
        return ctx.finish(0);
    };
    let name = call.u32(0)?;
    let Some(program) = call.objects.programs.get(&name) else {
        call.context.fail(INVALID_VALUE);
        return ctx.finish(0);
    };
    let bindings = program.bindings.clone();
    let shaders = program
        .shaders
        .iter()
        .filter_map(|shader| call.objects.shaders.get(shader));
    let mut stages = [None, None];
    let mut broken = None;
    for shader in shaders {
        let stage = usize::from(shader.kind == GL_FRAGMENT_SHADER);
        match &shader.compiled {
            Some(compiled) => stages[stage] = Some(Arc::clone(compiled)),
            None => broken = Some("error: a shader is not compiled".to_owned()),
        }
    }
    ctx.unlocked(
        move |_| {
            if let Some(error) = broken {
                return Err(error);
            }
            let [Some(vertex), fragment] = stages else {
                return Err("error: no vertex shader".to_owned());
            };
            let linked = crate::port::releasing(|| link(&vertex, fragment.as_deref(), &bindings));
            linked.map(|mut linked| {
                let shaders: Vec<&Shader> = [Some(&*vertex), fragment.as_deref()]
                    .into_iter()
                    .flatten()
                    .collect();
                linked.apply_defaults(&shaders);
                linked
            })
        },
        move |ctx, linked| {
            super::run(ctx, "gllinkprogram", |call| {
                if let Some(program) = call.objects.programs.get_mut(&name) {
                    program.log = linked.as_ref().err().cloned().unwrap_or_default();
                    if !program.log.is_empty() {
                        tracing::warn!(target: "wiegui", error = %program.log, "OpenGL: link");
                    }
                    program.linked = linked.ok();
                }
                Ok(0)
            })
        },
    )
}

pub(super) fn use_program(call: &mut Call<'_>) -> Result<u64> {
    let name = call.u32(0)?;
    let program = call.objects.programs.get(&name);
    if name != 0 && program.is_none_or(|program| program.linked.is_none()) {
        call.context.fail(INVALID_OPERATION);
        return Ok(0);
    }
    let old = std::mem::replace(&mut call.context.program, name);
    if old != name
        && call
            .objects
            .programs
            .get(&old)
            .is_some_and(|program| program.doomed)
    {
        call.objects.delete_program(old);
    }
    Ok(0)
}

pub(super) fn validate_program(call: &mut Call<'_>) -> Result<u64> {
    let _linked = call.linked()?;
    Ok(0)
}

pub(super) fn get_program(call: &mut Call<'_>) -> Result<u64> {
    let (name, what, out) = (call.u32(0)?, call.u32(1)?, call.ptr(2)?);
    let Some(program) = call.objects.programs.get(&name) else {
        call.context.fail(INVALID_VALUE);
        return Ok(0);
    };
    let count = |count: usize| u32::try_from(count).unwrap_or(0);
    let linked = program.linked.as_ref();
    let uniforms = linked
        .map(|linked| linked.uniforms.as_slice())
        .unwrap_or_default();
    let blocks = linked
        .map(|linked| linked.uniform_blocks.as_slice())
        .unwrap_or_default();
    let attributes = linked.map(|linked| linked.executable.attributes.as_slice());
    let attributes = attributes.unwrap_or_default();
    let value = match what {
        0x8B80 => program.doomed.into(),
        0x8B82 | 0x8B83 => linked.is_some().into(),
        0x8B84 => length_of(&program.log),
        0x8B85 => count(program.shaders.len()),
        0x8B86 => count(uniforms.len()),
        // An array goes by its first element.
        0x8B87 => uniforms
            .iter()
            .map(|it| length_of(&it.name) + 3)
            .max()
            .unwrap_or(0),
        0x8B89 => count(attributes.len()),
        0x8B8A => attributes
            .iter()
            .map(|it| length_of(&it.name))
            .max()
            .unwrap_or(0),
        0x8A36 => count(blocks.len()),
        0x8A35 => blocks
            .iter()
            .map(|it| length_of(&it.name))
            .max()
            .unwrap_or(0),
        _ => 0,
    };
    call.write_words(out, &[value])?;
    Ok(0)
}

pub(super) fn get_program_log(call: &mut Call<'_>) -> Result<u64> {
    let (name, room, length) = (call.u32(0)?, call.u32(1)?, call.ptr(2)?);
    let program = call.objects.programs.get(&name);
    let text = program
        .map(|program| program.log.clone())
        .unwrap_or_default();
    let out = call.ptr(3)?;
    call.write_text(&text, room, length, out)?;
    Ok(0)
}

pub(super) fn get_attached_shaders(call: &mut Call<'_>) -> Result<u64> {
    let (name, room) = (call.u32(0)?, usize::try_from(call.u32(1)?)?);
    let (count, out) = (call.ptr(2)?, call.ptr(3)?);
    let program = call.objects.programs.get(&name);
    let mut shaders = program
        .map(|program| program.shaders.clone())
        .unwrap_or_default();
    shaders.truncate(room);
    call.write_words(count, &[u32::try_from(shaders.len())?])?;
    call.write_words(out, &shaders)?;
    Ok(0)
}

pub(super) fn bind_attribute_location(call: &mut Call<'_>) -> Result<u64> {
    let (program, location, name) = (call.u32(0)?, call.u32(1)?, call.text(2)?);
    if let Some(program) = call.objects.programs.get_mut(&program) {
        let _old = program.bindings.attributes.insert(name, location);
    }
    Ok(0)
}

/// `glBindFragDataLocation`, and the form with an index after the colour.
pub(super) fn bind_output_location<const INDEXED: bool>(call: &mut Call<'_>) -> Result<u64> {
    let (program, color) = (call.u32(0)?, call.u32(1)?);
    let index = if INDEXED { call.u32(2)? } else { 0 };
    let name = call.text(if INDEXED { 3 } else { 2 })?;
    if let Some(program) = call.objects.programs.get_mut(&program) {
        let _old = program.bindings.outputs.insert(name, (color, index));
    }
    Ok(0)
}

/// A location, or -1.
fn answer(location: Option<u32>) -> u64 {
    location.unwrap_or(u32::MAX).into()
}

pub(super) fn get_attribute_location(call: &mut Call<'_>) -> Result<u64> {
    let name = call.text(1)?;
    let linked = call.linked()?;
    let found = linked.and_then(|linked| {
        let mut attributes = linked.executable.attributes.iter();
        attributes
            .find(|attribute| attribute.name == name)
            .map(|attribute| attribute.location)
    });
    Ok(answer(found))
}

/// `glGetFragDataLocation`, or the index of the output.
pub(super) fn get_output_location<const INDEX: bool>(call: &mut Call<'_>) -> Result<u64> {
    let name = call.text(1)?;
    let linked = call.linked()?;
    let found = linked.and_then(|linked| {
        let output = linked.outputs.iter().find(|(output, ..)| *output == name)?;
        Some(if INDEX { output.2 } else { output.1 })
    });
    Ok(answer(found))
}

pub(super) fn get_uniform_location(call: &mut Call<'_>) -> Result<u64> {
    let name = call.text(1)?;
    let linked = call.linked()?;
    Ok(answer(linked.and_then(|linked| linked.location(&name))))
}

/// `glGetActiveAttrib`, or `glGetActiveUniform`.
pub(super) fn get_active<const UNIFORM: bool>(call: &mut Call<'_>) -> Result<u64> {
    let (index, room) = (usize::try_from(call.u32(1)?)?, call.u32(2)?);
    let (length, size, kind, out) = (call.ptr(3)?, call.ptr(4)?, call.ptr(5)?, call.ptr(6)?);
    let Some(linked) = call.linked()? else {
        return Ok(0);
    };
    let found = if UNIFORM {
        linked.uniforms.get(index).map(|it| {
            let name = if it.is_array {
                format!("{}[0]", it.name)
            } else {
                it.name.clone()
            };
            (name, it.count, it.gl_type)
        })
    } else {
        let attribute = linked.executable.attributes.get(index);
        attribute.map(|it| (it.name.clone(), 1, it.gl_type))
    };
    let Some((name, count, gl_type)) = found else {
        call.context.fail(INVALID_VALUE);
        return Ok(0);
    };
    call.write_text(&name, room, length, out)?;
    call.write_words(size, &[count])?;
    call.write_words(kind, &[gl_type])?;
    Ok(0)
}

pub(super) fn get_active_uniform_name(call: &mut Call<'_>) -> Result<u64> {
    let (index, room) = (usize::try_from(call.u32(1)?)?, call.u32(2)?);
    let (length, out) = (call.ptr(3)?, call.ptr(4)?);
    let linked = call.linked()?;
    let name = linked.and_then(|linked| linked.uniforms.get(index).map(|it| it.name.clone()));
    if let Some(name) = name {
        call.write_text(&name, room, length, out)?;
    }
    Ok(0)
}

pub(super) fn get_uniform_indices(call: &mut Call<'_>) -> Result<u64> {
    let (count, names, out) = (
        u64::from(call.u32(1)?).min(4096),
        call.ptr(2)?,
        call.ptr(3)?,
    );
    let mut wanted = Vec::new();
    for name in call.read(names, count * 8)?.chunks_exact(8) {
        let name = u64::from_le_bytes(name.try_into()?);
        wanted.push(crate::guest_string::read_ansi_lossy(
            call.engine,
            name,
            LONGEST_NAME,
        )?);
    }
    let Some(linked) = call.linked()? else {
        return Ok(0);
    };
    let index = |name: &String| {
        let name = name.strip_suffix("[0]").unwrap_or(name);
        let found = linked
            .uniforms
            .iter()
            .position(|uniform| uniform.name == name);
        found
            .and_then(|index| u32::try_from(index).ok())
            .unwrap_or(u32::MAX)
    };
    let indices: Vec<u32> = wanted.iter().map(index).collect();
    call.write_words(out, &indices)?;
    Ok(0)
}

pub(super) fn get_active_uniforms(call: &mut Call<'_>) -> Result<u64> {
    let (count, indices) = (u64::from(call.u32(1)?).min(4096), call.ptr(2)?);
    let (what, out) = (call.u32(3)?, call.ptr(4)?);
    let indices = call.words(indices, count)?;
    let Some(linked) = call.linked()? else {
        return Ok(0);
    };
    let values = indices.iter().map(|index| {
        let index = usize::try_from(*index).unwrap_or(usize::MAX);
        let Some(uniform) = linked.uniforms.get(index) else {
            return 0;
        };
        let place = uniform.block.map(|(_, place)| place);
        let place = |field: usize| place.and_then(|place| place.get(field).copied());
        match what {
            0x8A37 => uniform.gl_type,
            0x8A38 => uniform.count,
            0x8A39 => length_of(&uniform.name),
            // -1 for a uniform that is in no block.
            0x8A3A => uniform.block.map_or(u32::MAX, |(block, _)| block),
            0x8A3B => place(0).unwrap_or(u32::MAX),
            0x8A3C => place(1).unwrap_or(u32::MAX),
            0x8A3D => place(2).unwrap_or(u32::MAX),
            _ => 0,
        }
    });
    let values: Vec<u32> = values.collect();
    call.write_words(out, &values)?;
    Ok(0)
}

pub(super) fn get_uniform_block_index(call: &mut Call<'_>) -> Result<u64> {
    let name = call.text(1)?;
    let linked = call.linked()?;
    let found = linked.and_then(|linked| {
        let index = linked
            .uniform_blocks
            .iter()
            .position(|block| block.name == name)?;
        u32::try_from(index).ok()
    });
    Ok(answer(found))
}

pub(super) fn uniform_block_binding(call: &mut Call<'_>) -> Result<u64> {
    let (index, binding) = (usize::try_from(call.u32(1)?)?, call.u32(2)?);
    let slot = call
        .linked()?
        .and_then(|linked| linked.block_bindings.get_mut(index));
    match slot {
        Some(slot) => *slot = binding,
        None => call.context.fail(INVALID_VALUE),
    }
    Ok(0)
}

pub(super) fn get_active_block(call: &mut Call<'_>) -> Result<u64> {
    let (index, what, out) = (call.u32(1)?, call.u32(2)?, call.ptr(3)?);
    let slot = usize::try_from(index)?;
    let Some(linked) = call.linked()? else {
        return Ok(0);
    };
    let Some(block) = linked.uniform_blocks.get(slot) else {
        call.context.fail(INVALID_VALUE);
        return Ok(0);
    };
    let members = linked.uniforms.iter().zip(0_u32..);
    let members = members.filter(|(it, _)| it.block.is_some_and(|(block, _)| block == index));
    let members: Vec<u32> = members.map(|(_, place)| place).collect();
    let values = match what {
        0x8A3F => vec![linked.block_bindings.get(slot).copied().unwrap_or(0)],
        0x8A40 => vec![block.size],
        0x8A41 => vec![length_of(&block.name)],
        0x8A42 => vec![u32::try_from(members.len())?],
        0x8A43 => members,
        0x8A44 => vec![block.stages[0].into()],
        0x8A46 => vec![block.stages[1].into()],
        _ => vec![0],
    };
    call.write_words(out, &values)?;
    Ok(0)
}

pub(super) fn get_active_block_name(call: &mut Call<'_>) -> Result<u64> {
    let (index, room) = (usize::try_from(call.u32(1)?)?, call.u32(2)?);
    let (length, out) = (call.ptr(3)?, call.ptr(4)?);
    let linked = call.linked()?;
    let name = linked.and_then(|linked| linked.uniform_blocks.get(index).map(|it| it.name.clone()));
    if let Some(name) = name {
        call.write_text(&name, room, length, out)?;
    }
    Ok(0)
}

// ── Uniforms ───────────────────────────────────────────────────────────────

fn write_uniform(
    call: &mut Call<'_>,
    location: u32,
    (columns, rows): (usize, usize),
    words: &[u32],
    transpose: bool,
) -> Result<u64> {
    // -1 is where the uniforms are that the shader does not use.
    if location == u32::MAX {
        return Ok(0);
    }
    let program = call.objects.programs.get_mut(&call.context.program);
    let linked = program.and_then(|program| program.linked.as_mut());
    if !linked.is_some_and(|linked| linked.write(location, columns, rows, words, transpose)) {
        call.context.fail(INVALID_OPERATION);
    }
    Ok(0)
}

/// `glUniform{1,2,3,4}f`.
pub(super) fn uniform_floats<const N: usize>(call: &mut Call<'_>) -> Result<u64> {
    let location = call.u32(0)?;
    let values = call.floats::<N>(1)?.map(f32::to_bits);
    write_uniform(call, location, (1, N), &values, false)
}

/// `glUniform{1,2,3,4}{i,ui}`.
pub(super) fn uniform_integers<const N: usize>(call: &mut Call<'_>) -> Result<u64> {
    let location = call.u32(0)?;
    let values = call.ints::<N>(1)?.map(i32::cast_unsigned);
    write_uniform(call, location, (1, N), &values, false)
}

/// `glUniform{1,2,3,4}{f,i,ui}v`.
pub(super) fn uniform_vector<const N: usize>(call: &mut Call<'_>) -> Result<u64> {
    let (location, count, values) = (call.u32(0)?, call.u32(1)?, call.ptr(2)?);
    if location == u32::MAX {
        return Ok(0);
    }
    let words = call.words(values, u64::from(count.min(4096)) * u64::try_from(N)?)?;
    write_uniform(call, location, (1, N), &words, false)
}

/// `glUniformMatrix*fv`.
pub(super) fn uniform_matrix<const COLUMNS: usize, const ROWS: usize>(
    call: &mut Call<'_>,
) -> Result<u64> {
    let (location, count) = (call.u32(0)?, call.u32(1)?);
    let (transpose, values) = (call.flag(2)?, call.ptr(3)?);
    if location == u32::MAX {
        return Ok(0);
    }
    let size = u64::try_from(COLUMNS * ROWS)?;
    let words = call.words(values, u64::from(count.min(4096)) * size)?;
    write_uniform(call, location, (COLUMNS, ROWS), &words, transpose)
}

/// `glGetUniform{f,i,ui}v`.
pub(super) fn get_uniform<const FLOAT: bool>(call: &mut Call<'_>) -> Result<u64> {
    let (location, out) = (call.u32(1)?, call.ptr(2)?);
    let Some(linked) = call.linked()? else {
        return Ok(0);
    };
    let Some((gl_type, words)) = linked.read(location) else {
        call.context.fail(INVALID_OPERATION);
        return Ok(0);
    };
    let is_float = matches!(gl_type, 0x1406 | 0x8B50..=0x8B52 | 0x8B5A..=0x8B5C | 0x8B65..=0x8B6A);
    let convert = |word: u32| match (is_float, FLOAT) {
        (true, false) => super::texture::whole(f32::from_bits(word).into()),
        (false, true) => narrow(f64::from(word.cast_signed())).to_bits(),
        _ => word,
    };
    let words: Vec<u32> = words.into_iter().map(convert).collect();
    call.write_words(out, &words)?;
    Ok(0)
}
