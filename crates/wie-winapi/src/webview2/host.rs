//! Which macOS window each web view is in, and the version comparison.
//!
//! A program makes its web view on its own thread, often before its window is on
//! screen. The host window tells its number when it appears, and every view that
//! waits for it moves in.

use std::sync::{Mutex, MutexGuard, PoisonError};

pub(crate) use safe_webkit::{Bounds, Event, EventSink, Response, WebViewHandle, move_window};

static HOST: Mutex<Host> = Mutex::new(Host {
    on: false,
    windows: Vec::new(),
    views: Vec::new(),
});

struct Host {
    /// Something runs the main thread's queue, which every view needs.
    on: bool,
    /// Top-level window and number of its `NSWindow`.
    windows: Vec<(u64, isize)>,
    /// Each view and the top-level window it belongs to.
    views: Vec<(WebViewHandle, u64)>,
}

impl Host {
    fn number_of(&self, hwnd: u64) -> Option<isize> {
        let known = self.windows.iter().find(|(known, _)| *known == hwnd);
        known.map(|(_, number)| *number)
    }
}

fn host() -> MutexGuard<'static, Host> {
    HOST.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Let programs have web views. The caller runs the main thread's event loop.
pub fn enable_web_views() {
    host().on = true;
}

/// The top-level window `hwnd` has the `NSWindow` with this number now, or none.
pub fn set_native_window(hwnd: u64, number: Option<isize>) {
    let mut host = host();
    host.windows.retain(|(known, _)| *known != hwnd);
    host.windows.extend(number.map(|number| (hwnd, number)));
    for (view, _) in host.views.iter().filter(|(_, of)| *of == hwnd) {
        view.set_window(number);
    }
}

/// A web view that reports to `events`, if this process shows any.
pub(super) fn create_view(events: EventSink) -> Option<WebViewHandle> {
    let mut host = host();
    host.on.then(|| {
        let view = WebViewHandle::create(events);
        host.views.push((view, 0));
        view
    })
}

/// Put `view` into the top-level window `hwnd`.
pub(super) fn show_in(view: WebViewHandle, hwnd: u64) {
    let mut host = host();
    let number = host.number_of(hwnd);
    if let Some((_, of)) = host.views.iter_mut().find(|(known, _)| *known == view)
        && *of != hwnd
    {
        *of = hwnd;
        view.set_window(number);
    }
}

pub(super) fn release_view(view: Option<WebViewHandle>) {
    if let Some(view) = view {
        host().views.retain(|(known, _)| *known != view);
        view.close();
    }
}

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
