//! The encoder half of the D3D11 GPU replay: one render pass per attachment
//! set, one compute encoder per dispatch, and the bound-state calls that go
//! between them.
//!
//! [`super::render::Renderer::warm`] has already created every pipeline, buffer
//! and texture this phase binds, so everything here is `&self`: a render pass
//! borrows the textures it draws into, and creating an object mid-pass would
//! need the mutable borrow that would invalidate those.

use std::sync::Arc;

use safe_metal::blit::{self, TextureRegion};
use safe_metal::buffer::{Buffer, StorageMode as BufferStorage};
use safe_metal::command::CommandBuffer;
use safe_metal::compute::ComputeEncoder;
use safe_metal::render::{
    ColorAttachment as PassColorAttachment, ColorLoad, DepthAttachment, DepthLoad, IndexType,
    PrimitiveType, RenderEncoder, RenderPassDescriptor, StencilAttachment, StencilLoad,
    StoreAction, begin,
};
use safe_metal::texture::{PixelFormat, TextureType};

use super::formats::{
    cull_mode, fill_mode, index_size, index_type, pixel_format, primitive, winding,
};
use super::geometry::ReorderedDraw;
use super::render::{Renderer, depth_stencil_state, stream_index};
use super::state::{
    Bindings, BlendDesc, Command, D3d11State, DrawArgs, MAX_RENDER_TARGETS, ResourceRecord,
    SamplerDesc, StateDesc, ViewKind, ViewRecord,
};
use crate::gpu::shader::{ResourceBindingMap, SIZES_BUFFER_SLOT};
use crate::gpu::{RenderTarget, stats};

/// What a draw's pipeline depends on.
///
/// Every field is something Metal bakes into the pipeline state object, so a
/// changed one needs a different object — which is why the key is this wide and
/// why the cache is per device rather than per draw.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PipelineKey {
    /// The vertex shader object.
    pub(crate) vertex_shader: u64,
    /// The pixel shader object (`0` for a depth-only draw).
    pub(crate) pixel_shader: u64,
    /// The input layout object (`0` when none is bound).
    pub(crate) input_layout: u64,
    /// What the draw renders into.
    pub(crate) attachments: Attachments,
    /// The blend state in force.
    pub(crate) blend: BlendDesc,
    /// Topology class: `1` point, `2` line, `4` triangle.
    pub(crate) topology: u32,
    /// `(slot, stride)` per bound vertex buffer: Metal validates every
    /// attribute against its slot's stride at pipeline creation.
    pub(crate) strides: Vec<(u32, u32)>,
}

/// The formats and sample count a pass and its pipelines agree on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(crate) struct Attachments {
    /// The colour attachments, contiguous from slot 0.
    pub(crate) colors: [Option<PixelFormat>; MAX_RENDER_TARGETS],
    /// The depth, or depth-stencil, attachment.
    pub(crate) depth: Option<PixelFormat>,
    /// MSAA sample count.
    pub(crate) samples: u32,
}

/// One render pass's identity: the views it draws into, `0` where there is none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(super) struct PassKey {
    colors: [u64; MAX_RENDER_TARGETS],
    depth: u64,
}

impl PassKey {
    /// The pass a draw's bindings render into.
    pub(super) fn of(bindings: &Bindings) -> Self {
        let mut colors = [0; MAX_RENDER_TARGETS];
        for (slot, view) in colors.iter_mut().zip(&bindings.render_targets) {
            *slot = *view;
        }
        Self {
            colors,
            depth: bindings.depth_stencil.unwrap_or(0),
        }
    }
}

/// What a fresh pass's attachments start from.
#[derive(Debug, Clone, Copy)]
pub(super) struct PassLoads {
    color: ColorLoad,
    depth: DepthLoad,
    stencil: StencilLoad,
}

impl Default for PassLoads {
    /// Keep everything: what a draw's pass does.
    fn default() -> Self {
        Self {
            color: ColorLoad::Load,
            depth: DepthLoad::Load,
            stencil: StencilLoad::Load,
        }
    }
}

/// One open render pass: its identity and the live encoder.
pub(super) struct OpenPass<'a> {
    pub(super) key: PassKey,
    pub(super) encoder: RenderEncoder<'a>,
}

/// The swap chain frame a submission produced, if any.
pub(super) type Presentation = Option<(Arc<RenderTarget>, usize)>;

impl Renderer {
    /// Replay `commands` into `command_buffer`, returning the swap chain frame
    /// the submission produced, if any.
    pub(crate) fn encode(
        &self,
        commands: &[Command],
        state: &D3d11State,
        command_buffer: &CommandBuffer,
    ) -> Result<Presentation, String> {
        let mut pass: Option<OpenPass<'_>> = None;
        let mut presentation: Presentation = None;
        for (index, command) in commands.iter().enumerate() {
            match command {
                Command::ClearRenderTarget { view, color } => {
                    self.clear_color(&mut pass, command_buffer, *view, *color, state)?;
                    note_view(*view, state, &mut presentation);
                }
                Command::ClearDepthStencil {
                    view,
                    depth,
                    stencil,
                } => {
                    self.clear_depth(&mut pass, command_buffer, *view, *depth, *stencil, state)?;
                }
                Command::Draw { bindings, args } => {
                    if bindings.hull.shader.is_some() {
                        // A tessellated draw is its pre-pass and the pass-through
                        // draw that consumes it; `warm` built the buffers, and an
                        // absent pre-pass is a refusal it already logged.
                        if let Some(draw) = self.tessellations.get(index).and_then(Option::as_ref) {
                            self.draw_tessellation(
                                &mut pass,
                                command_buffer,
                                draw,
                                bindings,
                                state,
                                &mut presentation,
                            )?;
                        }
                        continue;
                    }
                    let reordered = self.reordered.get(index).and_then(Option::as_ref);
                    if bindings.geometry.shader.is_some() && reordered.is_none() {
                        // A geometry draw is its pre-pass and the pass-through
                        // draw that consumes it; `warm` built the buffers, and
                        // an absent pre-pass is a refusal it already logged.
                        if let Some(draw) = self.prepasses.get(index).and_then(Option::as_ref) {
                            self.draw_geometry(
                                &mut pass,
                                command_buffer,
                                draw,
                                bindings,
                                state,
                                &mut presentation,
                            )?;
                        }
                        continue;
                    }
                    self.draw(
                        &mut pass,
                        command_buffer,
                        bindings,
                        (*args, reordered),
                        state,
                        &mut presentation,
                    )?;
                }
                Command::DrawIndirect {
                    bindings,
                    buffer,
                    offset,
                    indexed,
                } => {
                    if bindings.geometry.shader.is_some() || bindings.hull.shader.is_some() {
                        // Refused in `warm`, which logged the reason: an indirect
                        // draw's primitive count is the buffer's, not the CPU's.
                        continue;
                    }
                    self.draw_indirect(
                        &mut pass,
                        command_buffer,
                        bindings,
                        (*buffer, *offset, *indexed),
                        state,
                        &mut presentation,
                    )?;
                }
                Command::Dispatch { bindings, groups } => {
                    let mut pass = pass.take();
                    end_pass(&mut pass);
                    self.dispatch(command_buffer, bindings, *groups, state)?;
                }
                Command::DispatchIndirect {
                    bindings,
                    buffer,
                    offset,
                } => {
                    let mut pass = pass.take();
                    end_pass(&mut pass);
                    self.dispatch_indirect(command_buffer, bindings, (*buffer, *offset), state)?;
                }
                Command::GenerateMips { view } => {
                    let mut pass = pass.take();
                    end_pass(&mut pass);
                    self.generate_mips(command_buffer, *view, state)?;
                }
                Command::Upload {
                    dest,
                    region,
                    bytes,
                    pitches,
                } => {
                    let mut open = pass.take();
                    end_pass(&mut open);
                    self.upload(command_buffer, *dest, region, (bytes, *pitches), state)?;
                    note_resource(*dest, state, &mut presentation);
                }
                Command::CopyTexture {
                    dest,
                    target,
                    source,
                    region,
                } => {
                    let mut open = pass.take();
                    end_pass(&mut open);
                    self.copy_texture(command_buffer, (*dest, *target), *source, region, state)?;
                    note_resource(*dest, state, &mut presentation);
                }
                Command::ResolveSubresource {
                    dest,
                    dest_subresource,
                    source,
                    source_subresource,
                    format,
                } => {
                    let mut open = pass.take();
                    end_pass(&mut open);
                    let request = ResolveRequest {
                        dest: *dest,
                        dest_subresource: *dest_subresource,
                        source: *source,
                        source_subresource: *source_subresource,
                        format: *format,
                    };
                    self.resolve_subresource(command_buffer, &request, state)?;
                    note_resource(*dest, state, &mut presentation);
                }
            }
        }
        end_pass(&mut pass);
        Ok(presentation)
    }

    /// Create the state objects a draw's bindings need before the pass opens.
    pub(crate) fn warm_states(&mut self, bindings: &Bindings, state: &D3d11State) {
        let _ = self.bound_depth_state(depth_stencil_state(bindings, state));
        for object in bindings
            .samplers
            .iter()
            .chain([
                &bindings.geometry.samplers,
                &bindings.hull.samplers,
                &bindings.domain.samplers,
            ])
            .flatten()
        {
            if let Some(StateDesc::Sampler(desc)) = state.state(*object) {
                self.bound_sampler(*desc);
            }
        }
        // The default sampler a missing slot falls back to must exist too.
        self.bound_sampler(SamplerDesc::new());
    }

    /// Open the pass `key` names, ending whichever pass was open.
    pub(super) fn open_pass<'a>(
        &self,
        pass: &mut Option<OpenPass<'a>>,
        command_buffer: &'a CommandBuffer,
        key: PassKey,
        loads: PassLoads,
        state: &'a D3d11State,
    ) -> Result<(), String> {
        if pass.as_ref().is_some_and(|open| open.key == key) {
            return Ok(());
        }
        end_pass(pass);
        let mut descriptor = RenderPassDescriptor::new();
        let colors = key
            .colors
            .into_iter()
            .map_while(|view| self.view_texture(view, state));
        let mut empty = true;
        for texture in colors {
            empty = false;
            descriptor
                .push_color(
                    PassColorAttachment::new(texture)
                        .with_load(loads.color)
                        .with_store(StoreAction::Store),
                )
                .map_err(|error| format!("colour attachment: {error}"))?;
        }
        if let Some(depth) = self.view_texture(key.depth, state) {
            empty = false;
            descriptor.set_depth(
                DepthAttachment::new(depth)
                    .with_load(loads.depth)
                    .with_store(StoreAction::Store),
            );
            if depth.pixel_format().has_stencil() {
                descriptor.set_stencil(
                    StencilAttachment::new(depth)
                        .with_load(loads.stencil)
                        .with_store(StoreAction::Store),
                );
            }
        }
        if empty {
            return Ok(());
        }
        let encoder =
            begin(command_buffer, &descriptor).map_err(|error| format!("render pass: {error}"))?;
        *pass = Some(OpenPass { key, encoder });
        Ok(())
    }

    /// `ClearRenderTargetView`: a load action on a fresh pass.
    fn clear_color<'a>(
        &'a self,
        pass: &mut Option<OpenPass<'a>>,
        command_buffer: &'a CommandBuffer,
        view: u64,
        color: [f32; 4],
        state: &'a D3d11State,
    ) -> Result<(), String> {
        if state
            .view(view)
            .is_none_or(|record| record.kind != ViewKind::RenderTarget)
        {
            return Ok(());
        }
        // A pass already open on this attachment cannot retroactively clear it,
        // so it is closed first and the clear becomes the next pass's load.
        end_pass(pass);
        let mut key = PassKey::default();
        key.colors[0] = view;
        let [red, green, blue, alpha] = color;
        let loads = PassLoads {
            color: ColorLoad::Clear {
                red,
                green,
                blue,
                alpha,
            },
            ..PassLoads::default()
        };
        self.open_pass(pass, command_buffer, key, loads, state)
    }

    /// `ClearDepthStencilView`: its own pass, whose load actions clear the planes
    /// the guest named and keep the other.
    fn clear_depth<'a>(
        &'a self,
        pass: &mut Option<OpenPass<'a>>,
        command_buffer: &'a CommandBuffer,
        view: u64,
        depth: Option<f32>,
        stencil: Option<u8>,
        state: &'a D3d11State,
    ) -> Result<(), String> {
        if state
            .view(view)
            .is_none_or(|record| record.kind != ViewKind::DepthStencil)
        {
            return Ok(());
        }
        end_pass(pass);
        let key = PassKey {
            depth: view,
            ..PassKey::default()
        };
        let loads = PassLoads {
            depth: depth.map_or(DepthLoad::Load, DepthLoad::Clear),
            stencil: stencil.map_or(StencilLoad::Load, |value| {
                StencilLoad::Clear(u32::from(value))
            }),
            ..PassLoads::default()
        };
        self.open_pass(pass, command_buffer, key, loads, state)
    }

    /// One `Draw*` call.
    fn draw<'a>(
        &'a self,
        pass: &mut Option<OpenPass<'a>>,
        command_buffer: &'a CommandBuffer,
        bindings: &Bindings,
        (args, reordered): (DrawArgs, Option<&ReorderedDraw>),
        state: &'a D3d11State,
        presentation: &mut Presentation,
    ) -> Result<(), String> {
        let Some(key) = self.pipeline_key(bindings, state) else {
            return Ok(());
        };
        let Some(pipeline) = self.pipelines.get(&key) else {
            return Ok(());
        };
        let pass_key = PassKey::of(bindings);
        self.open_pass(pass, command_buffer, pass_key, PassLoads::default(), state)?;
        let Some(open) = pass.as_mut() else {
            return Ok(());
        };
        if open.key != pass_key {
            return Ok(());
        }
        note_pass(&pass_key, state, presentation);
        let encoder = &mut open.encoder;
        encoder
            .set_pipeline(pipeline)
            .map_err(|error| format!("bind pipeline: {error}"))?;
        if !self.bind_states(encoder, bindings, state)? {
            return Ok(());
        }
        self.bind_vertex_streams(encoder, bindings, state)?;
        self.bind_stage(encoder, bindings, state, 0)?;
        self.bind_stage(encoder, bindings, state, 1)?;
        let topology = primitive(bindings.topology);
        if let Some(draw) = reordered {
            encoder
                .draw_indexed_primitives_scan(
                    PrimitiveType::Triangle,
                    draw.count,
                    IndexType::U32,
                    &draw.indices,
                    0,
                    args.instance_count,
                    args.vertex_start.cast_signed(),
                    args.first_instance,
                )
                .map_err(|error| format!("draw reordered: {error}"))?;
        } else if args.indexed {
            let Some((index_buffer, format, offset)) = bindings.index_buffer else {
                return Ok(());
            };
            let Some(cached) = self.buffers.get(&index_buffer) else {
                return Ok(());
            };
            // `StartIndexLocation`: indexes into the buffer from its start,
            // so the element size shifts the byte offset.
            let index_offset = u64::from(offset) + u64::from(args.start_index) * index_size(format);
            encoder
                .draw_indexed_primitives_scan(
                    topology,
                    args.index_count,
                    index_type(format),
                    &cached.buffer,
                    index_offset,
                    args.instance_count,
                    // `BaseVertexLocation` is signed.
                    args.vertex_start.cast_signed(),
                    args.first_instance,
                )
                .map_err(|error| format!("draw indexed: {error}"))?;
        } else {
            encoder
                .draw_primitives_instanced(
                    topology,
                    args.vertex_start,
                    args.vertex_count,
                    args.instance_count,
                    args.first_instance,
                )
                .map_err(|error| format!("draw: {error}"))?;
        }
        Ok(())
    }

    /// `DrawInstancedIndirect` / `DrawIndexedInstancedIndirect`.
    fn draw_indirect<'a>(
        &'a self,
        pass: &mut Option<OpenPass<'a>>,
        command_buffer: &'a CommandBuffer,
        bindings: &Bindings,
        arguments: (u64, u64, bool),
        state: &'a D3d11State,
        presentation: &mut Presentation,
    ) -> Result<(), String> {
        let (buffer, offset, indexed) = arguments;
        let Some(key) = self.pipeline_key(bindings, state) else {
            return Ok(());
        };
        let Some(pipeline) = self.pipelines.get(&key) else {
            return Ok(());
        };
        let Some(arguments_buffer) = self.buffers.get(&buffer) else {
            return Ok(());
        };
        let pass_key = PassKey::of(bindings);
        self.open_pass(pass, command_buffer, pass_key, PassLoads::default(), state)?;
        let Some(open) = pass.as_mut() else {
            return Ok(());
        };
        if open.key != pass_key {
            return Ok(());
        }
        note_pass(&pass_key, state, presentation);
        let encoder = &mut open.encoder;
        encoder
            .set_pipeline(pipeline)
            .map_err(|error| format!("bind pipeline: {error}"))?;
        if !self.bind_states(encoder, bindings, state)? {
            return Ok(());
        }
        self.bind_vertex_streams(encoder, bindings, state)?;
        self.bind_stage(encoder, bindings, state, 0)?;
        self.bind_stage(encoder, bindings, state, 1)?;
        if indexed {
            let Some((index_buffer, format, index_offset)) = bindings.index_buffer else {
                return Ok(());
            };
            let Some(indices) = self.buffers.get(&index_buffer) else {
                return Ok(());
            };
            encoder
                .draw_indexed_primitives_indirect(
                    primitive(bindings.topology),
                    index_type(format),
                    &indices.buffer,
                    u64::from(index_offset),
                    &arguments_buffer.buffer,
                    offset,
                )
                .map_err(|error| format!("draw indexed indirect: {error}"))?;
        } else {
            encoder
                .draw_primitives_indirect(
                    primitive(bindings.topology),
                    &arguments_buffer.buffer,
                    offset,
                )
                .map_err(|error| format!("draw indirect: {error}"))?;
        }
        Ok(())
    }

    /// `Dispatch`.
    fn dispatch(
        &self,
        command_buffer: &CommandBuffer,
        bindings: &Bindings,
        groups: (u32, u32, u32),
        state: &D3d11State,
    ) -> Result<(), String> {
        let Some(shader) = bindings.shaders[2] else {
            return Ok(());
        };
        let Some(pipeline) = self.compute.get(&shader) else {
            return Ok(());
        };
        let threads = state
            .shader(shader)
            .and_then(|record| record.threads_per_group)
            .unwrap_or((1, 1, 1));
        let mut encoder = command_buffer
            .compute_encoder()
            .map_err(|error| format!("compute encoder: {error}"))?;
        encoder.set_pipeline(pipeline);
        self.bind_compute(&mut encoder, bindings, state)?;
        encoder
            .dispatch_threadgroups(groups, threads)
            .map_err(|error| format!("dispatch: {error}"))?;
        encoder.end();
        Ok(())
    }

    /// `DispatchIndirect`.
    fn dispatch_indirect(
        &self,
        command_buffer: &CommandBuffer,
        bindings: &Bindings,
        arguments: (u64, u64),
        state: &D3d11State,
    ) -> Result<(), String> {
        let (buffer, offset) = arguments;
        let Some(shader) = bindings.shaders[2] else {
            return Ok(());
        };
        let Some(pipeline) = self.compute.get(&shader) else {
            return Ok(());
        };
        let Some(arguments_buffer) = self.buffers.get(&buffer) else {
            return Ok(());
        };
        let threads = state
            .shader(shader)
            .and_then(|record| record.threads_per_group)
            .unwrap_or((1, 1, 1));
        let mut encoder = command_buffer
            .compute_encoder()
            .map_err(|error| format!("compute encoder: {error}"))?;
        encoder.set_pipeline(pipeline);
        self.bind_compute(&mut encoder, bindings, state)?;
        encoder
            .dispatch_threadgroups_indirect(&arguments_buffer.buffer, offset, threads)
            .map_err(|error| format!("dispatch indirect: {error}"))?;
        encoder.end();
        Ok(())
    }

    /// Bind a graphics stage's constant buffers, textures and samplers.
    pub(super) fn bind_stage(
        &self,
        encoder: &mut RenderEncoder<'_>,
        bindings: &Bindings,
        state: &D3d11State,
        stage: usize,
    ) -> Result<(), String> {
        let vertex_stage = stage == 0;
        let program = bindings
            .shaders
            .get(stage)
            .copied()
            .flatten()
            .and_then(|shader| state.shader(shader))
            .and_then(|record| record.program.as_ref());
        let Some(program) = program else {
            return Ok(());
        };
        for entry in &program.bindings.constant_buffers {
            let (buffer, offset) = self.bound_constants(
                bindings.constant_buffers.get(stage),
                bindings.constant_offsets.get(stage),
                entry.register,
            );
            let bound = if vertex_stage {
                encoder.set_vertex_buffer(entry.metal_index, &buffer, offset)
            } else {
                encoder.set_fragment_buffer(entry.metal_index, &buffer, offset)
            };
            bound.map_err(|error| format!("bind constant buffer {}: {error}", entry.register))?;
        }
        // shortcut: a pixel shader's own UAV buffers stay unbound and empty,
        // bind them when a program writes one from a draw.
        let mut lengths: Vec<(u32, u32)> = unbound_lengths(&program.bindings);
        for entry in &program.bindings.srv_buffers {
            let view = bindings
                .shader_resources
                .get(stage)
                .and_then(|slot| slot.get(usize::try_from(entry.register).unwrap_or(usize::MAX)))
                .copied()
                .unwrap_or(0);
            let (buffer, offset) = self.bound_view(view, state);
            lengths.push((entry.metal_index, view_length(&buffer, offset)));
            let bound = if vertex_stage {
                encoder.set_vertex_buffer(entry.metal_index, &buffer, offset)
            } else {
                encoder.set_fragment_buffer(entry.metal_index, &buffer, offset)
            };
            bound.map_err(|error| format!("bind buffer view {}: {error}", entry.register))?;
        }
        if !lengths.is_empty() {
            let table = length_table(lengths);
            let bound = if vertex_stage {
                encoder.set_vertex_bytes(SIZES_BUFFER_SLOT, &table)
            } else {
                encoder.set_fragment_bytes(SIZES_BUFFER_SLOT, &table)
            };
            bound.map_err(|error| format!("bind buffer lengths: {error}"))?;
        }
        // Bind every texture and sampler the shader declares: Metal validates
        // that each declared argument is bound at draw time.
        for entry in &program.bindings.textures {
            let object = bindings
                .shader_resources
                .get(stage)
                .and_then(|slot| slot.get(usize::try_from(entry.register).unwrap_or(usize::MAX)))
                .copied()
                .unwrap_or(0);
            let texture = self.bound_texture(object, state);
            let bound = if vertex_stage {
                encoder.set_vertex_texture(entry.metal_index, texture)
            } else {
                encoder.set_fragment_texture(entry.metal_index, texture)
            };
            bound.map_err(|error| format!("bind texture {}: {error}", entry.register))?;
        }
        for entry in &program.bindings.samplers {
            let desc = bindings
                .samplers
                .get(stage)
                .and_then(|slot| slot.get(usize::try_from(entry.register).unwrap_or(usize::MAX)))
                .and_then(|object| state.state(*object))
                .and_then(|desc| match desc {
                    StateDesc::Sampler(desc) => Some(*desc),
                    _ => None,
                });
            let sampler = match desc {
                Some(desc) => self.sampler_for(desc),
                None => &self.default_sampler,
            };
            let bound = if vertex_stage {
                encoder.set_vertex_sampler(entry.metal_index, sampler)
            } else {
                encoder.set_fragment_sampler(entry.metal_index, sampler)
            };
            bound.map_err(|error| format!("bind sampler {}: {error}", entry.register))?;
        }
        Ok(())
    }

    /// The buffer and byte offset a buffer view names, or zeros.
    fn bound_view(&self, view: u64, state: &D3d11State) -> (Arc<Buffer>, u64) {
        let record = state.view(view);
        let buffer = self.bound_buffer(record.map_or(0, |record| record.resource));
        let offset = record.map_or(0, |record| element_offset(record, state));
        (buffer, offset)
    }

    /// The buffer and byte offset of constant buffer `register`, or zeros.
    pub(super) fn bound_constants(
        &self,
        buffers: Option<&Vec<u64>>,
        offsets: Option<&Vec<u32>>,
        register: u32,
    ) -> (Arc<Buffer>, u64) {
        let slot = usize::try_from(register).unwrap_or(usize::MAX);
        let object = buffers.and_then(|list| list.get(slot)).copied();
        let buffer = self.bound_buffer(object.unwrap_or(0));
        let offset = constant_offset(&buffer, offsets.map(Vec::as_slice), slot);
        (buffer, offset)
    }

    /// Bind a compute stage's buffers, textures and samplers.
    fn bind_compute(
        &self,
        encoder: &mut ComputeEncoder<'_>,
        bindings: &Bindings,
        state: &D3d11State,
    ) -> Result<(), String> {
        let program = bindings.shaders[2]
            .and_then(|shader| state.shader(shader))
            .and_then(|record| record.program.as_ref());
        let Some(program) = program else {
            return Ok(());
        };
        self.bind_kernel_stage(
            encoder,
            (&bindings.constant_buffers[2], &bindings.constant_offsets[2]),
            &bindings.shader_resources[2],
            &bindings.samplers[2],
            state,
            program,
        )?;
        let view = |register: u32| {
            bindings
                .unordered_access
                .get(usize::try_from(register).unwrap_or(usize::MAX))
                .copied()
                .unwrap_or(0)
        };
        // UAV buffers are named by the shader's own binding map, which is the
        // only place their Metal slot is known. A register the shader updates
        // atomically has one more slot per atomic view of the same buffer.
        let plain = program.bindings.uav_buffers.iter();
        let atomic = program.bindings.uav_atomics.iter();
        let read_only = program.bindings.srv_buffers.iter().map(|entry| {
            let slot = usize::try_from(entry.register).unwrap_or(usize::MAX);
            let view = bindings.shader_resources[2].get(slot).copied();
            (view.unwrap_or(0), entry.metal_index)
        });
        let mut lengths = Vec::new();
        for (view, metal_index) in plain
            .map(|entry| (view(entry.register), entry.metal_index))
            .chain(atomic.map(|entry| (view(entry.register), entry.metal_index)))
            .chain(read_only)
        {
            let (buffer, offset) = self.bound_view(view, state);
            lengths.push((metal_index, view_length(&buffer, offset)));
            encoder
                .set_buffer(metal_index, &buffer, offset)
                .map_err(|error| format!("bind buffer view at {metal_index}: {error}"))?;
        }
        if !lengths.is_empty() {
            let table: Vec<u8> = length_table(lengths)
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect();
            encoder
                .set_bytes(SIZES_BUFFER_SLOT, &table)
                .map_err(|error| format!("bind buffer lengths: {error}"))?;
        }
        for entry in &program.bindings.uav_textures {
            if let Some(texture) = self.view_texture(view(entry.register), state) {
                encoder.set_texture(entry.metal_index, texture);
            }
        }
        Ok(())
    }

    /// Bind the pipeline-state objects and the dynamic state a draw carries.
    ///
    /// `false` when the scissor leaves nothing to draw, which Metal has no
    /// rectangle for.
    pub(super) fn bind_states(
        &self,
        encoder: &mut RenderEncoder<'_>,
        bindings: &Bindings,
        state: &D3d11State,
    ) -> Result<bool, String> {
        let rasterizer = bindings
            .rasterizer_state
            .and_then(|object| state.state(object))
            .and_then(|desc| match desc {
                StateDesc::Rasterizer(desc) => Some(*desc),
                _ => None,
            })
            .unwrap_or_default();
        encoder
            .set_cull_mode(cull_mode(rasterizer.cull_mode))
            .map_err(|error| format!("cull mode: {error}"))?;
        encoder
            .set_front_facing_winding(winding(rasterizer))
            .map_err(|error| format!("winding: {error}"))?;
        encoder
            .set_triangle_fill_mode(fill_mode(rasterizer.fill_mode))
            .map_err(|error| format!("fill mode: {error}"))?;
        encoder
            .set_depth_bias(
                rasterizer.depth_bias as f32,
                rasterizer.slope_scaled_depth_bias,
                rasterizer.depth_bias_clamp,
            )
            .map_err(|error| format!("depth bias: {error}"))?;
        let depth = depth_stencil_state(bindings, state);
        if let Some(depth_state) = self.depth_states.get(&depth) {
            encoder
                .set_depth_stencil_state(depth_state)
                .map_err(|error| format!("depth state: {error}"))?;
        }
        encoder
            .set_stencil_reference(bindings.stencil_ref, bindings.stencil_ref)
            .map_err(|error| format!("stencil reference: {error}"))?;
        encoder
            .set_blend_color(bindings.blend_factor)
            .map_err(|error| format!("blend colour: {error}"))?;
        let viewport = bindings
            .viewports
            .first()
            .copied()
            .unwrap_or(super::state::Viewport {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 1.0,
                min_depth: 0.0,
                max_depth: 1.0,
            });
        encoder
            .set_viewport(
                f64::from(viewport.x),
                f64::from(viewport.y),
                f64::from(viewport.width.max(1.0)),
                f64::from(viewport.height.max(1.0)),
                f64::from(viewport.min_depth),
                f64::from(viewport.max_depth),
            )
            .map_err(|error| format!("viewport: {error}"))?;
        let extent = self
            .color_views(bindings, state)
            .next()
            .or_else(|| self.view_texture(bindings.depth_stencil?, state))
            .map_or((0, 0), |texture| (texture.width(), texture.height()));
        let (left, top, right, bottom) = if rasterizer.scissor_enable {
            // Enabled without a rectangle is D3D11's empty rectangle.
            bindings.scissor.map_or((0, 0, 0, 0), |scissor| {
                let clamp = |edge: i32, limit: u32| u32::try_from(edge).unwrap_or(0).min(limit);
                (
                    clamp(scissor.left, extent.0),
                    clamp(scissor.top, extent.1),
                    clamp(scissor.right, extent.0),
                    clamp(scissor.bottom, extent.1),
                )
            })
        } else {
            (0, 0, extent.0, extent.1)
        };
        if right <= left || bottom <= top {
            return Ok(false);
        }
        encoder
            .set_scissor(left, top, right - left, bottom - top)
            .map_err(|error| format!("scissor: {error}"))?;
        Ok(true)
    }

    /// Bind the vertex streams.
    ///
    /// Every slot the pipeline's descriptor may fetch from but the guest left
    /// without a usable buffer gets the zero pool: D3D11 reads zeros from an
    /// unbound vertex buffer, and Metal needs some buffer wherever a fetch is
    /// declared. A draw with no input layout uses the zero-fill descriptor, which
    /// fetches slot 0 alone.
    fn bind_vertex_streams(
        &self,
        encoder: &mut RenderEncoder<'_>,
        bindings: &Bindings,
        state: &D3d11State,
    ) -> Result<(), String> {
        let elements = bindings
            .input_layout
            .and_then(|layout| state.input_layout(layout))
            .unwrap_or(&[]);
        let declared = elements
            .iter()
            .map(|element| element.slot.saturating_add(1))
            .max()
            .unwrap_or(1);
        for slot in 0..declared.min(16) {
            let stream = bindings
                .vertex_buffers
                .get(usize::try_from(slot).unwrap_or(usize::MAX))
                .filter(|_| !elements.is_empty())
                .and_then(|(object, _, offset)| Some((self.buffers.get(object)?, *offset)))
                .filter(|(cached, offset)| u64::from(*offset) < cached.buffer.len());
            let (buffer, offset) = stream.map_or((&self.zero_vertices, 0), |(cached, offset)| {
                (&cached.buffer, u64::from(offset))
            });
            encoder
                .set_vertex_buffer(stream_index(slot), buffer, offset)
                .map_err(|error| format!("bind vertex buffer {slot}: {error}"))?;
        }
        Ok(())
    }

    /// A CPU write into a texture, as a blit from a staging buffer.
    fn upload(
        &self,
        command_buffer: &CommandBuffer,
        dest: u64,
        region: &TextureRegion,
        (bytes, pitches): (&[u8], (u32, u32)),
        state: &D3d11State,
    ) -> Result<(), String> {
        let Some(texture) = self.resource_texture(dest, state) else {
            return Ok(());
        };
        let staging = Buffer::with_data(self.device.device(), bytes, BufferStorage::Shared)
            .map_err(|error| format!("upload staging: {error}"))?;
        let encoder =
            blit::begin(command_buffer).map_err(|error| format!("upload encoder: {error}"))?;
        encoder
            .upload_region(
                &staging,
                0,
                (u64::from(pitches.0), u64::from(pitches.1)),
                texture,
                region,
            )
            .map_err(|error| format!("texture upload: {error}"))
    }

    /// `CopySubresourceRegion` between two textures.
    fn copy_texture(
        &self,
        command_buffer: &CommandBuffer,
        (dest, (slice, mip, origin)): (u64, (u32, u32, [u32; 3])),
        source: u64,
        region: &TextureRegion,
        state: &D3d11State,
    ) -> Result<(), String> {
        let (Some(from), Some(to)) = (
            self.resource_texture(source, state),
            self.resource_texture(dest, state),
        ) else {
            return Ok(());
        };
        // D3D11 copies bits between formats of one family; Metal wants the two
        // to be the same format, so the source is seen through the other's.
        let cast = if from.pixel_format() == to.pixel_format() {
            None
        } else {
            Some(from.new_texture_view(to.pixel_format()).map_err(|error| {
                format!(
                    "copy of {:?} as {:?}: {error}",
                    from.pixel_format(),
                    to.pixel_format()
                )
            })?)
        };
        let encoder =
            blit::begin(command_buffer).map_err(|error| format!("copy encoder: {error}"))?;
        encoder
            .copy_region(
                cast.as_ref().unwrap_or(from),
                region,
                to,
                slice,
                mip,
                origin,
            )
            .map_err(|error| format!("texture copy: {error}"))
    }

    /// `ResolveSubresource` as a Metal multisample resolve.
    ///
    /// One pass with the multisampled texture as its colour attachment and the
    /// destination as its resolve target, and no draws: the store action is the
    /// resolve. Metal validates the pair — the destination must be single-sample,
    /// the same size and format, and created with `RENDER_TARGET` usage — so a
    /// destination that cannot receive the resolve is reported rather than
    /// written into.
    fn resolve_subresource(
        &self,
        command_buffer: &CommandBuffer,
        request: &ResolveRequest,
        state: &D3d11State,
    ) -> Result<(), String> {
        let (Some(source), Some(dest)) = (
            self.resource_texture(request.source, state),
            self.resource_texture(request.dest, state),
        ) else {
            return Ok(());
        };
        if source.sample_count() <= 1 || dest.sample_count() != 1 {
            return Ok(());
        }
        let dest_subresource = state
            .resource(request.dest)
            .and_then(|record| record.subresource(request.dest_subresource));
        let Some((mip, slice)) = dest_subresource else {
            return Ok(());
        };
        let _ = request.source_subresource;
        // Both ends of a resolve share one format, the one the guest named; a
        // whole single-level texture that already has it needs no view.
        let format = pixel_format(request.format).unwrap_or(dest.pixel_format());
        let describe = |error| format!("resolve as {format:?}: {error}");
        let source_view = (source.pixel_format() != format)
            .then(|| source.new_texture_view(format))
            .transpose()
            .map_err(describe)?;
        let whole = dest.mip_levels() == 1 && dest.array_length() == 1;
        let dest_view = (!whole || dest.pixel_format() != format)
            .then(|| {
                let mips = mip..mip.saturating_add(1);
                let slices = slice..slice.saturating_add(1);
                dest.new_texture_view_range(format, TextureType::D2, mips, slices)
            })
            .transpose()
            .map_err(describe)?;
        let mut descriptor = RenderPassDescriptor::new();
        descriptor
            .push_color(
                PassColorAttachment::new(source_view.as_ref().unwrap_or(source))
                    .with_resolve_texture(dest_view.as_ref().unwrap_or(dest))
                    .with_load(ColorLoad::Load)
                    .with_store(StoreAction::StoreAndMultisampleResolve),
            )
            .map_err(|error| format!("resolve attachment: {error}"))?;
        let encoder =
            begin(command_buffer, &descriptor).map_err(|error| format!("resolve pass: {error}"))?;
        let statistics = encoder.end();
        stats::add_encoder(
            u64::from(statistics.draws),
            u64::from(statistics.pipeline_switches),
            u64::from(statistics.redundant_skipped),
        );
        Ok(())
    }

    /// `GenerateMips` through a blit encoder.
    fn generate_mips(
        &self,
        command_buffer: &CommandBuffer,
        view: u64,
        state: &D3d11State,
    ) -> Result<(), String> {
        let Some(record) = state.view(view) else {
            return Ok(());
        };
        let Some(texture) = self.textures.get(&record.resource) else {
            return Ok(());
        };
        if texture.mip_levels() < 2 {
            return Ok(());
        }
        let encoder =
            blit::begin(command_buffer).map_err(|error| format!("blit encoder: {error}"))?;
        encoder
            .generate_mipmaps(texture)
            .map_err(|error| format!("generate mips: {error}"))?;
        Ok(())
    }
}

/// One `ResolveSubresource` the replay has to lower.
pub(crate) struct ResolveRequest {
    /// The single-sample destination resource.
    pub(crate) dest: u64,
    /// The destination subresource.
    pub(crate) dest_subresource: u32,
    /// The multisampled source resource.
    pub(crate) source: u64,
    /// The source subresource.
    pub(crate) source_subresource: u32,
    /// The `DXGI_FORMAT` both are interpreted as.
    pub(crate) format: u32,
}

/// Remember the swap chain frame a write to `resource` changed, if it is a
/// backbuffer.
fn note_resource(resource: u64, state: &D3d11State, presentation: &mut Presentation) {
    if let Some(backing) = state
        .resource(resource)
        .and_then(|record| record.swap_chain.as_ref())
    {
        let index = usize::try_from(backing.buffer).unwrap_or(0);
        *presentation = Some((Arc::clone(&backing.target), index));
    }
}

/// [`note_resource`] for the resource behind `view`.
fn note_view(view: u64, state: &D3d11State, presentation: &mut Presentation) {
    if let Some(record) = state.view(view) {
        note_resource(record.resource, state, presentation);
    }
}

/// [`note_resource`] for every colour view of a pass.
pub(super) fn note_pass(key: &PassKey, state: &D3d11State, presentation: &mut Presentation) {
    for view in key.colors {
        note_view(view, state, presentation);
    }
}

/// The bytes a shader may read of `buffer` from `offset` on.
fn view_length(buffer: &Buffer, offset: u64) -> u32 {
    u32::try_from(buffer.len().saturating_sub(offset)).unwrap_or(u32::MAX)
}

/// The `(slot, 0)` of every buffer view a graphics stage has no binding for.
fn unbound_lengths(bindings: &ResourceBindingMap) -> Vec<(u32, u32)> {
    let plain = bindings.uav_buffers.iter().map(|entry| entry.metal_index);
    let atomic = bindings.uav_atomics.iter().map(|entry| entry.metal_index);
    plain.chain(atomic).map(|slot| (slot, 0)).collect()
}

/// The words of the table at [`SIZES_BUFFER_SLOT`], from `(slot, bytes)` pairs.
fn length_table(mut lengths: Vec<(u32, u32)>) -> Vec<u32> {
    lengths.sort_unstable();
    lengths.into_iter().map(|(_slot, bytes)| bytes).collect()
}

/// The byte offset of a buffer view's first element.
fn element_offset(view: &ViewRecord, state: &D3d11State) -> u64 {
    let stride = ResourceRecord::bytes_per_pixel(view.format)
        .or_else(|| {
            state
                .resource(view.resource)
                .map(|record| record.byte_stride)
                .filter(|stride| *stride != 0)
        })
        .unwrap_or(4);
    u64::from(view.slice).saturating_mul(u64::from(stride))
}

/// The byte offset to bind constant-buffer `slot` at, from its stage's
/// `*SetConstantBuffers1` offsets.
///
/// An offset at or past the end of `buffer` (a NULL slot's placeholder, or a
/// guest window that outruns the buffer) binds from 0 instead: Metal rejects
/// it, and failing the whole draw would be worse than reading the first block.
pub(super) fn constant_offset(
    buffer: &safe_metal::buffer::Buffer,
    offsets: Option<&[u32]>,
    slot: usize,
) -> u64 {
    let offset = offsets
        .and_then(|offsets| offsets.get(slot))
        .map_or(0, |offset| u64::from(*offset));
    if offset < buffer.len() { offset } else { 0 }
}

/// End whichever pass is open and report its statistics.
pub(super) fn end_pass(pass: &mut Option<OpenPass<'_>>) {
    if let Some(open) = pass.take() {
        let statistics = open.encoder.end();
        stats::add_encoder(
            u64::from(statistics.draws),
            u64::from(statistics.pipeline_switches),
            u64::from(statistics.redundant_skipped),
        );
    }
}
