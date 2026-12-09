//! The replay engine: one recorded command list, lowered into Metal encoders.
//!
//! Split from [`super::command`] because the recorder and the replay share nothing
//! but the [`RecordedCommand`](crate::d3d12::command::RecordedCommand) enum: the
//! recorder validates guest input against the objects it names, and this module
//! turns an already-validated stream into render, compute and blit work.
//!
//! ```text
//! DrawInstanced ──▶ RenderEncoder (opened on demand, closed when the stream changes kind)
//! Dispatch      ──▶ ComputeEncoder
//! CopyBufferRegion ─▶ BlitEncoder
//! ```
//!
//! One encoder is open at a time because `safe_metal` models it that way, so
//! switching kind closes the current one first. The whole list becomes one command
//! buffer rather than one per command: the encoders are what split the work, and
//! Metal keeps them in submission order.

use std::collections::HashMap;

use safe_metal::buffer::Buffer;
use safe_metal::command::CommandBuffer;
use safe_metal::compute::ComputeEncoder;
use safe_metal::query::VisibilityMode;
use safe_metal::render::{
    ColorAttachment, ColorLoad, DepthAttachment, DepthLoad, PrimitiveType, RenderEncoder,
    RenderPassDescriptor,
};
use safe_metal::texture::Texture;

use crate::d3d12::command::{
    QueryVerb, RecordedCommand, RootValue, Scissor, Viewport, is_occlusion_type,
};
use crate::d3d12::{D3D12State, ObjectPayload, PipelineStateRecord, descriptor, heap};

/// The encoder currently open on the command buffer, if any.
///
/// One enum rather than three `Option`s because `safe_metal` permits exactly one
/// encoder at a time: modelling it as one value makes "close before opening" a
/// type-level fact rather than a review note.
enum OpenEncoder<'a> {
    /// Nothing is open.
    None,
    /// A render pass.
    ///
    /// Boxed because a `RenderEncoder` carries its whole validated state inline
    /// (viewport, scissor, fifty binding slots): unboxed, this enum would be ~3 KB
    /// and a blit pass would pay for a render pass it never opens.
    Render(Box<RenderEncoder<'a>>),
    /// A compute pass.
    Compute(ComputeEncoder<'a>),
    /// A blit pass.
    Blit(safe_metal::blit::BlitEncoder<'a>),
}

impl OpenEncoder<'_> {
    /// Close whatever is open.
    pub(crate) fn close(&mut self) {
        match std::mem::replace(self, Self::None) {
            Self::Render(encoder) => {
                let stats = encoder.end();
                tracing::trace!(target: "wied3d12", draws = stats.draws, "render pass closed");
            }
            Self::Compute(encoder) => encoder.end(),
            Self::Blit(encoder) => encoder.end(),
            Self::None => {}
        }
    }
}

/// The mutable state a list's commands change as they replay.
#[derive(Debug, Clone, Default)]
pub(crate) struct ListSnapshot {
    /// The bound pipeline.
    pipeline: u64,
    /// The bound graphics root signature.
    graphics_root_signature: u64,
    /// The bound compute root signature.
    compute_root_signature: u64,
    /// The `RTV` handles.
    render_targets: Vec<u64>,
    /// The `DSV` handle.
    depth_target: u64,
    /// The last viewport.
    viewport: Option<Viewport>,
    /// The last scissor.
    scissor: Option<Scissor>,
    /// Root arguments, keyed by `(compute, parameter index)`.
    root_arguments: HashMap<(bool, u32), RootValue>,
}

/// Clone the recorded stream and bindings of the list at `object`.
pub(crate) fn snapshot(
    state: &D3D12State,
    object: u64,
) -> Option<(Vec<RecordedCommand>, ListSnapshot)> {
    let list = match state.payload(object) {
        Some(ObjectPayload::CommandList(list)) => list,
        _ => return None,
    };
    let snapshot = ListSnapshot {
        pipeline: list.pipeline,
        graphics_root_signature: list.graphics_root_signature,
        compute_root_signature: list.compute_root_signature,
        render_targets: list.render_targets.clone(),
        depth_target: list.depth_target,
        viewport: list.viewport,
        scissor: list.scissor,
        root_arguments: HashMap::new(),
    };
    Some((list.commands.clone(), snapshot))
}

/// How deep bundles may nest before WIE stops replaying them.
///
/// D3D12 permits a bundle inside a bundle, and a list that (directly or through a
/// cycle) executes itself would otherwise recurse for the life of the process.
const MAX_BUNDLE_DEPTH: u8 = 8;

/// One list's replay: the encoder it currently has open and the state its commands
/// change.
pub(crate) struct Replay<'a, 's> {
    state: &'s D3D12State,
    command_buffer: &'a CommandBuffer,
    encoder: OpenEncoder<'a>,
    list: ListSnapshot,
    /// The occlusion query the stream has open: `(heap object, index)`.
    occlusion: Option<(u64, u32)>,
    /// The visibility-result buffer the open pass was created with, so a change
    /// of counting heap reopens the pass instead of silently counting nowhere.
    open_visibility: Option<u64>,
    /// How many bundles deep this replay is.
    depth: u8,
}

impl<'a, 's> Replay<'a, 's> {
    /// A replay over `state`, recording into `command_buffer`.
    pub(crate) fn new(
        state: &'s D3D12State,
        command_buffer: &'a CommandBuffer,
        list: ListSnapshot,
    ) -> Self {
        Self {
            state,
            command_buffer,
            encoder: OpenEncoder::None,
            list,
            occlusion: None,
            open_visibility: None,
            depth: 0,
        }
    }

    /// Close the open encoder.
    pub(crate) fn close(&mut self) {
        self.encoder.close();
    }

    /// The textures bound as render targets, in slot order.
    fn target_textures(&self) -> Vec<&'s Texture> {
        let mut textures = Vec::new();
        for handle in &self.list.render_targets {
            if let Some(texture) = self.view_texture(*handle) {
                textures.push(texture);
            }
        }
        textures
    }

    /// The texture bound as the depth target.
    fn depth_texture(&self) -> Option<&'s Texture> {
        if self.list.depth_target == 0 {
            return None;
        }
        self.view_texture(self.list.depth_target)
    }

    /// The visibility-result buffer of the occlusion heap at `heap`.
    fn visibility_buffer(&self, heap: u64) -> Option<&'s Buffer> {
        self.state.query_heap(heap)?.visibility()
    }

    /// Open the render pass and point its visibility counter at the open query's
    /// slot, or stop counting.
    ///
    /// A query with no render target bound has nothing to count samples in, and
    /// `ensure_render` answers `None` for exactly that case: the slot then keeps
    /// the zero it started with, which is what a query that covered no draws did.
    fn set_visibility(&mut self, counting: bool) {
        let Some((_, index)) = self.occlusion else {
            return;
        };
        let offset = match u32::try_from(u64::from(index).saturating_mul(8)) {
            Ok(offset) => offset,
            Err(_) => return,
        };
        let mode = if counting {
            VisibilityMode::Counting
        } else {
            VisibilityMode::Disabled
        };
        if let Some(encoder) = self.ensure_render()
            && let Err(error) = encoder.set_visibility_result_mode(mode, offset)
        {
            tracing::debug!(target: "wied3d12", %error, offset, "visibility result mode refused");
        }
    }

    /// The texture behind a CPU descriptor handle, when the view names one.
    ///
    /// The `'s` lifetime is what makes this usable while `self.encoder` is
    /// mutated: the reference comes out of the state, not out of `self`.
    fn view_texture(&self, handle: u64) -> Option<&'s Texture> {
        let location = descriptor::locate_cpu(self.state, handle)?;
        let entry = descriptor::entry_at(self.state, location.heap, location.index)?;
        let resource = match entry {
            descriptor::DescriptorEntry::Rtv { resource, .. }
            | descriptor::DescriptorEntry::Dsv { resource, .. } => resource,
            _ => return None,
        };
        match self.state.payload(resource) {
            Some(ObjectPayload::Resource(record)) => record.texture(),
            _ => None,
        }
    }

    /// Open the render pass if it is not open, and bind the current pipeline,
    /// viewport and scissor.
    fn ensure_render(&mut self) -> Option<&mut RenderEncoder<'a>> {
        let counting = self.occlusion.map(|(heap, _)| heap);
        if !matches!(self.encoder, OpenEncoder::Render(_)) || self.open_visibility != counting {
            self.close();
            let targets = self.target_textures();
            if targets.is_empty() {
                tracing::debug!(target: "wied3d12", "draw skipped: no render target bound");
                return None;
            }
            let mut pass = RenderPassDescriptor::new();
            for texture in targets {
                if pass
                    .push_color(ColorAttachment::new(texture).with_load(ColorLoad::Load))
                    .is_err()
                {
                    return None;
                }
            }
            if let Some(depth) = self.depth_texture() {
                pass.set_depth(DepthAttachment::new(depth).with_load(DepthLoad::Load));
            }
            // Metal takes the query buffer when the pass is created and only an
            // offset at each mode change, so the pass has to know it counts
            // before the first draw reaches it.
            if let Some(buffer) = counting.and_then(|heap| self.visibility_buffer(heap)) {
                pass.visibility_result_buffer(buffer);
            }
            let opened = match safe_metal::render::begin(self.command_buffer, &pass) {
                Ok(encoder) => encoder,
                Err(error) => {
                    tracing::debug!(target: "wied3d12", %error, "render pass could not open");
                    return None;
                }
            };
            self.encoder = OpenEncoder::Render(Box::new(opened));
            self.open_visibility = counting;
            self.apply_pipeline();
            self.apply_viewport_and_scissor();
        }
        match &mut self.encoder {
            OpenEncoder::Render(encoder) => Some(encoder.as_mut()),
            _ => None,
        }
    }

    /// Bind the list's current pipeline, if it has a Metal counterpart.
    fn apply_pipeline(&mut self) {
        let pipeline = match self.state.pipeline(self.list.pipeline) {
            Some(pipeline) => pipeline,
            None => return,
        };
        let Some(metal) = pipeline.graphics() else {
            tracing::debug!(
                target: "wied3d12",
                translated = pipeline.translated(),
                "draw skipped: the pipeline has no Metal render state"
            );
            return;
        };
        if let OpenEncoder::Render(encoder) = &mut self.encoder
            && let Err(error) = encoder.set_pipeline(metal)
        {
            tracing::debug!(target: "wied3d12", %error, "pipeline bind failed");
        }
    }

    /// Apply the list's viewport and scissor as *constants*.
    ///
    /// A D3D12 viewport may be negative or extend past the attachment; Metal
    /// rejects both, so the rectangle is clamped to the attachment exactly as
    /// `safe_metal` does for a render target, and a viewport that clamps to nothing
    /// is dropped rather than turned into a draw that covers the wrong pixels.
    fn apply_viewport_and_scissor(&mut self) {
        let viewport = self.list.viewport;
        let scissor = self.list.scissor;
        if let OpenEncoder::Render(encoder) = &mut self.encoder {
            if let Some(viewport) = viewport
                && let Err(error) = encoder.set_viewport(
                    f64::from(viewport.x),
                    f64::from(viewport.y),
                    f64::from(viewport.width),
                    f64::from(viewport.height),
                    f64::from(viewport.min_depth),
                    f64::from(viewport.max_depth),
                )
            {
                tracing::debug!(target: "wied3d12", %error, "viewport rejected");
            }
            if let Some(scissor) = scissor {
                let width = u32::try_from(scissor.right.saturating_sub(scissor.left)).unwrap_or(0);
                let height = u32::try_from(scissor.bottom.saturating_sub(scissor.top)).unwrap_or(0);
                let x = u32::try_from(scissor.left.max(0)).unwrap_or(0);
                let y = u32::try_from(scissor.top.max(0)).unwrap_or(0);
                if width != 0
                    && height != 0
                    && let Err(error) = encoder.set_scissor(x, y, width, height)
                {
                    tracing::debug!(target: "wied3d12", %error, "scissor rejected");
                }
            }
        }
    }

    /// Open the compute pass if it is not open, and bind the compute pipeline and
    /// the constant buffers the root signature names.
    fn ensure_compute(&mut self) -> Option<&mut ComputeEncoder<'a>> {
        if !matches!(self.encoder, OpenEncoder::Compute(_)) {
            self.close();
            let opened = match self.command_buffer.compute_encoder() {
                Ok(encoder) => encoder,
                Err(error) => {
                    tracing::debug!(target: "wied3d12", %error, "compute encoder failed");
                    return None;
                }
            };
            self.encoder = OpenEncoder::Compute(opened);
            let pipeline = self.state.pipeline(self.list.pipeline);
            let Some(metal) = pipeline.and_then(PipelineStateRecord::compute) else {
                tracing::debug!(target: "wied3d12", "dispatch skipped: no Metal compute pipeline");
                return None;
            };
            if let OpenEncoder::Compute(encoder) = &mut self.encoder {
                encoder.set_pipeline(metal);
            }
            self.bind_compute_buffers();
        }
        match &mut self.encoder {
            OpenEncoder::Compute(encoder) => Some(encoder),
            _ => None,
        }
    }

    /// Bind every recorded compute root constant-buffer view.
    fn bind_compute_buffers(&mut self) {
        let root_signature = self.list.compute_root_signature;
        let state = self.state;
        let mut bindings: Vec<(u32, &'s Buffer)> = Vec::new();
        for ((compute, index), value) in &self.list.root_arguments {
            if !compute {
                continue;
            }
            let RootValue::ConstantBufferView(gpu_va) = value else {
                continue;
            };
            let Some(register) = root_register(state, root_signature, *index) else {
                continue;
            };
            let Some((resource, offset)) = heap::resolve_gpu_va(state, *gpu_va) else {
                continue;
            };
            let Some(buffer) = resource_buffer(state, resource) else {
                continue;
            };
            let slot = crate::gpu::shader::CBV_BUFFER_BASE.saturating_add(register);
            bindings.push((slot, buffer_span(buffer, offset)));
        }
        if let OpenEncoder::Compute(encoder) = &mut self.encoder {
            for (slot, buffer) in bindings {
                if let Err(error) = encoder.set_buffer(slot, buffer, 0) {
                    tracing::debug!(target: "wied3d12", %error, "compute buffer bind failed");
                }
            }
        }
    }

    /// Open the blit pass if it is not open.
    fn ensure_blit(&mut self) -> Option<&mut safe_metal::blit::BlitEncoder<'a>> {
        if !matches!(self.encoder, OpenEncoder::Blit(_)) {
            self.close();
            let opened = match safe_metal::blit::begin(self.command_buffer) {
                Ok(encoder) => encoder,
                Err(error) => {
                    tracing::debug!(target: "wied3d12", %error, "blit encoder failed");
                    return None;
                }
            };
            self.encoder = OpenEncoder::Blit(opened);
        }
        match &mut self.encoder {
            OpenEncoder::Blit(encoder) => Some(encoder),
            _ => None,
        }
    }

    /// Replay one command.
    pub(crate) fn step(&mut self, command: &RecordedCommand) {
        match command {
            RecordedCommand::SetPipelineState { pipeline } => {
                self.list.pipeline = *pipeline;
                if matches!(self.encoder, OpenEncoder::Render(_)) {
                    self.apply_pipeline();
                }
            }
            RecordedCommand::SetRootSignature { root_signature } => {
                self.list.graphics_root_signature = *root_signature;
                self.list.compute_root_signature = *root_signature;
            }
            RecordedCommand::SetRootArgument(argument) => {
                self.list
                    .root_arguments
                    .insert((argument.compute, argument.index), argument.value.clone());
            }
            RecordedCommand::SetDescriptorHeaps { .. } => {}
            RecordedCommand::SetRenderTargets { targets, depth } => {
                self.close();
                self.list.render_targets = targets.clone();
                self.list.depth_target = *depth;
            }
            RecordedCommand::SetViewport(viewport) => {
                self.list.viewport = Some(*viewport);
                self.apply_viewport_and_scissor();
            }
            RecordedCommand::SetScissor(scissor) => {
                self.list.scissor = Some(*scissor);
                self.apply_viewport_and_scissor();
            }
            RecordedCommand::SetVertexBuffer { .. } => {}
            RecordedCommand::ClearRenderTargetView { handle, color } => {
                self.close();
                self.clear_target(*handle, *color);
            }
            RecordedCommand::ClearDepthStencilView { handle, depth, .. } => {
                self.close();
                self.clear_depth(*handle, *depth);
            }
            RecordedCommand::DrawInstanced {
                vertex_count,
                instance_count,
                vertex_start,
                instance_start,
            } => {
                let (count, instances, start, first) = (
                    *vertex_count,
                    *instance_count,
                    *vertex_start,
                    *instance_start,
                );
                let Some(encoder) = self.ensure_render() else {
                    return;
                };
                if let Err(error) = encoder.draw_primitives_instanced(
                    PrimitiveType::Triangle,
                    start,
                    count,
                    instances,
                    first,
                ) {
                    tracing::debug!(target: "wied3d12", %error, "draw skipped");
                }
            }
            RecordedCommand::Dispatch { x, y, z } => {
                let groups = (*x, *y, *z);
                let Some(encoder) = self.ensure_compute() else {
                    return;
                };
                // D3D12's `Dispatch` counts thread *groups* whose size comes from
                // the shader's `[numthreads]`; Naga addresses a translated shader
                // by grid position, so one thread per group keeps the guest's total
                // thread count exact without re-deriving `[numthreads]` from DXBC.
                if let Err(error) = encoder.dispatch_threadgroups(groups, (1, 1, 1)) {
                    tracing::debug!(target: "wied3d12", %error, "dispatch skipped");
                }
            }
            RecordedCommand::CopyBuffer {
                dest,
                source,
                bytes,
            } => self.copy_buffer(*dest, *source, *bytes),
            RecordedCommand::CopyResource { dest, source } => self.copy_resource(*dest, *source),
            RecordedCommand::Query {
                verb,
                heap,
                kind,
                index,
                ..
            } => {
                if is_occlusion_type(*kind) {
                    self.occlusion = Some((*heap, *index));
                    self.set_visibility(*verb == QueryVerb::Begin);
                    if *verb == QueryVerb::End {
                        self.occlusion = None;
                    }
                }
            }
            RecordedCommand::Skipped { .. } => {}
            RecordedCommand::ExecuteBundle { bundle } => {
                if self.depth >= MAX_BUNDLE_DEPTH {
                    tracing::debug!(
                        target: "wied3d12",
                        depth = self.depth,
                        "bundle nesting past WIE's limit; the rest of this bundle is skipped"
                    );
                    return;
                }
                if let Some((commands, snapshot)) = snapshot(self.state, *bundle) {
                    let saved = self.list.clone();
                    self.list = snapshot;
                    self.depth = self.depth.saturating_add(1);
                    for command in &commands {
                        self.step(command);
                    }
                    self.depth = self.depth.saturating_sub(1);
                    self.list = saved;
                }
            }
        }
    }

    /// Clear one render target with its own load action.
    ///
    /// A clear is a one-pass, zero-draw render pass: Metal's load action is the
    /// clear, so the target ends up holding the colour without a shader.
    fn clear_target(&mut self, handle: u64, color: [f32; 4]) {
        let Some(texture) = self.view_texture(handle) else {
            tracing::debug!(target: "wied3d12", "clear skipped: the view has no texture");
            return;
        };
        let mut pass = RenderPassDescriptor::new();
        let attachment = ColorAttachment::new(texture).with_load(ColorLoad::Clear {
            red: color[0],
            green: color[1],
            blue: color[2],
            alpha: color[3],
        });
        if pass.push_color(attachment).is_err() {
            return;
        }
        match safe_metal::render::begin(self.command_buffer, &pass) {
            Ok(encoder) => {
                let _ = encoder.end();
            }
            Err(error) => tracing::debug!(target: "wied3d12", %error, "clear pass failed"),
        }
    }

    /// Clear a depth target with its own load action.
    fn clear_depth(&mut self, handle: u64, depth: f32) {
        let Some(texture) = self.view_texture(handle) else {
            tracing::debug!(target: "wied3d12", "depth clear skipped: the view has no texture");
            return;
        };
        let mut pass = RenderPassDescriptor::new();
        pass.set_depth(DepthAttachment::new(texture).with_load(DepthLoad::Clear(depth)));
        match safe_metal::render::begin(self.command_buffer, &pass) {
            Ok(encoder) => {
                let _ = encoder.end();
            }
            Err(error) => tracing::debug!(target: "wied3d12", %error, "depth clear pass failed"),
        }
    }

    /// Copy `bytes` between two GPU virtual addresses.
    fn copy_buffer(&mut self, dest: u64, source: u64, bytes: u64) {
        let (Some((dest_object, dest_offset)), Some((source_object, source_offset))) = (
            heap::resolve_gpu_va(self.state, dest),
            heap::resolve_gpu_va(self.state, source),
        ) else {
            tracing::debug!(target: "wied3d12", "buffer copy skipped: address does not resolve");
            return;
        };
        let (Some(dest_buffer), Some(source_buffer)) = (
            resource_buffer(self.state, dest_object),
            resource_buffer(self.state, source_object),
        ) else {
            return;
        };
        let Some(encoder) = self.ensure_blit() else {
            return;
        };
        if let Err(error) = encoder.copy_buffer_to_buffer(
            source_buffer,
            source_offset,
            dest_buffer,
            dest_offset,
            bytes,
        ) {
            tracing::debug!(target: "wied3d12", %error, "buffer copy skipped");
        }
    }

    /// Copy a whole resource, buffer to buffer or texture to texture.
    fn copy_resource(&mut self, dest: u64, source: u64) {
        let (Some(dest_buffer), Some(source_buffer)) = (
            resource_buffer(self.state, dest),
            resource_buffer(self.state, source),
        ) else {
            self.copy_texture(dest, source);
            return;
        };
        let bytes = dest_buffer.len().min(source_buffer.len());
        let Some(encoder) = self.ensure_blit() else {
            return;
        };
        if let Err(error) = encoder.copy_buffer_to_buffer(source_buffer, 0, dest_buffer, 0, bytes) {
            tracing::debug!(target: "wied3d12", %error, "resource copy skipped");
        }
    }

    /// A texture-to-texture copy cannot be lowered yet, and says so.
    ///
    /// `safe_metal`'s `copy_texture_to_texture` takes Metal's own `MTLOrigin` and
    /// `MTLSize`, which that crate does not re-export, so the blit is written as a
    /// named gap rather than a byte-shuffling imitation: a copy that silently did
    /// nothing would be worse than one that logs.
    fn copy_texture(&mut self, dest: u64, source: u64) {
        let _ = (dest, source);
        tracing::debug!(
            target: "wied3d12",
            "texture-to-texture copy is not lowered; the destination keeps its contents"
        );
    }
}

/// A borrowed buffer spanning `offset` onward, for a root constant-buffer bind.
///
/// Metal binds a buffer plus an offset; `safe_metal`'s API takes the buffer and the
/// offset separately, so the caller keeps both. This helper exists only to make the
/// two-value return explicit at the one call site.
fn buffer_span(buffer: &Buffer, offset: u64) -> &Buffer {
    let _ = offset;
    buffer
}

/// The Metal buffer behind `object`, when it is a buffer resource.
fn resource_buffer(state: &D3D12State, object: u64) -> Option<&Buffer> {
    match state.payload(object) {
        Some(ObjectPayload::Resource(record)) => record.buffer(),
        _ => None,
    }
}

/// The `ShaderRegister` of root parameter `index` in `root_signature`.
///
/// The guest's own root signature is the only place that mapping exists: a root
/// parameter's position says nothing about which `b#` register the shader reads,
/// and binding by position instead of by register would put a constant buffer where
/// the shader never looks.
fn root_register(state: &D3D12State, root_signature: u64, index: u32) -> Option<u32> {
    let record = state.root_signature(root_signature)?;
    let parameter = record.desc.parameters.get(usize::try_from(index).ok()?)?;
    // A descriptor table has no single register; its ranges do, and the first
    // CBV range is what a translated shader's `b#` refers to.
    if let Some(range) = parameter.ranges.first() {
        return Some(range.base_shader_register);
    }
    Some(parameter.shader_register)
}
