//! Safe, higher-level bindings over Apple's WebKit framework (`WKWebView`) for
//! WIE.
//!
//! Like `safe-metal` and `safe-media`, this crate depends on no `wie-*` crate
//! and is where every WebKit `unsafe` lives: each call's preconditions are
//! established directly above it, so callers see only safe functions over plain
//! Rust data.
//!
//! # The shape of the surface
//!
//! [`WebViewHandle`] is a `Copy` token for one web view the host has created.
//! The `WKWebView` itself lives in a `thread_local` registry inside this crate,
//! for two reasons that are both about soundness rather than taste:
//!
//! * A `WKWebView` is `!Send` — Objective-C objects are main-thread-only — and
//!   WIE's WinAPI state is `Box<dyn Any + Send>`. A handle that is only a `u32`
//!   crosses that boundary; the object does not.
//! * Access is therefore *structurally* main-thread-only: the registry is
//!   thread-local, so a handle used from another thread finds no entry and
//!   answers [`WebViewError::UnknownHandle`] instead of touching an AppKit
//!   object off the main thread.
//!
//! # What a caller owns
//!
//! [`WebViewHandle::create`] is the only way to make one, and it fails off the
//! main thread ([`WebViewError::MainThread`]). Nothing frees the view but
//! [`WebViewHandle::close`] — a `Copy` token must not run `Drop` — and the
//! registry drops whatever is left at process exit.
//!
//! # JavaScript
//!
//! [`WebViewHandle::evaluate_javascript`] is asynchronous because WebKit's own
//! is: the completion closure runs on the main thread when the page answers, and
//! carries either the result's description or WebKit's error text. There is no
//! blocking variant on purpose — blocking the main thread waiting for the engine
//! that needs it is a deadlock, not a simplification.
#![cfg(target_os = "macos")]

mod url;
mod webview;

pub use url::{is_supported_url, normalize_url};
pub use webview::{Bounds, JavaScriptResult, WebViewConfig, WebViewHandle};

use core::fmt;

/// Why a [`WebViewHandle`] operation did not happen.
///
/// Every variant is reported rather than logged: a caller that gets one of these
/// knows the view did not move, navigate or run, which is the difference between
/// a page that renders nothing and a page that renders the wrong thing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebViewError {
    /// The call needs the process's main thread (WebKit is not thread-safe).
    MainThread,
    /// No live view is registered under this handle on this thread — either it
    /// was closed, or the handle was created on another thread.
    UnknownHandle,
    /// The URL is not one this crate will hand to WebKit; the payload is the
    /// offending input.
    InvalidUrl(String),
    /// WebKit itself refused the operation; the payload names the step.
    Framework(&'static str),
}

impl fmt::Display for WebViewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MainThread => f.write_str("a WKWebView must be used from the main thread"),
            Self::UnknownHandle => f.write_str("no live web view is registered under this handle"),
            Self::InvalidUrl(raw) => write!(f, "not a navigable URL: {raw:?}"),
            Self::Framework(step) => write!(f, "WebKit refused {step}"),
        }
    }
}

impl std::error::Error for WebViewError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_error_variant_explains_itself() {
        for (error, needle) in [
            (WebViewError::MainThread, "main thread"),
            (WebViewError::UnknownHandle, "no live web view"),
            (WebViewError::InvalidUrl("about".into()), "about"),
            (WebViewError::Framework("navigate"), "navigate"),
        ] {
            let text = error.to_string();
            assert!(
                text.contains(needle),
                "{error:?} should mention {needle:?}, got {text:?}"
            );
        }
    }
}
