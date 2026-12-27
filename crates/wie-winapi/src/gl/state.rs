//! What a context holds, and what the contexts of one group share.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use safe_metal::blit::{Aspect, TextureRegion};
use safe_metal::buffer::Buffer as MetalBuffer;
use safe_metal::sampler::SamplerState;
use safe_metal::texture::{PixelFormat, Texture as MetalTexture, TextureDescriptor};

use super::encode::{Counter, Recorder, Rows, Target, Work, new_buffer, transient};
use super::pixels::{Base, Format, Store};
use super::program::{Bindings, DRAW_BUFFERS, Linked, Shader};
use super::texture::{Params, Texture};
use crate::gpu::RenderTarget;

/// How long a call waits for the GPU before it goes on without it.
pub(super) const LONGEST_WAIT: Duration = Duration::from_secs(10);

pub(super) const INVALID_ENUM: u32 = 0x0500;
pub(super) const INVALID_VALUE: u32 = 0x0501;
pub(super) const INVALID_OPERATION: u32 = 0x0502;
pub(super) const OUT_OF_MEMORY: u32 = 0x0505;
pub(super) const INVALID_FRAMEBUFFER_OPERATION: u32 = 0x0506;

/// `GL_MAX_COMBINED_TEXTURE_IMAGE_UNITS`; a stage has 16 samplers.
pub(super) const UNITS: usize = 48;
/// `GL_MAX_UNIFORM_BUFFER_BINDINGS`.
pub(super) const UNIFORM_BINDINGS: usize = 36;

// ── Buffers ────────────────────────────────────────────────────────────────

/// A buffer object.
#[derive(Debug, Default)]
pub(super) struct Buffer {
    pub(super) size: u64,
    pub(super) usage: u32,
    pub(super) data: Option<Arc<MetalBuffer>>,
    /// The last submission that reads or writes it.
    used: u64,
    /// The last one that writes it.
    written: u64,
    /// Memory of the program that stands for the mapped range, and its size.
    pub(super) block: (u64, u64),
    pub(super) mapped: Option<Mapping>,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Mapping {
    pub(super) offset: u64,
    pub(super) length: u64,
    pub(super) access: u32,
}

/// Up to this size a buffer in use is copied to change part of it, so that the
/// pass that is being recorded goes on.
const COPIED_WHOLE: u64 = 0x1_0000;

// ── Programs ───────────────────────────────────────────────────────────────

#[derive(Debug, Default)]
pub(super) struct ShaderObject {
    pub(super) kind: u32,
    pub(super) source: String,
    pub(super) compiled: Option<Arc<Shader>>,
    pub(super) log: String,
    /// Deleted, but a program still has it.
    pub(super) doomed: bool,
}

#[derive(Debug, Default)]
pub(super) struct ProgramObject {
    pub(super) shaders: Vec<u32>,
    pub(super) bindings: Bindings,
    pub(super) linked: Option<Linked>,
    pub(super) log: String,
    /// Deleted, but still in use.
    pub(super) doomed: bool,
}

// ── Shared objects ─────────────────────────────────────────────────────────

/// The objects of a group of contexts, and their commands: one context can use
/// at once what another one changed, so the order is one for all.
#[derive(Debug, Default)]
pub(super) struct Objects {
    pub(super) recorder: Recorder,
    last_name: u32,
    pub(super) buffers: HashMap<u32, Buffer>,
    pub(super) textures: HashMap<u32, Texture>,
    pub(super) renderbuffers: HashMap<u32, Texture>,
    pub(super) samplers: HashMap<u32, Params>,
    pub(super) shaders: HashMap<u32, ShaderObject>,
    pub(super) programs: HashMap<u32, ProgramObject>,
    /// The submission each fence waits for.
    pub(super) fences: HashMap<u32, u64>,
    pub(super) sampler_states: HashMap<(Params, bool), Arc<SamplerState>>,
    /// What a sampler reads when its unit has no complete texture.
    pub(super) black: HashMap<u32, Arc<MetalTexture>>,
}

impl Objects {
    /// A name no object has. One count does for every kind.
    pub(super) fn name(&mut self) -> u32 {
        self.last_name = self.last_name.wrapping_add(1).max(1);
        self.last_name
    }

    /// The Metal buffer for a command that is about to be recorded.
    pub(super) fn use_buffer(&mut self, name: u32) -> Option<Arc<MetalBuffer>> {
        let serial = self.recorder.serial();
        let buffer = self.buffers.get_mut(&name)?;
        buffer.used = serial;
        buffer.data.clone()
    }

    /// `glBufferData`: a new content, which does not disturb what is recorded.
    pub(super) fn define_buffer(&mut self, name: u32, size: u64, data: Option<&[u8]>) -> bool {
        let Some(buffer) = self.buffers.get_mut(&name) else {
            return false;
        };
        let reused = buffer.size == size && !self.recorder.is_busy(buffer.used);
        if buffer.data.is_none() || !reused {
            match new_buffer(size) {
                Ok(made) => buffer.data = Some(Arc::new(made)),
                Err(error) => {
                    tracing::warn!(target: "wiegui", %error, size, "OpenGL: no buffer");
                    return false;
                }
            }
            (buffer.used, buffer.written) = (0, 0);
        }
        buffer.size = size;
        buffer.mapped = None;
        if let (Some(data), Some(bytes)) = (&buffer.data, data) {
            return data.write_bytes(0, bytes).is_ok();
        }
        true
    }

    /// Write part of a buffer, after the commands recorded so far and before the
    /// ones to come. `racing` is for a program that said nothing reads the range.
    pub(super) fn write_buffer(
        &mut self,
        name: u32,
        offset: u64,
        bytes: &[u8],
        racing: bool,
    ) -> bool {
        let Some(buffer) = self.buffers.get_mut(&name) else {
            return false;
        };
        let length = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let fits = offset
            .checked_add(length)
            .is_some_and(|end| end <= buffer.size);
        let Some(data) = buffer.data.clone().filter(|_| fits) else {
            return false;
        };
        if bytes.is_empty() {
            return true;
        }
        if racing || !self.recorder.is_busy(buffer.used) {
            return data.write_bytes(offset, bytes).is_ok();
        }
        let copied = buffer.size <= COPIED_WHOLE && !self.recorder.is_busy(buffer.written);
        if length == buffer.size || copied {
            let mut all = vec![0_u8; usize::try_from(buffer.size).unwrap_or(0)];
            let start = usize::try_from(offset).unwrap_or(0);
            if data.read_bytes(0, &mut all).is_err() {
                return false;
            }
            if let Some(part) = all.get_mut(start..start.saturating_add(bytes.len())) {
                part.copy_from_slice(bytes);
            }
            let Ok(made) = transient(&all) else {
                return false;
            };
            buffer.data = Some(Arc::new(made));
            buffer.used = 0;
            return true;
        }
        let Ok(staging) = transient(bytes) else {
            return false;
        };
        buffer.used = self.recorder.serial();
        buffer.written = buffer.used;
        self.recorder.work(Work::CopyBuffer {
            src: (Arc::new(staging), 0),
            dst: (data, offset),
            size: length,
        });
        true
    }

    /// Copy between two buffers on the GPU.
    pub(super) fn copy_buffer(&mut self, src: (u32, u64), dst: (u32, u64), size: u64) -> bool {
        let fits = |objects: &Self, (name, offset): (u32, u64)| {
            let size_of = objects.buffers.get(&name).map_or(0, |buffer| buffer.size);
            offset.checked_add(size).is_some_and(|end| end <= size_of)
        };
        if !fits(self, src) || !fits(self, dst) {
            return false;
        }
        let (Some(from), Some(to)) = (self.use_buffer(src.0), self.use_buffer(dst.0)) else {
            return false;
        };
        if size == 0 {
            return true;
        }
        let serial = self.recorder.serial();
        if let Some(buffer) = self.buffers.get_mut(&dst.0) {
            buffer.written = serial;
        }
        self.recorder.work(Work::CopyBuffer {
            src: (from, src.1),
            dst: (to, dst.1),
            size,
        });
        true
    }

    /// Part of a buffer, as the commands so far leave it.
    // shortcut: when the GPU writes the buffer this waits with the state locked,
    // wait outside once a program reads such buffers every frame.
    pub(super) fn read_buffer(&mut self, name: u32, offset: u64, length: u64) -> Option<Vec<u8>> {
        let written = self.buffers.get(&name)?.written;
        if self.recorder.is_busy(written) {
            let serial = self.recorder.flush();
            let _done = self.recorder.progress.wait(serial, LONGEST_WAIT);
        }
        let buffer = self.buffers.get(&name)?;
        if offset.checked_add(length)? > buffer.size {
            return None;
        }
        let mut bytes = vec![0_u8; usize::try_from(length).ok()?];
        buffer.data.as_ref()?.read_bytes(offset, &mut bytes).ok()?;
        Some(bytes)
    }

    /// Record the upload of rows without gaps to one level, `layered` when each
    /// image is a layer and not a depth plane.
    pub(super) fn upload(
        &mut self,
        texture: &Arc<MetalTexture>,
        level: u32,
        (origin, size): ([u32; 3], [u32; 3]),
        layered: bool,
        (bytes, aspect): (&[u8], Aspect),
    ) {
        if size.contains(&0) || bytes.is_empty() {
            return;
        }
        let Ok(buffer) = transient(bytes) else {
            return;
        };
        let images = u64::from(size[2]);
        let pixel = match aspect {
            Aspect::Whole => texture.pixel_format(),
            Aspect::Depth => PixelFormat::Depth32Float,
            Aspect::Stencil => PixelFormat::Stencil8,
        };
        let row = u64::from(pixel.min_bytes_per_row(size[0]));
        let image = row.saturating_mul(u64::from(pixel.row_count(size[1])));
        let buffer = Arc::new(buffer);
        let [x, y, z] = origin;
        for index in 0..if layered { images } else { 1 } {
            let slice = z.saturating_add(u32::try_from(index).unwrap_or(0));
            let region = TextureRegion {
                slice: if layered { slice } else { 0 },
                mip: level,
                origin: [x, y, if layered { 0 } else { z }],
                size: [size[0], size[1], if layered { 1 } else { size[2] }],
            };
            let rows = Rows {
                buffer: Arc::clone(&buffer),
                offset: image.saturating_mul(index),
                pitches: (row, image),
            };
            let texture = Arc::clone(texture);
            self.recorder
                .work(Work::Upload(rows, texture, region, aspect));
        }
    }

    /// Drop a shader that was deleted once no program has it.
    pub(super) fn release_shader(&mut self, name: u32) {
        let attached = self
            .programs
            .values()
            .any(|program| program.shaders.contains(&name));
        if !attached && self.shaders.get(&name).is_some_and(|shader| shader.doomed) {
            let _shader = self.shaders.remove(&name);
        }
    }

    pub(super) fn delete_program(&mut self, name: u32) {
        if let Some(program) = self.programs.remove(&name) {
            for shader in program.shaders {
                self.release_shader(shader);
            }
        }
    }
}

// ── Vertex arrays ──────────────────────────────────────────────────────────

/// One attribute of a vertex array.
#[derive(Debug, Clone, Copy)]
pub(super) struct Attribute {
    pub(super) enabled: bool,
    pub(super) size: usize,
    /// `size` was `GL_BGRA`.
    pub(super) swapped: bool,
    pub(super) kind: u32,
    pub(super) normalized: bool,
    /// Set by `glVertexAttribIPointer`.
    pub(super) integer: bool,
    pub(super) stride: u32,
    pub(super) offset: u64,
    pub(super) buffer: u32,
    pub(super) divisor: u32,
}

impl Default for Attribute {
    fn default() -> Self {
        Self {
            enabled: false,
            size: 4,
            swapped: false,
            kind: 0x1406,
            normalized: false,
            integer: false,
            stride: 0,
            offset: 0,
            buffer: 0,
            divisor: 0,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct VertexArray {
    pub(super) attributes: [Attribute; 16],
    pub(super) elements: u32,
}

// ── Framebuffers ───────────────────────────────────────────────────────────

/// What is attached to one point of a framebuffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Attachment {
    #[default]
    None,
    Texture {
        name: u32,
        level: u32,
        layer: u32,
    },
    Renderbuffer(u32),
}

#[derive(Debug, Default)]
pub(super) struct Framebuffer {
    pub(super) colors: [Attachment; 8],
    pub(super) depth: Attachment,
    pub(super) stencil: Attachment,
    /// The attachment each output of the shader goes to.
    pub(super) draws: Vec<Option<usize>>,
    pub(super) reads: Option<usize>,
    /// The last target, which stays the same as long as its textures do: that
    /// keeps draws in one pass.
    target: Option<Arc<Target>>,
}

impl Framebuffer {
    /// A new one: it draws to the first colour and reads from there.
    pub(super) fn on_first_color() -> Self {
        Self {
            draws: vec![Some(0)],
            reads: Some(0),
            ..Self::default()
        }
    }
}

/// The colour and the depth of a window.
#[derive(Debug)]
pub(super) struct Surface {
    pub(super) color: Arc<MetalTexture>,
    pub(super) depth: Arc<MetalTexture>,
    pub(super) target: Arc<Target>,
    /// The picture the right way up for the screen.
    pub(super) shown: Arc<MetalTexture>,
    pub(super) screen: Arc<RenderTarget>,
}

/// How the colour of a window is stored.
pub(super) const WINDOW_COLOR: Format = Format {
    internal: 0x8058,
    pixel: PixelFormat::Bgra8Unorm,
    base: Base::Rgba,
};
const WINDOW_DEPTH: Format = Format {
    internal: 0x88F0,
    pixel: PixelFormat::Depth32FloatStencil8,
    base: Base::DepthStencil,
};

impl Surface {
    pub(super) fn new(width: u32, height: u32) -> Result<Self, String> {
        let texture = |format: Format| {
            let shape = TextureDescriptor::new(width, height, format.pixel);
            let made = super::texture::create(format, &shape);
            made.map(Arc::new).map_err(|error| error.to_string())
        };
        let (color, depth) = (texture(WINDOW_COLOR)?, texture(WINDOW_DEPTH)?);
        let target = Target::new(vec![Arc::clone(&color)], Some(Arc::clone(&depth)));
        let gpu = crate::gpu::shared_gpu().ok_or("no GPU")?;
        Ok(Self {
            target: Arc::new(target.ok_or("no size")?),
            shown: texture(WINDOW_COLOR)?,
            screen: Arc::new(RenderTarget::new(gpu, width, height)?),
            color,
            depth,
        })
    }
}

/// One level and layer to read from, and how it is stored.
#[derive(Debug, Clone)]
pub(super) struct Source {
    pub(super) texture: Arc<MetalTexture>,
    pub(super) format: Format,
}

// ── Queries ────────────────────────────────────────────────────────────────

#[derive(Debug, Default)]
pub(super) struct Query {
    pub(super) target: u32,
    pub(super) counter: Counter,
    /// The submission its last draw is in.
    pub(super) serial: u64,
    pub(super) started: Option<Instant>,
    /// Known without the GPU.
    pub(super) value: Option<u64>,
}

impl Query {
    /// What the GPU counted. Only once `serial` is done.
    pub(super) fn result(&self) -> u64 {
        if let Some(value) = self.value {
            return value;
        }
        let places = self.counter.lock();
        let places = places.unwrap_or_else(std::sync::PoisonError::into_inner);
        let counts = places.iter().map(|(buffer, offset)| {
            let mut count = [0_u64; 1];
            buffer.read(*offset, &mut count).map_or(0, |()| count[0])
        });
        let total = counts.fold(0, u64::saturating_add);
        // `GL_SAMPLES_PASSED`; the others only say whether there were any.
        if self.target == 0x8914 {
            total
        } else {
            total.min(1)
        }
    }
}

// ── Context ────────────────────────────────────────────────────────────────

/// One stencil face, as OpenGL has it.
#[derive(Debug, Clone, Copy)]
pub(super) struct StencilSide {
    pub(super) compare: u32,
    pub(super) reference: i32,
    pub(super) compare_mask: u32,
    pub(super) write_mask: u32,
    /// Stencil fails, depth fails, both pass.
    pub(super) operations: [u32; 3],
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Unit {
    /// The texture of each of the [`TARGETS`].
    pub(super) textures: [u32; TARGETS.len()],
    pub(super) sampler: u32,
}

/// The texture targets that can be bound.
pub(super) const TARGETS: [u32; 7] = [
    super::GL_TEXTURE_2D,
    super::GL_TEXTURE_3D,
    super::GL_TEXTURE_CUBE_MAP,
    super::GL_TEXTURE_2D_ARRAY,
    super::GL_TEXTURE_1D,
    super::GL_TEXTURE_1D_ARRAY,
    super::GL_TEXTURE_RECTANGLE,
];

pub(super) fn target_index(target: u32) -> Option<usize> {
    TARGETS.iter().position(|known| *known == target)
}

/// The state of one context.
#[derive(Debug)]
pub(super) struct Context {
    pub(super) group: u64,
    pub(super) window: u64,
    pub(super) dc: u64,
    pub(super) error: u32,
    pub(super) surface: Option<Surface>,
    /// Nothing was drawn to the window since its last picture.
    pub(super) fresh: bool,
    pub(super) interval: i32,

    pub(super) enabled: HashSet<u32>,
    pub(super) clear_color: [f32; 4],
    pub(super) clear_depth: f32,
    pub(super) clear_stencil: i32,
    pub(super) viewport: [f32; 4],
    pub(super) depth_range: [f32; 2],
    pub(super) scissor: [i32; 4],
    /// One bit for each colour.
    pub(super) blended: u32,
    /// The operation and the two factors for the colour, then for alpha.
    pub(super) blend: [[u32; 6]; 8],
    pub(super) blend_color: [f32; 4],
    pub(super) color_mask: [u8; 8],
    pub(super) depth_compare: u32,
    pub(super) depth_write: bool,
    pub(super) stencil: [StencilSide; 2],
    pub(super) cull: u32,
    pub(super) front: u32,
    pub(super) polygon_mode: u32,
    /// Units, then factor.
    pub(super) polygon_offset: [f32; 2],
    pub(super) restart_index: u32,
    pub(super) provoking_first: bool,
    pub(super) line_width: f32,
    pub(super) pack: Store,
    pub(super) unpack: Store,

    pub(super) active_unit: usize,
    pub(super) units: Vec<Unit>,
    /// The buffer of each target but the element one, which is the array's.
    pub(super) buffers: HashMap<u32, u32>,
    /// Name, offset and size; a size of 0 is all of it.
    pub(super) uniform_buffers: Vec<(u32, u64, u64)>,
    pub(super) vertex_array: u32,
    pub(super) vertex_arrays: HashMap<u32, VertexArray>,
    /// The value of each attribute that has no array.
    pub(super) attributes: [[u32; 4]; 16],
    pub(super) framebuffers: HashMap<u32, Framebuffer>,
    pub(super) draw_framebuffer: u32,
    pub(super) read_framebuffer: u32,
    pub(super) renderbuffer: u32,
    pub(super) program: u32,
    pub(super) queries: HashMap<u32, Query>,
    /// The query that counts samples now.
    pub(super) counting: Option<u32>,
}

impl Context {
    pub(super) fn new(group: u64) -> Self {
        let side = StencilSide {
            compare: 0x0207,
            reference: 0,
            compare_mask: u32::MAX,
            write_mask: u32::MAX,
            operations: [0x1E00; 3],
        };
        Self {
            group,
            window: 0,
            dc: 0,
            error: 0,
            surface: None,
            fresh: true,
            interval: 1,
            // Dithering and multisampling are on from the start.
            enabled: HashSet::from([0x0BD0, 0x809D]),
            clear_color: [0.0; 4],
            clear_depth: 1.0,
            clear_stencil: 0,
            viewport: [0.0; 4],
            depth_range: [0.0, 1.0],
            scissor: [0; 4],
            blended: 0,
            blend: [[0x8006, 1, 0, 0x8006, 1, 0]; 8],
            blend_color: [0.0; 4],
            color_mask: [0xF; 8],
            depth_compare: 0x0201,
            depth_write: true,
            stencil: [side; 2],
            cull: 0x0405,
            front: 0x0901,
            polygon_mode: 0x1B02,
            polygon_offset: [0.0; 2],
            restart_index: 0,
            provoking_first: false,
            line_width: 1.0,
            pack: Store::default(),
            unpack: Store::default(),
            active_unit: 0,
            units: vec![Unit::default(); UNITS],
            buffers: HashMap::new(),
            uniform_buffers: vec![(0, 0, 0); UNIFORM_BINDINGS],
            vertex_array: 0,
            vertex_arrays: HashMap::from([(0, VertexArray::default())]),
            attributes: [[0, 0, 0, 1.0_f32.to_bits()]; 16],
            framebuffers: HashMap::new(),
            draw_framebuffer: 0,
            read_framebuffer: 0,
            renderbuffer: 0,
            program: 0,
            queries: HashMap::new(),
            counting: None,
        }
    }

    /// Note an error; the first one stays until it is asked for.
    pub(super) fn fail(&mut self, error: u32) {
        if self.error == 0 {
            self.error = error;
            tracing::debug!(target: "wiegui", error = format_args!("{error:#x}"), "OpenGL error");
        }
    }

    #[expect(
        clippy::cast_precision_loss,
        clippy::as_conversions,
        reason = "a viewport is far below 2^24"
    )]
    pub(super) fn set_viewport(&mut self, x: i32, y: i32, width: i32, height: i32) {
        self.viewport = [x, y, width, height].map(|value| value as f32);
    }

    pub(super) fn array(&mut self) -> &mut VertexArray {
        self.vertex_arrays.entry(self.vertex_array).or_default()
    }

    /// The buffer bound to a target.
    pub(super) fn bound_buffer(&self, target: u32) -> u32 {
        if target == super::GL_ELEMENT_ARRAY_BUFFER {
            let array = self.vertex_arrays.get(&self.vertex_array);
            return array.map_or(0, |array| array.elements);
        }
        self.buffers.get(&target).copied().unwrap_or(0)
    }

    /// The texture bound to a target of the active unit.
    pub(super) fn bound_texture(&self, target: u32) -> u32 {
        let unit = self.units.get(self.active_unit);
        let name = target_index(target).and_then(|index| unit?.textures.get(index));
        name.copied().unwrap_or(0)
    }

    /// Where draws go, `None` when the framebuffer is not complete.
    pub(super) fn target(&mut self, objects: &mut Objects) -> Option<Arc<Target>> {
        if self.draw_framebuffer == 0 {
            self.fresh = false;
            return Some(Arc::clone(&self.surface.as_ref()?.target));
        }
        let srgb = self.enabled.contains(&super::GL_FRAMEBUFFER_SRGB);
        let framebuffer = self.framebuffers.get_mut(&self.draw_framebuffer)?;
        let mut colors = Vec::with_capacity(DRAW_BUFFERS as usize);
        for draw in &framebuffer.draws {
            // shortcut: outputs after one that goes nowhere go nowhere too, give
            // `Target` holes once a program draws to the second colour alone.
            let Some(attachment) = draw.and_then(|index| framebuffer.colors.get(index)) else {
                break;
            };
            if *attachment == Attachment::None {
                break;
            }
            colors.push(attached(objects, *attachment, srgb)?.texture);
        }
        let depth = if framebuffer.depth == Attachment::None {
            framebuffer.stencil
        } else {
            framebuffer.depth
        };
        let depth = match depth {
            Attachment::None => None,
            attachment => Some(attached(objects, attachment, false)?.texture),
        };
        if let Some(known) = &framebuffer.target
            && known.colors.len() == colors.len()
            && known
                .colors
                .iter()
                .zip(&colors)
                .all(|(a, b)| Arc::ptr_eq(a, b))
            && match (&known.depth_stencil, &depth) {
                (Some(known), Some(depth)) => Arc::ptr_eq(known, depth),
                (None, None) => true,
                _ => false,
            }
        {
            return Some(Arc::clone(known));
        }
        framebuffer.target = Some(Arc::new(Target::new(colors, depth)?));
        framebuffer.target.clone()
    }

    /// The colour, or the depth, that reads come from.
    pub(super) fn source(&self, objects: &mut Objects, depth: bool) -> Option<Source> {
        if self.read_framebuffer == 0 {
            let surface = self.surface.as_ref()?;
            let (texture, format) = if depth {
                (&surface.depth, WINDOW_DEPTH)
            } else {
                (&surface.color, WINDOW_COLOR)
            };
            return Some(Source {
                texture: Arc::clone(texture),
                format,
            });
        }
        let framebuffer = self.framebuffers.get(&self.read_framebuffer)?;
        let attachment = if !depth {
            *framebuffer.colors.get(framebuffer.reads?)?
        } else if framebuffer.depth == Attachment::None {
            framebuffer.stencil
        } else {
            framebuffer.depth
        };
        attached(objects, attachment, false)
    }

    /// The part of a target that the scissor leaves, `None` when it is empty.
    pub(super) fn visible(&self, width: u32, height: u32) -> Option<[u32; 4]> {
        let limit = [width, height];
        if !self.enabled.contains(&super::GL_SCISSOR_TEST) {
            return Some([0, 0, width, height]);
        }
        let [x, y, across, up] = self.scissor;
        let mut area = [0; 4];
        for (axis, (origin, size)) in [(x, across), (y, up)].into_iter().enumerate() {
            let most = i64::from(limit[axis]);
            let start = i64::from(origin).clamp(0, most);
            let end = (i64::from(origin) + i64::from(size)).clamp(start, most);
            area[axis] = u32::try_from(start).ok()?;
            area[axis + 2] = u32::try_from(end - start).ok()?;
        }
        (area[2] > 0 && area[3] > 0).then_some(area)
    }
}

/// The texture of an attachment, as one level and layer.
fn attached(objects: &mut Objects, attachment: Attachment, srgb: bool) -> Option<Source> {
    let (texture, level, layer) = match attachment {
        Attachment::None => return None,
        Attachment::Texture { name, level, layer } => {
            (objects.textures.get_mut(&name)?, level, layer)
        }
        Attachment::Renderbuffer(name) => (objects.renderbuffers.get_mut(&name)?, 0, 0),
    };
    Some(Source {
        texture: texture.attachment(level, layer, srgb)?,
        format: texture.format?,
    })
}
