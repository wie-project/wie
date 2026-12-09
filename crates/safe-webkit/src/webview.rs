//! The `WKWebView` handle: creation, navigation, geometry, and JavaScript.
//!
//! The object itself lives in a `thread_local` registry (see the crate docs) and
//! this module is the only place that touches it. Every `unsafe` block below is
//! an Objective-C message send whose preconditions are stated immediately above
//! it; the safe surface is [`WebViewHandle`] and plain Rust data.

use std::cell::RefCell;

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol};
use objc2_foundation::{NSError, NSObject, NSRect, NSString, NSURL, NSURLRequest};
use objc2_web_kit::{WKPreferences, WKWebView, WKWebViewConfiguration};

use crate::WebViewError;
use crate::url::normalize_url;

/// What a page's JavaScript produced.
///
/// `Ok` carries the result's description (`"undefined"`, `"42"`, a JSON text —
/// whatever the expression evaluated to), `Err` carries WebKit's own error text.
pub type JavaScriptResult = Result<String, String>;

/// A rectangle in points, in the parent view's coordinates — an `NSRect`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bounds {
    /// Left edge.
    pub x: f64,
    /// Top edge.
    pub y: f64,
    /// Width.
    pub width: f64,
    /// Height.
    pub height: f64,
}

impl Bounds {
    /// A zero-sized rectangle at the origin, which is what a `WKWebView`
    /// complains least about when it is created before its host has laid out.
    pub const ZERO: Self = Self {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 0.0,
    };

    /// A rectangle with the given origin and size.
    #[must_use]
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    fn rect(self) -> NSRect {
        NSRect::new(
            objc2_foundation::NSPoint::new(self.x, self.y),
            objc2_foundation::NSSize::new(self.width, self.height),
        )
    }
}

/// How a new web view is configured.
///
/// The three settings a WebView2 host actually sets through
/// `ICoreWebView2Settings` before it navigates; everything else WebKit enables
/// is left at its default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebViewConfig {
    /// `WKPreferences.javaScriptEnabled` — `ICoreWebView2Settings::IsScriptEnabled`.
    pub javascript_enabled: bool,
    /// `WKWebView.allowsLinkPreview` — the long-press preview WebKit shows by
    /// default; off for an embedded view that is not a browser.
    pub allows_link_preview: bool,
    /// `WKWebView.customUserAgent`, when the guest set one.
    pub user_agent: Option<String>,
}

impl Default for WebViewConfig {
    fn default() -> Self {
        Self {
            javascript_enabled: true,
            allows_link_preview: false,
            user_agent: None,
        }
    }
}

thread_local! {
    /// One registry per thread, and only the main thread ever inserts into it.
    static VIEWS: RefCell<Views> = const { RefCell::new(Views::new()) };
}

/// The live views of one thread.
struct Views {
    next_id: u32,
    views: Vec<(u32, Retained<WKWebView>)>,
}

impl Views {
    const fn new() -> Self {
        Self {
            next_id: 0,
            views: Vec::new(),
        }
    }

    fn insert(&mut self, view: Retained<WKWebView>) -> u32 {
        let id = self.next_id;
        // Wrapping rather than panicking: a host that has opened 2^32 views has
        // larger problems, and a collision is still caught by `get` returning
        // the wrong view — never by a panic in a UI callback.
        self.next_id = self.next_id.wrapping_add(1);
        self.views.push((id, view));
        id
    }

    fn get(&self, id: u32) -> Option<&WKWebView> {
        self.views
            .iter()
            .find(|(entry, _)| *entry == id)
            .map(|(_, view)| &**view)
    }

    fn remove(&mut self, id: u32) -> bool {
        let before = self.views.len();
        self.views.retain(|(entry, _)| *entry != id);
        self.views.len() != before
    }
}

/// A live `WKWebView`, addressed by token.
///
/// `Copy` and `Eq` by design: the token is what crosses into WIE's WinAPI state,
/// and duplicating it must not duplicate the view. Only [`Self::close`] frees.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WebViewHandle {
    id: u32,
}

impl WebViewHandle {
    /// Create a web view with `config`, sized to `bounds`.
    ///
    /// Returns [`WebViewError::MainThread`] off the main thread: WebKit objects
    /// may only be created there, and creating one elsewhere is undefined
    /// behaviour rather than a slow path.
    pub fn create(config: &WebViewConfig, bounds: Bounds) -> Result<Self, WebViewError> {
        let mtm = MainThreadMarker::new().ok_or(WebViewError::MainThread)?;
        // SAFETY: `mtm` proves the main thread, which is the only precondition
        // these two initializers have.
        #[expect(
            unsafe_code,
            reason = "WKWebViewConfiguration / WKPreferences initializers"
        )]
        let (configuration, preferences) =
            unsafe { (WKWebViewConfiguration::new(mtm), WKPreferences::new(mtm)) };
        // SAFETY: `preferences` is a live object created on this thread, and
        // the setter is a plain property write.
        #[expect(unsafe_code, reason = "WKPreferences property setter")]
        // The per-navigation replacement (`WKWebpagePreferences`) only takes
        // effect on the *next* navigation, so it cannot switch JavaScript off
        // for the page this view is created for.
        #[expect(
            deprecated,
            reason = "the per-navigation replacement cannot disable JavaScript for the first load"
        )]
        unsafe {
            preferences.setJavaScriptEnabled(config.javascript_enabled);
        }
        // SAFETY: `configuration` is live and owned here.
        #[expect(unsafe_code, reason = "WKWebViewConfiguration property setter")]
        unsafe {
            configuration.setPreferences(&preferences);
        }
        // SAFETY: `mtm` proves the main thread, which is the only precondition
        // `initWithFrame:configuration:` has; the allocated instance is fresh
        // and owned here, and the initializer copies the configuration, so the
        // view outlives it.
        #[expect(unsafe_code, reason = "WKWebView designated initializer")]
        let view = unsafe {
            WKWebView::initWithFrame_configuration(
                mtm.alloc::<WKWebView>(),
                bounds.rect(),
                &configuration,
            )
        };
        // SAFETY: a live view on the main thread; both setters are property
        // writes with plain-data arguments.
        #[expect(unsafe_code, reason = "WKWebView property setters")]
        unsafe {
            view.setAllowsLinkPreview(config.allows_link_preview);
        }
        if let Some(user_agent) = config.user_agent.as_deref() {
            let agent = NSString::from_str(user_agent);
            // SAFETY: as above; `agent` outlives the call.
            #[expect(unsafe_code, reason = "WKWebView property setter")]
            unsafe {
                view.setCustomUserAgent(Some(&agent));
            }
        }
        Ok(Self {
            id: VIEWS.with(|views| views.borrow_mut().insert(view)),
        })
    }

    /// The token's raw id, for a caller that has to store it as a number.
    #[must_use]
    pub const fn id(self) -> u32 {
        self.id
    }

    /// Rebuild a token from [`Self::id`].
    ///
    /// The id is not a capability — [`Self::with_view`] still refuses one that
    /// names no live view — so this cannot resurrect a closed view.
    #[must_use]
    pub const fn from_id(id: u32) -> Self {
        Self { id }
    }

    /// Whether a live view is registered under this handle *on this thread*.
    #[must_use]
    pub fn is_open(self) -> bool {
        VIEWS.with(|views| views.borrow().get(self.id).is_some())
    }

    /// Drop the view. Returns whether one was live; closing twice is a no-op.
    pub fn close(self) -> bool {
        VIEWS.with(|views| views.borrow_mut().remove(self.id))
    }

    /// Load `url`, completing a bare host the way [`normalize_url`] documents.
    pub fn navigate(self, url: &str) -> Result<(), WebViewError> {
        let url = normalize_url(url).map_err(WebViewError::InvalidUrl)?;
        let parsed = parse_url(&url)?;
        let request = NSURLRequest::requestWithURL(&parsed);
        self.with_view(|view| {
            // SAFETY: a live view on the registry's own thread (so the main
            // thread), and a request built from a URL WebKit itself parsed.
            #[expect(unsafe_code, reason = "WKWebView navigation")]
            unsafe {
                view.loadRequest(&request);
            }
        })
    }

    /// Load `html` as the document, with `base_url` resolving its relative
    /// references (`None` means "no base", which is what `about:blank` does).
    pub fn navigate_html(self, html: &str, base_url: Option<&str>) -> Result<(), WebViewError> {
        let base = match base_url {
            Some(raw) => Some(parse_url(
                &normalize_url(raw).map_err(WebViewError::InvalidUrl)?,
            )?),
            None => None,
        };
        let document = NSString::from_str(html);
        self.with_view(|view| {
            // SAFETY: a live view on the main thread; `document` and `base`
            // outlive the call and WebKit copies the string.
            #[expect(unsafe_code, reason = "WKWebView navigation")]
            unsafe {
                view.loadHTMLString_baseURL(&document, base.as_deref());
            }
        })
    }

    /// Run `script` in the page, delivering the result to `done` on the main
    /// thread when WebKit answers.
    pub fn evaluate_javascript<F>(self, script: &str, done: F) -> Result<(), WebViewError>
    where
        F: FnOnce(JavaScriptResult) + 'static,
    {
        let source = NSString::from_str(script);
        // A block may be invoked more than once by contract, so the closure it
        // carries must be `Fn`; `Cell::take` is what lets a `FnOnce` caller
        // closure live inside it without a lock, and a second invocation — which
        // WebKit does not make — would be a no-op rather than a double call.
        let pending = std::cell::Cell::new(Some(done));
        let completion: RcBlock<dyn Fn(*mut AnyObject, *mut NSError)> =
            RcBlock::new(move |value, error| {
                if let Some(done) = pending.take() {
                    done(outcome_of(value, error));
                }
            });
        self.with_view(|view| {
            // SAFETY: a live view on the main thread. WebKit retains the block
            // for the duration of the evaluation, and `completion` keeps its
            // own reference for as long as the call needs it.
            #[expect(unsafe_code, reason = "WKWebView JavaScript evaluation")]
            unsafe {
                view.evaluateJavaScript_completionHandler(&source, Some(&completion));
            }
        })
    }

    /// Move and resize the view.
    pub fn set_bounds(self, bounds: Bounds) -> Result<(), WebViewError> {
        self.with_view(|view| view.setFrame(bounds.rect()))
    }

    /// Show or hide the view (`ICoreWebView2Controller::put_IsVisible`).
    pub fn set_visible(self, visible: bool) -> Result<(), WebViewError> {
        self.with_view(|view| view.setHidden(!visible))
    }

    /// Whether the view is currently shown.
    pub fn is_visible(self) -> Result<bool, WebViewError> {
        self.with_view(|view| !view.isHidden())
    }

    /// The view's current rectangle.
    pub fn bounds(self) -> Result<Bounds, WebViewError> {
        self.with_view(|view| {
            let frame = view.frame();
            Bounds::new(
                frame.origin.x,
                frame.origin.y,
                frame.size.width,
                frame.size.height,
            )
        })
    }

    /// Navigate one entry back in the history.
    pub fn go_back(self) -> Result<(), WebViewError> {
        // SAFETY: a live view on the main thread.
        self.with_view(|view| {
            #[expect(unsafe_code, reason = "WKWebView navigation")]
            unsafe {
                view.goBack();
            }
        })
    }

    /// Navigate one entry forward in the history.
    pub fn go_forward(self) -> Result<(), WebViewError> {
        // SAFETY: a live view on the main thread.
        self.with_view(|view| {
            #[expect(unsafe_code, reason = "WKWebView navigation")]
            unsafe {
                view.goForward();
            }
        })
    }

    /// Reload the current document.
    pub fn reload(self) -> Result<(), WebViewError> {
        // SAFETY: a live view on the main thread.
        self.with_view(|view| {
            #[expect(unsafe_code, reason = "WKWebView navigation")]
            unsafe {
                view.reload();
            }
        })
    }

    /// Stop the in-flight navigation, keeping the current document.
    pub fn stop_loading(self) -> Result<(), WebViewError> {
        // SAFETY: a live view on the main thread.
        self.with_view(|view| {
            #[expect(unsafe_code, reason = "WKWebView navigation")]
            unsafe {
                view.stopLoading();
            }
        })
    }

    /// Whether there is an entry behind the current one.
    pub fn can_go_back(self) -> Result<bool, WebViewError> {
        // SAFETY: a live view on the main thread.
        self.with_view(|view| {
            #[expect(unsafe_code, reason = "WKWebView history query")]
            unsafe {
                view.canGoBack()
            }
        })
    }

    /// Whether there is an entry ahead of the current one.
    pub fn can_go_forward(self) -> Result<bool, WebViewError> {
        // SAFETY: a live view on the main thread.
        self.with_view(|view| {
            #[expect(unsafe_code, reason = "WKWebView history query")]
            unsafe {
                view.canGoForward()
            }
        })
    }

    /// Whether a load is in progress.
    pub fn is_loading(self) -> Result<bool, WebViewError> {
        // SAFETY: a live view on the main thread.
        self.with_view(|view| {
            #[expect(unsafe_code, reason = "WKWebView load-state query")]
            unsafe {
                view.isLoading()
            }
        })
    }

    /// The document URL, once a load has assigned one.
    pub fn url(self) -> Result<Option<String>, WebViewError> {
        self.with_view(|view| {
            // SAFETY: a live view on the main thread.
            #[expect(unsafe_code, reason = "WKWebView property getter")]
            let url = unsafe { view.URL() };
            url.and_then(|url| url.absoluteString().map(|text| text.to_string()))
        })
    }

    /// The document title, once the page has set one.
    pub fn title(self) -> Result<Option<String>, WebViewError> {
        // SAFETY: a live view on the main thread.
        self.with_view(|view| {
            #[expect(unsafe_code, reason = "WKWebView property getter")]
            unsafe { view.title() }.map(|title| title.to_string())
        })
    }

    /// Run `f` with the live view, or report why there is none.
    ///
    /// The registry is thread-local, so a handle used off the main thread — or
    /// after [`Self::close`] — finds nothing and no Objective-C object is
    /// reached. That equivalence is the point: [`WebViewError::UnknownHandle`]
    /// is the *only* way a handle can be invalid here, which is why the error
    /// text has to cover "wrong thread" too.
    fn with_view<T>(self, f: impl FnOnce(&WKWebView) -> T) -> Result<T, WebViewError> {
        VIEWS.with(|views| {
            let views = views.borrow();
            let view = views.get(self.id).ok_or(WebViewError::UnknownHandle)?;
            Ok(f(view))
        })
    }
}

/// Parse an absolute URL string WebKit hands back to us, or report it.
fn parse_url(url: &str) -> Result<Retained<NSURL>, WebViewError> {
    let text = NSString::from_str(url);
    NSURL::URLWithString(&text).ok_or(WebViewError::InvalidUrl(url.to_owned()))
}

/// The completion callback's answer as [`JavaScriptResult`].
///
/// Both pointers are borrowed for the duration of the callback and may be null:
/// a `null` value is a script whose expression produced nothing
/// (`undefined`), and a non-null error is WebKit's own rejection of the script.
fn outcome_of(value: *mut AnyObject, error: *mut NSError) -> JavaScriptResult {
    // SAFETY: the callback's contract is that each non-null pointer refers to a
    // live object for the duration of the call; neither is retained here. The
    // `AnyObject` → `NSObject` reborrow is the documented way to reach
    // `description`: every Objective-C object in a WebKit callback is one.
    #[expect(
        unsafe_code,
        reason = "reading the JavaScript completion callback's objects"
    )]
    let outcome = unsafe {
        match (value.as_ref(), error.as_ref()) {
            (_, Some(error)) => Err(error.localizedDescription().to_string()),
            (Some(value), None) => {
                let object: &NSObject = &*core::ptr::from_ref(value).cast::<NSObject>();
                let described = Retained::cast_unchecked::<NSString>(object.description());
                Ok(described.to_string())
            }
            (None, None) => Ok("undefined".to_owned()),
        }
    };
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_match_an_embedded_view() {
        let config = WebViewConfig::default();
        assert!(config.javascript_enabled, "a web app needs its scripts");
        assert!(
            !config.allows_link_preview,
            "an embedded view is not a browser"
        );
        assert!(config.user_agent.is_none());
    }

    #[test]
    fn a_bounds_rect_carries_its_origin_and_size() {
        let rect = Bounds::new(1.5, 2.5, 640.0, 480.0).rect();
        assert_eq!(rect.origin.x, 1.5);
        assert_eq!(rect.origin.y, 2.5);
        assert_eq!(rect.size.width, 640.0);
        assert_eq!(rect.size.height, 480.0);
        assert_eq!(Bounds::ZERO.rect().size.height, 0.0);
    }

    /// The registry is thread-local, so this — the only test that could reach
    /// AppKit — runs on a cargo test worker thread and must be refused, not
    /// forced. `MainThreadMarker::new()` is the same guard the constructor uses,
    /// so the assertion is skipped rather than weakened on a main-thread runner.
    #[test]
    fn creating_a_view_off_the_main_thread_is_refused() {
        if MainThreadMarker::new().is_some() {
            return;
        }
        let error = WebViewHandle::create(&WebViewConfig::default(), Bounds::ZERO)
            .expect_err("WebKit may not be used from a worker thread");
        assert_eq!(error, WebViewError::MainThread);
    }

    #[test]
    fn an_unknown_handle_names_nothing_and_says_so() {
        let handle = WebViewHandle::from_id(u32::MAX);
        assert_eq!(handle.id(), u32::MAX);
        assert!(!handle.is_open());
        assert_eq!(handle.set_visible(true), Err(WebViewError::UnknownHandle));
        assert_eq!(
            handle.navigate("https://example.com"),
            Err(WebViewError::UnknownHandle)
        );
        assert_eq!(handle.title(), Err(WebViewError::UnknownHandle));
        assert_eq!(handle.can_go_back(), Err(WebViewError::UnknownHandle));
        assert!(!handle.close(), "closing an unknown handle frees nothing");
    }

    #[test]
    fn navigation_validates_the_url_before_reaching_webkit() {
        // The URL check runs before the registry lookup, so this answers with the
        // URL error even for a handle that names no view: a caller that forgot
        // `https://` learns that, not "no view".
        let handle = WebViewHandle::from_id(0);
        assert!(matches!(
            handle.navigate("javascript:alert(1)"),
            Err(WebViewError::InvalidUrl(_))
        ));
        assert!(matches!(
            handle.navigate_html("<p>x</p>", Some("mailto:a@b.c")),
            Err(WebViewError::InvalidUrl(_))
        ));
    }

    #[test]
    fn a_closed_or_foreign_view_is_reported_not_touched() {
        // No view exists on this thread at all, which is the state a handle from
        // another thread finds: every accessor says so and nothing is called.
        let handle = WebViewHandle::from_id(7);
        for result in [
            handle.bounds().map(|_| ()),
            handle.is_visible().map(|_| ()),
            handle.is_loading().map(|_| ()),
            handle.url().map(|_| ()),
            handle.reload(),
            handle.go_back(),
            handle.go_forward(),
            handle.stop_loading(),
            handle.navigate_html("<p>x</p>", None),
        ] {
            assert_eq!(result, Err(WebViewError::UnknownHandle));
        }
    }
}
