//! The host presenter: one Core Animation layer per window, and the outcome type
//! the present loop reasons about.
//!
//! # One backend, because there is one device
//!
//! A guest frame now reaches this module in one of two shapes, and both go to
//! [`present_layer`]:
//!
//! * a **CPU frame** — 0RGB pixels in a `u32` buffer, produced by GDI, the
//!   software D3D9 rasterizer or `WIE_D3D9=cpu`. The presenter copies them into
//!   one of its own rotated `IOSurface`s and hands that to the window server as
//!   a layer's `contents`.
//! * a **GPU frame** — the guest's D3D9 device rendered into an `IOSurface` of
//!   its own (`wie_winapi::gpu::RenderTarget`) and published it once the command
//!   buffer's completion handler said the GPU was done. The presenter sets that
//!   surface as the layer's `contents` directly: no copy, no Metal texture, no
//!   drawable.
//!
//! There used to be a second backend (`present_wgpu`, a `CAMetalLayer` blit) and
//! a `WIE_PRESENT` knob selecting between them. Both are gone: with the guest
//! renderer on Metal itself, the surface it already drew into is the cheapest
//! thing to composite, and a second stage that copied the frame into a texture
//! and blitted it to a drawable was strictly more work for the same picture.
//!
//! Both shapes honour the contract above this module: the frame size is the
//! guest's LOGICAL pixel size, nearest-neighbour scaling maps it across the
//! window, and `PresentOutcome` carries the occlusion/retry semantics.

use std::sync::Arc;

use anyhow::Result;
use wie_runtime::host::{ChildFrame, SurfaceFrame};
use winit::window::Window;

use crate::gui::present_layer::LayerPresenter;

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

/// One window's presenter.
///
/// Boxed: the layer presenter carries a rotated set of surfaces plus the AppKit
/// layer, several times the size of an `Option`, and
/// `clippy::large_enum_variant` was right that the difference should not inflate
/// every `WindowRuntime`. One allocation per window.
pub(crate) struct PresentBackend {
    inner: Box<LayerPresenter>,
}

impl PresentBackend {
    /// Attach the guest-frame layer to `window`'s NSView.
    ///
    /// `None` when the window has no usable view or its layer cannot be sized:
    /// the caller then presents nothing, which is what a hidden or
    /// non-AppKit window is.
    pub(crate) fn init(window: &Arc<Window>, translucent: bool) -> Option<Self> {
        match LayerPresenter::init(window, translucent) {
            Ok(presenter) => {
                tracing::info!(target: "wiegui", "present backend: layer (IOSurface)");
                Some(Self {
                    inner: Box::new(presenter),
                })
            }
            Err(error) => {
                tracing::warn!(target: "wiegui", %error, "present backend unavailable");
                None
            }
        }
    }

    /// Publish `frame` to the window. `window_w/h` is the client area in
    /// PHYSICAL pixels, used only to keep the sublayer sized to the view.
    pub(crate) fn present(
        &mut self,
        frame: SurfaceFrame,
        window_w: u32,
        window_h: u32,
    ) -> Result<PresentOutcome> {
        self.inner.present(frame, window_w, window_h)
    }

    /// Show the child windows that present frames of their own.
    pub(crate) fn present_children(&mut self, children: &[ChildFrame]) {
        self.inner.present_children(children);
    }

    /// Track a new window size. Nothing to do: `contentsGravity` resizes the
    /// surface into whatever the layer's bounds are, and the presenter re-fits
    /// the layer from the view on the next present.
    pub(crate) fn resize(&mut self, width: u32, height: u32) {
        self.inner.resize(width, height);
    }
}
