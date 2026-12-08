//! Core Animation (IOSurface) present backend — no Metal.
//!
//! The guest thread publishes [`SurfaceFrame`]s (0RGB u32, top-down); this
//! module CPU-copies them into IOSurfaces and hands the newest one to the
//! window server as a CALayer's `contents`. A frame a GPU renderer drew is
//! already an IOSurface (`SurfaceFrame::gpu`), so that one is published as it
//! stands — no copy — once its command buffer finished. The window server composites the
//! surface directly: there is no `MTLDevice`, no command queue and no drawable
//! pool, which is what the Metal path costs ~90 MB of "Owned physical footprint
//! (unmapped) (graphics)" for while a window draws.
//!
//! # Why several surfaces
//!
//! A layer's `contents` is read by the compositor asynchronously. Writing the
//! next frame into the surface that is *still on screen* would tear, and
//! re-assigning the same surface to `contents` does not reliably make Core
//! Animation recomposite, so a blinking caret written in place could simply not
//! appear. Each present therefore publishes a DIFFERENT surface from a small
//! rotation ([`SURFACE_COUNT`]), picked to avoid the one currently displayed and
//! the ones the compositor still holds (`IOSurfaceGetUseCount`).
//!
//! # Partial regions, and why they need a generation check
//!
//! A frame's `region` is the rect that changed since the previous PUBLISH, so a
//! region upload is only valid onto a surface that already holds that previous
//! frame — tracked per surface as the generation it was last synced to. When the
//! target surface is not current (it was behind the compositor, or the frame's
//! predecessor never reached it) the whole frame is written instead: the pixel
//! buffer always carries the full frame, so the region is a pure optimization,
//! never a correctness dependency. [`LayerPresenter::force_full`] widens that to
//! the generation-gap case.
//!
//! # Fidelity
//!
//! `contentsGravity = kCAGravityResize` stretches the surface across the
//! layer's bounds (the guest frame is LOGICAL pixels and the layer covers the
//! window), and `minificationFilter`/`magnificationFilter = kCAFilterNearest`
//! match the guest pixel grid one-to-one, so a Retina window shows each guest pixel as an
//! exact N×N block instead of a resampled blur.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString};
use objc2_foundation::{CGPoint, CGRect, CGSize};
use objc2_io_surface::{
    IOSurfaceLockOptions, IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceHeight,
    kIOSurfacePixelFormat, kIOSurfaceWidth,
};
use objc2_quartz_core::{
    CAAutoresizingMask, CALayer, CATransaction, kCAFilterNearest, kCAGravityResize,
};
use wie_runtime::host::{IRect, SurfaceFrame};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use super::present::PresentOutcome;

/// Surfaces in rotation.
///
/// Three is the smallest count that keeps the surface on screen and the one the
/// compositor is retiring both out of the way of the one being written. The
/// memory cost is `3 × w × h × 4` bytes — 21.7 MB for the 1710×1107 guest
/// window the footprint comparison used, against the Metal path's ~90 MB of
/// graphics working memory.
const SURFACE_COUNT: usize = 3;

/// Bytes per pixel of the guest frame (`0RGB` u32 words).
const BYTES_PER_PIXEL: i32 = 4;

/// `'BGRA'` — the surface pixel format.
///
/// In memory a guest pixel is B,G,R,0 (a little-endian `0x00RRGGBB` word), which
/// is exactly BGRA8 byte order, so the copy is a plain word-for-word move.
///
/// The alpha byte still needs a fix-up: guest pixels are 0RGB, so it is ALWAYS
/// 0, and an IOSurface handed to Core Animation with alpha 0 composites as a
/// fully transparent window (measured: a blank white view). `'BGRX'`, which
/// would make the fourth byte don't-care, is not accepted by the compositor at
/// all — measured, same blank window — so [`OPAQUE_ALPHA`] is OR-ed into every
/// word instead. The GPU render target forces its alpha the same way.
const PIXEL_FORMAT_BGRA: i32 = 0x4247_5241;

/// The alpha byte an opaque pixel word needs (guest frames are 0RGB).
const OPAQUE_ALPHA: u32 = 0xFF00_0000;

/// `IOSurfaceLock`'s option word: a plain read-write lock (no `ReadOnly`, no
/// `AvoidSync`) — the CPU wants the surface quiesced while it writes.
const LOCK_OPTIONS: IOSurfaceLockOptions = IOSurfaceLockOptions(0);

/// One rotated IOSurface plus what it currently holds.
struct FrameSurface {
    surface: CFRetained<IOSurfaceRef>,
    /// The publish generation whose FULL frame this surface holds, or `None`
    /// when it has never been written. A region delta is relative to the
    /// previous publish, so it may only be applied over exactly that
    /// generation.
    synced: Option<u64>,
}

/// Core Animation present backend for one winit window.
pub(crate) struct LayerPresenter {
    /// The winit window, kept so the presenter can re-read its NSView (bounds,
    /// size) — the app holds its own clone.
    window: Arc<Window>,
    /// The sublayer of the window's backing layer whose `contents` is a guest
    /// frame. Kept alive here; the superlayer also retains it.
    layer: Retained<CALayer>,
    /// The layer frame last pushed to AppKit, in POINTS, so a resize only
    /// touches the layer when the view actually changed size.
    layer_size: (f64, f64),
    /// The rotated surfaces; empty until the first frame fixes the size.
    surfaces: Vec<FrameSurface>,
    /// Surface pixel size (the guest frame's LOGICAL size).
    width: u32,
    height: u32,
    /// Where the next [`LayerPresenter::pick_target`] scan starts (round robin).
    next: usize,
    /// Index of the surface currently assigned to `layer.contents`.
    front: Option<usize>,
    /// Generation of the last frame published to the layer.
    last_published: Option<u64>,
    /// Generation-gap fallback: `true` when the surfaces may NOT all hold the
    /// previous frame, so the next write must cover a whole surface whatever
    /// the frame's region says. A frame's region is relative to the previous
    /// PUBLISH; if that publish did not reach the surfaces (an error, a size
    /// recreation) a region-limited write would lose the difference for good.
    force_full: bool,
}

impl LayerPresenter {
    /// Attach the guest-frame layer to `window`'s NSView and size it.
    ///
    /// `wantsLayer` is what makes AppKit create the view's backing layer; the
    /// guest frame then goes into a sublayer of it, which keeps AppKit's own
    /// layer contents untouched (nothing on this path draws through the view).
    pub(crate) fn init(window: &Arc<Window>) -> Result<Self> {
        let layer = attach_frame_layer(window)?;
        let mut presenter = Self {
            window: Arc::clone(window),
            layer,
            layer_size: (0.0, 0.0),
            surfaces: Vec::new(),
            width: 0,
            height: 0,
            next: 0,
            front: None,
            last_published: None,
            force_full: true,
        };
        presenter.fit_layer()?;
        Ok(presenter)
    }

    /// The window changed size: re-fit the layer to the view.
    ///
    /// The layer has to cover the whole client area, or the window shows the
    /// previous surface squeezed into an old rect. `resize` is the one place
    /// that must happen before the next frame arrives; every present re-checks
    /// it as well (a no-op unless the view size actually changed).
    pub(crate) fn resize(&mut self, _width: u32, _height: u32) {
        if let Err(error) = self.fit_layer() {
            tracing::warn!(target: "wiegui", %error, "layer present: resize failed");
        }
    }

    /// Copy `frame` into a free surface and publish it.
    ///
    /// `window_w/h` is the client area in PHYSICAL pixels; the layer is sized
    /// from the view itself, so both are ignored.
    pub(crate) fn present(
        &mut self,
        frame: SurfaceFrame,
        _window_w: u32,
        _window_h: u32,
    ) -> Result<PresentOutcome> {
        let outcome = self.present_inner(frame);
        if !matches!(outcome, Ok(PresentOutcome::Drawn)) {
            // The frame never reached the surface: the next write must cover a
            // whole surface regardless of its region.
            self.force_full = true;
        }
        outcome
    }

    /// The write + publish core of [`LayerPresenter::present`].
    fn present_inner(&mut self, frame: SurfaceFrame) -> Result<PresentOutcome> {
        let SurfaceFrame {
            width: frame_w_raw,
            stride: frame_stride,
            height: frame_h_raw,
            pixels,
            background_color: _,
            region,
            generation,
            gpu,
        } = frame;
        // A GPU frame already lives in an `IOSurface` the guest renderer drew
        // into, and the target only hands one over once its command buffer
        // finished — so publishing it is a `contents` swap, not a copy. The CPU
        // surfaces this presenter rotates are untouched by it, which is why the
        // next CPU frame has to cover a whole surface.
        if let Some(target) = gpu {
            self.force_full = true;
            self.front = None;
            let outcome = publish_surface(&self.layer, &target);
            if matches!(outcome, Ok(PresentOutcome::Drawn)) {
                self.last_published = Some(generation);
            }
            return outcome;
        }
        let (pixels, stride) = (pixels, frame_stride);
        let frame_w = frame_w_raw.max(1);
        let frame_h = frame_h_raw.max(1);
        // A fresh surface set is blank, so the first write into each one must
        // cover it fully.
        if self.surfaces.is_empty() || (self.width, self.height) != (frame_w, frame_h) {
            self.allocate(frame_w, frame_h)?;
            self.force_full = true;
        }
        self.fit_layer()?;

        let previous = self.last_published;
        let target = self.pick_target();
        // The delta path is only valid over the previous generation; a gap (or
        // a force-full) makes the region meaningless.
        let delta = if self.force_full { None } else { region };
        let target_is_current =
            matches!(previous, Some(previous) if self.synced(target) == Some(previous));
        let mut wrote_full = false;
        match delta.filter(|_| target_is_current) {
            Some(rect) => self.write_rect(target, &pixels, stride, frame_w, frame_h, rect)?,
            None => {
                self.write_full(target, &pixels, stride, frame_w, frame_h)?;
                wrote_full = true;
            }
        }
        self.set_synced(target, Some(generation));
        // Keep the spare surfaces on the same delta. They are what later
        // presents rotate onto, so catching them up here is what lets those
        // presents stay region-sized instead of re-writing a whole frame each
        // time. The surface on screen and any surface the compositor still
        // references are left alone: writing into those would tear.
        if let (false, Some(rect)) = (wrote_full, region) {
            for index in 0..self.surfaces.len() {
                if index == target || Some(index) == self.front {
                    continue;
                }
                if !matches!(previous, Some(previous) if self.synced(index) == Some(previous)) {
                    continue;
                }
                if self.in_use(index) {
                    continue;
                }
                self.write_rect(index, &pixels, stride, frame_w, frame_h, rect)?;
                self.set_synced(index, Some(generation));
            }
        }
        // Release the guest's frame buffer before the publish so the caller's
        // `Arc::try_unwrap` hand-back succeeds (see `ensure_surface`): the
        // pixels are already in the surface.
        drop(pixels);
        self.publish(target)?;
        self.front = Some(target);
        self.last_published = Some(generation);
        if wrote_full {
            self.force_full = false;
        }
        Ok(PresentOutcome::Drawn)
    }

    /// Create a full set of surfaces at `width`×`height`, replacing any
    /// previous set.
    fn allocate(&mut self, width: u32, height: u32) -> Result<()> {
        let mut surfaces = Vec::with_capacity(SURFACE_COUNT);
        for _ in 0..SURFACE_COUNT {
            surfaces.push(FrameSurface {
                surface: create_surface(width, height)?,
                synced: None,
            });
        }
        self.surfaces = surfaces;
        self.width = width;
        self.height = height;
        self.next = 0;
        self.front = None;
        self.last_published = None;
        tracing::debug!(
            target: "wiegui",
            width,
            height,
            surfaces = SURFACE_COUNT,
            "layer present: allocated IOSurfaces"
        );
        Ok(())
    }

    /// Choose the surface this present writes into.
    ///
    /// Round robin from the last choice, skipping the surface on screen and
    /// preferring one the compositor no longer references. When every spare is
    /// still held (frames faster than the compositor retires them) the rotation
    /// order wins — a tear is never correct, but neither is dropping the frame,
    /// and the compositor holds a surface for a frame or two at most.
    fn pick_target(&mut self) -> usize {
        let count = self.surfaces.len();
        if count == 0 {
            return 0;
        }
        let mut target = None;
        for step in 0..count {
            let index = (self.next + step) % count;
            if Some(index) != self.front && !self.in_use(index) {
                target = Some(index);
                break;
            }
        }
        if target.is_none() {
            target = (0..count)
                .map(|step| (self.next + step) % count)
                .find(|index| Some(*index) != self.front);
        }
        let target = target.unwrap_or(0);
        self.next = (target + 1) % count;
        target
    }

    /// The generation `index`'s surface was last synced to, if any.
    fn synced(&self, index: usize) -> Option<u64> {
        self.surfaces.get(index).and_then(|slot| slot.synced)
    }

    fn set_synced(&mut self, index: usize, generation: Option<u64>) {
        if let Some(slot) = self.surfaces.get_mut(index) {
            slot.synced = generation;
        }
    }

    /// Whether the compositor (or anyone else) still holds this surface.
    fn in_use(&self, index: usize) -> bool {
        self.surfaces
            .get(index)
            .is_some_and(|slot| slot.surface.use_count() > 0)
    }

    /// Write the whole frame into surface `index`.
    fn write_full(
        &self,
        index: usize,
        pixels: &[u32],
        stride: u32,
        frame_w: u32,
        frame_h: u32,
    ) -> Result<()> {
        self.write_region_at(
            index,
            pixels,
            stride,
            frame_w,
            frame_h,
            Region {
                left: 0,
                top: 0,
                width: frame_w,
                height: frame_h,
            },
        )
    }

    /// Write the frame's changed `region` into surface `index`.
    fn write_rect(
        &self,
        index: usize,
        pixels: &[u32],
        stride: u32,
        frame_w: u32,
        frame_h: u32,
        region: IRect,
    ) -> Result<()> {
        self.write_region_at(
            index,
            pixels,
            stride,
            frame_w,
            frame_h,
            clip_region(region, frame_w, frame_h),
        )
    }

    /// Copy `region` of the frame into surface `index`.
    fn write_region_at(
        &self,
        index: usize,
        pixels: &[u32],
        stride: u32,
        frame_w: u32,
        frame_h: u32,
        region: Region,
    ) -> Result<()> {
        let Some(slot) = self.surfaces.get(index) else {
            bail!("layer present: surface {index} does not exist");
        };
        copy_into_surface(&slot.surface, pixels, stride, frame_w, frame_h, region)
    }

    /// Point `layer.contents` at surface `index`.
    fn publish(&mut self, index: usize) -> Result<()> {
        let Some(slot) = self.surfaces.get(index) else {
            bail!("layer present: surface {index} does not exist");
        };
        set_contents(&self.layer, &slot.surface);
        Ok(())
    }

    /// Size the sublayer to the window's view (in points), if it changed.
    fn fit_layer(&mut self) -> Result<()> {
        let size = self.view_size()?;
        if size == self.layer_size {
            return Ok(());
        }
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        self.layer
            .setFrame(CGRect::new(CGPoint::ZERO, CGSize::new(size.0, size.1)));
        CATransaction::commit();
        self.layer_size = size;
        Ok(())
    }

    /// The window's content-view size in POINTS.
    ///
    /// winit reports sizes in physical pixels; AppKit lays the layer tree out in
    /// points, and `contentsGravity = kCAGravityResize` maps the surface across
    /// whatever the layer's bounds are, so this is the only size the layer needs.
    fn view_size(&self) -> Result<(f64, f64)> {
        let size = view_of(&self.window)?.bounds().size;
        Ok((size.width, size.height))
    }
}

/// Point `layer.contents` at a GPU render target's newest finished surface.
///
/// The surface is the one the guest renderer's command buffer wrote, and
/// `presented_surface` waits for that completion before returning it, so the
/// compositor can never be handed a half-rendered frame. It is the target's own
/// `IOSurface`, so there is no copy — the layer retains the surface itself for as
/// long as it is on screen.
fn publish_surface(
    layer: &CALayer,
    target: &wie_runtime::host::RenderTarget,
) -> Result<PresentOutcome> {
    let Some(surface) = target.presented_surface() else {
        // No frame has ever finished on the GPU (or the last one failed): keep
        // whatever is on screen rather than publishing a blank surface.
        return Ok(PresentOutcome::NotDrawn { retry: true });
    };
    set_contents(layer, surface.as_raw());
    Ok(PresentOutcome::Drawn)
}

/// Set a CALayer's `contents` to an IOSurface, inside a transaction with implicit
/// actions disabled so the swap never animates.
#[expect(
    unsafe_code,
    reason = "CALayer::setContents takes an untyped object pointer, and the IOSurface it must be given is a CoreFoundation object rather than an objc2 0.5 type"
)]
fn set_contents(layer: &CALayer, surface: &objc2_io_surface::IOSurfaceRef) {
    // SAFETY: an IOSurfaceRef is a CoreFoundation object and a reference to it is
    // the pointer `contents` documents for a CoreVideo/IOSurface image. The
    // caller keeps the surface alive (the render target owns it, and this layer
    // retains it as well).
    let contents = unsafe { &*std::ptr::from_ref(surface).cast::<AnyObject>() };
    CATransaction::begin();
    CATransaction::setDisableActions(true);
    // SAFETY: `contents` is the live IOSurface above; `setContents` is the
    // documented way to publish a surface-backed image on a CALayer.
    unsafe { layer.setContents(Some(contents)) };
    CATransaction::commit();
}

/// A rectangle of the guest frame, in frame pixels (already clipped).
#[derive(Debug, Clone, Copy)]
struct Region {
    left: u32,
    top: u32,
    width: u32,
    height: u32,
}

/// Clip a published dirty rect to a `frame_w`×`frame_h` frame.
///
/// The winapi side clips before publishing, but a malformed rect must not write
/// outside the surface, so the region is clipped again here.
#[must_use]
fn clip_region(region: IRect, frame_w: u32, frame_h: u32) -> Region {
    let frame_w_i = i32::try_from(frame_w).unwrap_or(i32::MAX);
    let frame_h_i = i32::try_from(frame_h).unwrap_or(i32::MAX);
    let left = u32::try_from(region.left.clamp(0, frame_w_i)).unwrap_or(0);
    let top = u32::try_from(region.top.clamp(0, frame_h_i)).unwrap_or(0);
    let right = u32::try_from(region.right.clamp(0, frame_w_i)).unwrap_or(0);
    let bottom = u32::try_from(region.bottom.clamp(0, frame_h_i)).unwrap_or(0);
    Region {
        left,
        top,
        width: right.saturating_sub(left),
        height: bottom.saturating_sub(top),
    }
}

/// The NSView backing `window`.
#[expect(
    unsafe_code,
    reason = "the raw window handle is an untyped pointer into winit's live NSView; AppKit objects are reached through Objective-C messages, which is inherently unsafe"
)]
fn view_of(window: &Window) -> Result<&objc2_app_kit::NSView> {
    use objc2_app_kit::NSView;
    let handle = window
        .window_handle()
        .context("layer present: window has no raw handle")?;
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        bail!("layer present: window is not AppKit");
    };
    // SAFETY: `ns_view` is the live NSView backing this winit window — winit
    // retains it for the window's lifetime, and the presenter is dropped before
    // the window.
    Ok(unsafe { &*appkit.ns_view.as_ptr().cast::<NSView>() })
}

/// Give `window`'s view a layer-backed sublayer for the guest frame and return
/// it.
#[expect(
    unsafe_code,
    reason = "attaching a sublayer and reading the view's backing layer go through Objective-C messages on AppKit objects"
)]
fn attach_frame_layer(window: &Arc<Window>) -> Result<Retained<CALayer>> {
    let layer = CALayer::new();
    // The layer shows a stretched image of the guest surface: fill it rather
    // than letterbox it.
    // SAFETY: `kCAGravityResize` is Core Animation's own immutable NSString
    // constant.
    layer.setContentsGravity(unsafe { kCAGravityResize });
    // SAFETY: as above — `kCAFilterNearest` is the framework's constant.
    layer.setMinificationFilter(unsafe { kCAFilterNearest });
    // SAFETY: as above.
    layer.setMagnificationFilter(unsafe { kCAFilterNearest });
    // A guest frame is opaque; saying so lets Core Animation skip the blend.
    layer.setOpaque(true);
    // Follow the view through a live resize instead of waiting for the next
    // present to re-fit the frame.
    layer.setAutoresizingMask(
        CAAutoresizingMask::kCALayerWidthSizable | CAAutoresizingMask::kCALayerHeightSizable,
    );
    let view = view_of(window)?;
    view.setWantsLayer(true);
    // SAFETY: `layer` is read right after `wantsLayer` made AppKit create the
    // view's backing layer; the borrow ends with this statement.
    let parent = unsafe { view.layer() }.context("layer present: view has no backing layer")?;
    parent.addSublayer(&layer);
    Ok(layer)
}

/// Create one `width`×`height` `'BGRA'` IOSurface.
#[expect(
    unsafe_code,
    reason = "IOSurfaceCreate takes a CFDictionary of property values, and the kIOSurface* keys are extern statics"
)]
fn create_surface(width: u32, height: u32) -> Result<CFRetained<IOSurfaceRef>> {
    let width_number = CFNumber::new_i32(i32::try_from(width).context("IOSurface width")?);
    let height_number = CFNumber::new_i32(i32::try_from(height).context("IOSurface height")?);
    let element_bytes = CFNumber::new_i32(BYTES_PER_PIXEL);
    let pixel_format = CFNumber::new_i32(PIXEL_FORMAT_BGRA);
    // SAFETY: the `kIOSurface*` property keys are the IOSurface framework's own
    // CFString constants; they are immutable for the process lifetime.
    let keys: [&CFString; 4] = unsafe {
        [
            kIOSurfaceWidth,
            kIOSurfaceHeight,
            kIOSurfaceBytesPerElement,
            kIOSurfacePixelFormat,
        ]
    };
    let values: [&CFNumber; 4] = [&width_number, &height_number, &element_bytes, &pixel_format];
    let properties: CFRetained<CFDictionary<CFString, CFNumber>> =
        CFDictionary::from_slices(&keys, &values);
    let properties: &CFDictionary = properties.as_ref();
    // SAFETY: `properties` carries exactly the `CFString -> CFNumber` pairs
    // IOSurfaceCreate documents for a width/height/bpp/pixel-format surface,
    // which is what its untyped dictionary parameter expects.
    let surface = unsafe { IOSurfaceRef::new(properties) }
        .context("layer present: IOSurfaceCreate failed")?;
    // CoreFoundation picks the row pitch (it pads), so check what came back: a
    // pitch narrower than `width × 4` would make the copy loop overrun, and a
    // pitch that is not a whole number of pixels would break the word-aligned
    // row view the copy takes.
    let row_bytes = usize::try_from(width).unwrap_or(0).saturating_mul(4);
    if surface.width() < usize::try_from(width).unwrap_or(usize::MAX)
        || surface.height() < usize::try_from(height).unwrap_or(usize::MAX)
        || surface.bytes_per_row() < row_bytes
        || surface.bytes_per_row() % 4 != 0
    {
        bail!(
            "layer present: IOSurface {width}x{height} came back {w}x{h} with a {pitch} B row (< {row_bytes})",
            w = surface.width(),
            h = surface.height(),
            pitch = surface.bytes_per_row(),
        );
    }
    Ok(surface)
}

/// Copy `region` of `pixels` into `surface`, honouring the surface's own
/// bytes-per-row (which the framework pads).
#[expect(
    unsafe_code,
    reason = "the IOSurface's pixel memory is reached through the raw base pointer the C API returns, under IOSurfaceLock"
)]
fn copy_into_surface(
    surface: &IOSurfaceRef,
    pixels: &[u32],
    stride: u32,
    frame_w: u32,
    frame_h: u32,
    region: Region,
) -> Result<()> {
    if region.width == 0 || region.height == 0 {
        return Ok(());
    }
    let pitch = surface.bytes_per_row();
    let row_bytes = usize::try_from(region.width).unwrap_or(0).saturating_mul(4);
    if row_bytes > pitch {
        bail!("layer present: region row {row_bytes} B wider than the surface's {pitch} B pitch");
    }
    let pitch_words = usize::try_from(stride)
        .unwrap_or(0)
        .max(usize::try_from(frame_w).unwrap_or(0));
    let frame_h_us = usize::try_from(frame_h).unwrap_or(0);
    let left = usize::try_from(region.left).unwrap_or(0);
    let top = usize::try_from(region.top).unwrap_or(0);
    let width = usize::try_from(region.width).unwrap_or(0);
    // SAFETY: `IOSurfaceLock` with a null seed pointer is the documented
    // read-write lock; a non-zero `kern_return_t` is a failure, checked below.
    let locked = unsafe { surface.lock(LOCK_OPTIONS, std::ptr::null_mut()) };
    if locked != 0 {
        bail!("layer present: IOSurfaceLock failed ({locked})");
    }
    // `base_address` is safe (the C function is marked non-null, so the binding
    // panics on a NULL instead of returning an Option); the lock above is what
    // makes dereferencing it exclusive to this thread.
    let base = surface.base_address().as_ptr().cast::<u8>();
    let mut failure = None;
    for row in 0..usize::try_from(region.height).unwrap_or(0) {
        let y = top.saturating_add(row);
        if y >= frame_h_us {
            failure = Some(anyhow::anyhow!(
                "layer present: row {y} is past the {frame_h_us}-row frame"
            ));
            break;
        }
        let start = y.saturating_mul(pitch_words).saturating_add(left);
        let Some(source) = pixels.get(start..start.saturating_add(width)) else {
            failure = Some(anyhow::anyhow!(
                "layer present: row {y} runs past the frame buffer"
            ));
            break;
        };
        let destination = y
            .saturating_mul(pitch)
            .saturating_add(left.saturating_mul(4));
        // SAFETY: `destination..destination + 4 * source.len()` lies inside the
        // locked surface (row `y` is below the surface height, and the row is
        // `row_bytes <= pitch` long, `pitch` being a multiple of 4), and the
        // base is 4-aligned for the same reason.
        let target = unsafe {
            std::slice::from_raw_parts_mut(base.add(destination).cast::<u32>(), source.len())
        };
        // An autovectorized word-at-a-time copy that also sets the alpha byte:
        // a plain memcpy would carry the guest's 0RGB alpha (0) into the
        // surface, and the layer would composite as fully transparent — the
        // same reason the GPU path's shader forces `alpha = 1.0`.
        for (slot, word) in target.iter_mut().zip(source.iter()) {
            *slot = *word | OPAQUE_ALPHA;
        }
    }
    // SAFETY: unlocks the lock taken above — exactly once on every path.
    let unlocked = unsafe { surface.unlock(LOCK_OPTIONS, std::ptr::null_mut()) };
    if let Some(error) = failure {
        return Err(error);
    }
    if unlocked != 0 {
        bail!("layer present: IOSurfaceUnlock failed ({unlocked})");
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use wie_runtime::host::IRect;

    use super::clip_region;

    /// A region running past the frame edge is clipped to the frame.
    #[test]
    fn region_is_clipped_to_the_frame() {
        let region = clip_region(
            IRect {
                left: -5,
                top: 40,
                right: 200,
                bottom: 200,
            },
            50,
            50,
        );
        assert_eq!(
            (region.left, region.top, region.width, region.height),
            (0, 40, 50, 10)
        );
    }

    /// A degenerate region stays empty, so the write it drives is a no-op.
    #[test]
    fn degenerate_region_is_empty() {
        let region = clip_region(IRect::empty(), 50, 50);
        assert_eq!((region.width, region.height), (0, 0));
    }

    /// A region entirely inside the frame is passed through unchanged.
    #[test]
    fn interior_region_is_unchanged() {
        let region = clip_region(
            IRect {
                left: 7,
                top: 3,
                right: 38,
                bottom: 8,
            },
            80,
            20,
        );
        assert_eq!(
            (region.left, region.top, region.width, region.height),
            (7, 3, 31, 5)
        );
    }
}
