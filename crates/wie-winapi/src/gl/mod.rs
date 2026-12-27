//! OpenGL 3.3 core on Metal.
//!
//! Only the contexts of `wglCreateContextAttribsARB` that ask for 3.0 or later
//! are here; the others keep the rasterizer of [`crate::opengl32`]. The shape of
//! it, from the guest down:
//!
//! - [`functions`] is the table of all names. A row leads to a handler of
//!   [`api`], [`images`], [`shaders`] or [`wgl`], which change the [`state`].
//! - [`glsl`] and [`program`] turn the shaders into Metal's language, by `naga`.
//! - [`draw`] makes a Metal draw of the state; [`encode`] records it with the
//!   copies and the clears, and hands them to the GPU together.
//!
//! Row 0 of every texture and target is OpenGL's bottom row, so only the picture
//! for the screen is turned over.
//!
//! Not there: geometry shaders, transform feedback, texture buffers, conditional
//! rendering and multisampling. The limits and the extensions say so.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Result;
use foldhash::HashMap;
use wie_cpu::CpuEngine;

use crate::guest_memory::{read_bytes, write_bytes};
use crate::win64_args::arg;
use crate::{GuestHeap, HandlerContext, WinApiHandlerResult};

mod api;
mod draw;
mod encode;
mod functions;
mod glsl;
mod images;
mod pixels;
mod program;
mod shaders;
mod state;
mod texture;
mod wgl;

pub(crate) use functions::DISPATCH;
pub(crate) use wgl::swap_buffers;

use state::{Context, LONGEST_WAIT, Objects};

const GL_TEXTURE_1D: u32 = 0x0DE0;
const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_TEXTURE_3D: u32 = 0x806F;
const GL_TEXTURE_RECTANGLE: u32 = 0x84F5;
const GL_TEXTURE_CUBE_MAP: u32 = 0x8513;
const GL_TEXTURE_1D_ARRAY: u32 = 0x8C18;
const GL_TEXTURE_2D_ARRAY: u32 = 0x8C1A;
const GL_TEXTURE_2D_MULTISAMPLE: u32 = 0x9100;

const GL_CULL_FACE: u32 = 0x0B44;
const GL_DEPTH_TEST: u32 = 0x0B71;
const GL_STENCIL_TEST: u32 = 0x0B90;
const GL_BLEND: u32 = 0x0BE2;
const GL_SCISSOR_TEST: u32 = 0x0C11;
const GL_DEPTH_CLAMP: u32 = 0x864F;
const GL_RASTERIZER_DISCARD: u32 = 0x8C89;
const GL_FRAMEBUFFER_SRGB: u32 = 0x8DB9;
const GL_PRIMITIVE_RESTART: u32 = 0x8F9D;

const GL_ARRAY_BUFFER: u32 = 0x8892;
const GL_ELEMENT_ARRAY_BUFFER: u32 = 0x8893;
const GL_TIME_ELAPSED: u32 = 0x88BF;

const EXTENSIONS: &[&str] = &[
    "GL_ARB_blend_func_extended",
    "GL_ARB_copy_buffer",
    "GL_ARB_depth_clamp",
    "GL_ARB_draw_elements_base_vertex",
    "GL_ARB_draw_instanced",
    "GL_ARB_explicit_attrib_location",
    "GL_ARB_framebuffer_object",
    "GL_ARB_framebuffer_sRGB",
    "GL_ARB_instanced_arrays",
    "GL_ARB_map_buffer_range",
    "GL_ARB_occlusion_query2",
    "GL_ARB_sampler_objects",
    "GL_ARB_sync",
    "GL_ARB_texture_compression_bptc",
    "GL_ARB_texture_compression_rgtc",
    "GL_ARB_texture_float",
    "GL_ARB_texture_non_power_of_two",
    "GL_ARB_texture_rg",
    "GL_ARB_texture_swizzle",
    "GL_ARB_timer_query",
    "GL_ARB_uniform_buffer_object",
    "GL_ARB_vertex_array_object",
    "GL_ARB_vertex_type_2_10_10_10_rev",
    "GL_EXT_texture_compression_s3tc",
    "GL_EXT_texture_filter_anisotropic",
    "GL_EXT_texture_sRGB",
];

/// A number no other context has; the old rasterizer counts from `0x6A00_0000`.
const FIRST_CONTEXT: u64 = 0x6B00_0000;

/// The contexts of a process.
#[derive(Debug, Default)]
pub(crate) struct GlState {
    contexts: HashMap<u64, Context>,
    groups: HashMap<u64, Objects>,
    /// The context of each thread.
    current: HashMap<u32, u64>,
    /// The texts the guest has a pointer to.
    strings: HashMap<String, u64>,
    made: u64,
}

impl GlState {
    /// Whether the thread draws with one of these contexts.
    fn is_current(&self, thread: u32) -> bool {
        self.current.contains_key(&thread)
    }
}

/// One call of an OpenGL function.
struct Call<'a> {
    engine: &'a mut dyn CpuEngine,
    heap: &'a Mutex<GuestHeap>,
    strings: &'a mut HashMap<String, u64>,
    context: &'a mut Context,
    objects: &'a mut Objects,
    name: &'static str,
}

/// What a row of the table does; the answer goes to the program.
type Handler = fn(&mut Call<'_>) -> Result<u64>;

impl<'a> Call<'a> {
    /// The call on the context of this thread, `None` when it has none.
    fn of(ctx: &'a mut HandlerContext<'_>, name: &'static str) -> Option<Self> {
        let thread = ctx.state.current_tid();
        let gl = ctx.state.gl();
        let context = gl.contexts.get_mut(gl.current.get(&thread)?)?;
        Some(Self {
            engine: &mut *ctx.engine,
            heap: &*ctx.heap,
            strings: &mut gl.strings,
            objects: gl.groups.get_mut(&context.group)?,
            context,
            name,
        })
    }
}

impl Call<'_> {
    fn ptr(&mut self, index: usize) -> Result<u64> {
        arg(self.engine, index)
    }

    /// The rest of a 32-bit argument's slot is undefined.
    fn u32(&mut self, index: usize) -> Result<u32> {
        Ok(u32::try_from(self.ptr(index)? & 0xFFFF_FFFF)?)
    }

    fn i32(&mut self, index: usize) -> Result<i32> {
        Ok(self.u32(index)?.cast_signed())
    }

    /// A `GLboolean`, which is one byte.
    fn flag(&mut self, index: usize) -> Result<bool> {
        Ok(self.ptr(index)? & 0xFF != 0)
    }

    /// The slot of a floating-point argument: the first four are in XMM
    /// registers.
    fn slot(&mut self, index: usize) -> Result<u64> {
        if index >= 4 {
            return self.ptr(index);
        }
        let context = self.engine.snapshot_thread_context();
        Ok(low(context.xmm.get(index).copied().unwrap_or(0)))
    }

    fn f64(&mut self, index: usize) -> Result<f64> {
        Ok(f64::from_bits(self.slot(index)?))
    }

    fn f32(&mut self, index: usize) -> Result<f32> {
        let [value] = self.floats(index)?;
        Ok(value)
    }

    fn floats<const N: usize>(&mut self, first: usize) -> Result<[f32; N]> {
        // The registers are read once for all of them.
        let context = (first < 4).then(|| self.engine.snapshot_thread_context());
        let mut values = [0.0; N];
        for (index, value) in (first..).zip(&mut values) {
            let slot = match context.as_ref().and_then(|context| context.xmm.get(index)) {
                Some(register) if index < 4 => low(*register),
                _ => self.ptr(index)?,
            };
            *value = f32::from_bits(u32::try_from(slot & 0xFFFF_FFFF)?);
        }
        Ok(values)
    }

    fn ints<const N: usize>(&mut self, first: usize) -> Result<[i32; N]> {
        let mut values = [0; N];
        for (index, value) in (first..).zip(&mut values) {
            *value = self.i32(index)?;
        }
        Ok(values)
    }

    fn read(&mut self, address: u64, length: u64) -> Result<Vec<u8>> {
        // A size no program means; it would only exhaust the host.
        anyhow::ensure!(length <= 1 << 32, "{} reads {length} bytes", self.name);
        let mut bytes = vec![0_u8; usize::try_from(length)?];
        if !bytes.is_empty() {
            read_bytes(self.engine, address, &mut bytes)?;
        }
        Ok(bytes)
    }

    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        write_bytes(self.engine, address, bytes)
    }

    fn words(&mut self, address: u64, count: u64) -> Result<Vec<u32>> {
        let bytes = self.read(address, count.saturating_mul(4))?;
        let words = bytes
            .chunks_exact(4)
            .map(|word| word.try_into().map(u32::from_le_bytes));
        Ok(words.collect::<Result<_, _>>()?)
    }

    fn engine_words<const N: usize>(&mut self, address: u64) -> Result<[u32; N]> {
        let mut words = [0; N];
        let given = self.words(address, u64::try_from(N)?)?;
        words.copy_from_slice(&given);
        Ok(words)
    }

    fn write_words(&mut self, address: u64, words: &[u32]) -> Result<()> {
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        self.write(address, &bytes)
    }

    /// Memory of the program, 0 when there is none left.
    fn allocate(&mut self, size: u64) -> Result<u64> {
        let mut heap = self.heap.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(heap.alloc_coherent(self.engine, size.max(1)))
    }

    fn free(&mut self, address: u64) -> Result<()> {
        let mut heap = self.heap.lock().unwrap_or_else(PoisonError::into_inner);
        let _known = heap.free_coherent(self.engine, address);
        Ok(())
    }

    /// A text the program may keep the pointer of.
    fn string(&mut self, text: &str) -> Result<u64> {
        if let Some(known) = self.strings.get(text) {
            return Ok(*known);
        }
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        let address = self.allocate(u64::try_from(bytes.len())?)?;
        if address != 0 {
            self.write(address, &bytes)?;
            let _new = self.strings.insert(text.to_owned(), address);
        }
        Ok(address)
    }
}

/// The low half of a register.
fn low(register: u128) -> u64 {
    u64::try_from(register & u128::from(u64::MAX)).unwrap_or(0)
}

/// End a call with what `handler` answers, or with 0 without a context.
fn run(
    ctx: &mut HandlerContext<'_>,
    name: &'static str,
    handler: impl FnOnce(&mut Call<'_>) -> Result<u64>,
) -> Result<WinApiHandlerResult> {
    let answer = match Call::of(ctx, name) {
        Some(mut call) => handler(&mut call)?,
        None => 0,
    };
    ctx.finish(answer)
}

/// Lead a call to `handler` when the thread's context is one of these, and to
/// the old rasterizer when it is not.
fn route(
    ctx: &mut HandlerContext<'_>,
    name: &'static str,
    handler: impl FnOnce(&mut HandlerContext<'_>) -> Result<WinApiHandlerResult>,
) -> Result<WinApiHandlerResult> {
    let thread = ctx.state.current_tid();
    if ctx.state.gl().is_current(thread) {
        return handler(ctx);
    }
    match crate::opengl32::dispatch_opengl32(ctx, name)? {
        Some(result) => Ok(result),
        None => ctx.finish(0),
    }
}

/// Submit what is recorded, wait until the GPU is done with `serial`, or with
/// all of it, and end the call with `finish`. Other threads go on meanwhile.
fn after_gpu(
    ctx: &mut HandlerContext<'_>,
    serial: Option<u64>,
    finish: impl FnOnce(&mut HandlerContext<'_>, bool) -> Result<WinApiHandlerResult> + 'static,
) -> Result<WinApiHandlerResult> {
    after_gpu_within(ctx, serial, LONGEST_WAIT, finish)
}

fn after_gpu_within(
    ctx: &mut HandlerContext<'_>,
    serial: Option<u64>,
    limit: Duration,
    finish: impl FnOnce(&mut HandlerContext<'_>, bool) -> Result<WinApiHandlerResult> + 'static,
) -> Result<WinApiHandlerResult> {
    let Some(call) = Call::of(ctx, "") else {
        return ctx.finish(0);
    };
    let recorder = &mut call.objects.recorder;
    let last = recorder.flush();
    let serial = serial.unwrap_or(last);
    let busy = recorder.is_busy(serial);
    let progress = Arc::clone(&recorder.progress);
    if !busy {
        return finish(ctx, true);
    }
    ctx.unlocked(move |_| progress.wait(serial, limit), finish)
}
