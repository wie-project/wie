//! Present-backend selection and the outcome type both presenters share.
//!
//! A window starts on [`present_layer`](super::present_layer) and is moved to
//! [`present_wgpu`](super::present_wgpu) when the guest makes it GPU-class, or
//! is pinned to one backend by `WIE_PRESENT`:
//!
//! * [`present_wgpu`](super::present_wgpu) — the wgpu/Metal path: upload each
//!   guest frame into a staging texture and blit it to a `CAMetalLayer`
//!   drawable.
//! * [`present_layer`](super::present_layer) — the Core Animation path: copy
//!   the frame into an IOSurface and hand the surface to the window server as
//!   a layer's `contents`. No `MTLDevice`, no command queue, no drawable pool.
//!
//! The choice is per window and revisable ([`PresentBackend::reselect`]): a
//! window the guest created a D3D9 device or made a WGL context current on is
//! *GPU-class* (`wie_runtime::GuestHandle::gpu_class`), and under the default
//! `auto` policy that mark is what moves it onto the wgpu path — the frames
//! are still produced by the CPU renderers, so this phase only decides which
//! presenter carries them. `WIE_PRESENT=layer` and `WIE_PRESENT=wgpu` pin every
//! window to one backend, mark or no mark.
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

/// What `WIE_PRESENT` asks for, read once per process (`WieApp` stores it).
///
/// Every window starts on the layer path and a GPU-class window moves to wgpu;
/// [`Self::Layer`] and [`Self::Wgpu`] are the two ways to make all windows agree
/// instead, which is what a memory measurement needs. `layer` is the starting
/// point since it was measured against `wgpu` on this machine (doomretro at
/// 1710×1107, notepad at 640×480): the Core Animation path holds a 142–146 MB
/// footprint against the Metal path's 294–306 MB on the moving guest and 52 MB
/// against 157 MB on notepad, and it presents more cheaply and far more
/// consistently (447–480 µs average, p95 ≤ 670 µs, against wgpu's 0.4–14 ms —
/// its present blocks on the drawable). Frames reach the screen at the same
/// rate either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PresentPolicy {
    /// Per-window: layer until the guest makes the window GPU-class, wgpu
    /// after. The default.
    Auto,
    /// Every window on the Core Animation path, whatever the guest does.
    Layer,
    /// Every window on wgpu, whatever the guest does.
    Wgpu,
}

impl PresentPolicy {
    /// Parse `WIE_PRESENT`: unset or `auto` is [`Self::Auto`], `layer` and
    /// `wgpu` pin a backend. An unknown value is loud and falls back to `auto`
    /// — silently ignoring a mistyped measurement knob is how a run "measured"
    /// a presenter it was not using.
    pub(crate) fn from_env() -> Self {
        Self::from_value(std::env::var("WIE_PRESENT").ok().as_deref())
    }

    /// [`Self::from_env`] over an already-read value, so the knob's parsing is
    /// a pure function of the string (the RUNBOOK row is the contract, and a
    /// unit test can state the whole mapping).
    fn from_value(value: Option<&str>) -> Self {
        match value {
            None | Some("auto") => Self::Auto,
            Some("layer") => Self::Layer,
            Some("wgpu") => Self::Wgpu,
            Some(other) => {
                tracing::warn!(
                    target: "wiegui",
                    value = other,
                    "WIE_PRESENT: unknown value, using auto"
                );
                Self::Auto
            }
        }
    }
}

/// The backend a window's presenter should use: the knob wins, and under
/// [`PresentPolicy::Auto`] the window's GPU-class mark decides.
fn select_backend(policy: PresentPolicy, gpu_class: bool) -> BackendKind {
    match policy {
        PresentPolicy::Layer => BackendKind::Layer,
        PresentPolicy::Wgpu => BackendKind::Wgpu,
        PresentPolicy::Auto => {
            if gpu_class {
                BackendKind::Wgpu
            } else {
                BackendKind::Layer
            }
        }
    }
}

/// The device-wide wgpu state, created on the first window that needs it and
/// reused by every later one.
///
/// A window that never becomes GPU-class needs no device at all, so under the
/// default policy this stays `None` for a pure-GDI guest and no Metal object is
/// ever created for it.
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
    /// Build the presenter a window starts on: always the layer path under
    /// `auto`, since a window that becomes GPU-class is switched by
    /// [`Self::reselect`] rather than predicted here.
    ///
    /// The layer path can fail (an unusable IOSurface pixel format or a view
    /// with no layer), and then the window falls back to wgpu — a fallback is
    /// loud: the measurement knobs are useless if the run silently used the
    /// other presenter.
    pub(crate) fn init(
        window: &Arc<Window>,
        gpu: &mut GpuState,
        policy: PresentPolicy,
    ) -> Option<Self> {
        Self::build(window, gpu, select_backend(policy, false))
    }

    /// Re-run the per-window selection and swap the presenter if the target
    /// backend changed. Returns whether it swapped.
    ///
    /// The only reachable transition is layer → wgpu (a window starts on layer
    /// and a GPU-class window never goes back), and the replacement is built
    /// BEFORE the old presenter is dropped, so a failed init leaves the working
    /// presenter in place instead of a window that presents nothing.
    pub(crate) fn reselect(
        &mut self,
        window: &Arc<Window>,
        gpu: &mut GpuState,
        policy: PresentPolicy,
        gpu_class: bool,
    ) -> bool {
        let target = select_backend(policy, gpu_class);
        if target == self.kind() {
            return false;
        }
        match Self::build(window, gpu, target) {
            Some(presenter) => {
                *self = presenter;
                true
            }
            None => false,
        }
    }

    /// The backend this window currently presents through.
    fn kind(&self) -> BackendKind {
        match self.inner {
            Presenter::Wgpu(_) => BackendKind::Wgpu,
            Presenter::Layer(_) => BackendKind::Layer,
        }
    }

    /// Build `kind`'s presenter, or `None` when even the wgpu path cannot be
    /// had (no Metal device, no surface): the caller then presents nothing.
    fn build(window: &Arc<Window>, gpu: &mut GpuState, kind: BackendKind) -> Option<Self> {
        if kind == BackendKind::Layer {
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

#[cfg(test)]
mod tests {
    use super::{BackendKind, PresentPolicy, select_backend};

    /// The whole selection rule, as a table: the knob decides when it names a
    /// backend, and `auto` follows the window's GPU-class mark. The four `auto`
    /// rows are what the per-window switch trades on — a GDI window must stay
    /// on the layer path (no Metal device is created for it) and a window the
    /// guest gave a device or GL context must land on wgpu.
    #[test]
    fn backend_selection_is_knob_times_gpu_class() {
        assert_eq!(
            select_backend(PresentPolicy::Auto, false),
            BackendKind::Layer
        );
        assert_eq!(select_backend(PresentPolicy::Auto, true), BackendKind::Wgpu);
        // A pin overrides the mark in both directions.
        assert_eq!(
            select_backend(PresentPolicy::Layer, true),
            BackendKind::Layer
        );
        assert_eq!(
            select_backend(PresentPolicy::Wgpu, false),
            BackendKind::Wgpu
        );
    }

    /// `WIE_PRESENT`'s value → policy, including the two defaults it must not
    /// distinguish (unset and the explicit `auto`), since the RUNBOOK row
    /// promises both mean the per-window switch.
    #[test]
    fn present_policy_parses_the_knob() {
        assert_eq!(PresentPolicy::from_value(None), PresentPolicy::Auto);
        assert_eq!(PresentPolicy::from_value(Some("auto")), PresentPolicy::Auto);
        assert_eq!(
            PresentPolicy::from_value(Some("layer")),
            PresentPolicy::Layer
        );
        assert_eq!(PresentPolicy::from_value(Some("wgpu")), PresentPolicy::Wgpu);
        // A mistyped measurement knob must not silently measure another
        // presenter: unknown values fall back to the default.
        assert_eq!(
            PresentPolicy::from_value(Some("metal")),
            PresentPolicy::Auto
        );
    }
}
