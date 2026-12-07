//! The GPU a guest renderer draws into: one process-wide wgpu device, and the
//! offscreen render targets that stand in for guest backbuffers.
//!
//! # Why the device lives here
//!
//! Two consumers need the same `MTLDevice`: the guest renderers (D3D9 now,
//! OpenGL later) and the host presenter that puts their output on screen. When
//! the presenter owned the device (`wie-cli`'s `SharedGpu`), a GPU-class window
//! had one device and a guest renderer would have needed a second — two Metal
//! devices, two command queues, and a readback between them. The device
//! therefore lives at the bottom of the stack, in the crate that runs guest
//! code, and the presenter borrows it.
//!
//! **It is created lazily and only by a guest that uses it.** Nothing on the
//! GDI/blit path calls [`shared_gpu`], so a GDI-only guest (notepad, `gui_blit`)
//! never creates a Metal device and its footprint is unchanged; the first
//! `WIE_D3D9=gpu` `Clear`, or the first window the presenter moves to the wgpu
//! backend, pays for it.
//!
//! # The render target
//!
//! [`RenderTarget`] is one offscreen `Bgra8Unorm` texture at the guest's own
//! render size (the D3D9 backbuffer, so `WIE_D3D9_SCALE` applies exactly as it
//! does on the CPU path). A renderer clears/draws into it; the frame it
//! publishes carries the texture ([`crate::present::SurfaceFrame::gpu`]) so the
//! host presenter samples it straight onto the drawable with no CPU readback.
//! Consumers that genuinely need bytes — the Core Animation presenter, the
//! `--screenshot` writer, the frame-capture hash — call
//! [`crate::present::SurfaceFrame::cpu_pixels`], which reads the texture back
//! once per render ([`RenderTarget::readback`] caches it).
//!
//! The format is `Bgra8Unorm` for the reason the presenter's staging texture is:
//! a 0RGB `u32` frame's little-endian bytes are `B,G,R,0`, so the CPU paths'
//! upload and this target's texels are the same encoding, the blit shader
//! forces alpha to 1 on either source, and a readback is `word & 0x00FF_FFFF`.

use std::sync::{Arc, OnceLock};

pub(crate) mod d3d9;
mod solid;
mod target;

pub use target::{RenderTarget, TARGET_FORMAT};

use solid::SolidFill;

/// The process's one GPU device, created on first use.
///
/// Holds the `wgpu` instance/adapter/device/queue plus the device-level objects
/// guest renderers share (today: the colour-fill pipeline a rect clear needs).
/// A `wgpu::Device` is the Metal device; the queue is its single `MTLCommandQueue`.
pub struct GpuDevice {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    /// `max_texture_dimension_2d` of the requested limits — a render target
    /// larger than this cannot be created, and the presenter clamps a window to
    /// it too.
    max_texture_dimension_2d: u32,
    /// The colour-fill pipeline, compiled on the first rect clear.
    solid_fill: OnceLock<SolidFill>,
}

impl GpuDevice {
    /// Create the instance, adapter, device and queue.
    ///
    /// Metal-only (this host's policy: WIE emulates Windows on macOS Apple
    /// Silicon) and headless — no surface is created here, because surfaces
    /// belong to individual host windows and this device outlives them. The two
    /// async requests block via `pollster`: `wie-winapi` has no async runtime.
    ///
    /// # Errors
    ///
    /// The adapter or the device request failed. On a host with no Metal
    /// backend (a non-Apple target compiles this module with the `metal`
    /// feature as a no-op) that is the normal outcome, and [`shared_gpu`]
    /// caches it: the caller degrades to the CPU path.
    fn new() -> Result<Arc<Self>, String> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::METAL,
            flags: wgpu::InstanceFlags::default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            backend_options: wgpu::BackendOptions::default(),
            display: None,
        });
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        }))
        .map_err(|error| format!("request wgpu adapter: {error}"))?;
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("wie guest device"),
            required_features: wgpu::Features::empty(),
            // Full device limits, not downlevel_defaults: that set caps
            // `max_texture_dimension_2d` at 2048, which a full-screen guest
            // backbuffer on a Retina display (2094×1366 physical) exceeds.
            required_limits: wgpu::Limits::default(),
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::Performance,
            trace: wgpu::Trace::Off,
        }))
        .map_err(|error| format!("request wgpu device: {error}"))?;
        let max_texture_dimension_2d = device.limits().max_texture_dimension_2d;
        // A validation error would otherwise reach wgpu's default handler and
        // panic the guest thread. Log it: a bad render operation drops one
        // frame, it does not take the session down.
        device.on_uncaptured_error(Arc::new(|error| {
            tracing::warn!(target: "wiegui", %error, "wgpu uncaptured error");
        }));
        tracing::info!(
            target: "wiegui",
            max_texture_dimension_2d,
            "wgpu device created (Metal)"
        );
        Ok(Arc::new(Self {
            instance,
            adapter,
            device,
            queue,
            max_texture_dimension_2d,
            solid_fill: OnceLock::new(),
        }))
    }

    /// The `wgpu` instance (the presenter needs it to create a window surface).
    #[must_use]
    pub fn instance(&self) -> &wgpu::Instance {
        &self.instance
    }

    /// The adapter (the presenter asks it for a surface's capabilities).
    #[must_use]
    pub fn adapter(&self) -> &wgpu::Adapter {
        &self.adapter
    }

    /// The device — one per process, shared by every guest renderer and every
    /// presenting window.
    #[must_use]
    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    /// The device's single queue.
    #[must_use]
    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    /// The largest 2D texture this device accepts.
    #[must_use]
    pub fn max_texture_dimension_2d(&self) -> u32 {
        self.max_texture_dimension_2d
    }

    /// The colour-fill pipeline, compiled on first use.
    fn solid_fill(&self) -> &SolidFill {
        self.solid_fill
            .get_or_init(|| SolidFill::new(&self.device, TARGET_FORMAT))
    }
}

/// Set once [`shared_gpu`] has returned a device — the process-wide answer to
/// "did anything on this run touch the GPU?".
static DEVICE_CREATED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The process-wide device, created on first call and cached — including a
/// failure, so a host with no Metal backend does not retry (and re-pay the
/// adapter request) per frame.
///
/// `None` means "no GPU available on this host"; every caller degrades to the
/// CPU path it had before. A GDI-only guest never calls this, so it never
/// creates a Metal device — the reason the call sites are the guest GPU
/// renderers and the presenter's GPU backend, and nothing else.
pub fn shared_gpu() -> Option<Arc<GpuDevice>> {
    static DEVICE: OnceLock<Option<Arc<GpuDevice>>> = OnceLock::new();
    DEVICE
        .get_or_init(|| match GpuDevice::new() {
            Ok(device) => {
                DEVICE_CREATED.store(true, std::sync::atomic::Ordering::Relaxed);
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
    DEVICE_CREATED.load(std::sync::atomic::Ordering::Relaxed)
}
