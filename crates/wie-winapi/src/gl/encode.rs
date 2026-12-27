//! What a context has asked for since its last submission, and turning that
//! into Metal commands.
//!
//! A Metal pass must say how it begins before its first draw, and an encoder
//! cannot outlive the call it is opened in. So calls leave [`Step`]s, with
//! everything they need in them, and [`Recorder::flush`] encodes them all.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use safe_metal::blit::{Aspect, BlitEncoder, TextureRegion};
use safe_metal::buffer::{Buffer, StorageMode};
use safe_metal::command::{CommandBuffer, CompletionStatus};
use safe_metal::pipeline::{
    BlendFactor, BlendOperation, BlendState, ColorAttachment, ColorWriteMask, PrimitiveTopology,
    RenderPipelineDescriptor, RenderPipelineState, VertexAttribute, VertexBufferLayout,
    VertexDescriptor, VertexFormat,
};
use safe_metal::query::VisibilityMode;
use safe_metal::render::{
    self, ColorLoad, CullMode, DepthLoad, FillMode, IndexType, PrimitiveType, RenderEncoder,
    RenderPassDescriptor, StencilLoad, Winding,
};
use safe_metal::sampler::SamplerState;
use safe_metal::texture::Texture;

use super::program::{Executable, VERTEX};
use crate::vulkan::format::{Numeric, numeric};
use crate::vulkan::graphics::DepthState;
use crate::vulkan::meta::{self, Stretch, TargetLayout};
use crate::vulkan::sync::Timeline;

fn failed(error: safe_metal::Error) -> String {
    error.to_string()
}

// ── Pipelines ──────────────────────────────────────────────────────────────

/// How often a vertex input moves on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Step {
    Vertex,
    /// Every so many instances.
    Instance(u32),
    /// Never: the attribute has one value.
    Constant,
}

/// One vertex input: its location, which is also its buffer slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Input {
    pub(super) location: u32,
    pub(super) format: VertexFormat,
    pub(super) stride: u64,
    pub(super) step: Step,
}

/// The state a Metal pipeline is made for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct PipelineKey {
    pub(super) layout: TargetLayout,
    pub(super) inputs: Vec<Input>,
    /// For each colour: the blend, as the operation and the two factors of the
    /// colour and then of alpha, and the channels written.
    pub(super) colors: Vec<(Option<[u32; 6]>, u8)>,
    pub(super) topology: PrimitiveType,
    pub(super) alpha_to_coverage: bool,
    pub(super) rasterize: bool,
}

/// The pipelines made from one program.
#[derive(Default)]
pub(super) struct Pipelines(Mutex<HashMap<PipelineKey, Result<Arc<RenderPipelineState>, String>>>);

impl Pipelines {
    /// A failure is kept too: it would fail again on every draw.
    pub(super) fn get(
        &self,
        program: &Executable,
        key: PipelineKey,
    ) -> Result<Arc<RenderPipelineState>, String> {
        let mut made = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(known) = made.get(&key) {
            return known.clone();
        }
        let result = create(program, &key).map(Arc::new);
        if let Err(error) = &result {
            tracing::warn!(target: "wiegui", %error, "OpenGL: no pipeline");
        }
        made.entry(key).or_insert(result).clone()
    }
}

fn blend_factor(factor: u32) -> BlendFactor {
    match factor {
        0 => BlendFactor::Zero,
        0x0300 => BlendFactor::SourceColor,
        0x0301 => BlendFactor::OneMinusSourceColor,
        0x0302 => BlendFactor::SourceAlpha,
        0x0303 => BlendFactor::OneMinusSourceAlpha,
        0x0304 => BlendFactor::DestinationAlpha,
        0x0305 => BlendFactor::OneMinusDestinationAlpha,
        0x0306 => BlendFactor::DestinationColor,
        0x0307 => BlendFactor::OneMinusDestinationColor,
        0x0308 => BlendFactor::SourceAlphaSaturated,
        0x8001 => BlendFactor::ConstantColor,
        0x8002 => BlendFactor::OneMinusConstantColor,
        0x8003 => BlendFactor::ConstantAlpha,
        0x8004 => BlendFactor::OneMinusConstantAlpha,
        0x88F9 => BlendFactor::Source1Color,
        0x8589 => BlendFactor::Source1Alpha,
        0x88FA => BlendFactor::OneMinusSource1Color,
        0x88FB => BlendFactor::OneMinusSource1Alpha,
        _ => BlendFactor::One,
    }
}

fn blend_operation(operation: u32) -> BlendOperation {
    match operation {
        0x8007 => BlendOperation::Min,
        0x8008 => BlendOperation::Max,
        0x800A => BlendOperation::Subtract,
        0x800B => BlendOperation::ReverseSubtract,
        _ => BlendOperation::Add,
    }
}

/// The channels of a `glColorMask`, red in the lowest bit.
fn write_mask(mask: u8) -> ColorWriteMask {
    let channels = [
        ColorWriteMask::RED,
        ColorWriteMask::GREEN,
        ColorWriteMask::BLUE,
        ColorWriteMask::ALPHA,
    ];
    let written = (0..4)
        .zip(channels)
        .filter(|(bit, _)| mask & (1 << bit) != 0);
    written.fold(ColorWriteMask::NONE, |all, (_, channel)| all.union(channel))
}

fn create(program: &Executable, key: &PipelineKey) -> Result<RenderPipelineState, String> {
    let gpu = crate::gpu::shared_gpu().ok_or("no GPU")?;
    let topology = match key.topology {
        PrimitiveType::Point => PrimitiveTopology::Point,
        PrimitiveType::Line | PrimitiveType::LineStrip => PrimitiveTopology::Line,
        _ => PrimitiveTopology::Triangle,
    };
    let points = topology == PrimitiveTopology::Point;
    let mut descriptor = RenderPipelineDescriptor::new(program.vertex_for(points)?)
        .with_primitive_topology(topology)
        .with_sample_count(key.layout.samples)
        .with_alpha_to_coverage(key.alpha_to_coverage)
        .with_rasterization(key.rasterize);
    if let Some(fragment) = program.fragment.as_ref().filter(|_| key.rasterize) {
        descriptor = descriptor.with_fragment_function(fragment.clone());
    }
    if !key.inputs.is_empty() {
        let mut vertex = VertexDescriptor::new();
        // The index of an attribute is its location; a gap repeats another one,
        // which no input of the shader reads.
        let last = key.inputs.iter().map(|input| input.location).max();
        for location in 0..=last.unwrap_or(0) {
            let own = key.inputs.iter().find(|input| input.location == location);
            if let Some(input) = own.or(key.inputs.first()) {
                let slot = u64::from(input.location);
                vertex = vertex.with_attribute(VertexAttribute::new(input.format, 0, slot));
            }
        }
        for input in &key.inputs {
            let slot = u64::from(input.location);
            vertex = vertex.with_layout(match input.step {
                Step::Vertex => VertexBufferLayout::new(slot, input.stride),
                Step::Instance(rate) => {
                    VertexBufferLayout::per_instance(slot, input.stride, rate.into())
                }
                Step::Constant => VertexBufferLayout::constant(slot, input.stride),
            });
        }
        descriptor = descriptor.with_vertex_descriptor(vertex);
    }
    for (index, (format, (blend, mask))) in key.layout.colors.iter().zip(&key.colors).enumerate() {
        let mut color = ColorAttachment::new(*format).with_write_mask(write_mask(*mask));
        if let Some([rgb_op, src_rgb, dst_rgb, alpha_op, src_alpha, dst_alpha]) = *blend
            && numeric(*format) == Numeric::Float
        {
            color = color.with_blending(BlendState {
                src_rgb: blend_factor(src_rgb),
                dst_rgb: blend_factor(dst_rgb),
                rgb_op: blend_operation(rgb_op),
                src_alpha: blend_factor(src_alpha),
                dst_alpha: blend_factor(dst_alpha),
                alpha_op: blend_operation(alpha_op),
            });
        }
        descriptor = descriptor.with_color_attachment(index, color);
    }
    if let Some(format) = key.layout.depth_stencil {
        if format.is_depth() {
            descriptor = descriptor.with_depth_format(format);
        }
        if format.has_stencil() {
            descriptor = descriptor.with_stencil_format(format);
        }
    }
    crate::gpu::stats::add_pipeline();
    RenderPipelineState::new(gpu.device(), &descriptor).map_err(failed)
}

// ── What is recorded ───────────────────────────────────────────────────────

/// The textures a pass draws into, each one level and one layer.
#[derive(Debug)]
pub(super) struct Target {
    pub(super) colors: Vec<Arc<Texture>>,
    pub(super) depth_stencil: Option<Arc<Texture>>,
    pub(super) layout: TargetLayout,
    pub(super) width: u32,
    pub(super) height: u32,
}

impl Target {
    /// `None` when there is nothing to draw into.
    pub(super) fn new(
        colors: Vec<Arc<Texture>>,
        depth_stencil: Option<Arc<Texture>>,
    ) -> Option<Self> {
        let all = || colors.iter().chain(&depth_stencil);
        Some(Self {
            layout: TargetLayout {
                colors: colors.iter().map(|color| color.pixel_format()).collect(),
                depth_stencil: depth_stencil.as_ref().map(|depth| depth.pixel_format()),
                samples: 1,
            },
            width: all().map(|texture| texture.width()).min()?,
            height: all().map(|texture| texture.height()).min()?,
            colors,
            depth_stencil,
        })
    }
}

/// The state of a draw that is not in its pipeline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Fixed {
    /// Origin, size and depth range.
    pub(super) viewport: [f32; 6],
    /// Left, bottom, width and height.
    pub(super) scissor: [u32; 4],
    pub(super) cull: CullMode,
    pub(super) winding: Winding,
    pub(super) fill: FillMode,
    pub(super) depth_clamp: bool,
    pub(super) depth: DepthState,
    /// `glPolygonOffset`: the units and the factor.
    pub(super) bias: [f32; 2],
    pub(super) blend_color: [f32; 4],
}

/// What a slot of an argument table gets.
#[derive(Debug, Clone)]
pub(super) enum Resource {
    Buffer(Arc<Buffer>, u64),
    Bytes(Arc<Vec<u8>>),
    /// One vertex attribute that is the same for all.
    Value([u32; 4]),
    Texture(Arc<Texture>),
    Sampler(Arc<SamplerState>),
    /// A buffer the program did not bind: it reads zeros.
    Nothing,
}

#[derive(Debug)]
pub(super) struct Draw {
    pub(super) pipeline: Arc<RenderPipelineState>,
    pub(super) fixed: Fixed,
    /// The stage and slot of each resource, vertex buffers included.
    pub(super) resources: Vec<(usize, u32, Resource)>,
    pub(super) primitive: PrimitiveType,
    pub(super) indices: Option<(Arc<Buffer>, u64, IndexType)>,
    pub(super) first: u32,
    pub(super) count: u32,
    pub(super) instances: u32,
    pub(super) base_vertex: i32,
    pub(super) counter: Option<Counter>,
}

/// Something to clear in a pass, inside `area`.
#[derive(Debug, Clone, Copy)]
pub(super) struct Clear {
    pub(super) area: [u32; 4],
    pub(super) what: Cleared,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Cleared {
    /// The attachment, the four words of the value and the channels.
    Color(usize, [u32; 4], u8),
    /// The aspects, the depth, the stencil and its mask.
    DepthStencil(u32, f32, u32, u32),
}

#[derive(Debug)]
enum Item {
    Draw(Box<Draw>),
    Clear(Clear),
}

#[derive(Debug)]
struct Pass {
    target: Arc<Target>,
    colors: Vec<ColorLoad>,
    depth: DepthLoad,
    stencil: StencilLoad,
    items: Vec<Item>,
}

/// One buffer and where a picture starts in it, with its row and image sizes.
#[derive(Debug, Clone)]
pub(super) struct Rows {
    pub(super) buffer: Arc<Buffer>,
    pub(super) offset: u64,
    pub(super) pitches: (u64, u64),
}

#[derive(Debug)]
pub(super) enum Work {
    Upload(Rows, Arc<Texture>, TextureRegion, Aspect),
    Download(Arc<Texture>, TextureRegion, Rows, Aspect),
    CopyBuffer {
        src: (Arc<Buffer>, u64),
        dst: (Arc<Buffer>, u64),
        size: u64,
    },
    CopyTexture {
        src: Arc<Texture>,
        region: TextureRegion,
        dst: Arc<Texture>,
        slice: u32,
        mip: u32,
        origin: [u32; 3],
    },
    /// A scaled copy between two single levels.
    Stretch(Arc<Texture>, Arc<Texture>, bool, Stretch),
    Mipmaps(Arc<Texture>),
}

#[derive(Debug)]
enum Entry {
    Pass(Box<Pass>),
    Work(Work),
}

/// The places an occlusion query counted in.
pub(super) type Counter = Arc<Mutex<Vec<(Arc<Buffer>, u64)>>>;

/// Which submissions the GPU has finished.
#[derive(Debug, Default)]
pub(super) struct Progress {
    timeline: Timeline,
    completed: AtomicU64,
}

impl Progress {
    /// Wait for a submission; `false` when it takes longer than `limit`.
    pub(super) fn wait(&self, serial: u64, limit: Duration) -> bool {
        self.timeline
            .wait(limit, |_| self.completed.load(Ordering::Acquire) >= serial)
    }
}

/// How many entries are kept before they are submitted unasked.
const MOST_ENTRIES: usize = 4096;

/// The commands of one group of contexts.
#[derive(Debug)]
pub(super) struct Recorder {
    entries: Vec<Entry>,
    items: usize,
    /// The number the entries will be submitted under.
    serial: u64,
    pub(super) progress: Arc<Progress>,
}

impl Default for Recorder {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            items: 0,
            serial: 1,
            progress: Arc::default(),
        }
    }
}

impl Recorder {
    /// What a resource used by the next entry is marked with.
    pub(super) const fn serial(&self) -> u64 {
        self.serial
    }

    /// The submission that ends what was recorded so far.
    pub(super) fn recorded(&self) -> u64 {
        if self.entries.is_empty() {
            self.serial.saturating_sub(1)
        } else {
            self.serial
        }
    }

    /// Whether the GPU, or an entry, still reads what was last used at `serial`.
    pub(super) fn is_busy(&self, serial: u64) -> bool {
        self.progress.completed.load(Ordering::Acquire) < serial
    }

    pub(super) fn work(&mut self, work: Work) {
        self.entries.push(Entry::Work(work));
        self.count();
    }

    fn count(&mut self) {
        self.items = self.items.saturating_add(1);
        if self.items >= MOST_ENTRIES {
            let _serial = self.flush();
        }
    }

    /// The pass that draws into `target`: the open one, or a new one.
    fn pass(&mut self, target: &Arc<Target>) -> Option<&mut Pass> {
        let open = matches!(self.entries.last(), Some(Entry::Pass(pass)) if Arc::ptr_eq(&pass.target, target));
        if !open {
            self.entries.push(Entry::Pass(Box::new(Pass {
                target: Arc::clone(target),
                colors: vec![ColorLoad::Load; target.colors.len()],
                depth: DepthLoad::Load,
                stencil: StencilLoad::Load,
                items: Vec::new(),
            })));
        }
        match self.entries.last_mut() {
            Some(Entry::Pass(pass)) => Some(pass),
            _ => None,
        }
    }

    pub(super) fn draw(&mut self, target: &Arc<Target>, draw: Draw) {
        if let Some(pass) = self.pass(target) {
            pass.items.push(Item::Draw(Box::new(draw)));
        }
        self.count();
    }

    /// Clear part of a target. Before the first draw, and when it is all of an
    /// attachment, it costs nothing: it is how the pass begins.
    pub(super) fn clear(&mut self, target: &Arc<Target>, clear: Clear) {
        let whole = clear.area == [0, 0, target.width, target.height];
        let Some(pass) = self.pass(target) else {
            return;
        };
        let mut left = Some(clear);
        if whole && pass.items.is_empty() {
            match clear.what {
                Cleared::Color(index, value, 0xF) => {
                    let format = target.layout.colors.get(index);
                    if let (Some(load), Some(format)) = (pass.colors.get_mut(index), format) {
                        *load = color_load(numeric(*format), value);
                    }
                    left = None;
                }
                Cleared::Color(..) => {}
                Cleared::DepthStencil(aspects, depth, stencil, mask) => {
                    let format = target.layout.depth_stencil;
                    let whole_stencil = mask & 0xFF == 0xFF
                        || aspects & STENCIL == 0
                        || !format.is_some_and(|format| format.has_stencil());
                    if whole_stencil {
                        if aspects & DEPTH != 0 {
                            pass.depth = DepthLoad::Clear(depth);
                        }
                        if aspects & STENCIL != 0 {
                            pass.stencil = StencilLoad::Clear(stencil & 0xFF);
                        }
                        left = None;
                    }
                }
            }
        }
        if let Some(clear) = left {
            pass.items.push(Item::Clear(clear));
        }
        self.count();
    }

    /// Submit what was recorded; the answer is the number to wait for.
    pub(super) fn flush(&mut self) -> u64 {
        let entries = std::mem::take(&mut self.entries);
        self.items = 0;
        if entries.is_empty() {
            return self.serial.saturating_sub(1);
        }
        let serial = self.serial;
        self.serial = serial.saturating_add(1);
        let progress = Arc::clone(&self.progress);
        self.progress.timeline.start();
        let submitted = crate::port::releasing(|| {
            submit(&entries, move |status| {
                if status != CompletionStatus::Completed {
                    tracing::warn!(target: "wiegui", ?status, "OpenGL: the GPU did not finish a submission");
                }
                progress.completed.fetch_max(serial, Ordering::AcqRel);
                progress.timeline.finish();
            })
        });
        if let Err(error) = submitted {
            tracing::warn!(target: "wiegui", %error, "OpenGL: submission failed");
            self.progress.completed.fetch_max(serial, Ordering::AcqRel);
            self.progress.timeline.finish();
        }
        serial
    }
}

pub(super) const DEPTH: u32 = crate::vulkan::image::ASPECT_DEPTH;
pub(super) const STENCIL: u32 = crate::vulkan::image::ASPECT_STENCIL;

#[expect(
    clippy::cast_precision_loss,
    clippy::as_conversions,
    reason = "Metal's clear colour is a floating-point number"
)]
fn color_load(numeric: Numeric, value: [u32; 4]) -> ColorLoad {
    let [red, green, blue, alpha] = value.map(|word| match numeric {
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

// ── Encoding ───────────────────────────────────────────────────────────────

fn submit(
    entries: &[Entry],
    completed: impl FnOnce(CompletionStatus) + Send + 'static,
) -> Result<(), String> {
    let gpu = crate::gpu::shared_gpu().ok_or("no GPU")?;
    let commands = gpu.queue().command_buffer().map_err(failed)?;
    let mut blit: Option<BlitEncoder<'_>> = None;
    for entry in entries {
        let result = match entry {
            Entry::Pass(pass) => {
                blit = None;
                encode_pass(&commands, pass)
            }
            Entry::Work(Work::Stretch(src, dst, linear, boxes)) => {
                blit = None;
                meta::stretch(&commands, src, dst, *linear, boxes)
            }
            Entry::Work(work) => {
                if blit.is_none() {
                    blit = Some(safe_metal::blit::begin(&commands).map_err(failed)?);
                }
                match &blit {
                    Some(encoder) => copy(encoder, work).map_err(failed),
                    None => Ok(()),
                }
            }
        };
        if let Err(error) = result {
            tracing::warn!(target: "wiegui", %error, "OpenGL: a command was dropped");
        }
    }
    drop(blit);
    commands.add_completed_handler(completed);
    crate::gpu::stats::add_command_buffer();
    let _committed = commands.commit();
    Ok(())
}

fn copy(encoder: &BlitEncoder<'_>, work: &Work) -> safe_metal::Result<()> {
    match work {
        Work::Upload(rows, texture, region, aspect) => {
            let (buffer, offset) = (&rows.buffer, rows.offset);
            encoder.upload_plane(buffer, offset, rows.pitches, texture, region, *aspect)
        }
        Work::Download(texture, region, rows, aspect) => {
            let (buffer, offset) = (&rows.buffer, rows.offset);
            encoder.download_plane(texture, region, buffer, offset, rows.pitches, *aspect)
        }
        Work::CopyBuffer { src, dst, size } => {
            encoder.copy_buffer_to_buffer(&src.0, src.1, &dst.0, dst.1, *size)
        }
        Work::CopyTexture {
            src,
            region,
            dst,
            slice,
            mip,
            origin,
        } => encoder.copy_region(src, region, dst, *slice, *mip, *origin),
        Work::Mipmaps(texture) => encoder.generate_mipmaps(texture),
        Work::Stretch(..) => Ok(()),
    }
}

fn encode_pass(commands: &CommandBuffer, pass: &Pass) -> Result<(), String> {
    let target = &pass.target;
    let mut descriptor = RenderPassDescriptor::new();
    for (texture, load) in target.colors.iter().zip(&pass.colors) {
        let color = render::ColorAttachment::new(texture).with_load(*load);
        descriptor.push_color(color).map_err(failed)?;
    }
    if let Some(texture) = &target.depth_stencil {
        if texture.pixel_format().is_depth() {
            descriptor.set_depth(render::DepthAttachment::new(texture).with_load(pass.depth));
        }
        if texture.pixel_format().has_stencil() {
            let stencil = render::StencilAttachment::new(texture).with_load(pass.stencil);
            descriptor.set_stencil(stencil);
        }
    }
    let counted = pass.items.iter().filter(|item| match item {
        Item::Draw(draw) => draw.counter.is_some(),
        Item::Clear(_) => false,
    });
    let slots = u64::try_from(counted.count()).unwrap_or(0);
    let visibility = if slots == 0 {
        None
    } else {
        Some(Arc::new(new_buffer(slots.saturating_mul(8))?))
    };
    if let Some(visibility) = &visibility {
        descriptor.visibility_result_buffer(visibility);
    }
    let mut encoder = render::begin(commands, &descriptor).map_err(failed)?;
    let mut fixed: Option<Fixed> = None;
    let mut counter: Option<&Counter> = None;
    let mut slot = 0_u32;
    let mut problem = Ok(());
    for item in &pass.items {
        let done = match item {
            Item::Clear(clear) => {
                fixed = None;
                encode_clear(&mut encoder, target, clear)
            }
            Item::Draw(draw) => {
                if let Some(visibility) = &visibility {
                    let same = match (counter, &draw.counter) {
                        (Some(open), Some(wanted)) => Arc::ptr_eq(open, wanted),
                        (None, None) => true,
                        _ => false,
                    };
                    if !same {
                        counter = draw.counter.as_ref();
                        let mode = match counter {
                            Some(counter) => {
                                let place = (Arc::clone(visibility), u64::from(slot) * 8);
                                let places = counter.lock();
                                places.unwrap_or_else(PoisonError::into_inner).push(place);
                                VisibilityMode::Counting
                            }
                            None => VisibilityMode::Disabled,
                        };
                        let offset = if counter.is_some() { slot * 8 } else { 0 };
                        encoder
                            .set_visibility_result_mode(mode, offset)
                            .map_err(failed)?;
                        slot = slot.saturating_add(u32::from(counter.is_some()));
                    }
                }
                encode_draw(&mut encoder, draw, &mut fixed)
            }
        };
        if done.is_err() {
            problem = done;
        }
    }
    let stats = encoder.end();
    crate::gpu::stats::add_encoder(
        stats.draws.into(),
        stats.pipeline_switches.into(),
        stats.redundant_skipped.into(),
    );
    problem
}

fn encode_clear(
    encoder: &mut RenderEncoder<'_>,
    target: &Target,
    clear: &Clear,
) -> Result<(), String> {
    let (width, height) = (f64::from(target.width), f64::from(target.height));
    let [x, y, across, up] = clear.area;
    encoder
        .set_viewport(0.0, 0.0, width, height, 0.0, 1.0)
        .and_then(|()| encoder.set_scissor(x, y, across, up))
        .map_err(failed)?;
    match clear.what {
        Cleared::Color(index, value, mask) => {
            let mut bytes = [0_u8; 16];
            for (slot, word) in bytes.chunks_exact_mut(4).zip(value) {
                slot.copy_from_slice(&word.to_le_bytes());
            }
            meta::clear_color(encoder, &target.layout, index, &bytes, write_mask(mask))
        }
        Cleared::DepthStencil(aspects, depth, stencil, mask) => {
            meta::clear_depth_stencil(encoder, &target.layout, aspects, depth, stencil, mask)
        }
    }
}

fn encode_draw(
    encoder: &mut RenderEncoder<'_>,
    draw: &Draw,
    set: &mut Option<Fixed>,
) -> Result<(), String> {
    encoder.set_pipeline(&draw.pipeline).map_err(failed)?;
    if *set != Some(draw.fixed) {
        set_fixed(encoder, &draw.fixed)?;
        *set = Some(draw.fixed);
    }
    for (stage, slot, resource) in &draw.resources {
        bind(encoder, *stage == VERTEX, *slot, resource)?;
    }
    match &draw.indices {
        Some((buffer, offset, kind)) => encoder.draw_indexed_primitives_unscanned(
            draw.primitive,
            draw.count,
            *kind,
            buffer,
            *offset,
            draw.instances,
            draw.base_vertex,
            0,
        ),
        None => encoder.draw_primitives(draw.primitive, draw.first, draw.count, draw.instances, 0),
    }
    .map_err(failed)
}

fn set_fixed(encoder: &mut RenderEncoder<'_>, fixed: &Fixed) -> Result<(), String> {
    let [x, y, width, height, near, far] = fixed.viewport.map(f64::from);
    encoder
        .set_viewport(x, y, width, height, near, far)
        .map_err(failed)?;
    let [x, y, width, height] = fixed.scissor;
    encoder.set_scissor(x, y, width, height).map_err(failed)?;
    encoder.set_cull_mode(fixed.cull).map_err(failed)?;
    encoder
        .set_front_facing_winding(fixed.winding)
        .map_err(failed)?;
    encoder.set_triangle_fill_mode(fixed.fill).map_err(failed)?;
    encoder.set_depth_clamp(fixed.depth_clamp).map_err(failed)?;
    let state = meta::depth_state(fixed.depth)?;
    encoder.set_depth_stencil_state(&state).map_err(failed)?;
    let [front, back] = fixed
        .depth
        .stencil
        .map_or([0; 2], |faces| faces.map(|face| face.reference));
    encoder.set_stencil_reference(front, back).map_err(failed)?;
    let [units, factor] = fixed.bias;
    encoder.set_depth_bias(units, factor, 0.0).map_err(failed)?;
    encoder.set_blend_color(fixed.blend_color).map_err(failed)
}

/// What an unbound buffer reads as.
const ZEROS: [u8; 4096] = [0; 4096];

fn bind(
    encoder: &mut RenderEncoder<'_>,
    vertex: bool,
    slot: u32,
    resource: &Resource,
) -> Result<(), String> {
    let bytes = |encoder: &mut RenderEncoder<'_>, bytes: &[u8]| {
        if vertex {
            encoder.set_vertex_bytes(slot, bytes)
        } else {
            encoder.set_fragment_bytes(slot, bytes)
        }
    };
    let done = match resource {
        Resource::Buffer(buffer, offset) if vertex => {
            encoder.set_vertex_buffer(slot, buffer, *offset)
        }
        Resource::Buffer(buffer, offset) => encoder.set_fragment_buffer(slot, buffer, *offset),
        // More than Metal takes with the commands.
        Resource::Bytes(data) if data.len() > ZEROS.len() => {
            let buffer = transient(data)?;
            if vertex {
                encoder.set_vertex_buffer(slot, &buffer, 0)
            } else {
                encoder.set_fragment_buffer(slot, &buffer, 0)
            }
        }
        Resource::Bytes(data) => bytes(encoder, data),
        Resource::Value(words) if vertex => encoder.set_vertex_bytes(slot, words),
        Resource::Nothing | Resource::Value(_) => bytes(encoder, &ZEROS),
        Resource::Texture(texture) if vertex => encoder.set_vertex_texture(slot, texture),
        Resource::Texture(texture) => encoder.set_fragment_texture(slot, texture),
        Resource::Sampler(sampler) if vertex => encoder.set_vertex_sampler(slot, sampler),
        Resource::Sampler(sampler) => encoder.set_fragment_sampler(slot, sampler),
    };
    done.map_err(failed)
}

/// A buffer the host reads and writes too.
pub(super) fn new_buffer(size: u64) -> Result<Buffer, String> {
    let gpu = crate::gpu::shared_gpu().ok_or("no GPU")?;
    Buffer::new(gpu.device(), size.max(16), StorageMode::Shared).map_err(failed)
}

/// A buffer with `data` in it.
pub(super) fn transient(data: &[u8]) -> Result<Buffer, String> {
    let gpu = crate::gpu::shared_gpu().ok_or("no GPU")?;
    Buffer::with_data(gpu.device(), data, StorageMode::Shared).map_err(failed)
}
