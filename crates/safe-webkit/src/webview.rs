//! The web view: creation, placement, scripts, and what it reports back.
//!
//! A [`WebViewHandle`] works from any thread. Each of its calls is queued for the
//! main thread, where the `WKWebView` lives in a `thread_local` registry, and
//! runs there in the order it was made. What the view does comes back as an
//! [`Event`] on that thread.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use block2::{DynBlock, RcBlock};
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, ProtocolObject, Sel};
use objc2::{
    ClassType as _, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
};
use objc2_app_kit::{NSApplication, NSEvent, NSEventModifierFlags, NSMenu, NSView};
use objc2_foundation::{
    NSArray, NSData, NSDictionary, NSError, NSHTTPURLResponse, NSJSONSerialization,
    NSJSONWritingOptions, NSKeyValueObservingOptions, NSNumber, NSObject,
    NSObjectNSKeyValueCoding as _, NSObjectNSKeyValueObserverRegistration as _, NSObjectProtocol,
    NSOperationQueue, NSPoint, NSRect, NSSize, NSString, NSURL, NSURLRequest, NSURLResponse,
    NSURLSession, NSURLSessionConfiguration,
};
use objc2_web_kit::{
    WKFrameInfo, WKNavigation, WKNavigationAction, WKNavigationActionPolicy, WKNavigationDelegate,
    WKNavigationType, WKScriptMessage, WKScriptMessageHandler, WKUIDelegate, WKURLSchemeHandler,
    WKURLSchemeTask, WKUserContentController, WKUserScript, WKUserScriptInjectionTime, WKWebView,
    WKWebViewConfiguration, WKWindowFeatures,
};

use crate::url::{matches_filter, normalize_url};

/// A rectangle in points, with the origin at the top left of the window.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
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

/// Whether the drag in progress on a page is to move its window.
static MOVE_WINDOW: AtomicBool = AtomicBool::new(false);

/// Let the user move the window with the mouse button that is down on a page.
/// Without one this has no effect.
pub fn move_window() {
    MOVE_WINDOW.store(true, Ordering::Relaxed);
}

/// What a web view reports, on the main thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// `window.chrome.webview.postMessage(…)`.
    Message {
        /// URL of the page.
        source: String,
        /// The message as JSON.
        json: String,
        /// The message itself, when it is a string.
        text: Option<String>,
    },
    /// The main frame is about to load `url`. It waits for
    /// [`WebViewHandle::decide`].
    NavigationStarting {
        /// Names the decision.
        decision: u64,
        /// Where to.
        url: String,
        /// A click or a form, and not a script or [`WebViewHandle::navigate`].
        user: bool,
    },
    /// The main frame shows a new document.
    Committed {
        /// Its URL.
        url: String,
    },
    /// The main frame finished loading, or failed to.
    Completed {
        /// It loaded.
        success: bool,
        /// There is a page to go back to.
        can_go_back: bool,
        /// There is a page to go forward to.
        can_go_forward: bool,
    },
    /// The document has this title now.
    Title(String),
    /// The page wants something a filter covers. It waits for
    /// [`WebViewHandle::respond`].
    Request {
        /// Names the request.
        request: u64,
        /// HTTP method.
        method: String,
        /// What it wants.
        url: String,
        /// Its header fields.
        headers: Vec<(String, String)>,
    },
    /// The page wants to open `url` in a window of its own.
    NewWindow {
        /// Where to.
        url: String,
        /// The user clicked something.
        user: bool,
    },
    /// `window.close()`.
    CloseRequested,
    /// An [`WebViewHandle::execute`] is done.
    ScriptDone {
        /// The token it was given.
        token: u64,
        /// The result as JSON; `null` when the script failed.
        json: String,
    },
}

/// Takes the events of one view.
pub type EventSink = Arc<dyn Fn(Event) + Send + Sync>;

/// The answer to an [`Event::Request`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    /// HTTP status.
    pub status: u16,
    /// Header fields.
    pub headers: Vec<(String, String)>,
    /// The content.
    pub body: Vec<u8>,
}

/// Defines the page's half of `window.chrome.webview`. The host's half is
/// [`WebViewHandle::post_message`]. JSON has no line break of its own, so the
/// first one ends it.
const BRIDGE: &str = "(() => {
    const webview = new EventTarget();
    const host = window.webkit.messageHandlers.wie;
    webview.postMessage = (message) => host.postMessage(
        (JSON.stringify(message) ?? 'null') + (typeof message === 'string' ? '\\n' + message : ''));
    window.chrome = Object.assign(window.chrome ?? {}, { webview });
})()";

thread_local! {
    /// Filled on the main thread only.
    static VIEWS: RefCell<HashMap<u64, View>> = RefCell::new(HashMap::new());
    /// Requests a page waits for.
    static TASKS: RefCell<HashMap<u64, Retained<ProtocolObject<dyn WKURLSchemeTask>>>> =
        RefCell::new(HashMap::new());
    /// Navigations that wait for a decision, with their view.
    static DECISIONS: RefCell<HashMap<u64, (u64, Decision)>> = RefCell::new(HashMap::new());
}

type Decision = RcBlock<dyn Fn(WKNavigationActionPolicy)>;

/// Names views, requests and decisions.
fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// One view, which exists before its `WKWebView`: what a page may ask the host
/// for is fixed when that is made.
struct View {
    events: EventSink,
    web: Option<(Retained<WebView>, Retained<Delegate>)>,
    /// Number of the `NSWindow` it is in.
    window: Option<isize>,
    bounds: Bounds,
    hidden: bool,
    transparent: bool,
    scripts: Vec<(u64, String)>,
    filters: Vec<String>,
    user_agent: Option<String>,
    context_menus: bool,
    zoom: f64,
}

/// A web view, named by a number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WebViewHandle(u64);

impl WebViewHandle {
    /// A new view that reports to `events`. It is in no window yet.
    #[must_use]
    pub fn create(events: EventSink) -> Self {
        let handle = Self(next_id());
        on_main(move |_| {
            let view = View {
                events,
                web: None,
                window: None,
                bounds: Bounds::default(),
                hidden: false,
                transparent: false,
                scripts: Vec::new(),
                filters: Vec::new(),
                user_agent: None,
                context_menus: true,
                zoom: 1.0,
            };
            VIEWS.with_borrow_mut(|views| views.insert(handle.0, view));
        });
        handle
    }

    /// Remove the view.
    pub fn close(self) {
        on_main(move |_| {
            let view = VIEWS.with_borrow_mut(|views| views.remove(&self.0));
            // WebKit raises when a navigation is never decided.
            let waiting: Vec<u64> = DECISIONS.with_borrow(|all| {
                let of_view = all.iter().filter(|(_, (owner, _))| *owner == self.0);
                of_view.map(|(id, _)| *id).collect()
            });
            for decision in waiting {
                settle(decision, false);
            }
            if let Some((web, delegate)) = view.and_then(|view| view.web) {
                // SAFETY: the main thread; `create_web` made this registration.
                #[expect(unsafe_code, reason = "undoes the registrations of create_web")]
                unsafe {
                    web.removeObserver_forKeyPath(&delegate, &NSString::from_str("title"));
                    web.setNavigationDelegate(None);
                    web.setUIDelegate(None);
                    web.stopLoading();
                }
                web.removeFromSuperview();
            }
        });
    }

    /// Put the view into the window with this number (`NSWindow.windowNumber`).
    pub fn set_window(self, window: Option<isize>) {
        self.update(move |view, mtm| {
            view.window = window;
            view.place(mtm);
        });
    }

    /// Move and resize the view.
    pub fn set_bounds(self, bounds: Bounds) {
        self.update(move |view, mtm| {
            view.bounds = bounds;
            view.place(mtm);
        });
    }

    /// Show or hide the view.
    pub fn set_visible(self, visible: bool) {
        self.update(move |view, _| {
            view.hidden = !visible;
            if let Some((web, _)) = &view.web {
                web.setHidden(!visible);
            }
        });
    }

    /// Let what is behind the page show where the page paints nothing.
    pub fn set_transparent(self, transparent: bool) {
        self.update(move |view, _| {
            view.transparent = transparent;
            view.apply_background();
        });
    }

    /// Scale the page.
    pub fn set_zoom(self, zoom: f64) {
        self.update(move |view, _| {
            view.zoom = zoom;
            if let Some((web, _)) = &view.web {
                // SAFETY: the main thread, and a plain number.
                #[expect(unsafe_code, reason = "WKWebView property setter")]
                unsafe {
                    web.setPageZoom(zoom);
                }
            }
        });
    }

    /// The `User-Agent` to send, instead of WebKit's.
    pub fn set_user_agent(self, agent: String) {
        self.update(move |view, _| {
            if let Some((web, _)) = &view.web {
                set_user_agent(web, &agent);
            }
            view.user_agent = Some(agent);
        });
    }

    /// Whether a right click shows WebKit's menu.
    pub fn set_context_menus(self, enabled: bool) {
        self.update(move |view, _| {
            view.context_menus = enabled;
            if let Some((web, _)) = &view.web {
                web.ivars().set(enabled);
            }
        });
    }

    /// Give the keyboard to the page.
    pub fn focus(self) {
        self.update(|view, _| {
            if let Some((web, _)) = &view.web
                && let Some(window) = web.window()
            {
                window.makeFirstResponder(Some(web));
            }
        });
    }

    /// Run `script` in every document from now on, before the document's own.
    /// The number removes it again.
    #[must_use]
    pub fn add_script(self, script: String) -> u64 {
        let id = next_id();
        self.update(move |view, mtm| {
            view.scripts.push((id, script));
            view.apply_scripts(mtm);
        });
        id
    }

    /// Undo an [`Self::add_script`].
    pub fn remove_script(self, id: u64) {
        self.update(move |view, mtm| {
            view.scripts.retain(|(known, _)| *known != id);
            view.apply_scripts(mtm);
        });
    }

    /// Ask with an [`Event::Request`] for every `http` and `https` URL that
    /// matches `pattern` (`*` and `?`). It has to come before the first document.
    pub fn add_filter(self, pattern: String) {
        self.update(move |view, _| view.filters.push(pattern));
    }

    /// Undo an [`Self::add_filter`].
    pub fn remove_filter(self, pattern: String) {
        self.update(move |view, _| {
            if let Some(at) = view.filters.iter().position(|known| *known == pattern) {
                view.filters.remove(at);
            }
        });
    }

    /// Load `url`.
    ///
    /// # Errors
    /// The reason `url` is none a web view shows.
    pub fn navigate(self, url: &str) -> Result<(), String> {
        let url = normalize_url(url)?;
        self.with_web(move |web| {
            if let Some(url) = NSURL::URLWithString(&NSString::from_str(&url)) {
                // SAFETY: the main thread, and a request WebKit made a URL of.
                #[expect(unsafe_code, reason = "WKWebView navigation")]
                let _navigation = unsafe { web.loadRequest(&NSURLRequest::requestWithURL(&url)) };
            }
        });
        Ok(())
    }

    /// Show `html`.
    pub fn navigate_html(self, html: String) {
        self.with_web(move |web| {
            // SAFETY: the main thread; WebKit copies the string.
            #[expect(unsafe_code, reason = "WKWebView navigation")]
            let _navigation =
                unsafe { web.loadHTMLString_baseURL(&NSString::from_str(&html), None) };
        });
    }

    /// Run `script` in the page now and report [`Event::ScriptDone`] with `token`.
    pub fn execute(self, script: String, token: u64) {
        self.with_view(move |view| {
            let Some((web, _)) = &view.web else { return };
            let events = Arc::clone(&view.events);
            let done = RcBlock::new(move |value: *mut AnyObject, _error: *mut NSError| {
                // SAFETY: null or an object that lives for this call.
                #[expect(unsafe_code, reason = "borrows the result of a script")]
                let json = unsafe { value.as_ref() }.and_then(json_of);
                let json = json.unwrap_or_else(|| "null".to_owned());
                events(Event::ScriptDone { token, json });
            });
            // SAFETY: the main thread; WebKit keeps the block for as long as it
            // needs it.
            #[expect(unsafe_code, reason = "WKWebView script evaluation")]
            unsafe {
                web.evaluateJavaScript_completionHandler(&NSString::from_str(&script), Some(&done));
            }
        });
    }

    /// Give the page `message`, a JSON text, as a `message` event.
    pub fn post_message(self, message: &str) {
        let script = format!(
            "window.chrome.webview.dispatchEvent(new MessageEvent('message', {{ data: {message} }}))"
        );
        self.with_web(move |web| {
            // SAFETY: as in `execute`.
            #[expect(unsafe_code, reason = "WKWebView script evaluation")]
            unsafe {
                web.evaluateJavaScript_completionHandler(&NSString::from_str(&script), None);
            }
        });
    }

    /// Go one page back.
    pub fn go_back(self) {
        // SAFETY: the main thread.
        #[expect(unsafe_code, reason = "WKWebView navigation")]
        self.with_web(|web| drop(unsafe { web.goBack() }));
    }

    /// Go one page forward.
    pub fn go_forward(self) {
        // SAFETY: the main thread.
        #[expect(unsafe_code, reason = "WKWebView navigation")]
        self.with_web(|web| drop(unsafe { web.goForward() }));
    }

    /// Load the page again.
    pub fn reload(self) {
        // SAFETY: the main thread.
        #[expect(unsafe_code, reason = "WKWebView navigation")]
        self.with_web(|web| drop(unsafe { web.reload() }));
    }

    /// Stop loading.
    pub fn stop_loading(self) {
        // SAFETY: the main thread.
        #[expect(unsafe_code, reason = "WKWebView navigation")]
        self.with_web(|web| unsafe { web.stopLoading() });
    }

    /// Answer an [`Event::NavigationStarting`].
    pub fn decide(decision: u64, allow: bool) {
        on_main(move |_| settle(decision, allow));
    }

    /// Answer an [`Event::Request`]. `None` gets it from the network.
    pub fn respond(request: u64, response: Option<Response>) {
        on_main(move |_| {
            let Some(response) = response else {
                fetch(request);
                return;
            };
            let Some(task) = TASKS.with_borrow_mut(|tasks| tasks.remove(&request)) else {
                return;
            };
            // SAFETY: the task was not stopped: that takes it from `TASKS`.
            #[expect(unsafe_code, reason = "reads the request of a live task")]
            let url = unsafe { task.request() }.URL();
            let names: Vec<_> = response.headers.iter().map(|(name, _)| name).collect();
            let names: Vec<_> = names.iter().map(|name| NSString::from_str(name)).collect();
            let values = response.headers.iter().map(|(_, value)| value);
            let values: Vec<_> = values.map(|value| NSString::from_str(value)).collect();
            let names: Vec<&NSString> = names.iter().map(|name| &**name).collect();
            let fields = NSDictionary::from_retained_objects(&names, &values);
            let head = url.and_then(|url| {
                NSHTTPURLResponse::initWithURL_statusCode_HTTPVersion_headerFields(
                    objc2::AnyThread::alloc(),
                    &url,
                    isize::from(response.status.cast_signed()),
                    Some(&NSString::from_str("HTTP/1.1")),
                    Some(&fields),
                )
            });
            if let Some(head) = head {
                finish(&task, &head, &NSData::with_bytes(&response.body));
            }
        });
    }

    /// Change the view on the main thread.
    fn update(self, change: impl FnOnce(&mut View, MainThreadMarker) + Send + 'static) {
        on_main(move |mtm| {
            VIEWS.with_borrow_mut(|views| {
                if let Some(view) = views.get_mut(&self.0) {
                    change(view, mtm);
                }
            });
        });
    }

    /// Use the view with a `WKWebView`, which this makes if there is none.
    fn with_view(self, act: impl FnOnce(&View) + Send + 'static) {
        on_main(move |mtm| {
            VIEWS.with_borrow_mut(|views| {
                if let Some(view) = views.get_mut(&self.0)
                    && view.web.is_none()
                {
                    view.create_web(self.0, mtm);
                }
            });
            VIEWS.with_borrow(|views| {
                if let Some(view) = views.get(&self.0) {
                    act(view);
                }
            });
        });
    }

    fn with_web(self, act: impl FnOnce(&WebView) + Send + 'static) {
        self.with_view(move |view| {
            if let Some((web, _)) = &view.web {
                act(web);
            }
        });
    }
}

impl View {
    /// Make the `WKWebView` with everything that was set until now.
    fn create_web(&mut self, id: u64, mtm: MainThreadMarker) {
        let delegate = Delegate::new(id, mtm);
        // SAFETY: the main thread, live objects, and a frame of plain numbers.
        #[expect(unsafe_code, reason = "configures and creates a WKWebView")]
        let web: Retained<WebView> = unsafe {
            let configuration = WKWebViewConfiguration::new(mtm);
            let content = configuration.userContentController();
            content.addScriptMessageHandler_name(
                ProtocolObject::from_ref(&*delegate),
                &NSString::from_str("wie"),
            );
            // Only then: the network has streaming and caching that `fetch` lacks.
            if !self.filters.is_empty() {
                give_up_web_schemes();
                for scheme in ["http", "https"] {
                    configuration.setURLSchemeHandler_forURLScheme(
                        Some(ProtocolObject::from_ref(&*delegate)),
                        &NSString::from_str(scheme),
                    );
                }
            }
            let web = WebView::alloc(mtm).set_ivars(Cell::new(self.context_menus));
            let frame = NSRect::new(NSPoint::ZERO, NSSize::new(1.0, 1.0));
            let web: Retained<WebView> =
                msg_send![super(web), initWithFrame: frame, configuration: &*configuration];
            web.setNavigationDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            web.setUIDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            web.setPageZoom(self.zoom);
            web.addObserver_forKeyPath_options_context(
                &delegate,
                &NSString::from_str("title"),
                NSKeyValueObservingOptions::empty(),
                std::ptr::null_mut(),
            );
            web
        };
        web.setHidden(self.hidden);
        if let Some(agent) = &self.user_agent {
            set_user_agent(&web, agent);
        }
        self.web = Some((web, delegate));
        self.apply_background();
        self.apply_scripts(mtm);
        self.place(mtm);
    }

    fn apply_background(&self) {
        if let Some((web, _)) = &self.web {
            // SAFETY: WebKit has answered this key since `WKWebView` exists, and
            // embedders have no other way to ask.
            #[expect(unsafe_code, reason = "sets a property that only a key names")]
            unsafe {
                web.setValue_forKey(
                    Some(&NSNumber::new_bool(!self.transparent)),
                    &NSString::from_str("drawsBackground"),
                );
            }
        }
    }

    fn apply_scripts(&self, mtm: MainThreadMarker) {
        let Some((web, _)) = &self.web else { return };
        // SAFETY: the main thread, and live objects.
        #[expect(unsafe_code, reason = "sets the scripts of a WKWebView")]
        unsafe {
            let content = web.configuration().userContentController();
            content.removeAllUserScripts();
            let sources = self.scripts.iter().map(|(_, script)| script.as_str());
            for source in std::iter::once(BRIDGE).chain(sources) {
                content.addUserScript(
                    &WKUserScript::initWithSource_injectionTime_forMainFrameOnly(
                        WKUserScript::alloc(mtm),
                        &NSString::from_str(source),
                        WKUserScriptInjectionTime::AtDocumentStart,
                        false,
                    ),
                );
            }
        }
    }

    fn place(&self, mtm: MainThreadMarker) {
        let Some((web, _)) = &self.web else { return };
        let window = self.window.and_then(|number| {
            NSApplication::sharedApplication(mtm).windowWithWindowNumber(number)
        });
        let Some(host) = window.and_then(|window| window.contentView()) else {
            web.removeFromSuperview();
            return;
        };
        // SAFETY: the main thread.
        #[expect(unsafe_code, reason = "reads the view a view is in")]
        let inside = unsafe { web.superview() };
        if inside.as_deref() != Some(&*host) {
            host.addSubview(web);
        }
        web.setFrame(frame_in(&host, self.bounds));
    }
}

/// `bounds` in the coordinates of `host`, which may count from the bottom.
fn frame_in(host: &NSView, bounds: Bounds) -> NSRect {
    let y = if host.isFlipped() {
        bounds.y
    } else {
        host.bounds().size.height - bounds.y - bounds.height
    };
    NSRect::new(
        NSPoint::new(bounds.x, y),
        NSSize::new(bounds.width, bounds.height),
    )
}

/// Run `act` on the main thread, after everything queued before it.
fn on_main(act: impl FnOnce(MainThreadMarker) + Send + 'static) {
    DispatchQueue::main().exec_async(move || {
        if let Some(mtm) = MainThreadMarker::new() {
            act(mtm);
        }
    });
}

/// Report `event` of the view `id`.
fn emit(id: u64, event: Event) {
    let events = VIEWS.with_borrow(|views| views.get(&id).map(|view| Arc::clone(&view.events)));
    if let Some(events) = events {
        events(event);
    }
}

fn settle(decision: u64, allow: bool) {
    let waiting = DECISIONS.with_borrow_mut(|all| all.remove(&decision));
    if let Some((_, block)) = waiting {
        block.call((if allow {
            WKNavigationActionPolicy::Allow
        } else {
            WKNavigationActionPolicy::Cancel
        },));
    }
}

fn set_user_agent(web: &WKWebView, agent: &str) {
    // SAFETY: the main thread; WebKit copies the string.
    #[expect(unsafe_code, reason = "WKWebView property setter")]
    unsafe {
        web.setCustomUserAgent(Some(&NSString::from_str(agent)));
    }
}

/// `value` as JSON, or `None` when JSON cannot say it.
fn json_of(value: &AnyObject) -> Option<String> {
    let list = NSArray::from_slice(&[value]);
    // SAFETY: an array is what `isValidJSONObject:` checks, and what it accepts
    // can be written.
    #[expect(unsafe_code, reason = "writes a checked object as JSON")]
    let data = unsafe {
        if !NSJSONSerialization::isValidJSONObject(&list) {
            return None;
        }
        NSJSONSerialization::dataWithJSONObject_options_error(&list, NSJSONWritingOptions::empty())
    };
    let text = String::from_utf8(data.ok()?.to_vec()).ok()?;
    Some(text.strip_prefix('[')?.strip_suffix(']')?.to_owned())
}

/// Send an answer in one piece.
fn finish(task: &ProtocolObject<dyn WKURLSchemeTask>, head: &NSURLResponse, body: &NSData) {
    // SAFETY: the main thread, the order WebKit asks for, and a task that was
    // neither finished nor stopped: both take it from `TASKS`.
    #[expect(unsafe_code, reason = "answers a live task")]
    unsafe {
        task.didReceiveResponse(head);
        task.didReceiveData(body);
        task.didFinish();
    }
}

/// Answer `request` from the network.
///
/// shortcut: the page gets the whole body at once and keeps the first URL after a
/// redirect; use a session delegate when a page streams.
fn fetch(request: u64) {
    let Some(task) = TASKS.with_borrow(|tasks| tasks.get(&request).cloned()) else {
        return;
    };
    let done = RcBlock::new(
        move |data: *mut NSData, head: *mut NSURLResponse, error: *mut NSError| {
            let Some(task) = TASKS.with_borrow_mut(|tasks| tasks.remove(&request)) else {
                return;
            };
            // SAFETY: each is null or an object that lives for this call, and the
            // task is live as in `finish`.
            #[expect(unsafe_code, reason = "borrows what the network answered")]
            unsafe {
                match (head.as_ref(), data.as_ref(), error.as_ref()) {
                    (_, _, Some(error)) => task.didFailWithError(error),
                    (Some(head), Some(data), None) => finish(&task, head, data),
                    (Some(head), None, None) => finish(&task, head, &NSData::new()),
                    (None, _, None) => {}
                }
            }
        },
    );
    // SAFETY: the session runs `done` on the main queue, so it never leaves the
    // main thread; the task is live, being in `TASKS`.
    #[expect(unsafe_code, reason = "starts a load that ends on the main thread")]
    unsafe {
        let session = NSURLSession::sessionWithConfiguration_delegate_delegateQueue(
            &NSURLSessionConfiguration::defaultSessionConfiguration(),
            None,
            Some(&NSOperationQueue::mainQueue()),
        );
        session
            .dataTaskWithRequest_completionHandler(&task.request(), &done)
            .resume();
        session.finishTasksAndInvalidate();
    }
}

/// Let `setURLSchemeHandler:forURLScheme:` take `http` and `https`, which it
/// refuses for a scheme that `+[WKWebView handlesURLScheme:]` claims.
fn give_up_web_schemes() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    extern "C-unwind" fn handles(_class: &AnyObject, _name: Sel, scheme: &NSString) -> Bool {
        let own = ["about", "blob", "data", "file", "ftp", "ws", "wss"];
        Bool::new(own.contains(&scheme.to_string().to_ascii_lowercase().as_str()))
    }
    ONCE.call_once(|| {
        if let Some(method) = WKWebView::class().class_method(sel!(handlesURLScheme:)) {
            // SAFETY: `handles` has the signature of the method it replaces.
            #[expect(unsafe_code, reason = "replaces a class method of WKWebView")]
            unsafe {
                let handles: extern "C-unwind" fn(&AnyObject, Sel, &NSString) -> Bool = handles;
                let _old = method.set_implementation(std::mem::transmute::<
                    extern "C-unwind" fn(&AnyObject, Sel, &NSString) -> Bool,
                    objc2::runtime::Imp,
                >(handles));
            }
        }
    });
}

fn url_of(request: &NSURLRequest) -> String {
    let text = request.URL().and_then(|url| url.absoluteString());
    text.map(|text| text.to_string()).unwrap_or_default()
}

define_class!(
    /// A `WKWebView` that can leave out its menu. The variable says whether it
    /// shows one.
    #[unsafe(super(WKWebView, NSView, objc2_app_kit::NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Cell<bool>]
    struct WebView;

    impl WebView {
        #[unsafe(method(willOpenMenu:withEvent:))]
        fn will_open_menu(&self, menu: &NSMenu, event: &NSEvent) {
            if self.ivars().get() {
                // SAFETY: the arguments AppKit gave.
                #[expect(unsafe_code, reason = "calls the method this one overrides")]
                unsafe {
                    let () = msg_send![super(self), willOpenMenu: menu, withEvent: event];
                }
            } else {
                menu.removeAllItems();
            }
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            MOVE_WINDOW.store(false, Ordering::Relaxed);
            // SAFETY: the argument AppKit gave.
            #[expect(unsafe_code, reason = "calls the method this one overrides")]
            unsafe {
                msg_send![super(self), mouseDown: event]
            }
        }

        /// The page has every drag that began on it, so one that is to move the
        /// window starts here.
        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            if MOVE_WINDOW.swap(false, Ordering::Relaxed)
                && let Some(window) = self.window()
            {
                window.performWindowDragWithEvent(event);
                return;
            }
            // SAFETY: the argument AppKit gave.
            #[expect(unsafe_code, reason = "calls the method this one overrides")]
            unsafe {
                msg_send![super(self), mouseDragged: event]
            }
        }

        /// The editing keys of macOS, which an application's Edit menu answers.
        /// A Windows program has none.
        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> Bool {
            let held = event.modifierFlags()
                & (NSEventModifierFlags::Command
                    | NSEventModifierFlags::Control
                    | NSEventModifierFlags::Option);
            let key = event.charactersIgnoringModifiers().map(|key| key.to_string());
            let action = match key.as_deref() {
                _ if held != NSEventModifierFlags::Command => None,
                Some("c") => Some(sel!(copy:)),
                Some("v") => Some(sel!(paste:)),
                Some("x") => Some(sel!(cut:)),
                Some("a") => Some(sel!(selectAll:)),
                Some("z") => Some(sel!(undo:)),
                Some("Z") => Some(sel!(redo:)),
                _ => None,
            };
            // SAFETY: the main thread; these are actions of the responder chain,
            // which take any sender.
            #[expect(unsafe_code, reason = "sends an editing action")]
            let sent = action.is_some_and(|action| unsafe {
                NSApplication::sharedApplication(self.mtm()).sendAction_to_from(
                    action,
                    None,
                    Some(self),
                )
            });
            if sent {
                return Bool::YES;
            }
            // SAFETY: the argument AppKit gave.
            #[expect(unsafe_code, reason = "calls the method this one overrides")]
            unsafe {
                msg_send![super(self), performKeyEquivalent: event]
            }
        }
    }
);

define_class!(
    /// Everything WebKit asks and tells about the view its variable names.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = u64]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    impl Delegate {
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn observe(
            &self,
            _path: Option<&NSString>,
            _object: Option<&AnyObject>,
            _change: Option<&AnyObject>,
            _context: *mut std::ffi::c_void,
        ) {
            // SAFETY: the main thread.
            #[expect(unsafe_code, reason = "WKWebView property getter")]
            let title = self.web().and_then(|web| unsafe { web.title() });
            if let Some(title) = title {
                self.emit(Event::Title(title.to_string()));
            }
        }
    }

    unsafe impl WKScriptMessageHandler for Delegate {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn message(&self, _content: &WKUserContentController, message: &WKScriptMessage) {
            // SAFETY: the main thread, and the message of this call.
            #[expect(unsafe_code, reason = "WKScriptMessage property getters")]
            let (body, frame) = unsafe { (message.body(), message.frameInfo()) };
            let Some(body) = body.downcast_ref::<NSString>().map(ToString::to_string) else {
                return;
            };
            let (json, text) = match body.split_once('\n') {
                Some((json, text)) => (json.to_owned(), Some(text.to_owned())),
                None => (body, None),
            };
            // SAFETY: as above.
            #[expect(unsafe_code, reason = "WKFrameInfo property getter")]
            let source = url_of(&*unsafe { frame.request() });
            self.emit(Event::Message { source, json, text });
        }
    }

    unsafe impl WKNavigationDelegate for Delegate {
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        fn decide(
            &self,
            _web: &WKWebView,
            action: &WKNavigationAction,
            decide: &DynBlock<dyn Fn(WKNavigationActionPolicy)>,
        ) {
            // SAFETY: the main thread, and the action of this call.
            #[expect(unsafe_code, reason = "WKNavigationAction property getters")]
            let (target, request, kind): (Option<Retained<WKFrameInfo>>, _, _) = unsafe {
                (action.targetFrame(), action.request(), action.navigationType())
            };
            // SAFETY: as above.
            #[expect(unsafe_code, reason = "WKFrameInfo property getter")]
            let main = target.is_some_and(|frame| unsafe { frame.isMainFrame() });
            if !main {
                decide.call((WKNavigationActionPolicy::Allow,));
                return;
            }
            let decision = next_id();
            DECISIONS.with_borrow_mut(|all| {
                all.insert(decision, (*self.ivars(), decide.copy()));
            });
            self.emit(Event::NavigationStarting {
                decision,
                url: url_of(&request),
                user: kind != WKNavigationType::Other,
            });
        }

        #[unsafe(method(webView:didCommitNavigation:))]
        fn committed(&self, web: &WKWebView, _navigation: Option<&WKNavigation>) {
            // SAFETY: the main thread.
            #[expect(unsafe_code, reason = "WKWebView property getter")]
            let url = unsafe { web.URL() }.and_then(|url| url.absoluteString());
            let url = url.map(|url| url.to_string()).unwrap_or_default();
            self.emit(Event::Committed { url });
        }

        #[unsafe(method(webView:didFinishNavigation:))]
        fn finished(&self, web: &WKWebView, _navigation: Option<&WKNavigation>) {
            self.completed(web, true);
        }

        #[unsafe(method(webView:didFailNavigation:withError:))]
        fn failed(&self, web: &WKWebView, _navigation: Option<&WKNavigation>, _error: &NSError) {
            self.completed(web, false);
        }

        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        fn failed_early(
            &self,
            web: &WKWebView,
            _navigation: Option<&WKNavigation>,
            _error: &NSError,
        ) {
            self.completed(web, false);
        }
    }

    unsafe impl WKUIDelegate for Delegate {
        #[unsafe(method_id(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
        fn new_window(
            &self,
            _web: &WKWebView,
            _configuration: &WKWebViewConfiguration,
            action: &WKNavigationAction,
            _features: &WKWindowFeatures,
        ) -> Option<Retained<WKWebView>> {
            // SAFETY: the main thread, and the action of this call.
            #[expect(unsafe_code, reason = "WKNavigationAction property getters")]
            let (request, kind) = unsafe { (action.request(), action.navigationType()) };
            self.emit(Event::NewWindow {
                url: url_of(&request),
                user: kind != WKNavigationType::Other,
            });
            None
        }

        #[unsafe(method(webViewDidClose:))]
        fn closed(&self, _web: &WKWebView) {
            self.emit(Event::CloseRequested);
        }
    }

    unsafe impl WKURLSchemeHandler for Delegate {
        #[unsafe(method(webView:startURLSchemeTask:))]
        fn start(&self, _web: &WKWebView, task: &ProtocolObject<dyn WKURLSchemeTask>) {
            // SAFETY: the main thread, and a task that just started.
            #[expect(unsafe_code, reason = "reads the request of a live task")]
            let asked = unsafe { task.request() };
            let url = url_of(&asked);
            let request = next_id();
            // SAFETY: `task` is the object WebKit gave, and it stays one.
            #[expect(unsafe_code, reason = "keeps a task beyond this call")]
            let kept = unsafe { Retained::retain(std::ptr::from_ref(task).cast_mut()) };
            let Some(kept) = kept else { return };
            TASKS.with_borrow_mut(|tasks| tasks.insert(request, kept));
            let covered = VIEWS.with_borrow(|views| {
                views.get(self.ivars()).is_some_and(|view| {
                    view.filters.iter().any(|filter| matches_filter(filter, &url))
                })
            });
            if !covered {
                fetch(request);
                return;
            }
            let method = asked.HTTPMethod().map(|method| method.to_string());
            let mut headers = Vec::new();
            if let Some(fields) = asked.allHTTPHeaderFields() {
                let (names, values) = fields.to_vecs();
                let pairs = names.iter().zip(&values);
                headers.extend(pairs.map(|(name, value)| (name.to_string(), value.to_string())));
            }
            self.emit(Event::Request {
                request,
                method: method.unwrap_or_else(|| "GET".to_owned()),
                url,
                headers,
            });
        }

        #[unsafe(method(webView:stopURLSchemeTask:))]
        fn stop(&self, _web: &WKWebView, task: &ProtocolObject<dyn WKURLSchemeTask>) {
            TASKS.with_borrow_mut(|tasks| tasks.retain(|_, known| !std::ptr::eq(&**known, task)));
        }
    }
);

impl Delegate {
    fn new(id: u64, mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(id);
        // SAFETY: `init` of `NSObject`.
        #[expect(unsafe_code, reason = "NSObject initializer")]
        unsafe {
            msg_send![super(this), init]
        }
    }

    fn emit(&self, event: Event) {
        emit(*self.ivars(), event);
    }

    fn web(&self) -> Option<Retained<WebView>> {
        VIEWS.with_borrow(|views| {
            let view = views.get(self.ivars())?;
            view.web.as_ref().map(|(web, _)| web.clone())
        })
    }

    fn completed(&self, web: &WKWebView, success: bool) {
        // SAFETY: the main thread.
        #[expect(unsafe_code, reason = "WKWebView property getters")]
        let (can_go_back, can_go_forward) = unsafe { (web.canGoBack(), web.canGoForward()) };
        self.emit(Event::Completed {
            success,
            can_go_back,
            can_go_forward,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_script_result_is_json() {
        let text = |value: &AnyObject| json_of(value);
        assert_eq!(
            text(&NSString::from_str("a\"b")).as_deref(),
            Some("\"a\\\"b\"")
        );
        assert_eq!(text(&NSNumber::new_i32(42)).as_deref(), Some("42"));
        assert_eq!(text(&NSObject::new()), None, "JSON has no word for it");
    }
}
