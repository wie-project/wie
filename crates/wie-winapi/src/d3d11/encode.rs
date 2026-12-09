//! The encoder half of the D3D11 GPU replay: one render pass per attachment
//! set, one compute encoder per dispatch, and the bound-state calls that go
//! between them.
//!
//! [`super::render::Renderer::warm`] has already created every pipeline, buffer
//! and texture this phase binds, so everything here is `&self`: a render pass
//! borrows the textures it draws into, and creating an object mid-pass would
//! need the mutable borrow that would invalidate those.

use std::sync::Arc;

use safe_metal::blit;
use safe_metal::command::CommandBuffer;
use safe_metal::compute::ComputeEncoder;
use safe_metal::render::{
    ColorAttachment as PassColorAttachment, ColorLoad, DepthAttachment, DepthLoad, RenderEncoder,
    RenderPassDescriptor, StoreAction, begin,
};
use safe_metal::texture::Texture;

use super::formats::{cull_mode, fill_mode, index_type, primitive, winding};
use super::render::Renderer;
use super::state::{
    Bindings, BlendDesc, Command, D3d11State, DepthStencilDesc, DrawArgs, RasterizerDesc, STAGES,
    SamplerDesc, StateDesc, ViewKind,
};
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
    /// The pixel shader object.
    pub(crate) pixel_shader: u64,
    /// The input layout object (`0` when none is bound).
    pub(crate) input_layout: u64,
    /// `DXGI_FORMAT` of colour attachment 0.
    pub(crate) color_format: u32,
    /// `DXGI_FORMAT` of the depth attachment (`0` when none is bound).
    pub(crate) depth_format: u32,
    /// The blend state in force.
    pub(crate) blend: BlendDesc,
    /// The depth-stencil state in force.
    pub(crate) depth_stencil: DepthStencilDesc,
    /// The rasterizer state in force.
    pub(crate) rasterizer: RasterizerDesc,
    /// Topology class: `1` point, `2` line, `4` triangle.
    pub(crate) topology: u32,
    /// MSAA sample count.
    pub(crate) sample_count: u32,
    /// `(slot, stride)` per bound vertex buffer: Metal validates every
    /// attribute against its slot's stride at pipeline creation.
    pub(crate) strides: Vec<(u32, u32)>,
}

/// One render pass's identity: the colour view it draws into and its depth view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct PassKey {
    pub(super) color: u64,
    pub(super) depth: u64,
}

impl PassKey {
    /// The pass a draw's bindings render into.
    pub(super) fn of(bindings: &Bindings) -> Self {
        Self {
            color: *bindings.render_targets.first().unwrap_or(&0),
            depth: bindings.depth_stencil.unwrap_or(0),
        }
    }

    /// The colour view the pass draws into, for the presenter's bookkeeping.
    pub(super) const fn color(self) -> u64 {
        self.color
    }
}

/// One open render pass: its identity and the live encoder.
pub(super) struct OpenPass<'a> {
    pub(super) key: PassKey,
    pub(super) encoder: RenderEncoder<'a>,
}

/// A resolved colour attachment.
struct ResolvedColor<'a> {
    texture: &'a Texture,
    mip: u32,
}

impl Renderer {
    /// Replay `commands` into `command_buffer`, returning the swap chain frame
    /// the submission produced, if any.
    pub(crate) fn encode(
        &self,
        commands: &[Command],
        state: &D3d11State,
        command_buffer: &CommandBuffer,
    ) -> Result<Option<(Arc<RenderTarget>, usize)>, String> {
        let mut pass: Option<OpenPass<'_>> = None;
        let mut presentation: Option<(Arc<RenderTarget>, usize)> = None;
        for (index, command) in commands.iter().enumerate() {
            match command {
                Command::ClearRenderTarget { view, color } => {
                    self.clear_color(&mut pass, command_buffer, *view, *color, state)?;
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
                    if bindings.geometry.shader.is_some() {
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
                        *args,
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
                Command::ResolveSubresource {
                    dest,
                    dest_subresource,
                    source,
                    source_subresource,
                } => {
                    let mut open = pass.take();
                    end_pass(&mut open);
                    let request = ResolveRequest {
                        dest: *dest,
                        dest_subresource: *dest_subresource,
                        source: *source,
                        source_subresource: *source_subresource,
                    };
                    self.resolve_subresource(command_buffer, &request, state)?;
                }
            }
        }
        end_pass(&mut pass);
        Ok(presentation)
    }

    /// Create the state objects a draw's bindings need before the pass opens.
    pub(crate) fn warm_states(&mut self, bindings: &Bindings, state: &D3d11State) {
        if let Some(object) = bindings.depth_stencil_state
            && let Some(StateDesc::DepthStencil(desc)) = state.state(object)
        {
            let _ = self.bound_depth_state(*desc);
        }
        for stage in 0..STAGES {
            for object in bindings
                .samplers
                .get(stage)
                .into_iter()
                .flatten()
                .filter(|object| **object != 0)
            {
                if let Some(StateDesc::Sampler(desc)) = state.state(*object) {
                    self.bound_sampler(*desc);
                }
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
        color_load: ColorLoad,
        depth_load: DepthLoad,
        state: &'a D3d11State,
    ) -> Result<(), String> {
        if pass.as_ref().is_some_and(|open| open.key == key) {
            return Ok(());
        }
        end_pass(pass);
        let Some(color) = self.resolve_color(key.color, state) else {
            return Ok(());
        };
        let mut descriptor = RenderPassDescriptor::new();
        descriptor
            .push_color(
                PassColorAttachment::new(color.texture)
                    .with_mip_level(color.mip)
                    .with_load(color_load)
                    .with_store(StoreAction::Store),
            )
            .map_err(|error| format!("colour attachment: {error}"))?;
        if key.depth != 0
            && let Some(depth) = self.resolve_depth(key.depth, state)
        {
            descriptor.set_depth(
                DepthAttachment::new(depth)
                    .with_load(depth_load)
                    .with_store(StoreAction::Store),
            );
        }
        let encoder =
            begin(command_buffer, &descriptor).map_err(|error| format!("render pass: {error}"))?;
        *pass = Some(OpenPass { key, encoder });
        Ok(())
    }

    /// The colour texture behind a render-target view.
    fn resolve_color<'a>(&'a self, view: u64, state: &'a D3d11State) -> Option<ResolvedColor<'a>> {
        let record = state.view(view)?;
        let resource = state.resource(record.resource)?;
        if let Some(backing) = &resource.swap_chain {
            let index = usize::try_from(backing.buffer).unwrap_or(0);
            let texture = backing.target.surface_texture(index)?;
            return Some(ResolvedColor { texture, mip: 0 });
        }
        let cached = self.textures.get(&record.resource)?;
        Some(ResolvedColor {
            texture: &cached.texture,
            mip: record.mip,
        })
    }

    /// The depth texture behind a depth-stencil view.
    fn resolve_depth<'a>(&'a self, view: u64, state: &'a D3d11State) -> Option<&'a Texture> {
        let record = state.view(view)?;
        let resource = state.resource(record.resource)?;
        if let Some(backing) = &resource.swap_chain {
            let index = usize::try_from(backing.buffer).unwrap_or(0);
            return backing.target.depth_texture(index);
        }
        self.textures
            .get(&record.resource)
            .map(|cached| &*cached.texture)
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
        let Some(record) = state.view(view) else {
            return Ok(());
        };
        if record.kind != ViewKind::RenderTarget {
            return Ok(());
        }
        // A pass already open on this attachment cannot retroactively clear it,
        // so it is closed first and the clear becomes the next pass's load.
        end_pass(pass);
        let key = PassKey {
            color: view,
            depth: 0,
        };
        let load = ColorLoad::Clear {
            red: color[0],
            green: color[1],
            blue: color[2],
            alpha: color[3],
        };
        self.open_pass(pass, command_buffer, key, load, DepthLoad::Load, state)
    }

    /// `ClearDepthStencilView`.
    ///
    /// Its own pass keyed on the depth view, so the draws that follow open a new
    /// pass whose depth load action is the clear.
    fn clear_depth<'a>(
        &'a self,
        pass: &mut Option<OpenPass<'a>>,
        command_buffer: &'a CommandBuffer,
        view: u64,
        depth: Option<f32>,
        _stencil: Option<u8>,
        state: &'a D3d11State,
    ) -> Result<(), String> {
        let Some(record) = state.view(view) else {
            return Ok(());
        };
        if record.kind != ViewKind::DepthStencil {
            return Ok(());
        }
        let color = pass.as_ref().map_or(0, |open| open.key.color);
        end_pass(pass);
        let key = PassKey { color, depth: view };
        let load = depth.map_or(DepthLoad::Load, DepthLoad::Clear);
        self.open_pass(pass, command_buffer, key, ColorLoad::Load, load, state)
    }

    /// One `Draw*` call.
    fn draw<'a>(
        &'a self,
        pass: &mut Option<OpenPass<'a>>,
        command_buffer: &'a CommandBuffer,
        bindings: &Bindings,
        args: DrawArgs,
        state: &'a D3d11State,
        presentation: &mut Option<(Arc<RenderTarget>, usize)>,
    ) -> Result<(), String> {
        let Some(key) = self.pipeline_key(bindings, state) else {
            return Ok(());
        };
        let Some(pipeline) = self.pipelines.get(&key) else {
            return Ok(());
        };
        let pass_key = PassKey {
            color: *bindings.render_targets.first().unwrap_or(&0),
            depth: bindings.depth_stencil.unwrap_or(0),
        };
        self.open_pass(
            pass,
            command_buffer,
            pass_key,
            ColorLoad::Load,
            DepthLoad::Load,
            state,
        )?;
        let Some(open) = pass.as_mut() else {
            return Ok(());
        };
        if open.key != pass_key {
            return Ok(());
        }
        self.note_presentation(pass_key.color, state, presentation);
        let encoder = &mut open.encoder;
        encoder
            .set_pipeline(pipeline)
            .map_err(|error| format!("bind pipeline: {error}"))?;
        self.bind_states(encoder, bindings, state)?;
        self.bind_vertex_streams(encoder, bindings)?;
        self.bind_stage(encoder, bindings, state, 0)?;
        self.bind_stage(encoder, bindings, state, 1)?;
        let topology = primitive(bindings.topology);
        if args.indexed {
            let Some((index_buffer, format, offset)) = bindings.index_buffer else {
                return Ok(());
            };
            let Some(cached) = self.buffers.get(&index_buffer) else {
                return Ok(());
            };
            encoder
                .draw_indexed_primitives_scan(
                    topology,
                    args.index_count,
                    index_type(format),
                    &cached.buffer,
                    u64::from(offset),
                    args.instance_count.max(1),
                    i32::try_from(args.vertex_start).unwrap_or(0),
                    0,
                )
                .map_err(|error| format!("draw indexed: {error}"))?;
        } else {
            encoder
                .draw_primitives_instanced(
                    topology,
                    args.vertex_start,
                    args.vertex_count,
                    args.instance_count.max(1),
                    0,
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
        presentation: &mut Option<(Arc<RenderTarget>, usize)>,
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
        let pass_key = PassKey {
            color: *bindings.render_targets.first().unwrap_or(&0),
            depth: bindings.depth_stencil.unwrap_or(0),
        };
        self.open_pass(
            pass,
            command_buffer,
            pass_key,
            ColorLoad::Load,
            DepthLoad::Load,
            state,
        )?;
        let Some(open) = pass.as_mut() else {
            return Ok(());
        };
        if open.key != pass_key {
            return Ok(());
        }
        self.note_presentation(pass_key.color, state, presentation);
        let encoder = &mut open.encoder;
        encoder
            .set_pipeline(pipeline)
            .map_err(|error| format!("bind pipeline: {error}"))?;
        self.bind_states(encoder, bindings, state)?;
        self.bind_vertex_streams(encoder, bindings)?;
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

    /// Remember the swap chain frame a draw into `view` produced.
    pub(super) fn note_presentation(
        &self,
        view: u64,
        state: &D3d11State,
        presentation: &mut Option<(Arc<RenderTarget>, usize)>,
    ) {
        if let Some(source) = perspective_target(view, state) {
            *presentation = Some(source);
        }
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
        for (slot, object) in bindings
            .constant_buffers
            .get(stage)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let buffer = self.bound_buffer(*object);
            let index = crate::gpu::shader::CBV_BUFFER_BASE
                .saturating_add(u32::try_from(slot).unwrap_or(0));
            let bound = if vertex_stage {
                encoder.set_vertex_buffer(index, &buffer, 0)
            } else {
                encoder.set_fragment_buffer(index, &buffer, 0)
            };
            bound.map_err(|error| format!("bind constant buffer {slot}: {error}"))?;
        }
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
        // Bind every texture and sampler the shader declares: Metal validates
        // that each declared argument is bound at draw time.
        for entry in &program.bindings.textures {
            let object = bindings
                .shader_resources
                .get(stage)
                .and_then(|slot| slot.get(usize::try_from(entry.register).unwrap_or(usize::MAX)))
                .copied()
                .unwrap_or(0);
            let texture = self.bound_texture(object);
            let index = crate::gpu::shader::SRV_TEXTURE_BASE.saturating_add(entry.metal_index);
            let bound = if vertex_stage {
                encoder.set_vertex_texture(index, &texture)
            } else {
                encoder.set_fragment_texture(index, &texture)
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
            let index = crate::gpu::shader::SAMPLER_BASE.saturating_add(entry.metal_index);
            let bound = if vertex_stage {
                encoder.set_vertex_sampler(index, sampler)
            } else {
                encoder.set_fragment_sampler(index, sampler)
            };
            bound.map_err(|error| format!("bind sampler {}: {error}", entry.register))?;
        }
        Ok(())
    }

    /// Bind a compute stage's buffers and textures.
    fn bind_compute(
        &self,
        encoder: &mut ComputeEncoder<'_>,
        bindings: &Bindings,
        state: &D3d11State,
    ) -> Result<(), String> {
        for (slot, object) in bindings
            .constant_buffers
            .get(2)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let buffer = self.bound_buffer(*object);
            let index = crate::gpu::shader::CBV_BUFFER_BASE
                .saturating_add(u32::try_from(slot).unwrap_or(0));
            encoder
                .set_buffer(index, &buffer, 0)
                .map_err(|error| format!("bind compute constant buffer {slot}: {error}"))?;
        }
        let program = bindings.shaders[2]
            .and_then(|shader| state.shader(shader))
            .and_then(|record| record.program.as_ref());
        let Some(program) = program else {
            return Ok(());
        };
        // UAV buffers are named by the shader's own binding map, which is the
        // only place their Metal slot is known.
        for entry in &program.bindings.uav_buffers {
            let resource = bindings
                .unordered_access
                .get(usize::try_from(entry.register).unwrap_or(usize::MAX))
                .and_then(|view| state.view(*view))
                .map_or(0, |view| view.resource);
            let buffer = self.bound_buffer(resource);
            encoder
                .set_buffer(entry.metal_index, &buffer, 0)
                .map_err(|error| format!("bind UAV buffer {}: {error}", entry.register))?;
        }
        for entry in &program.bindings.textures {
            let object = bindings
                .shader_resources
                .get(2)
                .and_then(|slot| slot.get(usize::try_from(entry.register).unwrap_or(usize::MAX)))
                .copied()
                .unwrap_or(0);
            encoder.set_texture(entry.metal_index, &self.bound_texture(object));
        }
        Ok(())
    }

    /// Bind the pipeline-state objects and the dynamic state a draw carries.
    pub(super) fn bind_states(
        &self,
        encoder: &mut RenderEncoder<'_>,
        bindings: &Bindings,
        state: &D3d11State,
    ) -> Result<(), String> {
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
        let depth = bindings
            .depth_stencil_state
            .and_then(|object| state.state(object))
            .and_then(|desc| match desc {
                StateDesc::DepthStencil(desc) => Some(*desc),
                _ => None,
            })
            .unwrap_or_default();
        if let Some(depth_state) = self.depth_states.get(&depth) {
            encoder
                .set_depth_stencil_state(depth_state)
                .map_err(|error| format!("depth state: {error}"))?;
        }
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
        if let Some(scissor) = bindings.scissor {
            let width = u32::try_from(scissor.right.saturating_sub(scissor.left)).unwrap_or(0);
            let height = u32::try_from(scissor.bottom.saturating_sub(scissor.top)).unwrap_or(0);
            encoder
                .set_scissor(
                    u32::try_from(scissor.left).unwrap_or(0),
                    u32::try_from(scissor.top).unwrap_or(0),
                    width,
                    height,
                )
                .map_err(|error| format!("scissor: {error}"))?;
        }
        Ok(())
    }

    /// Bind the vertex streams.
    fn bind_vertex_streams(
        &self,
        encoder: &mut RenderEncoder<'_>,
        bindings: &Bindings,
    ) -> Result<(), String> {
        for (slot, (object, _, offset)) in bindings.vertex_buffers.iter().enumerate() {
            let Some(cached) = self.buffers.get(object) else {
                continue;
            };
            encoder
                .set_vertex_buffer(
                    u32::try_from(slot).unwrap_or(0),
                    &cached.buffer,
                    u64::from(*offset),
                )
                .map_err(|error| format!("bind vertex buffer {slot}: {error}"))?;
        }
        Ok(())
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
            self.textures.get(&request.source),
            self.textures.get(&request.dest),
        ) else {
            return Ok(());
        };
        if source.sample_count <= 1 || dest.sample_count != 1 {
            return Ok(());
        }
        let mut descriptor = RenderPassDescriptor::new();
        descriptor
            .push_color(
                PassColorAttachment::new(&source.texture)
                    .with_resolve_texture(&dest.texture)
                    .with_load(ColorLoad::Load)
                    .with_store(StoreAction::MultisampleResolve),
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
        // The mirror was resolved when the call was recorded; the metadata here
        // only says which pair reached Metal.
        let _ = (request.dest_subresource, request.source_subresource, state);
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
        let Some(cached) = self.textures.get(&record.resource) else {
            return Ok(());
        };
        if cached.mip_levels < 2 {
            return Ok(());
        }
        let encoder =
            blit::begin(command_buffer).map_err(|error| format!("blit encoder: {error}"))?;
        encoder
            .generate_mipmaps(&cached.texture)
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
}

/// The swap chain frame a colour view draws into, if it is a backbuffer.
fn perspective_target(view: u64, state: &D3d11State) -> Option<(Arc<RenderTarget>, usize)> {
    let record = state.view(view)?;
    let resource = state.resource(record.resource)?;
    let backing = resource.swap_chain.as_ref()?;
    Some((
        Arc::clone(&backing.target),
        usize::try_from(backing.buffer).unwrap_or(0),
    ))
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

/// Keep the re-exported helpers this module builds pipelines with in one place,
/// so `formats` stays the only file that names a Metal enum.
pub(crate) use super::formats::DXGI_B8G8R8A8_UNORM;
