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
//! [`WebViewHandle`] is a number that names one web view. WebKit objects belong
//! to the main thread, so a call on a handle is queued for that thread and
//! returns at once; the objects never leave it. What the view does comes back as
//! an [`Event`]. A call that has an answer therefore gives it as an event too:
//! waiting for the main thread from a thread it waits for is a deadlock.
//!
//! The page sees the object WebView2 gives it, `window.chrome.webview`.
#![cfg(target_os = "macos")]

mod url;
mod webview;

pub use url::{is_supported_url, normalize_url};
pub use webview::{Bounds, Event, EventSink, Response, WebViewHandle, move_window};
