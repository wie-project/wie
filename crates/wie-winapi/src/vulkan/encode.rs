//! Turning recorded commands into Metal ones.
//!
//! A Metal command buffer has one encoder open at a time: a pass, a run of
//! dispatches or a run of copies. [`Encoder`] opens the one the next command
//! needs, and sets what changed before each draw or dispatch.

use std::sync::Arc;

use safe_metal::argument::ResourceUsage;
use safe_metal::blit::{Aspect, BlitEncoder, TextureRegion};
use safe_metal::buffer::{Buffer, StorageMode};
use safe_metal::command::CommandBuffer;
use safe_metal::compute::ComputeEncoder;
use safe_metal::pipeline::ColorWriteMask;
use safe_metal::query::VisibilityMode;
use safe_metal::render::{
    self, ColorLoad, DepthLoad, IndexType, PrimitiveType, RenderEncoder, RenderPassDescriptor,
    StencilLoad,
};
use safe_metal::sampler::SamplerState;
use safe_metal::texture::{PixelFormat, Texture, TextureType};

use super::command::{
    BlitRegion, BoundSet, BufferImageRegion, ClearAttachment, Command, ImageRegion, StencilField,
};
use super::descriptor::Descriptor;
use super::format::{Numeric, numeric};
use super::graphics::{GraphicsPipeline, Pipeline, StageBindings, StencilFace};
use super::image::{ASPECT_DEPTH, ASPECT_STENCIL, ImageObject, SubresourceRange};
use super::meta::{self, Stretch, TargetLayout};
use super::pass::{LoadOp, PassBegin, Rect, Target};
use super::query::{QueryPool, Request};
use super::shader::{PUSH_CONSTANT_SLOT, SIZES_SLOT, SlotKind};
use super::sync::{Flag, set};
use super::{MAX_PUSH_CONSTANTS, VulkanState};

/// Something to do on the host once the GPU has finished the submission.
pub(crate) enum Finished {
    Timestamp(Arc<QueryPool>, u32),
    Occlusion(Arc<QueryPool>, u32),
    Results(Arc<QueryPool>, Request, Arc<Buffer>, u64),
    Event(Flag, bool),
}

impl Finished {
    pub(crate) fn run(self) {
        match self {
            Self::Timestamp(pool, query) => pool.finish_timestamp(query),
            Self::Occlusion(pool, query) => pool.finish_occlusion(query),
            // shortcut: too late for a later command of the same submission
            // that reads them, use a GPU copy once a program does that.
            Self::Results(pool, request, buffer, base) => {
                for (offset, bytes) in pool.results(&request).0 {
                    if let Err(error) = buffer.write_bytes(base.saturating_add(offset), &bytes) {
                        tracing::warn!(target: "wiegui", %error, "Vulkan: query results");
                    }
                }
            }
            Self::Event(event, value) => set(&event, value),
        }
    }
}

/// The encoder that is open.
enum Active<'a> {
    None,
    Render(Box<RenderEncoder<'a>>),
    Compute(ComputeEncoder<'a>),
    Blit(BlitEncoder<'a>),
}

/// The pass being drawn.
#[derive(Debug, Default)]
struct Pass {
    layout: TargetLayout,
    width: u32,
    height: u32,
}

/// What is bound for drawing, or for dispatching.
#[derive(Debug, Default)]
struct Bound {
    pipeline: u64,
    sets: Vec<BoundSet>,
}

impl Bound {
    fn bind(&mut self, first: usize, sets: &[BoundSet]) {
        let end = first.saturating_add(sets.len());
        if self.sets.len() < end {
            self.sets.resize(end, BoundSet::default());
        }
        for (slot, set) in self.sets.iter_mut().skip(first).zip(sets) {
            slot.clone_from(set);
        }
    }
}

/// What the open encoder has not been told yet.
#[derive(Debug, Clone, Copy)]
struct Dirty {
    pipeline: bool,
    fixed: bool,
    vertex: bool,
    sets: bool,
    push: bool,
}

impl Dirty {
    const ALL: Self = Self {
        pipeline: true,
        fixed: true,
        vertex: true,
        sets: true,
        push: true,
    };
}

/// The values of [`super::graphics::Dynamic`] state.
#[derive(Debug, Default)]
struct DynamicState {
    viewport: Option<[f32; 6]>,
    scissor: Option<Rect>,
    bias: [f32; 3],
    blend_constants: [f32; 4],
    /// Compare mask, write mask and reference of the front and back faces.
    stencil: [[u32; 3]; 2],
}

/// What an empty or missing buffer descriptor reads.
const ZEROS: [u8; INLINE_BYTES] = [0; INLINE_BYTES];

/// The most Metal copies into a command buffer for one slot.
const INLINE_BYTES: usize = 4096;

/// A command buffer being encoded.
pub(crate) struct Encoder<'a> {
    state: &'a VulkanState,
    commands: &'a CommandBuffer,
    active: Active<'a>,
    pass: Option<Pass>,
    graphics: Bound,
    compute: Bound,
    push: Vec<u8>,
    vertex: Vec<(u64, u64)>,
    index: Option<(u64, u64, IndexType)>,
    dynamic: DynamicState,
    dirty: Dirty,
    /// The occlusion query that is counting.
    query: Option<(&'a Arc<QueryPool>, u32)>,
    finished: Vec<Finished>,
}

/// Say once in a while that a command was dropped, and go on with the next.
fn dropped(what: &str, error: &dyn std::fmt::Display) {
    tracing::warn!(target: "wiegui", %error, "Vulkan: {what} dropped");
}

impl<'a> Encoder<'a> {
    pub(crate) fn new(state: &'a VulkanState, commands: &'a CommandBuffer) -> Self {
        Self {
            state,
            commands,
            active: Active::None,
            pass: None,
            graphics: Bound::default(),
            compute: Bound::default(),
            push: vec![0; usize::try_from(MAX_PUSH_CONSTANTS).unwrap_or(0)],
            vertex: Vec::new(),
            index: None,
            dynamic: DynamicState::default(),
            dirty: Dirty::ALL,
            query: None,
            finished: Vec::new(),
        }
    }

    /// Close the last encoder and hand over what is left for the host.
    pub(crate) fn finish(mut self) -> Vec<Finished> {
        self.end();
        std::mem::take(&mut self.finished)
    }

    /// Encode one primary command buffer. It inherits nothing.
    pub(crate) fn run_buffer(&mut self, buffer: u64) {
        self.graphics = Bound::default();
        self.compute = Bound::default();
        self.dynamic = DynamicState::default();
        self.dirty = Dirty::ALL;
        self.run(buffer, 0);
    }

    fn run(&mut self, buffer: u64, depth: u32) {
        let Some(buffer) = self.state.command_buffers.get(&buffer) else {
            return;
        };
        for (index, command) in buffer.commands.iter().enumerate() {
            match command {
                Command::BeginPass(pass) => {
                    let rest = buffer.commands.get(index..).unwrap_or_default();
                    self.begin_pass(pass, rest);
                }
                // A secondary buffer has no secondary buffers of its own.
                Command::Execute(buffers) if depth == 0 => {
                    for buffer in buffers {
                        self.run(*buffer, 1);
                    }
                }
                command => self.command(command),
            }
        }
    }

    fn command(&mut self, command: &Command) {
        match command {
            Command::BeginPass(_) | Command::Execute(_) => {}
            Command::EndPass => {
                self.end();
                self.pass = None;
            }
            Command::BindPipeline(..)
            | Command::BindSets { .. }
            | Command::PushConstants { .. }
            | Command::Viewport(_)
            | Command::Scissor(_)
            | Command::DepthBias(_)
            | Command::BlendConstants(_)
            | Command::Stencil { .. }
            | Command::VertexBuffers { .. }
            | Command::IndexBuffer { .. } => self.set_state(command),
            Command::Draw { .. } | Command::DrawIndexed { .. } | Command::DrawIndirect { .. } => {
                if let Err(error) = self.draw(command) {
                    dropped("a draw", &error);
                }
            }
            Command::Dispatch(_) | Command::DispatchIndirect { .. } => {
                if let Err(error) = self.dispatch(command) {
                    dropped("a dispatch", &error);
                }
            }
            Command::ClearAttachments { attachments, areas } => {
                self.clear_attachments(attachments, areas);
            }
            Command::BeginQuery { pool, query } => {
                self.query = self.state.query_pools.get(pool).map(|pool| (pool, *query));
                self.count_visibility();
            }
            Command::EndQuery => {
                if let Some((pool, query)) = self.query.take() {
                    let pool = Arc::clone(pool);
                    self.finished.push(Finished::Occlusion(pool, query));
                    self.count_visibility();
                }
            }
            Command::ResetQueries { pool, first, count } => {
                if let Some(pool) = self.state.query_pools.get(pool) {
                    pool.reset(*first, *count);
                }
            }
            Command::WriteTimestamp { pool, query } => {
                if let Some(pool) = self.state.query_pools.get(pool) {
                    let pool = Arc::clone(pool);
                    self.finished.push(Finished::Timestamp(pool, *query));
                }
            }
            Command::CopyQueryResults {
                request,
                buffer,
                offset,
            } => {
                let pool = self.state.query_pools.get(&request.pool);
                let buffer = self.state.buffers.get(buffer);
                let bound = buffer.and_then(|buffer| buffer.bound.as_ref());
                if let (Some(pool), Some((buffer, start))) = (pool, bound) {
                    self.finished.push(Finished::Results(
                        Arc::clone(pool),
                        *request,
                        Arc::clone(buffer),
                        start.saturating_add(*offset),
                    ));
                }
            }
            Command::SetEvent { event, set } => {
                if let Some(event) = self.state.events.get(event) {
                    self.finished.push(Finished::Event(Arc::clone(event), *set));
                }
            }
            Command::ClearImage {
                image,
                value,
                ranges,
            } => self.clear_image(*image, value, ranges),
            Command::BlitImage {
                src,
                dst,
                linear,
                regions,
            } => self.blit_image(*src, *dst, *linear, regions),
            Command::CopyBuffer { .. }
            | Command::FillBuffer { .. }
            | Command::UpdateBuffer { .. }
            | Command::CopyBufferImage { .. }
            | Command::CopyImage { .. } => {
                if let Err(error) = self.copy(command) {
                    dropped("a copy", &error);
                }
            }
        }
    }

    fn set_state(&mut self, command: &Command) {
        match command {
            Command::BindPipeline(pipeline) => {
                match self.state.pipelines.get(pipeline) {
                    Some(Pipeline::Compute(_)) => self.compute.pipeline = *pipeline,
                    _ => self.graphics.pipeline = *pipeline,
                }
                self.dirty.pipeline = true;
            }
            Command::BindSets {
                compute,
                first,
                sets,
            } => {
                if *compute {
                    self.compute.bind(*first, sets);
                } else {
                    self.graphics.bind(*first, sets);
                }
                self.dirty.sets = true;
            }
            Command::PushConstants { offset, data } => {
                for (slot, byte) in self.push.iter_mut().skip(*offset).zip(data) {
                    *slot = *byte;
                }
                self.dirty.push = true;
            }
            Command::VertexBuffers { first, buffers } => {
                let end = first.saturating_add(buffers.len());
                if self.vertex.len() < end {
                    self.vertex.resize(end, (0, 0));
                }
                for (slot, buffer) in self.vertex.iter_mut().skip(*first).zip(buffers) {
                    *slot = *buffer;
                }
                self.dirty.vertex = true;
            }
            Command::IndexBuffer {
                buffer,
                offset,
                wide,
            } => {
                let kind = if *wide {
                    IndexType::U32
                } else {
                    IndexType::U16
                };
                self.index = Some((*buffer, *offset, kind));
            }
            command => {
                let dynamic = &mut self.dynamic;
                match command {
                    Command::Viewport(viewport) => dynamic.viewport = Some(*viewport),
                    Command::Scissor(scissor) => dynamic.scissor = Some(*scissor),
                    Command::DepthBias(bias) => dynamic.bias = *bias,
                    Command::BlendConstants(constants) => dynamic.blend_constants = *constants,
                    Command::Stencil {
                        field,
                        faces,
                        value,
                    } => {
                        for (bit, face) in [1, 2].into_iter().zip(&mut dynamic.stencil) {
                            let [compare, write, reference] = face;
                            if faces & bit != 0 {
                                match field {
                                    StencilField::CompareMask => *compare = *value,
                                    StencilField::WriteMask => *write = *value,
                                    StencilField::Reference => *reference = *value,
                                }
                            }
                        }
                    }
                    _ => {}
                }
                self.dirty.fixed = true;
            }
        }
    }

    // ── Passes ─────────────────────────────────────────────────────────────

    fn end(&mut self) {
        match std::mem::replace(&mut self.active, Active::None) {
            Active::None => {}
            Active::Render(encoder) => {
                let stats = encoder.end();
                crate::gpu::stats::add_encoder(
                    stats.draws.into(),
                    stats.pipeline_switches.into(),
                    stats.redundant_skipped.into(),
                );
            }
            Active::Compute(encoder) => encoder.end(),
            Active::Blit(encoder) => encoder.end(),
        }
    }

    /// Open a pass. `rest` is the commands from its beginning on: Metal wants to
    /// know where a pass counts visibility before it draws.
    fn begin_pass(&mut self, begin: &PassBegin, rest: &[Command]) {
        self.end();
        self.dirty = Dirty::ALL;
        let state = self.state;
        let counted = rest
            .iter()
            .take_while(|command| !matches!(command, Command::EndPass))
            .find_map(|command| match command {
                Command::BeginQuery { pool, .. } => state.query_pools.get(pool),
                _ => None,
            });
        let pool = self.query.map(|(pool, _)| pool).or(counted);

        let attachment = |target: &Target| Some(state.image_views.get(&target.view)?.attachment());
        // Metal numbers its attachments without gaps.
        let colors: Vec<(Target, &Texture)> = begin
            .colors
            .iter()
            .map_while(|target| target.and_then(|target| Some((target, attachment(&target)?))))
            .collect();
        let depth = begin
            .depth_stencil
            .and_then(|target| Some((target, attachment(&target)?)));
        let first = colors.first().or(depth.as_ref());
        let area = begin.area;
        // Without an attachment the shaders write to buffers. Only the area says
        // for which pixels, and only the pipeline for how many samples.
        let bound = rest
            .iter()
            .take_while(|command| !matches!(command, Command::EndPass))
            .find_map(|command| match command {
                Command::BindPipeline(pipeline) => match state.pipelines.get(pipeline) {
                    Some(Pipeline::Graphics(pipeline)) => Some(pipeline),
                    _ => None,
                },
                _ => None,
            });
        let bound = bound.or_else(|| match state.pipelines.get(&self.graphics.pipeline) {
            Some(Pipeline::Graphics(pipeline)) => Some(pipeline),
            _ => None,
        });
        let (samples, width, height) = first.map_or(
            (
                bound.map_or(1, |pipeline| pipeline.state.sample_count()),
                area.x
                    .saturating_add_unsigned(area.width)
                    .max(1)
                    .cast_unsigned(),
                area.y
                    .saturating_add_unsigned(area.height)
                    .max(1)
                    .cast_unsigned(),
            ),
            |(_, first)| (first.sample_count().max(1), first.width(), first.height()),
        );
        let mut pass = Pass {
            layout: TargetLayout {
                samples,
                ..TargetLayout::default()
            },
            width,
            height,
        };
        // Outside the render area the contents stay.
        let whole = clip(area, pass.width, pass.height) == Some([0, 0, pass.width, pass.height]);
        let mut clears = Vec::new();
        let mut descriptor = RenderPassDescriptor::new();
        descriptor.set_size_without_attachments(width, height, samples);
        for (index, (target, texture)) in (0_u32..).zip(&colors) {
            let load = match target.load {
                LoadOp::Clear if whole => clear_color(texture.pixel_format(), &target.clear),
                LoadOp::DontCare if whole => ColorLoad::DontCare,
                load => {
                    if load == LoadOp::Clear {
                        clears.push(ClearAttachment {
                            aspects: 1,
                            color: index,
                            value: target.clear,
                        });
                    }
                    ColorLoad::Load
                }
            };
            let mut color = render::ColorAttachment::new(texture).with_load(load);
            if let Some(resolve) = state.image_views.get(&target.resolve) {
                color = color.with_resolve_texture(resolve.attachment());
            }
            if let Err(error) = descriptor.push_color(color) {
                dropped("an attachment", &error);
            }
            pass.layout.colors.push(texture.pixel_format());
        }
        if let Some((target, texture)) = &depth {
            let format = texture.pixel_format();
            let (value, stencil) = depth_stencil_value(&target.clear);
            let mut aspects = 0;
            let mut later = |load: LoadOp, aspect| {
                if load == LoadOp::Clear && !whole {
                    aspects |= aspect;
                }
                if whole { load } else { LoadOp::Load }
            };
            if format.is_depth() {
                let load = match later(target.load, ASPECT_DEPTH) {
                    LoadOp::Load => DepthLoad::Load,
                    LoadOp::Clear => DepthLoad::Clear(value),
                    LoadOp::DontCare => DepthLoad::DontCare,
                };
                descriptor.set_depth(render::DepthAttachment::new(texture).with_load(load));
            }
            if format.has_stencil() {
                let load = match later(target.stencil_load, ASPECT_STENCIL) {
                    LoadOp::Load => StencilLoad::Load,
                    LoadOp::Clear => StencilLoad::Clear(stencil),
                    LoadOp::DontCare => StencilLoad::DontCare,
                };
                descriptor.set_stencil(render::StencilAttachment::new(texture).with_load(load));
            }
            if aspects != 0 {
                clears.push(ClearAttachment {
                    aspects,
                    color: 0,
                    value: target.clear,
                });
            }
            pass.layout.depth_stencil = Some(format);
        }
        if let Some(visibility) = pool.and_then(|pool| pool.visibility.as_ref()) {
            descriptor.visibility_result_buffer(visibility);
        }
        match render::begin(self.commands, &descriptor) {
            Ok(encoder) => {
                self.active = Active::Render(Box::new(encoder));
                self.pass = Some(pass);
                self.count_visibility();
                self.clear_attachments(&clears, &[area]);
            }
            Err(error) => {
                dropped("a pass", &error);
                self.pass = None;
            }
        }
    }

    /// Tell an open pass which query counts from here on.
    fn count_visibility(&mut self) {
        let Active::Render(encoder) = &mut self.active else {
            return;
        };
        let (mode, offset) = match self.query {
            Some((_, query)) => (VisibilityMode::Counting, query.saturating_mul(8)),
            None => (VisibilityMode::Disabled, 0),
        };
        // A pass without a query has nothing to turn off.
        if let Err(error) = encoder.set_visibility_result_mode(mode, offset)
            && self.query.is_some()
        {
            dropped("an occlusion query", &error);
        }
    }

    fn clear_attachments(&mut self, attachments: &[ClearAttachment], areas: &[Rect]) {
        let (Active::Render(encoder), Some(pass)) = (&mut self.active, &self.pass) else {
            return;
        };
        if attachments.is_empty() {
            return;
        }
        self.dirty = Dirty::ALL;
        let (width, height) = (f64::from(pass.width), f64::from(pass.height));
        for area in areas {
            let Some([x, y, right, bottom]) = clip(*area, pass.width, pass.height) else {
                continue;
            };
            let placed = encoder
                .set_viewport(0.0, 0.0, width, height, 0.0, 1.0)
                .and_then(|()| encoder.set_scissor(x, y, right - x, bottom - y));
            if let Err(error) = placed {
                dropped("a clear", &error);
                continue;
            }
            for attachment in attachments {
                let done = if attachment.aspects & (ASPECT_DEPTH | ASPECT_STENCIL) == 0 {
                    let index = usize::try_from(attachment.color).unwrap_or(usize::MAX);
                    let mask = ColorWriteMask::ALL;
                    meta::clear_color(encoder, &pass.layout, index, &attachment.value, mask)
                } else {
                    let (depth, stencil) = depth_stencil_value(&attachment.value);
                    let aspects = attachment.aspects;
                    let layout = &pass.layout;
                    meta::clear_depth_stencil(encoder, layout, aspects, depth, stencil, 0xFF)
                };
                if let Err(error) = done {
                    dropped("a clear", &error);
                }
            }
        }
    }

    // ── Draws ──────────────────────────────────────────────────────────────

    fn draw(&mut self, command: &Command) -> Result<(), String> {
        let failed = |error: safe_metal::Error| error.to_string();
        let state = self.state;
        let Some(Pipeline::Graphics(pipeline)) = state.pipelines.get(&self.graphics.pipeline)
        else {
            // The guest was told when the pipeline failed.
            return Ok(());
        };
        if !self.prepare_draw(pipeline)? {
            return Ok(());
        }
        let Active::Render(encoder) = &mut self.active else {
            return Ok(());
        };
        let primitive = pipeline.primitive;
        let index = self.index.and_then(|(buffer, offset, kind)| {
            let (buffer, offset) = state.buffer_at(buffer, offset)?;
            Some((buffer, offset, kind))
        });
        match *command {
            Command::Draw {
                vertices,
                instances,
                first_vertex,
                first_instance,
            } => encoder
                .draw_primitives(primitive, first_vertex, vertices, instances, first_instance)
                .map_err(failed),
            Command::DrawIndexed {
                indices,
                instances,
                first_index,
                base_vertex,
                first_instance,
            } => {
                let (buffer, offset, kind) = index.ok_or("no index buffer")?;
                let start = u64::from(first_index).saturating_mul(kind.size());
                encoder
                    .draw_indexed_primitives_unscanned(
                        primitive,
                        indices,
                        kind,
                        buffer,
                        offset.saturating_add(start),
                        instances,
                        base_vertex,
                        first_instance,
                    )
                    .map_err(failed)
            }
            Command::DrawIndirect {
                buffer,
                offset,
                draws,
                stride,
                indexed,
            } => {
                let (arguments, base) = state.buffer_at(buffer, offset).ok_or("no arguments")?;
                for draw in 0..u64::from(draws) {
                    let at = base.saturating_add(draw.saturating_mul(u64::from(stride)));
                    if indexed {
                        let (buffer, offset, kind) = index.ok_or("no index buffer")?;
                        encoder.draw_indexed_primitives_indirect(
                            primitive, kind, buffer, offset, arguments, at,
                        )
                    } else {
                        encoder.draw_primitives_indirect(primitive, arguments, at)
                    }
                    .map_err(failed)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Set what changed since the last draw. `false` when nothing would show.
    fn prepare_draw(&mut self, pipeline: &GraphicsPipeline) -> Result<bool, String> {
        let failed = |error: safe_metal::Error| error.to_string();
        let state = self.state;
        let (Active::Render(encoder), Some(pass)) = (&mut self.active, &self.pass) else {
            return Ok(false);
        };
        let mut dirty = self.dirty;
        if dirty.pipeline {
            encoder.set_pipeline(&pipeline.state).map_err(failed)?;
            // Another pipeline has its slots elsewhere.
            dirty = Dirty::ALL;
        }
        let triangles = matches!(
            pipeline.primitive,
            PrimitiveType::Triangle | PrimitiveType::TriangleStrip
        );
        if (pipeline.fixed.cull_all && triangles)
            || (dirty.fixed && !set_fixed(encoder, pipeline, &self.dynamic, pass)?)
        {
            self.dirty = dirty;
            return Ok(false);
        }
        if dirty.vertex {
            for (slot, binding) in (0_u32..).zip(&pipeline.vertex_slots) {
                let index = usize::try_from(*binding).unwrap_or(usize::MAX);
                let bound = self.vertex.get(index);
                let buffer = bound.and_then(|(buffer, offset)| state.buffer_at(*buffer, *offset));
                match buffer {
                    Some((buffer, offset)) => encoder.set_vertex_buffer(slot, buffer, offset),
                    None => encoder.set_vertex_bytes(slot, &ZEROS),
                }
                .map_err(failed)?;
            }
        }
        for (stage, bindings) in [
            (Stage::Vertex, &pipeline.vertex),
            (Stage::Fragment, &pipeline.fragment),
        ] {
            let mut sink = Sink::Render(encoder, stage);
            if dirty.sets {
                bind_sets(&mut sink, state, bindings, &self.graphics.sets).map_err(failed)?;
            }
            if dirty.push && bindings.push_constants {
                sink.bytes(PUSH_CONSTANT_SLOT, &self.push).map_err(failed)?;
            }
        }
        self.dirty = Dirty {
            pipeline: false,
            fixed: false,
            vertex: false,
            sets: false,
            push: false,
        };
        Ok(true)
    }

    // ── Dispatches ─────────────────────────────────────────────────────────

    fn dispatch(&mut self, command: &Command) -> Result<(), String> {
        let failed = |error: safe_metal::Error| error.to_string();
        let state = self.state;
        let Some(Pipeline::Compute(program)) = state.pipelines.get(&self.compute.pipeline) else {
            return Ok(());
        };
        if !matches!(self.active, Active::Compute(_)) {
            self.end();
            self.active = Active::Compute(self.commands.compute_encoder().map_err(failed)?);
            self.dirty = Dirty::ALL;
        }
        let Active::Compute(encoder) = &mut self.active else {
            return Ok(());
        };
        let dirty = self.dirty;
        if dirty.pipeline {
            encoder.set_pipeline(&program.state);
            for (index, length) in (0..).zip(&program.workgroup_memory) {
                encoder
                    .set_threadgroup_memory_length(index, *length)
                    .map_err(failed)?;
            }
        }
        let mut sink = Sink::Compute(encoder);
        if dirty.pipeline || dirty.sets {
            bind_sets(&mut sink, state, &program.bindings, &self.compute.sets).map_err(failed)?;
        }
        if program.bindings.push_constants && (dirty.pipeline || dirty.push) {
            sink.bytes(PUSH_CONSTANT_SLOT, &self.push).map_err(failed)?;
        }
        self.dirty = Dirty {
            pipeline: false,
            sets: false,
            push: false,
            ..Dirty::ALL
        };
        let [x, y, z] = program.workgroup;
        match *command {
            Command::Dispatch([0, _, _] | [_, 0, _] | [_, _, 0]) => Ok(()),
            Command::Dispatch([groups_x, groups_y, groups_z]) => encoder
                .dispatch_threadgroups((groups_x, groups_y, groups_z), (x, y, z))
                .map_err(failed),
            Command::DispatchIndirect { buffer, offset } => {
                let (buffer, offset) = state.buffer_at(buffer, offset).ok_or("no arguments")?;
                encoder
                    .dispatch_threadgroups_indirect(buffer, offset, (x, y, z))
                    .map_err(failed)
            }
            _ => Ok(()),
        }
    }

    // ── Copies ─────────────────────────────────────────────────────────────

    fn blit(&mut self) -> Result<&BlitEncoder<'a>, String> {
        if !matches!(self.active, Active::Blit(_)) {
            self.end();
            let encoder = safe_metal::blit::begin(self.commands);
            self.active = Active::Blit(encoder.map_err(|error| error.to_string())?);
        }
        match &self.active {
            Active::Blit(encoder) => Ok(encoder),
            _ => Err("no encoder for copies".to_owned()),
        }
    }

    fn copy(&mut self, command: &Command) -> Result<(), String> {
        let failed = |error: safe_metal::Error| error.to_string();
        let state = self.state;
        if let Command::CopyImage { src, dst, regions } = command
            && let (Some(src), Some(dst)) = (state.images.get(src), state.images.get(dst))
            && src.texture.sample_count() > dst.texture.sample_count()
        {
            for region in regions {
                self.resolve_image(src, dst, region);
            }
            return Ok(());
        }
        let encoder = self.blit()?;
        match command {
            Command::CopyBuffer { src, dst, regions } => {
                for [from, to, size] in regions {
                    let (src, from) = state.buffer_at(*src, *from).ok_or("no source buffer")?;
                    let (dst, to) = state.buffer_at(*dst, *to).ok_or("no destination buffer")?;
                    encoder
                        .copy_buffer_to_buffer(src, from, dst, to, *size)
                        .map_err(failed)?;
                }
                Ok(())
            }
            Command::FillBuffer {
                buffer,
                offset,
                size,
                value,
            } => {
                let whole = state.buffers.get(buffer).map_or(0, |buffer| buffer.size);
                let size = Descriptor::length(*size, whole, *offset) & !3;
                if size == 0 {
                    return Ok(());
                }
                let (buffer, offset) = state.buffer_at(*buffer, *offset).ok_or("no buffer")?;
                let [first, others @ ..] = value.to_le_bytes();
                if others == [first; 3] {
                    return encoder
                        .fill_buffer(buffer, offset, size, first)
                        .map_err(failed);
                }
                let words = usize::try_from(size / 4).map_err(|error| error.to_string())?;
                let staging = staging(&value.to_le_bytes().repeat(words))?;
                encoder
                    .copy_buffer_to_buffer(&staging, 0, buffer, offset, size)
                    .map_err(failed)
            }
            Command::UpdateBuffer {
                buffer,
                offset,
                data,
            } => {
                let (buffer, offset) = state.buffer_at(*buffer, *offset).ok_or("no buffer")?;
                let size = u64::try_from(data.len()).unwrap_or(0);
                encoder
                    .copy_buffer_to_buffer(&staging(data)?, 0, buffer, offset, size)
                    .map_err(failed)
            }
            Command::CopyBufferImage {
                buffer,
                image,
                to_image,
                regions,
            } => {
                let image = state.images.get(image).ok_or("no image")?;
                for region in regions {
                    let (buffer, offset) = state
                        .buffer_at(*buffer, region.offset)
                        .ok_or("no buffer for an image")?;
                    copy_buffer_image(encoder, (buffer, offset), &image.texture, *to_image, region)
                        .map_err(failed)?;
                }
                Ok(())
            }
            Command::CopyImage { src, dst, regions } => {
                let src = state.images.get(src).ok_or("no source image")?;
                let dst = state.images.get(dst).ok_or("no destination image")?;
                for region in regions {
                    copy_image(encoder, &src.texture, &dst.texture, region).map_err(failed)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Average the samples of each layer.
    /// shortcut: always a whole level, give the region its own pass once a
    /// program resolves less.
    fn resolve_image(&mut self, src: &ImageObject, dst: &ImageObject, region: &ImageRegion) {
        self.end();
        for index in 0..region.src.layers {
            let from = src.single(region.src.mip, region.src.layer.saturating_add(index));
            let to = dst.single(region.dst.mip, region.dst.layer.saturating_add(index));
            let done = from.and_then(|from| {
                let to = to?;
                let mut pass = RenderPassDescriptor::new();
                pass.push_color(render::ColorAttachment::new(&from).with_resolve_texture(&to))?;
                let _stats = render::begin(self.commands, &pass)?.end();
                Ok(())
            });
            if let Err(error) = done {
                dropped("a resolve", &error);
            }
        }
    }

    fn blit_image(&mut self, src: u64, dst: u64, linear: bool, regions: &[BlitRegion]) {
        let state = self.state;
        let (Some(src), Some(dst)) = (state.images.get(&src), state.images.get(&dst)) else {
            return;
        };
        for region in regions {
            let result = if let Some(copy) = plain_copy(src, dst, region) {
                self.blit().and_then(|encoder| {
                    copy_image(encoder, &src.texture, &dst.texture, &copy)
                        .map_err(|error| error.to_string())
                })
            } else {
                self.end();
                stretch_image(self.commands, src, dst, linear, region)
            };
            if let Err(error) = result {
                dropped("a scaled copy", &error);
            }
        }
    }

    /// Clear whole levels and layers, each through a pass that only clears.
    fn clear_image(&mut self, image: u64, value: &[u8; 16], ranges: &[SubresourceRange]) {
        let Some(image) = self.state.images.get(&image) else {
            return;
        };
        self.end();
        for range in ranges {
            for level in 0..image.levels(range.mip, range.mips) {
                let level = range.mip.saturating_add(level);
                if image.texture.texture_type() == TextureType::D3 {
                    let [_, _, depth] = image.extent(level);
                    for plane in 0..depth {
                        let color = render::ColorAttachment::new(&image.texture)
                            .with_mip_level(level)
                            .with_depth_plane(plane)
                            .with_load(clear_color(image.texture.pixel_format(), value));
                        let mut pass = RenderPassDescriptor::new();
                        let cleared = pass
                            .push_color(color)
                            .and_then(|()| render::begin(self.commands, &pass));
                        if let Err(error) = cleared {
                            dropped("a clear", &error);
                        }
                    }
                    continue;
                }
                for layer in 0..image.layers(range.layer, range.layers) {
                    let target = image.single(level, range.layer.saturating_add(layer));
                    let done = target.and_then(|target| {
                        clear_texture(self.commands, &target, value, range.aspects)
                    });
                    if let Err(error) = done {
                        dropped("a clear", &error);
                    }
                }
            }
        }
    }
}

/// The part of an area inside a target: left, top, right, bottom. `None` when
/// there is none.
fn clip(area: Rect, width: u32, height: u32) -> Option<[u32; 4]> {
    let edge = |origin: i32, extent: u32, limit: u32| {
        let start = i64::from(origin).clamp(0, i64::from(limit));
        let end = (i64::from(origin) + i64::from(extent)).clamp(start, i64::from(limit));
        Some((u32::try_from(start).ok()?, u32::try_from(end).ok()?))
    };
    let (left, right) = edge(area.x, area.width, width)?;
    let (top, bottom) = edge(area.y, area.height, height)?;
    (left < right && top < bottom).then_some([left, top, right, bottom])
}

/// The words of a `VkClearColorValue`.
fn words(value: &[u8; 16]) -> [u32; 4] {
    let mut words = [0_u32; 4];
    for (word, bytes) in words.iter_mut().zip(value.chunks_exact(4)) {
        *word = u32::from_le_bytes(bytes.try_into().unwrap_or_default());
    }
    words
}

/// A clear as Metal takes it: floats whatever the format.
fn clear_color(format: PixelFormat, value: &[u8; 16]) -> ColorLoad {
    // shortcut: an integer above 2^24 is rounded, give Metal its double once a
    // program clears to one.
    #[expect(
        clippy::cast_precision_loss,
        clippy::as_conversions,
        reason = "Metal's clear colour is a floating-point number"
    )]
    let [red, green, blue, alpha] = words(value).map(|word| match numeric(format) {
        Numeric::Float => f32::from_bits(word),
        Numeric::Unsigned => word as f32,
        Numeric::Signed => word.cast_signed() as f32,
    });
    ColorLoad::Clear {
        red,
        green,
        blue,
        alpha,
    }
}

fn depth_stencil_value(value: &[u8; 16]) -> (f32, u32) {
    let [depth, stencil, ..] = words(value);
    (f32::from_bits(depth), stencil)
}

fn clear_texture(
    commands: &CommandBuffer,
    target: &Texture,
    value: &[u8; 16],
    aspects: u32,
) -> safe_metal::Result<()> {
    let format = target.pixel_format();
    let (depth, stencil) = depth_stencil_value(value);
    let mut pass = RenderPassDescriptor::new();
    if format.is_depth() {
        let load = if aspects & ASPECT_DEPTH == 0 {
            DepthLoad::Load
        } else {
            DepthLoad::Clear(depth)
        };
        pass.set_depth(render::DepthAttachment::new(target).with_load(load));
    }
    if format.has_stencil() {
        let load = if aspects & ASPECT_STENCIL == 0 {
            StencilLoad::Load
        } else {
            StencilLoad::Clear(stencil)
        };
        pass.set_stencil(render::StencilAttachment::new(target).with_load(load));
    }
    if !format.is_depth() && !format.has_stencil() {
        let load = clear_color(format, value);
        pass.push_color(render::ColorAttachment::new(target).with_load(load))?;
    }
    let _stats = render::begin(commands, &pass)?.end();
    Ok(())
}

/// The viewport and every other state that is not in the Metal pipeline.
/// `false` when nothing can show.
fn set_fixed(
    encoder: &mut RenderEncoder<'_>,
    pipeline: &GraphicsPipeline,
    dynamic: &DynamicState,
    pass: &Pass,
) -> Result<bool, String> {
    let failed = |error: safe_metal::Error| error.to_string();
    let fixed = &pipeline.fixed;
    let by_command = fixed.dynamic;
    let viewport = if by_command.viewport {
        dynamic.viewport
    } else {
        fixed.viewport
    };
    if let Some([x, y, width, height, near, far]) = viewport {
        if width <= 0.0 || height == 0.0 {
            return Ok(false);
        }
        let [x, y, width, height] = [x, y, width, height].map(f64::from);
        let [near, far] = [near, far].map(|depth| f64::from(depth.clamp(0.0, 1.0)));
        encoder
            .set_viewport(x, y, width, height, near, far)
            .map_err(failed)?;
    }
    let scissor = if by_command.scissor {
        dynamic.scissor
    } else {
        fixed.scissor
    };
    if let Some(scissor) = scissor {
        let Some([x, y, right, bottom]) = clip(scissor, pass.width, pass.height) else {
            return Ok(false);
        };
        encoder
            .set_scissor(x, y, right - x, bottom - y)
            .map_err(failed)?;
    }
    encoder.set_cull_mode(fixed.cull).map_err(failed)?;
    encoder
        .set_front_facing_winding(fixed.winding)
        .map_err(failed)?;
    encoder.set_triangle_fill_mode(fixed.fill).map_err(failed)?;
    encoder.set_depth_clamp(fixed.depth_clamp).map_err(failed)?;

    let mut depth = fixed.depth;
    let mut references = [0; 2];
    if let Some(faces) = &mut depth.stencil {
        for ((face, values), reference) in
            faces.iter_mut().zip(&dynamic.stencil).zip(&mut references)
        {
            let [compare_mask, write_mask, given] = *values;
            *face = StencilFace {
                compare_mask: if by_command.compare_mask {
                    compare_mask
                } else {
                    face.compare_mask
                },
                write_mask: if by_command.write_mask {
                    write_mask
                } else {
                    face.write_mask
                },
                reference: if by_command.reference {
                    given
                } else {
                    face.reference
                },
                ..*face
            };
            *reference = face.reference;
        }
    }
    let state = meta::depth_state(depth)?;
    encoder.set_depth_stencil_state(&state).map_err(failed)?;
    let [front, back] = references;
    encoder.set_stencil_reference(front, back).map_err(failed)?;
    let [constant, clamp, slope] = match fixed.bias {
        Some(_) if by_command.bias => dynamic.bias,
        Some(bias) => bias,
        None => [0.0; 3],
    };
    encoder
        .set_depth_bias(constant, slope, clamp)
        .map_err(failed)?;
    let constants = if by_command.blend_constants {
        dynamic.blend_constants
    } else {
        fixed.blend_constants
    };
    encoder.set_blend_color(constants).map_err(failed)?;
    Ok(true)
}

/// The stage of a pass a resource is for.
#[derive(Debug, Clone, Copy)]
enum Stage {
    Vertex,
    Fragment,
}

/// One stage's argument tables.
enum Sink<'e, 'a> {
    Render(&'e mut RenderEncoder<'a>, Stage),
    Compute(&'e mut ComputeEncoder<'a>),
}

impl Sink<'_, '_> {
    fn buffer(&mut self, slot: u32, buffer: &Buffer, offset: u64) -> safe_metal::Result<()> {
        match self {
            Self::Render(encoder, Stage::Vertex) => encoder.set_vertex_buffer(slot, buffer, offset),
            Self::Render(encoder, Stage::Fragment) => {
                encoder.set_fragment_buffer(slot, buffer, offset)
            }
            Self::Compute(encoder) => encoder.set_buffer(slot, buffer, offset),
        }
    }

    fn bytes(&mut self, slot: u32, bytes: &[u8]) -> safe_metal::Result<()> {
        match self {
            Self::Render(encoder, Stage::Vertex) => encoder.set_vertex_bytes(slot, bytes),
            Self::Render(encoder, Stage::Fragment) => encoder.set_fragment_bytes(slot, bytes),
            Self::Compute(encoder) => encoder.set_bytes(slot, bytes),
        }
    }

    fn texture(&mut self, slot: u32, texture: &Texture) -> safe_metal::Result<()> {
        match self {
            Self::Render(encoder, Stage::Vertex) => encoder.set_vertex_texture(slot, texture),
            Self::Render(encoder, Stage::Fragment) => encoder.set_fragment_texture(slot, texture),
            Self::Compute(encoder) => {
                encoder.set_texture(slot, texture);
                Ok(())
            }
        }
    }

    /// Say that the stage reaches `texture` through its id.
    fn use_texture(&mut self, texture: &Texture, writable: bool) -> safe_metal::Result<()> {
        let usage = if writable {
            ResourceUsage::Write
        } else {
            ResourceUsage::Read
        };
        match self {
            Self::Render(encoder, _) => encoder.use_texture(texture, usage),
            Self::Compute(encoder) => encoder.use_texture(texture, usage),
        }
    }

    fn sampler(&mut self, slot: u32, sampler: &SamplerState) -> safe_metal::Result<()> {
        match self {
            Self::Render(encoder, Stage::Vertex) => encoder.set_vertex_sampler(slot, sampler),
            Self::Render(encoder, Stage::Fragment) => encoder.set_fragment_sampler(slot, sampler),
            Self::Compute(encoder) => encoder.set_sampler(slot, sampler),
        }
    }
}

/// The descriptor at `element` of `binding` of a bound set, and its dynamic
/// offset.
fn descriptor(
    state: &VulkanState,
    sets: &[BoundSet],
    set: u32,
    binding: u32,
    element: u32,
) -> Option<(Descriptor, u64)> {
    let bound = sets.get(usize::try_from(set).ok()?)?;
    let (found, dynamic) = state
        .descriptor_sets
        .get(&bound.set)?
        .read(binding, element)?;
    let offset = dynamic.and_then(|index| bound.offsets.get(usize::try_from(index).ok()?));
    Some((found, offset.copied().map_or(0, u64::from)))
}

/// Bind every resource a stage reads.
fn bind_sets(
    sink: &mut Sink<'_, '_>,
    state: &VulkanState,
    bindings: &StageBindings,
    sets: &[BoundSet],
) -> safe_metal::Result<()> {
    for slot in &bindings.slots {
        let found = descriptor(state, sets, slot.set, slot.binding, 0);
        match (slot.kind, found) {
            (SlotKind::Buffer, Some((Descriptor::Buffer { buffer, offset, .. }, dynamic))) => {
                match state.buffer_at(buffer, offset.saturating_add(dynamic)) {
                    Some((buffer, offset)) if offset < buffer.len() => {
                        sink.buffer(slot.index, buffer, offset)?;
                    }
                    _ => sink.bytes(slot.index, &ZEROS)?,
                }
            }
            (SlotKind::Buffer, _) => sink.bytes(slot.index, &ZEROS)?,
            (SlotKind::Textures { count, writable }, _) => {
                let mut ids = Vec::new();
                for element in 0..count {
                    let found = descriptor(state, sets, slot.set, slot.binding, element);
                    let view = match found {
                        Some((Descriptor::Image { view, .. }, _)) => state.image_views.get(&view),
                        _ => None,
                    };
                    // Metal reads zeros from a texture whose id is zero.
                    let id = view.map_or(0, |view| view.texture.gpu_resource_id());
                    ids.extend_from_slice(&id.to_le_bytes());
                    if let Some(view) = view {
                        sink.use_texture(&view.texture, writable)?;
                    }
                }
                if ids.len() <= INLINE_BYTES {
                    sink.bytes(slot.index, &ids)?;
                } else if let Ok(buffer) = staging(&ids) {
                    sink.buffer(slot.index, &buffer, 0)?;
                }
            }
            (SlotKind::Texture, Some((Descriptor::Image { view, .. }, _))) => {
                if let Some(view) = state.image_views.get(&view) {
                    sink.texture(slot.index, &view.texture)?;
                }
            }
            (SlotKind::Sampler, Some((Descriptor::Image { sampler, .. }, _))) => {
                if let Some(sampler) = state.samplers.get(&sampler) {
                    sink.sampler(slot.index, sampler)?;
                }
            }
            // Metal reads zeros from a texture that is not there.
            _ => {}
        }
    }
    if !bindings.sizes.is_empty() {
        let mut sizes = Vec::with_capacity(bindings.sizes.len().saturating_mul(4));
        for (set, binding) in &bindings.sizes {
            let length = match descriptor(state, sets, *set, *binding, 0) {
                Some((
                    Descriptor::Buffer {
                        buffer,
                        offset,
                        range,
                    },
                    dynamic,
                )) => {
                    let whole = state.buffers.get(&buffer).map_or(0, |buffer| buffer.size);
                    Descriptor::length(range, whole, offset.saturating_add(dynamic))
                }
                _ => 0,
            };
            let length = u32::try_from(length).unwrap_or(u32::MAX);
            sizes.extend_from_slice(&length.to_le_bytes());
        }
        sink.bytes(SIZES_SLOT, &sizes)?;
    }
    Ok(())
}

/// A buffer that holds `data` for one copy. The command buffer keeps it.
fn staging(data: &[u8]) -> Result<Buffer, String> {
    let gpu = crate::gpu::shared_gpu().ok_or("no GPU")?;
    Buffer::with_data(gpu.device(), data, StorageMode::Shared).map_err(|error| error.to_string())
}

/// Which plane of a texture a copy is about, and the format of its bytes.
fn plane(texture: &Texture, aspects: u32) -> (Aspect, PixelFormat) {
    let format = texture.pixel_format();
    if !(format.is_depth() && format.has_stencil()) {
        (Aspect::Whole, format)
    } else if aspects & ASPECT_STENCIL != 0 && aspects & ASPECT_DEPTH == 0 {
        (Aspect::Stencil, PixelFormat::Stencil8)
    } else {
        (Aspect::Depth, PixelFormat::Depth32Float)
    }
}

fn copy_buffer_image(
    encoder: &BlitEncoder<'_>,
    (buffer, offset): (&Buffer, u64),
    texture: &Texture,
    to_image: bool,
    region: &BufferImageRegion,
) -> safe_metal::Result<()> {
    let (aspect, format) = plane(texture, region.image.aspects);
    let or = |given: u32, size: u32| if given == 0 { size } else { given };
    let [width, height, depth] = region.size;
    let row = u64::from(format.min_bytes_per_row(or(region.row_length, width)));
    let rows = u64::from(format.row_count(or(region.image_height, height)));
    let image = row.saturating_mul(rows);
    let layer_size = image.saturating_mul(u64::from(depth));
    for layer in 0..region.image.layers {
        let part = TextureRegion {
            slice: region.image.layer.saturating_add(layer),
            mip: region.image.mip,
            origin: region.origin,
            size: region.size,
        };
        let offset = offset.saturating_add(layer_size.saturating_mul(u64::from(layer)));
        if to_image {
            encoder.upload_plane(buffer, offset, (row, image), texture, &part, aspect)?;
        } else {
            encoder.download_plane(texture, &part, buffer, offset, (row, image), aspect)?;
        }
    }
    Ok(())
}

fn copy_image(
    encoder: &BlitEncoder<'_>,
    src: &Texture,
    dst: &Texture,
    region: &ImageRegion,
) -> safe_metal::Result<()> {
    // A 3D image has slices where an array has layers, on either side.
    let is_3d = |texture: &Texture| texture.texture_type() == TextureType::D3;
    let mixed = is_3d(src) != is_3d(dst);
    let [width, height, depth] = region.size;
    let count = region.src.layers.min(region.dst.layers).max(1);
    let (count, size) = if mixed {
        (count.max(depth), [width, height, 1])
    } else {
        (count, region.size)
    };
    let place = |texture: &Texture, layer: u32, origin: [u32; 3], index: u32| {
        let [x, y, z] = origin;
        if mixed && is_3d(texture) {
            (0, [x, y, z.saturating_add(index)])
        } else {
            (layer.saturating_add(index), origin)
        }
    };
    for index in 0..count {
        let (slice, origin) = place(src, region.src.layer, region.src_origin, index);
        let part = TextureRegion {
            slice,
            mip: region.src.mip,
            origin,
            size,
        };
        let (dst_slice, dst_origin) = place(dst, region.dst.layer, region.dst_origin, index);
        if src.pixel_format() == dst.pixel_format() {
            encoder.copy_region(src, &part, dst, dst_slice, region.dst.mip, dst_origin)?;
            continue;
        }
        // Texels of the same size but another format: through a buffer.
        let (from, from_format) = plane(src, region.src.aspects);
        let (to, _) = plane(dst, region.dst.aspects);
        let [width, height, depth] = size;
        let row = u64::from(from_format.min_bytes_per_row(width));
        let image = row.saturating_mul(u64::from(from_format.row_count(height)));
        let gpu = crate::gpu::shared_gpu().ok_or(safe_metal::Error::Creation("GPU device"))?;
        let len = image.saturating_mul(u64::from(depth));
        let between = Buffer::new(gpu.device(), len, StorageMode::Private)?;
        encoder.download_plane(src, &part, &between, 0, (row, image), from)?;
        let part = TextureRegion {
            slice: dst_slice,
            mip: region.dst.mip,
            origin: dst_origin,
            size,
        };
        encoder.upload_plane(&between, 0, (row, image), dst, &part, to)?;
    }
    Ok(())
}

/// The copy a blit is when it neither scales, flips nor converts.
fn plain_copy(src: &ImageObject, dst: &ImageObject, region: &BlitRegion) -> Option<ImageRegion> {
    let size = |[from, to]: [[i32; 3]; 2]| {
        let mut size = [0_u32; 3];
        for ((size, from), to) in size.iter_mut().zip(from).zip(to) {
            *size = u32::try_from(to.checked_sub(from)?).ok()?;
        }
        Some(size)
    };
    let corner = |[from, _]: [[i32; 3]; 2]| {
        let mut corner = [0_u32; 3];
        for (corner, from) in corner.iter_mut().zip(from) {
            *corner = u32::try_from(from).ok()?;
        }
        Some(corner)
    };
    let (src_size, dst_size) = (size(region.src_box)?, size(region.dst_box)?);
    (src.format == dst.format && src_size == dst_size && !src_size.contains(&0)).then_some(
        ImageRegion {
            src: region.src,
            src_origin: corner(region.src_box)?,
            dst: region.dst,
            dst_origin: corner(region.dst_box)?,
            size: src_size,
        },
    )
}

/// Order the corners of a blit's destination, exchanging the source's with them.
fn stretch(region: &BlitRegion) -> Stretch {
    #[expect(
        clippy::cast_precision_loss,
        clippy::as_conversions,
        reason = "texel coordinates, far below 2^24"
    )]
    let flat = |[from, to]: [[i32; 3]; 2]| {
        let [x0, y0, _] = from.map(|at| at as f32);
        let [x1, y1, _] = to.map(|at| at as f32);
        [[x0, y0], [x1, y1]]
    };
    let ([[mut sx0, mut sy0], [mut sx1, mut sy1]], [[mut x0, mut y0], [mut x1, mut y1]]) =
        (flat(region.src_box), flat(region.dst_box));
    if x0 > x1 {
        std::mem::swap(&mut x0, &mut x1);
        std::mem::swap(&mut sx0, &mut sx1);
    }
    if y0 > y1 {
        std::mem::swap(&mut y0, &mut y1);
        std::mem::swap(&mut sy0, &mut sy1);
    }
    Stretch {
        src: [[sx0, sy0], [sx1, sy1]],
        dst: [[x0, y0], [x1, y1]],
    }
}

fn stretch_image(
    commands: &CommandBuffer,
    src: &ImageObject,
    dst: &ImageObject,
    linear: bool,
    region: &BlitRegion,
) -> Result<(), String> {
    let failed = |error: safe_metal::Error| error.to_string();
    let boxes = stretch(region);
    let empty = |[[x0, y0], [x1, y1]]: [[f32; 2]; 2]| x0 == x1 || y0 == y1;
    if empty(boxes.dst) || empty(boxes.src) {
        return Ok(());
    }
    for layer in 0..region.src.layers.min(region.dst.layers) {
        let (mip, from) = (region.src.mip, region.src.layer.saturating_add(layer));
        let source = src.texture.new_swizzled_view(
            src.format.pixel,
            TextureType::D2,
            mip..mip.saturating_add(1),
            from..from.saturating_add(1),
            src.format.swizzle,
        );
        let target = dst.single(region.dst.mip, region.dst.layer.saturating_add(layer));
        meta::stretch(
            commands,
            &source.map_err(failed)?,
            &target.map_err(failed)?,
            linear,
            &boxes,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::command::{CommandBufferObject, Layers};
    use super::super::{format, image, memory};
    use super::*;
    use safe_metal::texture::TextureDescriptor;

    /// Every plane of a 3D image is cleared, and samples become one texel.
    #[test]
    fn a_clear_fills_a_volume_and_a_resolve_averages() {
        const VOLUME: u64 = 1;
        const SAMPLES: u64 = 2;
        const RESOLVED: u64 = 3;
        const PIXELS: u64 = 4;
        let Some(gpu) = crate::gpu::shared_gpu() else {
            return;
        };
        let mut state = VulkanState::default();
        let rgba = format::lookup(37).expect("VK_FORMAT_R8G8B8A8_UNORM");
        let flat = TextureDescriptor::new(4, 4, rgba.pixel);
        let volume = flat.with_texture_type(TextureType::D3).with_depth(2);
        let samples = flat
            .with_texture_type(TextureType::D2Multisample)
            .with_sample_count(4);
        for (id, shape) in [(VOLUME, &volume), (SAMPLES, &samples), (RESOLVED, &flat)] {
            let texture = image::create_texture(rgba, shape, 0, false).expect("a texture");
            let texture = Arc::new(texture);
            let format = rgba;
            state.images.insert(id, ImageObject { format, texture });
        }
        let pixels = Arc::new(staging(&[0; 128]).expect("a buffer"));
        let bound = Some((Arc::clone(&pixels), 0));
        let buffer = memory::BufferObject { size: 128, bound };
        state.buffers.insert(PIXELS, buffer);

        let layers = Layers {
            aspects: 1,
            mip: 0,
            layer: 0,
            layers: 1,
        };
        let clear = |image, channel: usize| {
            let mut value = [0; 16];
            value[channel * 4..][..4].copy_from_slice(&1.0_f32.to_le_bytes());
            Command::ClearImage {
                image,
                value,
                ranges: vec![SubresourceRange {
                    aspects: 1,
                    mip: 0,
                    mips: 1,
                    layer: 0,
                    layers: 1,
                }],
            }
        };
        // The last plane, then the resolved image.
        let read = |image, offset, plane| Command::CopyBufferImage {
            buffer: PIXELS,
            image,
            to_image: false,
            regions: vec![BufferImageRegion {
                offset,
                row_length: 0,
                image_height: 0,
                image: layers,
                origin: [0, 0, plane],
                size: [4, 4, 1],
            }],
        };
        let mut recorded = CommandBufferObject::default();
        recorded.commands = vec![
            clear(VOLUME, 0),
            clear(SAMPLES, 1),
            Command::CopyImage {
                src: SAMPLES,
                dst: RESOLVED,
                regions: vec![ImageRegion {
                    src: layers,
                    src_origin: [0; 3],
                    dst: layers,
                    dst_origin: [0; 3],
                    size: [4, 4, 1],
                }],
            },
            read(VOLUME, 0, 1),
            read(RESOLVED, 64, 0),
        ];
        state.command_buffers.insert(5, recorded);

        let commands = gpu.queue().command_buffer().expect("commands");
        let mut encoder = Encoder::new(&state, &commands);
        encoder.run_buffer(5);
        drop(encoder.finish());
        let committed = commands.commit();
        let _status = committed.wait_until_completed();
        assert!(committed.error().is_none(), "{:?}", committed.error());
        let mut found = [0_u8; 128];
        pixels.read_bytes(0, &mut found).expect("in range");
        assert_eq!(found[..64], [255, 0, 0, 0].repeat(16));
        assert_eq!(found[64..], [0, 255, 0, 0].repeat(16));
    }

    /// A flipped destination is drawn upright from a flipped source.
    #[test]
    fn a_blit_into_a_flipped_box_flips_the_source() {
        let layers = Layers {
            aspects: 1,
            mip: 0,
            layer: 0,
            layers: 1,
        };
        let region = BlitRegion {
            src: layers,
            src_box: [[0, 0, 0], [8, 4, 1]],
            dst: layers,
            dst_box: [[0, 16, 0], [32, 0, 1]],
        };
        let boxes = stretch(&region);
        assert_eq!(boxes.dst, [[0.0, 0.0], [32.0, 16.0]]);
        assert_eq!(boxes.src, [[0.0, 4.0], [8.0, 0.0]]);
    }

    #[test]
    fn an_area_is_clipped_to_its_target() {
        let area = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        assert_eq!(clip(area(-4, 2, 10, 100), 8, 8), Some([0, 2, 6, 8]));
        assert_eq!(clip(area(8, 0, 4, 4), 8, 8), None);
        assert_eq!(clip(area(0, 0, u32::MAX, 4), 8, 8), Some([0, 0, 8, 4]));
    }
}
