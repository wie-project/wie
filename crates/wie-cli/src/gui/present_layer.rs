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
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_quartz_core::{
    CAAutoresizingMask, CALayer, CATransaction, kCAFilterLinear, kCAFilterNearest, kCAGravityResize,
};
use safe_metal::iosurface::IoSurface;
use safe_metal::texture::PixelFormat;
use wie_runtime::host::{ChildFrame, IRect, SurfaceFrame};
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

/// The alpha byte an opaque pixel word needs (guest frames are 0RGB).
///
/// In memory a guest pixel is B,G,R,0 (a little-endian `0x00RRGGBB` word), which
/// is BGRA8 byte order, so the copy is a plain word-for-word move with alpha
/// forced to `0xFF`. An IOSurface handed to Core Animation with alpha 0
/// composites as fully transparent, and `'BGRX'` is rejected by the compositor.
const OPAQUE_ALPHA: u32 = 0xFF00_0000;

/// One rotated IOSurface plus what it currently holds.
struct FrameSurface {
    surface: IoSurface,
    /// The publish generation whose FULL frame this surface holds, or `None`
    /// when it has never been written. A region delta is relative to the
    /// previous publish, so it may only be applied over exactly that
    /// generation.
    synced: Option<u64>,
}

/// The layer of a child window that presents frames of its own.
struct ChildLayer {
    hwnd: u64,
    layer: Retained<CALayer>,
    /// Generation of the frame it shows.
    shown: Option<u64>,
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
    /// The layer blends pixels it stretches, instead of repeating them.
    smooth: bool,
    /// Sublayers of `layer`, back to front.
    children: Vec<ChildLayer>,
}

impl LayerPresenter {
    /// Attach the guest-frame layer to `window`'s NSView and size it.
    ///
    /// `wantsLayer` is what makes AppKit create the view's backing layer; the
    /// guest frame then goes into a sublayer of it, which keeps AppKit's own
    /// layer contents untouched (nothing on this path draws through the view).
    pub(crate) fn init(window: &Arc<Window>, translucent: bool) -> Result<Self> {
        let layer = attach_frame_layer(window, translucent)?;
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
            smooth: false,
            children: Vec::new(),
        };
        presenter.fit_layer()?;
        Ok(presenter)
    }

    /// Show `children`, back to front, over the window's own frame.
    pub(crate) fn present_children(&mut self, children: &[ChildFrame]) {
        if !self
            .children
            .iter()
            .map(|old| old.hwnd)
            .eq(children.iter().map(|child| child.hwnd))
        {
            let mut old = std::mem::take(&mut self.children);
            self.children = children
                .iter()
                .map(|child| {
                    let known = old.iter().position(|layer| layer.hwnd == child.hwnd);
                    known.map_or_else(
                        || ChildLayer {
                            hwnd: child.hwnd,
                            layer: frame_layer(false),
                            shown: None,
                        },
                        |index| old.swap_remove(index),
                    )
                })
                .collect();
            for gone in old {
                gone.layer.removeFromSuperlayer();
            }
            for child in &self.children {
                // Adding a layer again moves it to the front.
                self.layer.addSublayer(&child.layer);
            }
        }
        for (slot, child) in self.children.iter_mut().zip(children) {
            let points = |length: i32| f64::from(length) / wie_runtime::host::host_scale();
            let (width, height) = (points(child.width), points(child.height));
            let y = if self.layer.contentsAreFlipped() {
                points(child.y)
            } else {
                self.layer_size.1 - points(child.y) - height
            };
            let place = CGRect::new(CGPoint::new(points(child.x), y), CGSize::new(width, height));
            if slot.layer.frame() != place {
                CATransaction::begin();
                CATransaction::setDisableActions(true);
                slot.layer.setFrame(place);
                CATransaction::commit();
            }
            if slot.shown != Some(child.frame.generation)
                && let Some(target) = &child.frame.gpu
                && matches!(
                    publish_surface(&slot.layer, target, false),
                    Ok(PresentOutcome::Drawn)
                )
            {
                slot.shown = Some(child.frame.generation);
            }
        }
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
            clipped,
        } = frame;
        // A GPU frame already lives in an `IOSurface` the guest renderer drew
        // into, and the target only hands one over once its command buffer
        // finished — so publishing it is a `contents` swap, not a copy. The CPU
        // surfaces this presenter rotates are untouched by it, which is why the
        // next CPU frame has to cover a whole surface.
        if let Some(target) = gpu {
            self.force_full = true;
            self.front = None;
            self.stretch_smoothly(false);
            let outcome = publish_surface(&self.layer, &target, clipped);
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
        let scale = self.window.scale_factor();
        let shown = (self.layer_size.0 * scale, self.layer_size.1 * scale);
        self.stretch_smoothly(!is_whole_multiple(shown, (frame_w, frame_h)));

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

    /// Repeated pixels are sharp as long as each is repeated equally often. At any
    /// other scale, as in the middle of a resize, text gets uneven strokes. A GPU
    /// frame is most often a game's, which picked its own resolution.
    #[expect(
        unsafe_code,
        reason = "the CALayer filter constants are extern statics"
    )]
    fn stretch_smoothly(&mut self, smooth: bool) {
        if self.smooth == smooth {
            return;
        }
        self.smooth = smooth;
        // SAFETY: Core Animation's own immutable NSString constants.
        let filter = unsafe {
            if smooth {
                kCAFilterLinear
            } else {
                kCAFilterNearest
            }
        };
        self.layer.setMinificationFilter(filter);
        self.layer.setMagnificationFilter(filter);
    }

    /// Create a full set of surfaces at `width`×`height`, replacing any
    /// previous set.
    fn allocate(&mut self, width: u32, height: u32) -> Result<()> {
        let mut surfaces = Vec::with_capacity(SURFACE_COUNT);
        for _ in 0..SURFACE_COUNT {
            surfaces.push(FrameSurface {
                surface: IoSurface::new(width, height, PixelFormat::Bgra8Unorm)
                    .map_err(|error| anyhow::anyhow!("layer present: {error}"))?,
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
            .is_some_and(|slot| slot.surface.is_in_use())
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
        set_contents(&self.layer, &slot.surface, CGSize::new(1.0, 1.0));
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

/// Whether `shown` (physical pixels) holds every pixel of a frame equally often.
fn is_whole_multiple(shown: (f64, f64), frame: (u32, u32)) -> bool {
    let times = (shown.0 / f64::from(frame.0), shown.1 / f64::from(frame.1));
    times.0 == times.1 && times.0 >= 1.0 && times.0.fract() == 0.0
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
    clipped: bool,
) -> Result<PresentOutcome> {
    let Some(surface) = target.presented_surface() else {
        // No frame has ever finished on the GPU (or the last one failed): keep
        // whatever is on screen rather than publishing a blank surface.
        return Ok(PresentOutcome::NotDrawn { retry: true });
    };
    let part = if clipped { opaque_part(surface) } else { None };
    let part = part.map_or(CGSize::new(1.0, 1.0), |(width, height)| {
        CGSize::new(
            f64::from(width) / f64::from(target.width()),
            f64::from(height) / f64::from(target.height()),
        )
    });
    set_contents(layer, surface, part);
    Ok(PresentOutcome::Drawn)
}

/// The size of the part of `surface` that was drawn, from its top left corner.
///
/// While its window is resized, Chromium draws into a surface larger than the
/// window, whose edge cuts it off on Windows. The rest of it stays transparent.
fn opaque_part(surface: &IoSurface) -> Option<(u32, u32)> {
    let opaque = |texel: &[u8]| texel.get(3).is_some_and(|&alpha| alpha != 0);
    let guard = surface.lock_read().ok()?;
    let width = guard
        .row(0)?
        .as_chunks::<4>()
        .0
        .iter()
        .rposition(|texel| opaque(texel))?;
    let height = (0..surface.height())
        .rev()
        .find(|&y| guard.row(y).is_some_and(opaque))?;
    Some((u32::try_from(width).ok()? + 1, height + 1))
}

/// Set a CALayer's `contents` to the top left `part` of an IOSurface, inside a transaction with implicit
/// actions disabled so the swap never animates.
#[expect(
    unsafe_code,
    reason = "CALayer::setContents takes an untyped object pointer, and the IOSurface it must be given is a CoreFoundation object rather than an objc2 type"
)]
fn set_contents(layer: &CALayer, surface: &IoSurface, part: CGSize) {
    // SAFETY: an IOSurfaceRef is a CoreFoundation object and a pointer to it is
    // what `contents` documents for a CoreVideo/IOSurface image. The caller
    // keeps `surface` alive (the render target or presenter owns it, and this
    // layer retains it as well).
    let contents = unsafe { &*surface.as_raw_ptr().cast::<AnyObject>() };
    CATransaction::begin();
    CATransaction::setDisableActions(true);
    // SAFETY: `contents` is the live IOSurface above; `setContents` is the
    // documented way to publish a surface-backed image on a CALayer.
    unsafe { layer.setContents(Some(contents)) };
    layer.setContentsRect(CGRect::new(CGPoint::ZERO, part));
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

/// A layer that shows a guest frame.
#[expect(
    unsafe_code,
    reason = "the CALayer content gravity and filter constants are extern statics, so reaching them is unsafe"
)]
fn frame_layer(translucent: bool) -> Retained<CALayer> {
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
    // Saying that a frame is opaque lets Core Animation skip the blend.
    layer.setOpaque(!translucent);
    // It is blended all the same. A guest may leave any alpha in a frame whose
    // alpha Windows ignores, and over black only its colours are left.
    if !translucent {
        layer.setBackgroundColor(Some(&objc2_app_kit::NSColor::blackColor().CGColor()));
    }
    layer
}

/// Give `window`'s view a layer-backed sublayer for the guest frame and return
/// it.
fn attach_frame_layer(window: &Arc<Window>, translucent: bool) -> Result<Retained<CALayer>> {
    let layer = frame_layer(translucent);
    // Follow the view through a live resize instead of waiting for the next
    // present to re-fit the frame.
    layer.setAutoresizingMask(
        CAAutoresizingMask::LayerWidthSizable | CAAutoresizingMask::LayerHeightSizable,
    );
    let view = view_of(window)?;
    view.setWantsLayer(true);
    // `layer` is read right after `wantsLayer` made AppKit create the view's
    // backing layer.
    let parent = view
        .layer()
        .context("layer present: view has no backing layer")?;
    parent.addSublayer(&layer);
    Ok(layer)
}

/// Copy `region` of `pixels` into `surface`, honouring the surface's own
/// bytes-per-row (which `safe_metal::iosurface::IoSurface` validates and pads).
fn copy_into_surface(
    surface: &IoSurface,
    pixels: &[u32],
    stride: u32,
    frame_w: u32,
    frame_h: u32,
    region: Region,
) -> Result<()> {
    if region.width == 0 || region.height == 0 {
        return Ok(());
    }
    let pitch_words = usize::try_from(stride)
        .unwrap_or(0)
        .max(usize::try_from(frame_w).unwrap_or(0));
    let left = usize::try_from(region.left).unwrap_or(0);
    let width = usize::try_from(region.width).unwrap_or(0);
    let mut guard = surface
        .lock_write()
        .map_err(|error| anyhow::anyhow!("layer present: {error}"))?;
    for row in 0..region.height {
        let y = region.top.saturating_add(row);
        if y >= frame_h {
            bail!("layer present: row {y} is past the {frame_h}-row frame");
        }
        let start = usize::try_from(y)
            .unwrap_or(0)
            .saturating_mul(pitch_words)
            .saturating_add(left);
        let Some(source) = pixels.get(start..start.saturating_add(width)) else {
            bail!("layer present: row {y} runs past the frame buffer");
        };
        let Some(dest_row) = guard.row_u32_mut(y) else {
            bail!("layer present: row {y} is outside the IOSurface");
        };
        let Some(target) = dest_row.get_mut(left..left.saturating_add(source.len())) else {
            bail!("layer present: region row runs past the IOSurface width");
        };
        // An autovectorized word-at-a-time copy that also sets the alpha byte:
        // a plain memcpy would carry the guest's 0RGB alpha (0) into the
        // surface, and the layer would composite as fully transparent — the
        // same reason the GPU path's shader forces `alpha = 1.0`.
        for (slot, word) in target.iter_mut().zip(source.iter()) {
            *slot = *word | OPAQUE_ALPHA;
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use wie_runtime::host::IRect;

    use super::{IoSurface, clip_region, opaque_part};

    /// The part Chromium drew of a surface larger than its window.
    #[test]
    fn opaque_part_ends_at_the_last_drawn_pixel() {
        let surface = IoSurface::new(8, 6, safe_metal::texture::PixelFormat::Bgra8Unorm)
            .expect("a small surface");
        assert_eq!(opaque_part(&surface), None, "nothing drawn");
        {
            let mut guard = surface.lock_write().expect("lock");
            for y in 0..4 {
                guard.row_mut(y).expect("row")[..5 * 4].fill(0xFF);
            }
        }
        assert_eq!(opaque_part(&surface), Some((5, 4)));
    }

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
    fn only_whole_multiples_repeat_pixels() {
        assert!(super::is_whole_multiple((1280.0, 960.0), (640, 480)));
        assert!(super::is_whole_multiple((640.0, 480.0), (640, 480)));
        assert!(!super::is_whole_multiple((1290.0, 960.0), (640, 480)));
        assert!(!super::is_whole_multiple((1280.0, 480.0), (640, 480)));
        assert!(!super::is_whole_multiple((320.0, 240.0), (640, 480)));
    }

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
