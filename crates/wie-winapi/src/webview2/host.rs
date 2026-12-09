//! The seam between the `ICoreWebView2*` object graph and the host engine.
//!
//! Every function here has two implementations with one signature: on macOS the
//! call reaches `safe-webkit` and a real `WKWebView`; everywhere else — and on
//! macOS when the creation call is not on the main thread — it is a no-op that
//! reports what it can. That is why the COM layer never mentions `safe-webkit`:
//! the objects keep their own state and this module mirrors it into a renderer
//! when there is one, so a platform without WebKit still answers every getter
//! correctly.

use super::Rect;

/// The version of the runtime this host reports, as three comparable segments.
///
/// Split out of [`compare_versions`] so the parser is one function with one
/// documented rule instead of a rule inlined in each caller.
#[must_use]
pub(crate) fn version_segments(text: &str) -> Vec<u64> {
    text.split('.')
        .map(|segment| segment.trim().parse::<u64>().unwrap_or(0))
        .collect()
}

/// `CompareBrowserVersions`' answer: `<0`, `0`, `>0` as `left` is older, equal
/// or newer than `right`.
///
/// Segments are compared numerically left to right, and a missing segment counts
/// as zero — so `"131.0"` and `"131.0.0.0"` are equal, which is what the real
/// loader documents. A segment that is not a number counts as zero rather than
/// failing the call: a version string is guest-supplied text, and "not a number"
/// is the only thing it can mean.
#[must_use]
pub(crate) fn compare_versions(left: &str, right: &str) -> i32 {
    let left = version_segments(left);
    let right = version_segments(right);
    for index in 0..left.len().max(right.len()) {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        match a.cmp(&b) {
            core::cmp::Ordering::Less => return -1,
            core::cmp::Ordering::Greater => return 1,
            core::cmp::Ordering::Equal => {}
        }
    }
    0
}

#[cfg(target_os = "macos")]
mod imp {
    //! The macOS seam: a real `WKWebView` behind every controller.
    //!
    //! `safe-webkit` answers these on the main thread only. Creating one off the
    //! main thread — which is where a guest thread runs — returns
    //! `WebViewError::MainThread`, and the controller then works without a
    //! renderer instead of failing: a guest that never sees a window on screen
    //! has nothing to notice.

    use super::Rect;
    use safe_webkit::{Bounds, WebViewConfig, WebViewHandle};

    fn bounds(rect: Rect) -> Bounds {
        Bounds::new(
            f64::from(rect.left),
            f64::from(rect.top),
            f64::from(rect.width()),
            f64::from(rect.height()),
        )
    }

    /// Add `error` to the trace when a host call refused to run.
    fn note(operation: &str, result: Result<(), safe_webkit::WebViewError>) {
        if let Err(error) = result {
            tracing::debug!(%error, operation, "webview2: the host web view did nothing");
        }
    }

    /// Create a host web view for a new controller, if this thread can have one.
    pub(crate) fn create_view(rect: Rect) -> Option<u32> {
        match WebViewHandle::create(&WebViewConfig::default(), bounds(rect)) {
            Ok(view) => Some(view.id()),
            Err(error) => {
                tracing::debug!(%error, "webview2: no host web view for this controller");
                None
            }
        }
    }

    /// Drop a host web view the controller owned.
    pub(crate) fn release_view(view: Option<u32>) {
        if let Some(view) = view {
            WebViewHandle::from_id(view).close();
        }
    }

    /// Load `url` in the host view.
    pub(crate) fn navigate(view: Option<u32>, url: &str) {
        if let Some(view) = view {
            note("navigate", WebViewHandle::from_id(view).navigate(url));
        }
    }

    /// Load `html` as the document.
    pub(crate) fn navigate_html(view: Option<u32>, html: &str) {
        if let Some(view) = view {
            note(
                "navigate_html",
                WebViewHandle::from_id(view).navigate_html(html, None),
            );
        }
    }

    /// Move and resize the host view.
    pub(crate) fn set_bounds(view: Option<u32>, rect: Rect) {
        if let Some(view) = view {
            note(
                "set_bounds",
                WebViewHandle::from_id(view).set_bounds(bounds(rect)),
            );
        }
    }

    /// Show or hide the host view.
    pub(crate) fn set_visible(view: Option<u32>, visible: bool) {
        if let Some(view) = view {
            note(
                "set_visible",
                WebViewHandle::from_id(view).set_visible(visible),
            );
        }
    }

    /// One step back in the host view's history.
    pub(crate) fn go_back(view: Option<u32>) {
        if let Some(view) = view {
            note("go_back", WebViewHandle::from_id(view).go_back());
        }
    }

    /// One step forward in the host view's history.
    pub(crate) fn go_forward(view: Option<u32>) {
        if let Some(view) = view {
            note("go_forward", WebViewHandle::from_id(view).go_forward());
        }
    }

    /// Reload the host view's document.
    pub(crate) fn reload(view: Option<u32>) {
        if let Some(view) = view {
            note("reload", WebViewHandle::from_id(view).reload());
        }
    }

    /// Stop the host view's load.
    pub(crate) fn stop_loading(view: Option<u32>) {
        if let Some(view) = view {
            note("stop_loading", WebViewHandle::from_id(view).stop_loading());
        }
    }

    /// The host view's own answer, when there is one.
    pub(crate) fn can_go_back(view: Option<u32>) -> Option<bool> {
        let view = view?;
        WebViewHandle::from_id(view).can_go_back().ok()
    }

    /// The host view's own answer, when there is one.
    pub(crate) fn can_go_forward(view: Option<u32>) -> Option<bool> {
        let view = view?;
        WebViewHandle::from_id(view).can_go_forward().ok()
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    //! Everywhere else: no renderer, so every verb is a no-op and every query
    //! answers `None` — which is the COM layer's signal to use its own state.

    use super::Rect;

    pub(crate) fn create_view(_rect: Rect) -> Option<u32> {
        None
    }

    pub(crate) fn release_view(_view: Option<u32>) {}

    pub(crate) fn navigate(_view: Option<u32>, _url: &str) {}

    pub(crate) fn navigate_html(_view: Option<u32>, _html: &str) {}

    pub(crate) fn set_bounds(_view: Option<u32>, _rect: Rect) {}

    pub(crate) fn set_visible(_view: Option<u32>, _visible: bool) {}

    pub(crate) fn go_back(_view: Option<u32>) {}

    pub(crate) fn go_forward(_view: Option<u32>) {}

    pub(crate) fn reload(_view: Option<u32>) {}

    pub(crate) fn stop_loading(_view: Option<u32>) {}

    pub(crate) fn can_go_back(_view: Option<u32>) -> Option<bool> {
        None
    }

    pub(crate) fn can_go_forward(_view: Option<u32>) -> Option<bool> {
        None
    }
}

pub(crate) use imp::{
    can_go_back, can_go_forward, create_view, go_back, go_forward, navigate, navigate_html,
    release_view, reload, set_bounds, set_visible, stop_loading,
};
