//! One device's render target: three `IOSurface`-backed colour textures in
//! rotation, the depth texture that goes with each, and the CPU readback the
//! consumers that need bytes use.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use safe_metal::iosurface::{self, IoSurface};
use safe_metal::texture::{PixelFormat, StorageMode, Texture, TextureDescriptor, TextureUsage};

use super::GpuDevice;

/// Surfaces in rotation, and therefore frames in flight.
///
/// Three is the smallest count that keeps both the surface a frame is drawing
/// into and the one the compositor may still be reading out of the way of the
/// next frame. The same count rotates the depth textures, because a depth test
/// against the previous frame's depths would be a different picture than the CPU
/// renderer's.
pub const SURFACE_COUNT: usize = 3;

/// The texel format every render target uses.
///
/// `Bgra8Unorm`, matching the layer presenter's own surfaces: a 0RGB `u32`
/// frame's little-endian bytes are `B,G,R,0`, so a CPU upload and this target's
/// texels are the same encoding, the readback is `word & 0x00FF_FFFF`, and the
/// compositor reads the surface without a conversion. An `Rgba8` target would
/// swap R and B.
pub const TARGET_FORMAT: PixelFormat = PixelFormat::Bgra8Unorm;

/// The depth format the GPU path tests against.
///
/// `Depth32Float` is float-exact, which is what the CPU renderer's `f32` depth
/// buffer compares; a packed 24-bit format would quantise where the CPU does
/// not. `Private`: the CPU never reads depth, and D3D9 keeps a depth surface's
/// contents across frames until the guest clears it, so the attachment cannot be
/// `Memoryless` (which is undefined outside its own pass).
const DEPTH_FORMAT: PixelFormat = PixelFormat::Depth32Float;

/// One colour surface: the `IOSurface` the frame is drawn into and the Metal
/// texture view of it.
struct Surface {
    /// The surface the compositor is handed. Kept because the texture retains
    /// the surface too, but naming it directly is what the presenter needs.
    iosurface: IoSurface,
    /// The render attachment drawn into: a texture over `iosurface`.
    texture: Texture,
}

/// How many frames were started and how many finished, plus the surface of the
/// newest finish.
///
/// A condvar rather than a spin: the readback path is synchronous host code that
/// has to wait for the GPU, and parking costs no CPU where a spin loop would burn
/// a core in a guest that renders faster than it presents.
///
/// The counters are what make the wait correct: a `readback` call after a flush
/// must wait for *that* frame, not for whichever frame happened to finish first,
/// otherwise it would read the surface of an earlier frame out of the rotation.
#[derive(Default)]
struct Completion {
    signal: Condvar,
    state: Mutex<CompletionState>,
}

#[derive(Default)]
struct CompletionState {
    /// Frames committed so far.
    started: u64,
    /// Frames the GPU has finished.
    completed: u64,
    /// The surface of the newest *successful* finish (`index + 1`, `0` = none).
    newest: u64,
}

impl Completion {
    /// Count a frame that is about to be committed.
    fn start(&self) {
        let mut state = self.lock();
        state.started = state.started.saturating_add(1);
    }

    /// Record that the frame writing surface `index` finished (or that it
    /// failed, with `None`).
    fn finish(&self, index: Option<usize>) {
        let mut state = self.lock();
        state.completed = state.completed.saturating_add(1);
        if let Some(index) = index {
            state.newest = u64::try_from(index).unwrap_or(0).saturating_add(1);
        }
        self.signal.notify_all();
    }

    /// The surface of the newest finished frame, once every started frame has
    /// finished, or `None` when that did not happen inside `timeout` or the
    /// newest frame reported a failure.
    fn wait(&self, timeout: std::time::Duration) -> Option<usize> {
        let mut state = self.lock();
        let deadline = std::time::Instant::now() + timeout;
        if state.started == 0 {
            return None;
        }
        loop {
            if state.completed >= state.started {
                // `newest` is `index + 1`, so `0` means no frame ever finished.
                let index = usize::try_from(state.newest.checked_sub(1)?).ok()?;
                return Some(index);
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            state = match self.signal.wait_timeout(state, remaining) {
                Ok((state, _)) => state,
                // A poisoned mutex means a panicking completion handler; the
                // readback then reports "no frame" instead of panicking too.
                Err(poison) => poison.into_inner().0,
            };
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CompletionState> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poison) => poison.into_inner(),
        }
    }
}

/// An offscreen render target for one guest window.
///
/// Sized at the guest's own render resolution (the D3D9 backbuffer, so
/// `WIE_D3D9_SCALE` divides it exactly as on the CPU path). The presenter
/// nearest-scales it into the host window, which is what the CPU path's
/// `stretch_nearest` blit does.
pub struct RenderTarget {
    device: Arc<GpuDevice>,
    width: u32,
    height: u32,
    surfaces: Vec<Surface>,
    /// The depth texture that goes with `surfaces[i]`.
    depth: Vec<Texture>,
    /// How many frames have been flushed into this target. Bumped by the
    /// renderer's flush, and the key the readback cache is validated against: a
    /// consumer that reads the same frame twice pays one readback.
    renders: AtomicU64,
    /// The completion of the newest flushed frame.
    completion: Completion,
    /// The slot a DXGI swap chain's guest draws into (`index + 1`, `0` = it has
    /// drawn nothing yet). See [`Self::present_drawn`].
    drawn: AtomicUsize,
    /// The last readback, tagged with the `renders` value it describes.
    cached_readback: Mutex<Option<(u64, Arc<Vec<u32>>)>>,
    /// The bound depth-stencil surface's guest VA whose contents the depth
    /// textures hold (`0` = never initialised).
    depth_surface: AtomicU64,
    /// Whether rotation slot `i`'s depth attachment already holds a defined
    /// value. A fresh target starts undefined, which is why this lives on the
    /// target rather than in the renderer: a resize creates a new target and the
    /// depth textures with it.
    depth_initialized: Vec<AtomicBool>,
}

impl std::fmt::Debug for RenderTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderTarget")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("surfaces", &self.surfaces.len())
            .field("renders", &self.renders.load(Ordering::Relaxed))
            .finish()
    }
}

impl RenderTarget {
    /// Create a `width`×`height` target on `device`.
    ///
    /// Each surface is an `IOSurface` with a `RenderTarget | ShaderRead` texture
    /// over it: `ShaderRead` because a pixel shader can sample the backbuffer
    /// (`SetTexture` on the device's own backbuffer texture), `RenderTarget`
    /// because the frame is drawn into it.
    ///
    /// # Errors
    ///
    /// `width`/`height` is zero or past the device's texture limit, or Metal
    /// refused one of the surfaces.
    pub fn new(device: Arc<GpuDevice>, width: u32, height: u32) -> Result<Self, String> {
        if width == 0 || height == 0 {
            return Err(format!("render target {width}x{height} has no area"));
        }
        let limit = device.max_texture_size_2d();
        if width > limit || height > limit {
            return Err(format!(
                "render target {width}x{height} exceeds the device limit {limit}"
            ));
        }
        let usage = TextureUsage::RENDER_TARGET | TextureUsage::SHADER_READ;
        let mut surfaces = Vec::with_capacity(SURFACE_COUNT);
        let mut depth = Vec::with_capacity(SURFACE_COUNT);
        for _ in 0..SURFACE_COUNT {
            let iosurface = IoSurface::new(width, height, TARGET_FORMAT)
                .map_err(|error| format!("render target {width}x{height} IOSurface: {error}"))?;
            let texture = iosurface::texture_from(device.device(), &iosurface, usage)
                .map_err(|error| format!("render target {width}x{height} texture: {error}"))?;
            surfaces.push(Surface { iosurface, texture });
            depth.push(
                Texture::new(
                    device.device(),
                    &TextureDescriptor::new(width, height, DEPTH_FORMAT)
                        .with_storage_mode(StorageMode::Private)
                        .with_usage(TextureUsage::RENDER_TARGET),
                )
                .map_err(|error| format!("depth texture {width}x{height}: {error}"))?,
            );
        }
        Ok(Self {
            device,
            width,
            height,
            surfaces,
            depth,
            renders: AtomicU64::new(0),
            completion: Completion::default(),
            drawn: AtomicUsize::new(0),
            cached_readback: Mutex::new(None),
            depth_surface: AtomicU64::new(0),
            depth_initialized: (0..SURFACE_COUNT).map(|_| AtomicBool::new(false)).collect(),
        })
    }

    /// Target width in texels.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Target height in texels.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Whether this target already has exactly `width`×`height` texels — the
    /// check a renderer makes before reusing the target it holds.
    #[must_use]
    pub fn matches(&self, width: u32, height: u32) -> bool {
        self.width == width && self.height == height
    }

    /// The device this target lives on.
    #[must_use]
    pub fn device(&self) -> &Arc<GpuDevice> {
        &self.device
    }

    /// The colour texture for rotation slot `index`, or `None` when the index is
    /// past the rotation.
    #[must_use]
    pub fn surface_texture(&self, index: usize) -> Option<&Texture> {
        self.surfaces.get(index).map(|surface| &surface.texture)
    }

    /// The depth texture that goes with rotation slot `index`.
    #[must_use]
    pub fn depth_texture(&self, index: usize) -> Option<&Texture> {
        self.depth.get(index)
    }

    /// Count a frame that is about to be committed. Its completion handler calls
    /// [`Self::finish_frame`], and [`Self::readback`] waits for it by count.
    pub(crate) fn frame_started(&self) {
        self.renders.fetch_add(1, Ordering::Relaxed);
        self.completion.start();
    }

    /// Report the completion of the frame that wrote surface `index` (or that it
    /// failed, with `None`). Called from the command buffer's completion
    /// handler, which is what makes "the compositor never sees a half-rendered
    /// surface" true by construction.
    pub(crate) fn finish_frame(&self, index: Option<usize>) {
        self.completion.finish(index);
    }

    /// Note that a swap chain's guest draws its next frame into slot `index`.
    pub(crate) fn note_drawn(&self, index: usize) {
        self.drawn.store(index.saturating_add(1), Ordering::Relaxed);
    }

    /// `IDXGISwapChain::Present`: make what was drawn the newest frame.
    ///
    /// A D3D11 guest draws every frame into buffer 0, one submission per draw,
    /// so the screen gets a copy: the buffer itself would show frames half
    /// drawn. The copy is committed after the draws, on the same queue. Returns
    /// whether there is a frame.
    pub(crate) fn present_drawn(self: &Arc<Self>) -> Result<bool, String> {
        let Some(source) = self.drawn.load(Ordering::Relaxed).checked_sub(1) else {
            return Ok(false);
        };
        // Waiting for the frame before keeps the guest from running ahead of the
        // GPU, as DXGI's frame latency limit does.
        let shown = self.completion.wait(std::time::Duration::from_secs(2));
        let Some(from) = self.surface_texture(source) else {
            return Ok(false);
        };
        self.copy_to_screen(from, [Some(source), shown])
    }

    /// Make a copy of `source`, which has this target's size and format, the
    /// newest frame. For a swap chain whose images are textures of its own.
    pub(crate) fn present_texture(self: &Arc<Self>, source: &Texture) -> Result<bool, String> {
        let shown = self.completion.wait(std::time::Duration::from_secs(2));
        self.copy_to_screen(source, [None, shown])
    }

    /// Copy `from` into a surface that is not one of `taken`, and count it as a
    /// frame.
    fn copy_to_screen(
        self: &Arc<Self>,
        from: &Texture,
        taken: [Option<usize>; 2],
    ) -> Result<bool, String> {
        let in_use = |index: &usize| {
            let surface = self.surfaces.get(*index);
            surface.is_some_and(|surface| surface.iosurface.is_in_use())
        };
        let Some(dest) = (0..SURFACE_COUNT)
            .filter(|index| !taken.contains(&Some(*index)))
            .min_by_key(|index| in_use(index))
        else {
            return Ok(false);
        };
        let Some(to) = self.surface_texture(dest) else {
            return Ok(false);
        };
        let failed = |error: safe_metal::Error| format!("present copy: {error}");
        let command_buffer = self.device.queue().command_buffer().map_err(failed)?;
        let encoder = safe_metal::blit::begin(&command_buffer).map_err(failed)?;
        let whole = safe_metal::blit::TextureRegion {
            slice: 0,
            mip: 0,
            origin: [0; 3],
            size: [self.width, self.height, 1],
        };
        encoder
            .copy_region(from, &whole, to, 0, 0, [0; 3])
            .map_err(failed)?;
        drop(encoder);
        let target = Arc::clone(self);
        command_buffer.add_completed_handler(move |status| {
            target.finish_frame(status.is_terminal().then_some(dest));
        });
        self.frame_started();
        let _committed = command_buffer.commit();
        Ok(true)
    }

    /// The newest frame's `IOSurface`, waiting for the GPU if it has not
    /// finished.
    ///
    /// `None` when no frame has ever been drawn, or the last one failed, or the
    /// GPU did not finish within the timeout — the presenter keeps whatever it
    /// had rather than showing a torn surface.
    #[must_use]
    pub fn presented_surface(&self) -> Option<&IoSurface> {
        let index = self.completion.wait(std::time::Duration::from_secs(2))?;
        self.surfaces.get(index).map(|surface| &surface.iosurface)
    }

    /// The target's newest frame as a 0RGB CPU buffer (`width * height` words,
    /// stride `width`), read once per render.
    ///
    /// This is the "consumer needs pixels" path: the frame-capture hash, the
    /// `--screenshot` writer and a device falling back to the CPU renderer. The
    /// layer presenter takes the surface itself, so only byte consumers do.
    ///
    /// `None` when the readback failed (a poisoned cache, an unlockable surface,
    /// no finished frame) — the caller keeps whatever it had rather than
    /// presenting a black frame as if it were content.
    #[must_use]
    pub fn readback(&self) -> Option<Arc<Vec<u32>>> {
        let renders = self.renders.load(Ordering::Relaxed);
        let mut cache = match self.cached_readback.lock() {
            Ok(cache) => cache,
            Err(poison) => poison.into_inner(),
        };
        if let Some((cached_renders, pixels)) = cache.as_ref()
            && *cached_renders == renders
        {
            return Some(Arc::clone(pixels));
        }
        let pixels = Arc::new(self.read_surface()?);
        *cache = Some((renders, Arc::clone(&pixels)));
        Some(pixels)
    }

    /// Write a whole CPU frame into rotation slot `index` and record it as a
    /// finished frame.
    ///
    /// This is the Direct2D-onto-a-swap-chain-surface path: the 2D rasterizer
    /// produces the pixels and the chain's target is handed the texels, so the
    /// next `Present` publishes them. Recording the frame is what makes
    /// [`Self::presented_surface`] and [`Self::readback`] hand it out — a CPU
    /// frame starts and finishes inside this call, with no GPU in between.
    ///
    /// # Errors
    ///
    /// `index` is past the rotation, `pixels` is shorter than one
    /// `width * height` frame, or Metal refused the upload.
    pub fn upload(&self, index: usize, pixels: &[u32]) -> Result<(), String> {
        let Some(texture) = self.surface_texture(index) else {
            return Err(format!(
                "rotation slot {index} is past the {SURFACE_COUNT} a target holds"
            ));
        };
        let width = usize::try_from(self.width).unwrap_or(0);
        let height = usize::try_from(self.height).unwrap_or(0);
        let expected = width.saturating_mul(height);
        if pixels.len() < expected {
            return Err(format!(
                "upload of {} pixels is short of the {}x{} target",
                pixels.len(),
                self.width,
                self.height
            ));
        }
        let mut bytes = Vec::with_capacity(expected.saturating_mul(4));
        for pixel in pixels.iter().take(expected) {
            // A 0xAARRGGBB word's little-endian bytes are B, G, R, A, which is
            // exactly what this target's `Bgra8Unorm` texels are.
            bytes.extend_from_slice(&pixel.to_le_bytes());
        }
        let stride = u32::try_from(width.saturating_mul(4)).unwrap_or(u32::MAX);
        self.note_drawn(index);
        self.frame_started();
        let result = texture
            .replace_region(0, 0, 0, self.width, self.height, &bytes, stride)
            .map_err(|error| format!("upload {}x{}: {error}", self.width, self.height));
        self.finish_frame(result.is_ok().then_some(index));
        result
    }

    /// Copy the newest finished surface's texels into 0RGB words.
    fn read_surface(&self) -> Option<Vec<u32>> {
        let index = self.completion.wait(std::time::Duration::from_secs(2))?;
        let surface = self.surfaces.get(index)?;
        let guard = surface.iosurface.lock_read().ok()?;
        let width = usize::try_from(self.width).ok()?;
        let height = usize::try_from(self.height).ok()?;
        let mut words = Vec::with_capacity(width.checked_mul(height)?);
        for row in 0..u32::try_from(height).ok()? {
            let bytes = guard.row(row)?;
            let bytes = bytes.get(..width.checked_mul(4)?)?;
            // B,G,R,A → 0RGB: the alpha byte is dropped, exactly like the CPU
            // paths' `D3DCOLOR_RGB_MASK`.
            words.extend(bytes.as_chunks::<4>().0.iter().map(|texel| {
                u32::from_ne_bytes([texel[0], texel[1], texel[2], texel[3]]) & 0x00FF_FFFF
            }));
        }
        Some(words)
    }

    /// Claim slot `index`'s initial depth clear: `true` the first time a frame
    /// writes that surface, so its pass's depth load action is D3D9's `1.0`
    /// rather than whatever undefined memory the attachment holds.
    pub(crate) fn claim_depth_initial_clear(&self, index: usize) -> bool {
        self.depth_initialized
            .get(index)
            .is_some_and(|flag| !flag.swap(true, Ordering::Relaxed))
    }

    /// Whether the bound depth-stencil surface has changed since the depth
    /// textures were last cleared, and if so record the new one.
    ///
    /// The renderer calls this when a frame's first depth-using draw arrives: a
    /// different bound surface must start from D3D9's initial `1.0` rather than
    /// inherit the previous surface's depths.
    pub(crate) fn take_depth_surface_change(&self, surface: u64) -> bool {
        let previous = self.depth_surface.swap(surface, Ordering::Relaxed);
        previous != surface
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic)]
mod tests {
    use super::{DEPTH_FORMAT, RenderTarget, SURFACE_COUNT, TARGET_FORMAT};
    use std::sync::Arc;

    /// A target allocates one surface per rotation slot, each an IOSurface at
    /// the guest's own render size, and refuses the sizes Metal would reject
    /// instead of letting validation abort later.
    #[test]
    fn a_target_has_one_surface_per_slot_and_needs_area() {
        let Some(device) = crate::gpu::shared_gpu() else {
            return;
        };
        let target = RenderTarget::new(Arc::clone(&device), 8, 4).expect("render target");
        assert!(target.matches(8, 4));
        assert!(!target.matches(4, 8), "a target is orientation-specific");
        for index in 0..SURFACE_COUNT {
            let texture = target.surface_texture(index).expect("a rotation surface");
            assert_eq!((texture.width(), texture.height()), (8, 4));
            assert_eq!(texture.pixel_format(), TARGET_FORMAT);
            let depth = target.depth_texture(index).expect("a rotation depth");
            assert_eq!(depth.pixel_format(), DEPTH_FORMAT);
        }
        assert!(
            target.surface_texture(SURFACE_COUNT).is_none(),
            "the rotation is exactly SURFACE_COUNT surfaces"
        );

        assert!(RenderTarget::new(Arc::clone(&device), 0, 4).is_err());
        assert!(RenderTarget::new(Arc::clone(&device), 4, 0).is_err());
        let limit = device.max_texture_size_2d();
        assert!(RenderTarget::new(Arc::clone(&device), limit.saturating_add(1), 2).is_err());
    }
}
