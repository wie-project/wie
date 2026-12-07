//! Present-backend selection and the outcome type both presenters share.
//!
//! A window gets one [`PresentBackend`] at construction; which presenter it
//! wraps is decided once, from `WIE_PRESENT`:
//!
//! * [`present_wgpu`](super::present_wgpu) — the wgpu/Metal path: upload each
//!   guest frame into a staging texture and blit it to a `CAMetalLayer`
//!   drawable.
//! * [`present_layer`](super::present_layer) — the Core Animation path: copy
//!   the frame into an IOSurface and hand the surface to the window server as
//!   a layer's `contents`. No `MTLDevice`, no command queue, no drawable pool.
//!
//! Both honour the same contract, which is why the choice is invisible above
//! this module: partial-region uploads, the generation-gap force-full rule,
//! resize, fullscreen, occlusion/retry semantics through [`PresentOutcome`],
//! and the logical-pixel frame size scaled to the window by the presenter.

use std::sync::Arc;

use anyhow::Result;
use wie_runtime::host::SurfaceFrame;
use winit::window::Window;

use crate::gui::present_layer::LayerPresenter;
use crate::gui::present_wgpu::{SharedGpu, WgpuPresenter};

/// Whether a [`PresentBackend::present`] call actually drew the frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PresentOutcome {
    /// The frame reached the screen.
    Drawn,
    /// The frame was NOT drawn. `retry` is `true` for transient skips
    /// (occluded / out-of-date / lost surface) that a re-requested redraw can
    /// resolve; `false` for persistent failures (validation) where
    /// re-requesting would spin. The app bounds the re-request to once per
    /// presentable frame (`RetryBudget` in app.rs), so a persistently
    /// `retry: true` skip cannot spin the event loop.
    NotDrawn { retry: bool },
}

/// The presenters the CLI can build a window around.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackendKind {
    Wgpu,
    Layer,
}

/// What `WIE_PRESENT` selects when it is unset or unparsable.
///
/// `layer` since it was measured against `wgpu` on this machine (doomretro at
/// 1710×1107, notepad at 640×480): the Core Animation path holds a
/// 142–146 MB footprint against the Metal path's 294–306 MB on the moving
/// guest and 52 MB against 157 MB on notepad, and it presents more cheaply and
/// far more consistently (447–480 µs average, p95 ≤ 670 µs, against wgpu's
/// 0.4–14 ms — its present blocks on the drawable). Frames reach the screen at
/// the same rate either way.
const DEFAULT_BACKEND: BackendKind = BackendKind::Layer;

/// Parse the `WIE_PRESENT` knob: `layer` (default) or `wgpu`.
///
/// Read once per window build rather than memoized: two windows of one guest
/// must never end up on different presenters, and a per-call read is what keeps
/// this a pure function of the environment (the RUNBOOK row is the contract).
fn selected_backend() -> BackendKind {
    match std::env::var("WIE_PRESENT").as_deref() {
        Ok("layer") => BackendKind::Layer,
        Ok("wgpu") => BackendKind::Wgpu,
        Ok(other) => {
            tracing::warn!(
                target: "wiegui",
                value = other,
                "WIE_PRESENT: unknown value, using the default backend"
            );
            DEFAULT_BACKEND
        }
        Err(_) => DEFAULT_BACKEND,
    }
}

/// The device-wide wgpu state, created with the first window and reused by
/// every later one.
///
/// The layer path needs no device at all, so this stays `None` under
/// `WIE_PRESENT=layer` and no Metal object is ever created.
type GpuState = Option<Arc<SharedGpu>>;

/// One window's presenter, whichever backend it landed on.
pub(crate) struct PresentBackend {
    inner: Presenter,
}

enum Presenter {
    /// Boxed: a `WgpuPresenter` carries a configured surface plus the staging
    /// and upload state, several times the size of the layer presenter, and
    /// `clippy::large_enum_variant` is right that the difference should not
    /// inflate every `WindowRuntime`. One allocation per window.
    Wgpu(Box<WgpuPresenter>),
    Layer(Box<LayerPresenter>),
}

impl PresentBackend {
    /// Build the presenter `WIE_PRESENT` asks for, falling back to wgpu when
    /// the layer path cannot initialize (an unusable IOSurface pixel format or
    /// a view with no layer). A fallback is loud: the measurement knobs are
    /// useless if the run silently used the other presenter.
    pub(crate) fn init(window: &Arc<Window>, gpu: &mut GpuState) -> Option<Self> {
        if selected_backend() == BackendKind::Layer {
            match LayerPresenter::init(window) {
                Ok(presenter) => {
                    tracing::info!(target: "wiegui", "present backend: layer (IOSurface)");
                    return Some(Self {
                        inner: Presenter::Layer(Box::new(presenter)),
                    });
                }
                Err(error) => tracing::warn!(
                    target: "wiegui",
                    %error,
                    "layer present backend unavailable; falling back to wgpu"
                ),
            }
        }
        // One device (one MTLDevice, one queue, one blit pipeline) for the whole
        // process: a second top-level window reuses it and pays only for its own
        // surface, staging texture and upload buffer.
        let shared = match gpu.as_ref() {
            Some(shared) => Arc::clone(shared),
            None => {
                let created = SharedGpu::create().ok()?;
                *gpu = Some(Arc::clone(&created));
                created
            }
        };
        let presenter = WgpuPresenter::init(Arc::clone(window), shared).ok()?;
        tracing::info!(target: "wiegui", "present backend: wgpu (Metal)");
        Some(Self {
            inner: Presenter::Wgpu(Box::new(presenter)),
        })
    }

    /// Publish `frame` to the window. `window_w/h` is the client area in
    /// PHYSICAL pixels, used by the wgpu path to reconfigure its surface (and
    /// by the layer path only to keep the sublayer sized to the view).
    pub(crate) fn present(
        &mut self,
        frame: SurfaceFrame,
        window_w: u32,
        window_h: u32,
    ) -> Result<PresentOutcome> {
        match &mut self.inner {
            Presenter::Wgpu(presenter) => presenter.present(frame, window_w, window_h),
            Presenter::Layer(presenter) => presenter.present(frame, window_w, window_h),
        }
    }

    /// Track a new window size. The wgpu path reconfigures its swapchain; the
    /// layer path needs nothing — `contentsGravity` resizes the surface into
    /// whatever the layer's bounds are.
    pub(crate) fn resize(&mut self, width: u32, height: u32) {
        match &mut self.inner {
            Presenter::Wgpu(presenter) => presenter.resize(width, height),
            Presenter::Layer(presenter) => presenter.resize(width, height),
        }
    }
}
