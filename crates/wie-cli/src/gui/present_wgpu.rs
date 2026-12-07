//! wgpu (Metal) present backend.
//!
//! The guest thread publishes [`SurfaceFrame`]s; this module blits one to the
//! window's CAMetalLayer-backed surface. Where the pixels come from is the
//! frame's business:
//!
//! * a **CPU frame** (`frame.gpu == None`) is 0RGB u32 top-down pixels, which
//!   are uploaded to a persistent staging texture (region-sized when the frame
//!   carries a dirty region) before the blit;
//! * a **GPU frame** (`frame.gpu == Some(target)`) is a texture a guest renderer
//!   drew into on the process-wide device ([`shared_gpu`]) — the blit samples
//!   it directly, with no upload and no readback. That is the whole point of
//!   the GPU path: the guest's render target IS the presented frame.
//!
//! The device is not this module's: it lives in `wie_winapi`'s `gpu` module so
//! guest rendering and presenting share one `MTLDevice`. [`SharedGpu`] keeps
//! only the presenter's own device-level objects (bind-group layout, sampler,
//! blit pipelines).
//!
//! Why a blit pass instead of `write_texture` straight into the surface?
//! Guest pixels are 0RGB with the alpha byte ALWAYS 0. wgpu honors alpha, so a
//! direct upload would present a fully transparent window (the AppKit path
//! must force alpha opaque). The blit forces `alpha = 1.0` and gives
//! dirty-region uploads real savings: the staging texture persists across
//! frames, so only the dirty region is re-uploaded.
//!
//! All wgpu calls are safe — no `unsafe` lives outside wie-cpu.

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use wie_runtime::host::{GpuDevice, IRect, RenderTarget, SurfaceFrame, shared_gpu};
use winit::window::Window;

/// `PresentOutcome` lives in [`super::present`] because both presenters report
/// through it; this module is one of its two users.
use super::present::PresentOutcome;

/// The bind group that lets the blit pipeline sample `target`'s texture.
///
/// Free (rather than a method) so the device-level test below can build the
/// same group the presenter builds and run the same pipeline against an
/// offscreen "drawable": that is the only way to prove the guest-texture blit
/// without a window server.
fn guest_frame_bind_group(shared: &SharedGpu, target: &RenderTarget) -> wgpu::BindGroup {
    shared
        .device()
        .create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wie guest frame bind group"),
            layout: &shared.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(target.view()),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&shared.sampler),
                },
            ],
        })
}

/// Fullscreen-triangle blit: sample the staging texture and write opaque RGB.
///
/// The fragment output must force alpha to 1.0 — guest pixels carry alpha=0
/// (0RGB), and without the override the window would be fully transparent.
/// Nearest sampling gives the same scaling semantics as the CPU
/// `stretch_nearest` when the window size differs from the frame size.
const BLIT_SHADER: &str = r#"
@group(0) @binding(0) var frame_tex: texture_2d<f32>;
@group(0) @binding(1) var frame_sampler: sampler;

struct VsOut {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    // Three vertices cover the whole viewport with no vertex buffer: idx 0 →
    // (-1,-1), idx 1 → (3,-1), idx 2 → (-1,3). The x multiplier must be 4.0
    // (not 2.0): with 2.0 the triangle is (-1,-1),(1,-1),(-1,3), which leaves
    // the top-right corner of the viewport uncovered (black triangle).
    let pos = vec2f(
        f32(idx & 1u) * 4.0 - 1.0,
        f32(idx & 2u) * 2.0 - 1.0,
    );
    var out: VsOut;
    out.position = vec4f(pos, 0.0, 1.0);
    // Clip-space y grows upward but texture v=0 is the first (top) row, so
    // flip y to sample the texture top-down.
    out.uv = vec2f((pos.x + 1.0) * 0.5, (1.0 - pos.y) * 0.5);
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4f {
    let c = textureSample(frame_tex, frame_sampler, in.uv);
    return vec4f(c.rgb, 1.0);
}
"#;

/// The persistent guest-frame staging texture and its GPU-side bindings.
///
/// Recreated only when the guest frame's dimensions change. The sampler is
/// shared (created once in [`WgpuPresenter::init`]); the bind group references
/// the per-texture view plus that shared sampler. The view itself is not
/// stored — the bind group keeps it alive inside wgpu.
struct StagingFrame {
    width: u32,
    height: u32,
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

/// The persistent CPU→GPU frame upload buffer.
///
/// `Queue::write_texture` and `write_buffer` each allocate a **fresh** GPU
/// staging buffer per call (wgpu-core's `StagingBuffer`) that is released only
/// when the submission completes, so a 30 fps 1726×1146 guest kept several
/// 7.6 MB copies alive. One mapped buffer, reused every frame, holds one frame.
struct UploadBuffer {
    buffer: wgpu::Buffer,
    /// Allocation size in bytes; grows when the frame (or its 256-aligned
    /// pitch) does.
    capacity: u64,
    /// True while the buffer is CPU-mapped for the next write.
    mapped: bool,
}

/// One staged frame awaiting its `copy_buffer_to_texture`.
struct PendingUpload {
    buffer: wgpu::Buffer,
    bytes_per_row: u32,
    origin_x: u32,
    origin_y: u32,
    width: u32,
    height: u32,
}

/// Device-wide present state, created once and shared by every window.
///
/// The **device itself is not created here any more**: it lives in
/// `wie_winapi`'s `gpu` module (`wie_runtime::host::shared_gpu`) because the
/// guest renderers draw with it too — one `MTLDevice` for the whole process,
/// whichever side asks first. This type owns only what is the *presenter's*:
/// the blit bind-group layout, the sampler, and the compiled blit pipelines,
/// which are device-level objects built once per process and reused by every
/// window's [`WgpuPresenter`].
pub(crate) struct SharedGpu {
    /// The process-wide device, borrowed from the session's GPU layer.
    device_state: Arc<GpuDevice>,
    bind_group_layout: wgpu::BindGroupLayout,
    /// Nearest clamp-to-edge sampler shared by every staging bind group.
    sampler: wgpu::Sampler,
    /// Blit pipelines by surface format. A window on a display with different
    /// colour handling can advertise a different format (that is what makes the
    /// format per-surface), so the pipeline is cached per format instead of
    /// assuming every window shares one.
    pipelines: Mutex<Vec<(wgpu::TextureFormat, wgpu::RenderPipeline)>>,
}

impl SharedGpu {
    /// Build the presenter-side objects on the process-wide device.
    ///
    /// The device, queue and adapter come from
    /// [`wie_runtime::host::shared_gpu`] — the same `MTLDevice` a guest
    /// renderer draws with, so a GPU frame's texture needs no device-to-device
    /// copy. `None` when this host has no GPU at all: the caller then presents
    /// nothing rather than inventing a second device.
    pub(crate) fn create() -> Result<Arc<Self>> {
        let device_state = shared_gpu().context("no shared wgpu device")?;
        let device = device_state.device();
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("wie present blit layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("wie present nearest sampler"),
            // Nearest = identical scaling semantics to the CPU `stretch_nearest`.
            // Clamp-to-edge: sampling past the last
            // pixel row/column repeats the edge, matching a clamped blit.
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            lod_min_clamp: 0.0,
            lod_max_clamp: 0.0,
            compare: None,
            anisotropy_clamp: 1,
            border_color: None,
        });
        Ok(Arc::new(Self {
            device_state,
            bind_group_layout,
            sampler,
            pipelines: Mutex::new(Vec::new()),
        }))
    }

    /// The process-wide device.
    fn device(&self) -> &wgpu::Device {
        self.device_state.device()
    }

    /// Its queue — the presenter's upload, blit and present all go through it.
    fn queue(&self) -> &wgpu::Queue {
        self.device_state.queue()
    }

    /// The instance a window surface is created from.
    fn instance(&self) -> &wgpu::Instance {
        self.device_state.instance()
    }

    /// The adapter a surface's capabilities are queried against.
    fn adapter(&self) -> &wgpu::Adapter {
        self.device_state.adapter()
    }

    /// `max_texture_dimension_2d` — the swap chain width/height are clamped to
    /// it so `surface.configure` can never fail validation on an absurd window
    /// size.
    fn max_tex_dim(&self) -> u32 {
        self.device_state.max_texture_dimension_2d()
    }

    /// The blit pipeline for `format`, compiled on first use and cached.
    ///
    /// A format cache rather than one pipeline: the target format is a surface
    /// property, and every window's presenter draws with the pipeline built for
    /// its own surface.
    fn pipeline_for(&self, format: wgpu::TextureFormat) -> Result<wgpu::RenderPipeline> {
        let mut pipelines = self
            .pipelines
            .lock()
            .map_err(|_| anyhow::anyhow!("blit pipeline cache poisoned"))?;
        if let Some((_, pipeline)) = pipelines.iter().find(|(cached, _)| *cached == format) {
            return Ok(pipeline.clone());
        }
        let shader = self
            .device()
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("wie present blit shader"),
                source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(BLIT_SHADER)),
            });
        let pipeline_layout =
            self.device()
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("wie present blit pipeline layout"),
                    bind_group_layouts: &[Some(&self.bind_group_layout)],
                    immediate_size: 0,
                });
        let pipeline = self
            .device()
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("wie present blit pipeline"),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        // No blending: the shader outputs opaque colors.
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            });
        pipelines.push((format, pipeline.clone()));
        Ok(pipeline)
    }
}

/// wgpu/Metal present backend for one winit window.
///
/// Owns an [`Arc<Window>`] (alongside the app's copy) so the `Surface` can be
/// `'static` — wgpu keeps the raw window handle alive internally, avoiding a
/// self-referential struct in `WieApp`.
///
/// Everything except `shared` is per-surface state. The device, queue, shader
/// and sampler live in [`SharedGpu`]; `pipeline` is a clone of the shared
/// pipeline for this surface's format (cheap, refcounted) kept here because
/// every submit needs it.
pub(crate) struct WgpuPresenter {
    window: Arc<Window>,
    shared: Arc<SharedGpu>,
    surface: wgpu::Surface<'static>,
    /// Current surface configuration; width/height are updated on resize.
    /// The pixel format is baked into this config and the pipeline.
    config: wgpu::SurfaceConfiguration,
    /// Fullscreen-triangle blit pipeline (layout from the explicit bind-group
    /// layout in [`SharedGpu`]).
    pipeline: wgpu::RenderPipeline,
    /// Guest-frame staging texture (frame-sized), recreated on size change.
    staging: Option<StagingFrame>,
    /// Generation + size of the frame currently staged in `staging`. A present
    /// whose surface acquire skipped the frame is retried by the app (it
    /// re-requests the redraw) with the SAME published frame, so the
    /// generation matches and the re-upload is skipped — without holding the
    /// pixels Arc, which would pin a full frame buffer and defeat the
    /// zero-copy hand-back in `ensure_surface`.
    last_uploaded: Option<(u64, u32, u32)>,
    /// Generation-gap fallback: `true` when the staging texture may NOT hold
    /// the full previous frame, so the NEXT upload must be a full-frame copy
    /// regardless of the frame's region. A frame's region is relative to the
    /// previous PUBLISH — if that publish's present was skipped (`NotDrawn`)
    /// or failed, its delta was never staged, and a region-limited upload
    /// would permanently lose it (the exact bug that killed the old
    /// region-delta contract). Set by any present that did not draw; cleared
    /// once a full upload (or a same-frame upload skip) completes.
    force_full: bool,
    /// Reused pack buffer for region / unaligned uploads (ADR-0001): capacity
    /// grows to the largest packed upload and is never freed, so a steady
    /// state of region uploads allocates nothing. Full frames on a 64-padded
    /// surface never touch it (zero-copy borrow path).
    upload_scratch: Vec<u8>,
    /// Persistent GPU-side frame upload buffer (see [`UploadBuffer`]).
    upload: Option<UploadBuffer>,
    /// The guest render target this presenter last built a bind group for, and
    /// that bind group. A target changes only when the guest's render size
    /// changes, so the steady state is one `Arc::ptr_eq` per frame.
    gpu_frame: Option<(Arc<RenderTarget>, wgpu::BindGroup)>,
    /// Set once the guest GPU frame path has been logged at info — a
    /// `RUST_LOG=wiegui=info` run states which path presented, once per window,
    /// instead of once per frame.
    logged_gpu_frame: bool,
}

impl WgpuPresenter {
    /// Create this window's surface, configure it, and bind the shared device
    /// state to it.
    ///
    /// The device, queue, shader, bind-group layout and sampler come from
    /// `shared` ([`SharedGpu`]) — a window adds only what belongs to its own
    /// surface. The adapter is not re-probed here, so a second window costs one
    /// surface plus one pipeline lookup instead of a whole device.
    pub(crate) fn init(window: Arc<Window>, shared: Arc<SharedGpu>) -> Result<Self> {
        // `Arc<Window>` implements HasWindowHandle + HasDisplayHandle (rwh_06),
        // so create_surface yields a 'static surface — the presenter owns a
        // window clone and wgpu keeps the handle alive internally.
        let surface = shared
            .instance()
            .create_surface(window.clone())
            .context("create wgpu surface")?;
        let max_tex_dim = shared.max_tex_dim();

        let caps = surface.get_capabilities(shared.adapter());
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| *f == wgpu::TextureFormat::Bgra8Unorm)
            .or_else(|| caps.formats.first().copied())
            .context("surface advertises no formats")?;

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            // Guest pixels are already sRGB-encoded; Auto resolves to sRGB for
            // 8-bit formats, which matches how they were produced.
            color_space: wgpu::SurfaceColorSpace::Auto,
            // Clamp to the device's 2D texture limit so configure can never
            // fail validation on an absurd window size.
            width: window.inner_size().width.max(1).min(max_tex_dim),
            height: window.inner_size().height.max(1).min(max_tex_dim),
            // Fifo = vsync, the blocking-present equivalent.
            present_mode: wgpu::PresentMode::Fifo,
            // Drives `CAMetalLayer.maximumDrawableCount = latency + 1`: 2 keeps
            // one drawable of pipelining and drops the third, which at a
            // 3420x2214 retina window is 29.6 MB of IOSurface (measured).
            desired_maximum_frame_latency: 1,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: Vec::new(),
        };
        surface.configure(shared.device(), &config);

        let pipeline = shared.pipeline_for(format)?;

        Ok(Self {
            window,
            shared,
            surface,
            config,
            pipeline,
            staging: None,
            last_uploaded: None,
            force_full: false,
            upload_scratch: Vec::new(),
            upload: None,
            gpu_frame: None,
            logged_gpu_frame: false,
        })
    }

    /// Re-create the surface (e.g. after `CurrentSurfaceTexture::Lost`) and
    /// reconfigure it at the current window size.
    fn recreate_surface(&mut self) -> Result<()> {
        self.surface = self
            .shared
            .instance()
            .create_surface(self.window.clone())
            .context("recreate wgpu surface")?;
        self.surface.configure(self.shared.device(), &self.config);
        Ok(())
    }

    /// Reconfigure the surface for a new window size. The staging texture
    /// stays frame-sized — the blit pass nearest-scales. The size is clamped
    /// to the device's 2D texture limit so an absurd size can never trip
    /// `surface.configure` validation.
    pub(crate) fn resize(&mut self, width: u32, height: u32) {
        self.config.width = width.max(1).min(self.shared.max_tex_dim());
        self.config.height = height.max(1).min(self.shared.max_tex_dim());
        self.surface.configure(self.shared.device(), &self.config);
    }

    /// Upload `frame` (region or full) to the staging texture and blit it to
    /// the surface. `window_w/h` is the current client size, used only when the
    /// surface must be reconfigured (`Outdated`) or recreated (`Lost`).
    ///
    /// Returns whether the frame actually reached the swapchain. A surface
    /// acquire that skips the draw (`Timeout`/`Occluded`/`Outdated`/`Lost`/
    /// `Validation`) reports `NotDrawn` instead of pretending the frame was
    /// presented — the app must NOT record a skipped frame as presented, or
    /// its per-window `Arc::ptr_eq` skip would reject the retry of that same
    /// frame (and a modal dialog that publishes exactly once would stay
    /// invisible until the next repaint).
    ///
    /// The upload copies only the frame's `region` hint (a partial repaint,
    /// e.g. a caret blink) onto the persistent staging texture; the
    /// fullscreen-triangle blit then samples the whole texture. Any present
    /// that did NOT draw arms the generation-gap fallback, so the next upload
    /// is full — the region delta must never be applied to a staging texture
    /// that missed a skipped frame.
    pub(crate) fn present(
        &mut self,
        frame: SurfaceFrame,
        window_w: u32,
        window_h: u32,
    ) -> Result<PresentOutcome> {
        // Which source this window presents, stated once at info — before the
        // surface acquire, because a window whose drawable is unavailable
        // (`Timeout`/`Occluded`) still takes this path and a reader diagnosing
        // that must be able to tell it apart from the CPU upload path.
        if !self.logged_gpu_frame
            && let Some(target) = frame.gpu.as_ref()
        {
            self.logged_gpu_frame = true;
            tracing::info!(
                target: "wiegui",
                width = target.width(),
                height = target.height(),
                "present path: guest GPU texture (no readback, no upload)"
            );
        }
        // Generation-gap fallback: a frame whose present did NOT draw (acquire
        // skip, or an upload error) leaves the staging possibly missing that
        // frame's delta. The next frame's region is relative to the previous
        // PUBLISH, not the last successfully-staged frame, so a region-limited
        // upload would lose the gap permanently (the exact bug that killed the
        // old region-delta contract). Force a full upload next.
        let outcome = self.present_inner(frame, window_w, window_h);
        if !matches!(outcome, Ok(PresentOutcome::Drawn)) {
            self.force_full = true;
        }
        outcome
    }

    /// The upload + draw core of [`Self::present`]; the caller arms the
    /// generation-gap fallback when the draw did not happen.
    fn present_inner(
        &mut self,
        frame: SurfaceFrame,
        window_w: u32,
        window_h: u32,
    ) -> Result<PresentOutcome> {
        // Consume the frame up front: the pixel Arc is only needed for the
        // staging upload below, and `write_texture` copies it synchronously.
        // Taking ownership (instead of borrowing) lets us drop the Arc right
        // after the upload — before the render pass — shrinking the host hold
        // window so the guest's next `ensure_surface` hand-back can
        // `Arc::try_unwrap` the published buffer zero-copy instead of cloning.
        let SurfaceFrame {
            width: frame_w_raw,
            stride: frame_stride,
            height: frame_h_raw,
            pixels,
            background_color,
            region,
            generation,
            gpu,
        } = frame;
        let frame_w = frame_w_raw.max(1);
        let frame_h = frame_h_raw.max(1);
        // Acquire BEFORE staging anything. `write_texture` allocates a fresh
        // staging buffer per call and only a `submit` releases it, so uploading
        // a frame for a present that will not draw (an occluded or timed-out
        // window skips the acquire) pins ~8 MB of staging buffer per retry —
        // the unbounded growth an occluded DOOM window showed (648 MB -> 3.4 GB
        // in six seconds). A skipped present now costs one failed acquire.
        let stex = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(stex)
            | wgpu::CurrentSurfaceTexture::Suboptimal(stex) => stex,
            // Nothing to draw — the frame is NOT presented. Report it so the
            // caller re-requests the redraw and retries this same frame; the
            // upload-skip below makes the retry cheap.
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                tracing::debug!(target: "wiegui", "surface acquire skipped (timeout/occluded)");
                return Ok(PresentOutcome::NotDrawn { retry: true });
            }
            // The surface geometry changed; reconfigure and let the retried
            // redraw re-acquire.
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.resize(window_w, window_h);
                return Ok(PresentOutcome::NotDrawn { retry: true });
            }
            // Lost — recreate the surface from the window and reconfigure.
            wgpu::CurrentSurfaceTexture::Lost => {
                self.recreate_surface()?;
                return Ok(PresentOutcome::NotDrawn { retry: true });
            }
            // Persistent misconfiguration: re-requesting would spin forever.
            wgpu::CurrentSurfaceTexture::Validation => {
                tracing::debug!(target: "wiegui", "surface acquire validation error; skipping frame");
                return Ok(PresentOutcome::NotDrawn { retry: false });
            }
        };

        // A GPU frame needs no staging at all: the guest rendered straight into
        // a `Bgra8Unorm` texture (the format this pipeline samples), so the blit
        // pass below binds that texture and draws. No upload, no region
        // bookkeeping (`last_uploaded`/`force_full` describe the staging
        // texture, which this frame never touches), no CPU readback — the whole
        // point of the GPU path.
        if let Some(target) = gpu {
            let bind_group = self.gpu_frame_bind_group(&target);
            self.blit(stex, bind_group, background_color, None);
            return Ok(PresentOutcome::Drawn);
        }

        // Recreate the staging texture when the guest frame size changed. A
        // fresh texture is blank — the upload must cover it fully.
        if self
            .staging
            .as_ref()
            .is_none_or(|s| s.width != frame_w || s.height != frame_h)
        {
            self.staging = Some(self.make_staging_frame(frame_w, frame_h)?);
            self.force_full = true;
        }
        // Clone the two handles (wgpu handles are refcounted) so the upload
        // below can take `&mut self`; the texture and bind group stay alive.
        let (staging_texture, staging_bind_group) = {
            let staging = self.staging.as_ref().context("staging texture")?;
            (staging.texture.clone(), staging.bind_group.clone())
        };

        // Skip the re-upload when the staging texture already holds this exact
        // frame: a present whose acquire skipped is retried with the same
        // pixels Arc, and re-copying ~4 MB per retry would pin the event-loop
        // thread. The size check covers a staging recreation (the new texture
        // is blank, so a size change forces the copy). When the staging holds
        // this frame, a generation-gap flag set by a skipped present is moot.
        let already_staged = self
            .last_uploaded
            .as_ref()
            .is_some_and(|(prev, w, h)| *prev == generation && *w == frame_w && *h == frame_h);
        let mut pending_upload: Option<PendingUpload> = None;
        if already_staged {
            self.force_full = false;
        } else {
            // A generation gap forces the whole frame; otherwise upload only
            // the published region (None region = full frame).
            let upload_region = if self.force_full { None } else { region };
            pending_upload =
                self.stage_upload(&pixels, frame_stride, frame_w, frame_h, upload_region)?;
            // The pixels now live in the upload buffer; the render pass below
            // only samples the staging texture. Release the guest Arc now
            // instead of holding it across the render + present.
            self.last_uploaded = Some((generation, frame_w, frame_h));
            if upload_region.is_none() {
                // A full upload completed — the staging equals the frame.
                self.force_full = false;
            }
        }
        drop(pixels);

        let upload = pending_upload
            .as_ref()
            .map(|upload| (staging_texture.clone(), upload));
        self.blit(stex, staging_bind_group, background_color, upload);
        Ok(PresentOutcome::Drawn)
    }

    /// Blit `bind_group`'s texture (nearest-scaled) onto `stex`, after the
    /// staging copy when this is a CPU frame.
    ///
    /// One pass for both sources: the sampling contract is identical, so the
    /// only difference between a guest GPU texture and the presenter's own
    /// staging texture is where the pixels came from — and the optional
    /// `copy_buffer_to_texture` that puts them there.
    fn blit(
        &self,
        stex: wgpu::SurfaceTexture,
        bind_group: wgpu::BindGroup,
        background_color: u32,
        upload: Option<(wgpu::Texture, &PendingUpload)>,
    ) {
        let view = stex
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .shared
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        if let Some((staging_texture, upload)) = upload {
            encoder.copy_buffer_to_texture(
                wgpu::TexelCopyBufferInfo {
                    buffer: &upload.buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(upload.bytes_per_row),
                        rows_per_image: Some(upload.height),
                    },
                },
                wgpu::TexelCopyTextureInfo {
                    texture: &staging_texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: upload.origin_x,
                        y: upload.origin_y,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: upload.width,
                    height: upload.height,
                    depth_or_array_layers: 1,
                },
            );
        }
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("wie blit to surface"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        // Clear to the owning window's background
                        // color (recorded on the frame by the erase
                        // machinery; falls back to COLOR_WINDOW-white):
                        // untouched areas of the window (e.g. behind
                        // an unmaximized guest frame, or resize seams
                        // the frame does not yet cover) read as the
                        // window background rather than black. The
                        // whole surface is redrawn every frame and the
                        // swapchain target is transient, so a clear is
                        // cheaper than loading the previous frame's
                        // contents.
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: color_channel(background_color, 16),
                            g: color_channel(background_color, 8),
                            b: color_channel(background_color, 0),
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        self.shared.queue().submit(Some(encoder.finish()));
        // wgpu 30 moved present from `SurfaceTexture::present()` to
        // `Queue::present(&self, stex)` — same operation.
        self.shared.queue().present(stex);
    }

    /// The bind group that samples `target`'s texture, created once per target.
    ///
    /// Cached by `Arc` identity: a target is replaced only when the guest's
    /// render size changes, so the steady state costs one pointer compare per
    /// frame instead of a bind group per frame.
    fn gpu_frame_bind_group(&mut self, target: &Arc<RenderTarget>) -> wgpu::BindGroup {
        if let Some((cached, group)) = self.gpu_frame.as_ref()
            && Arc::ptr_eq(cached, target)
        {
            return group.clone();
        }
        let group = guest_frame_bind_group(&self.shared, target);
        self.gpu_frame = Some((Arc::clone(target), group.clone()));
        group
    }

    /// Write `region` (None = the whole frame) of `pixels` into the persistent
    /// upload buffer and return the copy to encode.
    ///
    /// `copy_buffer_to_texture` requires a 256-aligned `bytes_per_row`, unlike
    /// `write_texture`, which accepts the frame's own pitch — so a frame whose
    /// pitch is not already aligned is re-packed row by row here (the same work
    /// wgpu did internally, minus the per-call buffer allocation).
    fn stage_upload(
        &mut self,
        pixels: &[u32],
        stride: u32,
        frame_w: u32,
        frame_h: u32,
        region: Option<IRect>,
    ) -> Result<Option<PendingUpload>> {
        let Self {
            shared,
            upload,
            upload_scratch,
            ..
        } = self;
        let src = upload_source(pixels, stride, frame_w, frame_h, region, upload_scratch);
        if src.rows == 0 || src.width == 0 || src.height == 0 {
            return Ok(None);
        }
        let aligned = u32::try_from(COPY_BYTES_PER_ROW_ALIGNMENT).unwrap_or(256);
        let pitch = src.bytes_per_row.div_ceil(aligned).saturating_mul(aligned);
        let needed = u64::from(pitch).saturating_mul(u64::from(src.rows));
        let slot = ensure_upload_buffer(shared.device(), shared.queue(), upload, needed)?;
        {
            let mut view = slot
                .buffer
                .slice(0..needed)
                .get_mapped_range_mut()
                .map_err(|e| anyhow::anyhow!("map upload buffer: {e}"))?;
            let row_dst = pitch as usize;
            let row_src = src.bytes_per_row as usize;
            let row_len = (src.width as usize).saturating_mul(4);
            if row_src == row_dst {
                // Already at the copy's pitch: one contiguous copy.
                let len = row_dst
                    .saturating_mul(src.rows as usize)
                    .min(src.bytes.len())
                    .min(needed as usize);
                // `len` is already min'd with `src.bytes.len()`, so the short
                // case cannot happen — `get` is what the crate's
                // `indexing_slicing` deny requires rather than a range index.
                let Some(bytes) = src.bytes.get(..len) else {
                    return Ok(None);
                };
                view.slice(0..len).copy_from_slice(bytes);
            } else {
                // The frame's pitch is not 256-aligned: repack row by row into
                // the copy's pitch (the same per-row copy wgpu did internally).
                for row in 0..src.rows as usize {
                    let src_start = row.saturating_mul(row_src);
                    let Some(from) = src.bytes.get(src_start..src_start.saturating_add(row_len))
                    else {
                        break;
                    };
                    let dst_start = row.saturating_mul(row_dst);
                    let Some(end) = dst_start
                        .checked_add(row_len)
                        .filter(|&end| end <= needed as usize)
                    else {
                        break;
                    };
                    view.slice(dst_start..end).copy_from_slice(from);
                }
            }
        }
        slot.buffer.unmap();
        slot.mapped = false;
        Ok(Some(PendingUpload {
            buffer: slot.buffer.clone(),
            bytes_per_row: pitch,
            origin_x: src.origin_x,
            origin_y: src.origin_y,
            width: src.width,
            height: src.height,
        }))
    }

    /// Create a staging texture at `width`×`height` plus its view and bind
    /// group. `Bgra8Unorm`: guest pixels are 0RGB u32s whose little-endian
    /// memory bytes are B,G,R,0 — exactly a BGRA8 texel row, so the zero-copy
    /// upload stays valid and the R channel receives the guest's R. (An
    /// RGBA8 staging here would swap R/B: guest blue #0078D7 rendered as
    /// orange.)
    fn make_staging_frame(&self, width: u32, height: u32) -> Result<StagingFrame> {
        let texture = self
            .shared
            .device()
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("wie guest frame staging"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Bgra8Unorm,
                usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = self
            .shared
            .device()
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("wie guest frame staging bind group"),
                layout: &self.shared.bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.shared.sampler),
                    },
                ],
            });
        Ok(StagingFrame {
            width,
            height,
            texture,
            bind_group,
        })
    }
}

/// Return the upload buffer, allocating (or growing) it to hold `needed` bytes
/// and leaving it mapped for writing.
///
/// A fresh buffer is created `mapped_at_creation`, so a resize costs one
/// allocation; the steady state costs one `map_async` per frame, and the poll
/// after it waits for the copy submitted a frame ago that used this buffer.
fn ensure_upload_buffer<'a>(
    device: &wgpu::Device,
    _queue: &wgpu::Queue,
    slot: &'a mut Option<UploadBuffer>,
    needed: u64,
) -> Result<&'a mut UploadBuffer> {
    if slot.as_ref().is_none_or(|held| held.capacity < needed) {
        // The old buffer may still be in flight; wait before dropping it.
        if slot.take().is_some() {
            let _ = device.poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            });
        }
        *slot = Some(UploadBuffer {
            buffer: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("wie frame upload"),
                size: needed,
                // The CPU writes this buffer (`MAP_WRITE`) and the GPU reads it
                // (`COPY_SRC`). wgpu only allows `MAP_WRITE` with the opposite
                // `COPY` usage, so `COPY_DST` must not be here.
                usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: true,
            }),
            capacity: needed,
            mapped: true,
        });
    }
    let slot = slot.as_mut().context("upload buffer")?;
    if !slot.mapped {
        // The previous frame's copy used this buffer; wait for the map, which
        // completes once that submission is done (it is a frame old).
        let mapped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&mapped);
        slot.buffer
            .slice(0..slot.capacity)
            .map_async(wgpu::MapMode::Write, move |result| {
                flag.store(result.is_ok(), std::sync::atomic::Ordering::SeqCst);
            });
        device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        })?;
        if !mapped.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("frame upload buffer did not map");
        }
        slot.mapped = true;
    }
    Ok(slot)
}

/// wgpu's `COPY_BYTES_PER_ROW_ALIGNMENT`.
///
/// This is the alignment for a user `copy_buffer_to_texture`, **not** for
/// `Queue::write_texture`: wgpu-core passes `false` for "alignment not
/// required for buffer offset or bytes per row" on the queue path
/// (`wgpu-core-30.0.0/src/device/queue.rs:888-895`), and on Metal
/// `buffer_copy_pitch` is 4 (`wgpu-hal-30.0.0/src/metal/adapter.rs:1498`), so
/// any pitch is accepted. It is kept only for the fallback pack below, which
/// hands wgpu a 256-aligned buffer when the frame cannot be borrowed.
const COPY_BYTES_PER_ROW_ALIGNMENT: usize = 256;

/// The source bytes + copy layout for one `write_texture` call.
struct UploadSource<'a> {
    /// Source bytes. Borrowed directly from the frame's pixel buffer when the
    /// copy is zero-copy (full frame, 256-aligned pitch — always true with
    /// ADR-0001 pitch padding); borrowed from the presenter's REUSED scratch
    /// otherwise (region uploads and `WIE_SURFACE_PAD=0` unaligned frames).
    bytes: Cow<'a, [u8]>,
    /// Row stride in `bytes` — the frame's own pitch (`stride * 4`), or the
    /// 256-aligned pack pitch on the fallback path.
    bytes_per_row: u32,
    /// Number of rows in `bytes`.
    rows: u32,
    /// Destination origin and extent inside the staging texture.
    origin_x: u32,
    origin_y: u32,
    width: u32,
    height: u32,
    /// Whether `bytes` aliases the frame's pixel buffer (zero-copy). Test
    /// seam: the ADR-0001 invariant is "steady-state full frames never pack".
    #[cfg_attr(not(test), allow(dead_code))]
    zero_copy: bool,
}

/// Build the source buffer for a `write_texture` of `region` (None = full
/// frame) out of the frame's `pixels` (0RGB u32, top-down, row pitch
/// `stride`).
///
/// The staging texture is LOGICAL-width; `write_texture`'s `bytes_per_row` is
/// the SOURCE pitch, so the padding columns are never copied into the texture
/// because the copy extent is the logical width.
///
/// **No pack in the steady state.** The upload is a borrow of the frame at its
/// own pitch for a full frame *and* for a region: a region is a slice starting
/// at `(top * stride + left)` with `bytes_per_row = stride * 4`, which wgpu
/// walks row by row internally
/// (`wgpu-core-30.0.0/src/device/queue.rs:1003-1026`). Packing first, as this
/// did, meant the region was copied twice — once here, once by wgpu — plus a
/// memset of the whole scratch spanning every caret blink and status-bar
/// update. `scratch` survives only as the fallback for a frame buffer too short
/// to cover the copy, where borrowing would over-read.
#[must_use]
fn upload_source<'a>(
    pixels: &'a [u32],
    stride: u32,
    frame_w: u32,
    frame_h: u32,
    region: Option<IRect>,
    scratch: &'a mut Vec<u8>,
) -> UploadSource<'a> {
    let stride_u = usize::try_from(stride)
        .unwrap_or(0)
        .max(usize::try_from(frame_w).unwrap_or(0));
    let frame_w_i = i32::try_from(frame_w).unwrap_or(0);
    let frame_h_i = i32::try_from(frame_h).unwrap_or(0);
    let (left, top, right, bottom) = match region {
        None => (0, 0, frame_w_i, frame_h_i),
        // Defensive clip: the winapi side clips the dirty rect to the
        // surface, but a malformed region must not over-read the buffer.
        Some(r) => (
            r.left.max(0),
            r.top.max(0),
            r.right.min(frame_w_i),
            r.bottom.min(frame_h_i),
        ),
    };
    let width = right.saturating_sub(left).max(0);
    let height = bottom.saturating_sub(top).max(0);
    let width_us = usize::try_from(width).unwrap_or(0);
    let height_us = usize::try_from(height).unwrap_or(0);
    let left_us = usize::try_from(left.max(0)).unwrap_or(0);
    let top_us = usize::try_from(top.max(0)).unwrap_or(0);
    if width_us == 0 || height_us == 0 {
        return UploadSource {
            bytes: Cow::Owned(Vec::new()),
            bytes_per_row: 0,
            rows: 0,
            origin_x: 0,
            origin_y: 0,
            width: 0,
            height: 0,
            zero_copy: false,
        };
    }
    // Source pitch in bytes: the frame's own stride, padded or not. wgpu's
    // `write_texture` does not require a 256-aligned `bytes_per_row` (see
    // `COPY_BYTES_PER_ROW_ALIGNMENT`), so the frame is uploaded where it lives.
    let src_row_bytes = stride_u.saturating_mul(4);
    // Bytes the copy will read from `start`: every row but the last at the full
    // pitch, the last one at the logical width.
    let start_words = top_us.saturating_mul(stride_u).saturating_add(left_us);
    let needed_words = height_us
        .saturating_sub(1)
        .saturating_mul(stride_u)
        .saturating_add(width_us);
    if let Some(start) = start_words
        .checked_add(needed_words)
        .filter(|&end| end <= pixels.len())
        .map(|_| start_words)
        && let Some(tail) = pixels.get(start..)
    {
        // Zero-copy u32 → u8 view of the 0RGB buffer (LE on all supported
        // hosts). `bytemuck::cast_slice` is safe: u32 → u8 is any-bit-pattern.
        // A region is just a slice at its first pixel; the copy extent stays
        // logical, so neither the padding tail of a row nor the rows outside
        // the region are read as pixels.
        return UploadSource {
            bytes: Cow::Borrowed(bytemuck::cast_slice(tail)),
            bytes_per_row: u32::try_from(src_row_bytes).unwrap_or(0),
            rows: u32::try_from(height_us).unwrap_or(0),
            origin_x: u32::try_from(left).unwrap_or(0),
            origin_y: u32::try_from(top).unwrap_or(0),
            width: u32::try_from(width).unwrap_or(0),
            height: u32::try_from(height).unwrap_or(0),
            zero_copy: true,
        };
    }
    // Fallback only: the frame buffer is too short to cover the copy, so a
    // borrow would over-read. Pack the rows that exist into the reused scratch
    // at a 256-aligned pitch, leaving the rest zeroed.
    let padded = src_row_bytes
        .div_ceil(COPY_BYTES_PER_ROW_ALIGNMENT)
        .saturating_mul(COPY_BYTES_PER_ROW_ALIGNMENT);
    // Pack the region rows into the REUSED scratch (region copies and
    // unaligned full frames — the latter only under `WIE_SURFACE_PAD=0`).
    // The inner copy is a per-row u32 memcpy at the source's padded stride.
    scratch.clear();
    scratch.resize(height_us.saturating_mul(padded), 0);
    let buf: &mut [u8] = scratch.as_mut_slice();
    let buf_u32: &mut [u32] = bytemuck::cast_slice_mut(buf);
    let row_words = padded / 4;
    for row in 0..height_us {
        let src_start = top_us
            .saturating_add(row)
            .saturating_mul(stride_u)
            .saturating_add(left_us);
        let Some(src) = pixels.get(src_start..src_start.saturating_add(width_us)) else {
            continue;
        };
        let dst_start = row.saturating_mul(row_words);
        let dst_end = dst_start.saturating_add(width_us);
        if let Some(dst) = buf_u32.get_mut(dst_start..dst_end) {
            dst.copy_from_slice(src);
        }
    }
    UploadSource {
        bytes: Cow::Borrowed(scratch.as_slice()),
        bytes_per_row: u32::try_from(padded).unwrap_or(0),
        rows: u32::try_from(height_us).unwrap_or(0),
        origin_x: u32::try_from(left).unwrap_or(0),
        origin_y: u32::try_from(top).unwrap_or(0),
        width: u32::try_from(width).unwrap_or(0),
        height: u32::try_from(height).unwrap_or(0),
        zero_copy: false,
    }
}

/// Extract one 0RGB channel (bits `shift..shift+8` of an `0x00RRGGBB` u32)
/// as a normalized `f64` for the wgpu clear color.
#[must_use]
fn color_channel(background_color: u32, shift: u32) -> f64 {
    let byte = u8::try_from((background_color >> shift) & 0xFF).unwrap_or(u8::MAX);
    f64::from(byte) / 255.0
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use wie_runtime::host::IRect;

    /// A `w × h` frame filled with one color.
    fn frame(w: u32, h: u32, fill: u32) -> Vec<u32> {
        vec![fill; usize::try_from(w.saturating_mul(h)).unwrap_or(0)]
    }

    /// `upload_source` with an unpitched frame (stride == width) and a fresh
    /// scratch — the pre-padding call shape.
    fn src<'a>(
        pixels: &'a [u32],
        w: u32,
        h: u32,
        region: Option<IRect>,
        scratch: &'a mut Vec<u8>,
    ) -> super::UploadSource<'a> {
        super::upload_source(pixels, w, w, h, region, scratch)
    }

    /// The region pixel at frame coordinates (col, row) inside a packed
    /// source, read back as a u32 (0RGB LE).
    fn packed_pixel(bytes: &[u8], bytes_per_row: usize, col: usize, row: usize) -> u32 {
        let off = row
            .saturating_mul(bytes_per_row)
            .saturating_add(col.saturating_mul(4));
        let Some(slot) = bytes.get(off..off.saturating_add(4)) else {
            return u32::MAX;
        };
        u32::from_le_bytes([slot[0], slot[1], slot[2], slot[3]])
    }

    /// The full-frame upload for a naturally 256-aligned pitch is zero-copy:
    /// `640 × 4 = 2560 = 10 × 256`.
    #[test]
    fn full_aligned_pitch_is_zero_copy() {
        let pixels = frame(640, 480, 0x00FF_FFFF);
        let mut scratch = Vec::new();
        let src = src(&pixels, 640, 480, None, &mut scratch);
        assert!(
            src.zero_copy,
            "an aligned full frame must borrow the pixels, not pack them"
        );
        assert_eq!(src.bytes_per_row, 2560);
        assert_eq!(src.rows, 480);
        assert_eq!(
            (src.origin_x, src.origin_y, src.width, src.height),
            (0, 0, 640, 480)
        );
    }

    /// A partial region is packed into a 256-aligned buffer (the alignment
    /// wgpu requires for `write_texture`) carrying the region's pixels, with
    /// the region's origin as the copy origin.
    #[test]
    fn region_borrows_the_frame_at_its_own_pitch() {
        let mut pixels = frame(100, 50, 0x0000_00FF); // blue fill
        // A distinctive pixel inside the region: frame (30, 10).
        let idx = 10_usize.saturating_mul(100).saturating_add(30);
        if let Some(px) = pixels.get_mut(idx) {
            *px = 0x00FF_0000; // red
        }
        let region = IRect {
            left: 20,
            top: 5,
            right: 40,
            bottom: 15,
        };
        let mut scratch = Vec::new();
        let src = src(&pixels, 100, 50, Some(region), &mut scratch);
        // A region is NOT packed: it is a borrow starting at the region's first
        // pixel, at the frame's own pitch. wgpu walks the rows internally.
        assert!(
            src.zero_copy,
            "a region upload must borrow, not pack: the pack copies the region \
             and wgpu copies it again"
        );
        assert_eq!(src.bytes_per_row, 400, "the frame's pitch in bytes");
        assert_eq!(src.rows, 10);
        assert_eq!(
            (src.origin_x, src.origin_y, src.width, src.height),
            (20, 5, 20, 10)
        );
        // The borrowed slice starts at frame (20,5), so its row 5 / col 10 is
        // frame (30,10) — read at the FRAME pitch, not a packed one.
        let word_off = 5_usize.saturating_mul(100).saturating_add(10);
        let pixel = packed_pixel(src.bytes.as_ref(), 400, word_off, 0);
        assert_eq!(pixel, 0x00FF_0000, "the borrow carries the region pixel");
    }

    /// A full frame whose natural pitch is not 256-aligned must be packed
    /// into a padded buffer (the latent-unaligned-width case).
    #[test]
    fn unaligned_full_frame_borrows_without_padding() {
        // 90 words = 360 B/row: not a multiple of 256. `write_texture` accepts
        // any pitch on the queue path (Metal's `buffer_copy_pitch` is 4), so
        // this must upload the frame where it lies rather than pack it.
        let pixels = frame(90, 40, 0x00AB_CDEF);
        let mut scratch = Vec::new();
        let src = src(&pixels, 90, 40, None, &mut scratch);
        assert!(src.zero_copy, "an unaligned pitch is still zero-copy");
        assert_eq!(src.bytes_per_row, 360, "90 × 4, the frame's own pitch");
        assert_eq!(src.rows, 40);
        assert_eq!(
            (src.origin_x, src.origin_y, src.width, src.height),
            (0, 0, 90, 40)
        );
        let pixel = packed_pixel(src.bytes.as_ref(), 360, 0, 0);
        assert_eq!(pixel, 0x00AB_CDEF);
    }

    /// A degenerate region copies nothing (an empty extent); the copy layout
    /// is all zeros so `write_texture` is a no-op-sized call.
    #[test]
    fn degenerate_region_produces_no_copy() {
        let pixels = frame(100, 100, 0);
        let mut scratch = Vec::new();
        let src = src(&pixels, 100, 100, Some(IRect::empty()), &mut scratch);
        assert_eq!((src.width, src.height), (0, 0));
        assert_eq!(src.bytes.as_ref().len(), 0);
    }

    /// A region running past the frame edge is clipped to the frame.
    #[test]
    fn region_is_clipped_to_the_frame() {
        let pixels = frame(50, 50, 0);
        let mut scratch = Vec::new();
        let src = src(
            &pixels,
            50,
            50,
            Some(IRect {
                left: 40,
                top: 40,
                right: 200,
                bottom: 200,
            }),
            &mut scratch,
        );
        assert_eq!(
            (src.origin_x, src.origin_y, src.width, src.height),
            (40, 40, 10, 10)
        );
    }

    /// The region pack must be byte-identical regardless of row count (the
    /// per-row u32 memcpy path writes exactly the region's pixels, padding
    /// rows untouched).
    #[test]
    fn region_borrow_reads_every_row_at_the_frame_pitch() {
        // 31 cols × 4 = 124 B of content per row, at an 80-word frame pitch.
        let pixels = frame(80, 20, 0x0011_2233);
        let region = IRect {
            left: 7,
            top: 3,
            right: 38,
            bottom: 8,
        };
        let mut scratch = Vec::new();
        let src = src(&pixels, 80, 20, Some(region), &mut scratch);
        assert!(src.zero_copy);
        assert_eq!(src.rows, 5);
        assert_eq!(src.bytes_per_row, 320, "80 words * 4 B");
        let bytes = src.bytes.as_ref();
        // Reading at `bytes_per_row` from the borrow start must land on every
        // row of the region, and only within it.
        for row in 0_usize..5 {
            for col in 0_usize..31 {
                let off = row
                    .saturating_mul(320)
                    .saturating_add(col.saturating_mul(4));
                let slot = &bytes[off..off.saturating_add(4)];
                assert_eq!(
                    u32::from_le_bytes([slot[0], slot[1], slot[2], slot[3]]),
                    0x0011_2233,
                    "row {row} col {col} must round-trip"
                );
            }
        }
    }

    /// The borrow has to cover the whole copy or fall back: a frame buffer that
    /// ends before the last region row must not be read past its end.
    #[test]
    fn short_frame_falls_back_to_the_pack() {
        let pixels = frame(80, 4, 0x0011_2233);
        let region = IRect {
            left: 0,
            top: 0,
            right: 80,
            bottom: 20, // taller than the buffer
        };
        let mut scratch = Vec::new();
        let src = src(&pixels, 80, 20, Some(region), &mut scratch);
        assert!(!src.zero_copy, "an over-long region must not borrow");
        // Exactly the rows the buffer holds are present; the rest stays zero.
        // The fallback pack uses a 256-aligned pitch: 320 B → 512 B.
        assert_eq!(src.bytes_per_row, 512);
        let bytes = src.bytes.as_ref();
        let last_real = 3_usize.saturating_mul(512);
        assert_eq!(
            u32::from_le_bytes([
                bytes[last_real],
                bytes[last_real + 1],
                bytes[last_real + 2],
                bytes[last_real + 3]
            ]),
            0x0011_2233,
            "the last row the buffer holds is packed"
        );
        let missing = 4_usize.saturating_mul(512);
        assert_eq!(
            &bytes[missing..missing + 4],
            &[0, 0, 0, 0],
            "rows past the buffer are left zeroed, not read"
        );
    }

    /// The guest-texture blit, proven without a window: the SAME pipeline, the
    /// SAME bind group and the SAME shader the presenter uses, drawn into an
    /// offscreen texture instead of a drawable. A 0RGB clear colour rendered
    /// into a [`RenderTarget`] must come out of the blit unchanged — one
    /// texel-for-texel pass is what "no readback, no upload" has to mean.
    ///
    /// Skips (rather than fails) when the host has no GPU: `shared_gpu()` is
    /// `None` on a non-Apple target, where this module is compiled out anyway.
    #[test]
    fn the_blit_samples_a_guest_render_target_unchanged() {
        use wie_runtime::host::shared_gpu;

        let Some(device_state) = shared_gpu() else {
            return;
        };
        let shared = match super::SharedGpu::create() {
            Ok(shared) => shared,
            Err(_) => return,
        };
        const SIZE: u32 = 8;
        const CLEAR_0RGB: u32 = 0x00C8_1020;
        let target =
            wie_runtime::host::RenderTarget::new(std::sync::Arc::clone(&device_state), SIZE, SIZE)
                .expect("render target");
        target.clear(CLEAR_0RGB, &[]);

        // The "drawable": offscreen, so a test can read it back.
        let output = shared.device().create_texture(&wgpu::TextureDescriptor {
            label: Some("blit test output"),
            size: wgpu::Extent3d {
                width: SIZE,
                height: SIZE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = output.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = super::guest_frame_bind_group(&shared, &target);
        let pipeline = shared
            .pipeline_for(wgpu::TextureFormat::Bgra8Unorm)
            .expect("blit pipeline");
        let mut encoder = shared
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("blit test pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        // Clear to black first: anything non-black in the
                        // result was drawn by the blit.
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        // A texture→buffer copy needs a 256-aligned row pitch, so the row is
        // padded and the assertions below walk it row by row.
        let pitch = super::COPY_BYTES_PER_ROW_ALIGNMENT as u32;
        let readback = shared.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("blit test readback"),
            size: u64::from(pitch) * u64::from(SIZE),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &output,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pitch),
                    rows_per_image: Some(SIZE),
                },
            },
            wgpu::Extent3d {
                width: SIZE,
                height: SIZE,
                depth_or_array_layers: 1,
            },
        );
        shared.queue().submit(Some(encoder.finish()));
        let mapped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&mapped);
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                flag.store(result.is_ok(), std::sync::atomic::Ordering::SeqCst);
            });
        assert!(
            shared
                .device()
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: None,
                })
                .is_ok(),
            "the blit submission must complete"
        );
        assert!(
            mapped.load(std::sync::atomic::Ordering::SeqCst),
            "the readback buffer must map"
        );
        let words: Vec<u32> = {
            let view = readback.slice(..).get_mapped_range().expect("mapped range");
            let row_bytes = usize::try_from(SIZE * 4).unwrap_or(0);
            let pitch_bytes = usize::try_from(pitch).unwrap_or(0);
            (0..usize::try_from(SIZE).unwrap_or(0))
                .flat_map(|row| {
                    let start = row * pitch_bytes;
                    let row_view = view.get(start..start + row_bytes).expect("row in range");
                    row_view
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|texel| {
                            u32::from_ne_bytes([texel[0], texel[1], texel[2], texel[3]])
                                & 0x00FF_FFFF
                        })
                        .collect::<Vec<u32>>()
                })
                .collect()
        };
        readback.unmap();
        assert_eq!(words.len(), usize::try_from(SIZE * SIZE).unwrap_or(0));
        assert!(
            words.iter().all(|&pixel| pixel == CLEAR_0RGB),
            "every blitted texel must carry the guest's clear colour, got {:08x?}",
            &words[..words.len().min(8)]
        );
    }
}
