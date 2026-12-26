//! The GPU a guest renderer draws into: one process-wide Metal device, the
//! offscreen render targets that stand in for guest backbuffers, and the
//! counters the runtime profile reports.
//!
//! # Why the device lives here
//!
//! Two consumers need the same `MTLDevice`: the guest renderers (D3D9 now,
//! OpenGL later) and the host presenter that puts their output on screen. A
//! device per side would mean two command queues and a readback between them,
//! so the device lives at the bottom of the stack, in the crate that runs guest
//! code, and the presenter only ever handles an `IOSurface` the device already
//! wrote.
//!
//! **It is created lazily and only by a guest that uses it.** Nothing on the
//! GDI/blit path calls [`shared_gpu`], so a GDI-only guest (notepad, `gui_blit`)
//! never creates a Metal device and its footprint is unchanged; the first
//! `WIE_D3D9=gpu` `Clear`, or the first draw, pays for it.
//!
//! # The render target
//!
//! [`RenderTarget`] is three `Bgra8Unorm` textures in rotation, each backed by
//! an `IOSurface`, at the guest's own render size (the D3D9 backbuffer, so
//! `WIE_D3D9_SCALE` applies exactly as it does on the CPU path). A renderer
//! clears and draws into the frame's surface; the frame it publishes carries the
//! target ([`crate::present::SurfaceFrame::gpu`]), so the host presenter sets
//! the finished `IOSurface` as its layer's contents with no CPU copy at all.
//! Consumers that genuinely need bytes — the frame-capture hash, the
//! `--screenshot` writer, a device falling back to the CPU renderer — call
//! [`crate::present::SurfaceFrame::cpu_pixels`], which reads the surface back
//! once per frame ([`RenderTarget::readback`] caches it).
//!
//! The format is `Bgra8Unorm` for the reason the layer presenter's own surfaces
//! are: a 0RGB `u32` frame's little-endian bytes are `B,G,R,0`, so the CPU
//! paths' encoding and this target's texels are the same bytes, and a readback
//! is `word & 0x00FF_FFFF`.
//!
//! Each surface also owns a `Depth32Float` depth buffer: private storage, never
//! read by a consumer, present on every pass so every pipeline has a depth
//! format to be validated against, and initialised to `1.0` by the frame's
//! first clear. D3D9's "no depth surface" is a *state* fact (compare `Always`,
//! write off), not an attachment fact.
//!
//! # No `unsafe` here
//!
//! Every Metal call goes through `safe-metal`, which validates its arguments and
//! owns the `unsafe` blocks. This module holds no `unsafe` at all, which is the
//! rule the whole GPU path follows: if something is missing, it is added to
//! `safe-metal` with the same safety model rather than worked around here.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

pub(crate) mod d3d9;
/// DXBC/DXIL shader front ends and their Metal shading language translation
/// (`CreateVertexShader`/`CreatePixelShader`/`CreateComputeShader`). Pure Rust
/// and target-independent: it produces source, it never talks to Metal.
pub(crate) mod libraries;
pub(crate) mod shader;
mod solid;
mod target;

pub use safe_metal::iosurface::IoSurface;
pub use target::{RenderTarget, SURFACE_COUNT, TARGET_FORMAT};

use safe_metal::command::CommandQueue;
use safe_metal::device::Device;

/// How many frames one command buffer may cover, and therefore how many render
/// surfaces are in rotation: a surface is only handed out again once the frame
/// that used it has finished on the GPU.
pub const FRAMES_IN_FLIGHT: usize = SURFACE_COUNT;

/// The process's one GPU device.
///
/// The `MTLDevice` and its single `MTLCommandQueue`, plus the device-level
/// objects every guest renderer shares. Deliberately holds no per-renderer
/// state: pipelines and caches belong to the renderer that compiles them.
pub struct GpuDevice {
    device: Device,
    queue: CommandQueue,
    /// `maxThreadsPerThreadgroup`-independent 2D texture limit — a render target
    /// larger than this cannot be created, and the renderer refuses a texture
    /// past it instead of letting Metal's validation abort.
    max_texture_size_2d: u32,
}

impl GpuDevice {
    /// Open the system's default Metal device and its command queue.
    ///
    /// # Errors
    ///
    /// No Metal device on this host (the normal outcome of a build that cannot
    /// reach Metal), or the queue could not be created. [`shared_gpu`] caches
    /// the failure, so the CPU path is taken once and the request is not repaid
    /// per frame.
    fn new() -> Result<Arc<Self>, String> {
        let device = Device::system_default().map_err(|error| format!("Metal device: {error}"))?;
        let queue = device
            .new_command_queue()
            .map_err(|error| format!("Metal command queue: {error}"))?;
        let max_texture_size_2d = device.max_texture_size_2d();
        tracing::info!(
            target: "wiegui",
            name = %device.name(),
            max_texture_size_2d,
            "Metal device created"
        );
        Ok(Arc::new(Self {
            device,
            queue,
            max_texture_size_2d,
        }))
    }

    /// The Metal device.
    #[must_use]
    pub fn device(&self) -> &Device {
        &self.device
    }

    /// The device's single command queue.
    #[must_use]
    pub fn queue(&self) -> &CommandQueue {
        &self.queue
    }

    /// The largest 2D texture this device accepts.
    #[must_use]
    pub fn max_texture_size_2d(&self) -> u32 {
        self.max_texture_size_2d
    }
}

/// Set once [`shared_gpu`] has returned a device — the process-wide answer to
/// "did anything on this run touch the GPU?".
static DEVICE_CREATED: AtomicBool = AtomicBool::new(false);

/// The process-wide device, created on first call and cached — including a
/// failure, so a host without Metal does not retry per frame.
///
/// `None` means "no GPU available on this host"; every caller degrades to the
/// CPU path it had before.
pub fn shared_gpu() -> Option<Arc<GpuDevice>> {
    static DEVICE: OnceLock<Option<Arc<GpuDevice>>> = OnceLock::new();
    DEVICE
        .get_or_init(|| match GpuDevice::new() {
            Ok(device) => {
                DEVICE_CREATED.store(true, Ordering::Relaxed);
                Some(device)
            }
            Err(error) => {
                tracing::warn!(
                    target: "wiegui",
                    %error,
                    "no GPU device; guest rendering stays on the CPU path"
                );
                None
            }
        })
        .clone()
}

/// Whether [`shared_gpu`] has produced a device in this process, WITHOUT
/// creating one — the probe a no-GPU regression is asserted with.
#[must_use]
pub fn gpu_device_created() -> bool {
    DEVICE_CREATED.load(Ordering::Relaxed)
}

/// What the GPU path did, as process-wide counters the runtime profile reports.
///
/// Atomics rather than reachable state: the counters are read once by the
/// profile dump and written from whichever thread the guest's renderer runs on,
/// and modelling that as a shared struct would mean threading a reference
/// through every call site for a number nobody branches on.
pub mod stats {
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Draw calls the encoders issued to Metal.
    static DRAWS: AtomicU64 = AtomicU64::new(0);
    /// Render encoders opened (one per frame per target, plus one per mid-frame
    /// depth clear that needed its own pass).
    static ENCODERS: AtomicU64 = AtomicU64::new(0);
    /// Command buffers committed.
    static COMMAND_BUFFERS: AtomicU64 = AtomicU64::new(0);
    /// Pipeline bindings that reached Metal inside those encoders.
    static PIPELINE_SWITCHES: AtomicU64 = AtomicU64::new(0);
    /// State calls and bindings the encoder skipped because it already held
    /// them (`safe_metal::render::EncoderStats::redundant_skipped`).
    static REDUNDANT_SKIPPED: AtomicU64 = AtomicU64::new(0);
    /// Ring bytes handed out in the most recent frame.
    static RING_BYTES_LAST: AtomicU64 = AtomicU64::new(0);
    /// Ring bytes handed out in every frame so far.
    static RING_BYTES_TOTAL: AtomicU64 = AtomicU64::new(0);
    /// Frames the GPU path finished (a flush that committed a command buffer).
    static FRAMES: AtomicU64 = AtomicU64::new(0);
    /// Pipelines compiled from Metal shading language.
    static PIPELINES_COMPILED: AtomicU64 = AtomicU64::new(0);

    /// One encoder's statistics, added as they are reported.
    pub(crate) fn add_encoder(draws: u64, pipeline_switches: u64, redundant_skipped: u64) {
        DRAWS.fetch_add(draws, Ordering::Relaxed);
        PIPELINE_SWITCHES.fetch_add(pipeline_switches, Ordering::Relaxed);
        REDUNDANT_SKIPPED.fetch_add(redundant_skipped, Ordering::Relaxed);
        ENCODERS.fetch_add(1, Ordering::Relaxed);
    }

    /// One committed command buffer.
    pub(crate) fn add_command_buffer() {
        COMMAND_BUFFERS.fetch_add(1, Ordering::Relaxed);
    }

    /// One finished frame and the ring bytes it consumed.
    pub(crate) fn add_frame(ring_bytes: u64) {
        FRAMES.fetch_add(1, Ordering::Relaxed);
        RING_BYTES_LAST.store(ring_bytes, Ordering::Relaxed);
        RING_BYTES_TOTAL.fetch_add(ring_bytes, Ordering::Relaxed);
    }

    /// One pipeline compiled.
    pub(crate) fn add_pipeline() {
        PIPELINES_COMPILED.fetch_add(1, Ordering::Relaxed);
    }

    /// The profile's GPU line(s), or none when nothing on this run used the GPU
    /// — a GDI-only guest must not gain a line saying it drew zero frames.
    #[must_use]
    pub fn report_lines() -> Vec<String> {
        let frames = FRAMES.load(Ordering::Relaxed);
        if frames == 0 && COMMAND_BUFFERS.load(Ordering::Relaxed) == 0 {
            return Vec::new();
        }
        let frames_for_average = frames.max(1);
        vec![format!(
            "gpu: frames={frames} draws={} encoders={} command_buffers={} pipeline_switches={} \
             redundant_skipped={} pipelines_compiled={} ring_bytes_last={} ring_bytes_per_frame={}",
            DRAWS.load(Ordering::Relaxed),
            ENCODERS.load(Ordering::Relaxed),
            COMMAND_BUFFERS.load(Ordering::Relaxed),
            PIPELINE_SWITCHES.load(Ordering::Relaxed),
            REDUNDANT_SKIPPED.load(Ordering::Relaxed),
            PIPELINES_COMPILED.load(Ordering::Relaxed),
            RING_BYTES_LAST.load(Ordering::Relaxed),
            RING_BYTES_TOTAL.load(Ordering::Relaxed) / frames_for_average,
        )]
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic)]
mod tests {
    /// The device is process-wide and lazy: a test that creates a render target
    /// makes it observable, and the counters start reporting from then on.
    #[test]
    fn the_device_is_lazy_and_observable() {
        let Some(device) = super::shared_gpu() else {
            return;
        };
        assert!(super::gpu_device_created());
        assert!(device.max_texture_size_2d() >= 2048);
        // A second call is the same device, not a second `MTLDevice`.
        let again = super::shared_gpu().expect("the cached device");
        assert!(std::sync::Arc::ptr_eq(&device, &again));
    }
}
