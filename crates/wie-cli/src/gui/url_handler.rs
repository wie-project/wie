//! Receive macOS `kAEGetURL` AppleEvents (`x-github-desktop-auth://...`, etc.)
//! and deliver them to the running guest instance (in-process or over a
//! per-app Unix domain socket when macOS launches the `.app` bundle while
//! another `wie` process is already running the app).

use std::fs;
use std::io::{BufRead, BufReader, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::NSApplication;
use objc2_foundation::{
    MainThreadMarker, NSAppleEventDescriptor, NSAppleEventManager, NSObject, NSObjectProtocol,
};
use wie_runtime::GuestHandle;
use wie_runtime::host::{DELIVER_URL_MESSAGE, queue_open_url};

const K_INTERNET_EVENT_CLASS: u32 = u32::from_be_bytes(*b"GURL");
const K_AE_GET_URL: u32 = u32::from_be_bytes(*b"GURL");
const KEY_DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");

enum Target {
    /// Deliver directly to this process's running guest.
    Direct(GuestHandle),
    /// Relay to an already-running `wie` process listening on this Unix socket.
    Relay(PathBuf),
}

static TARGET: OnceLock<Mutex<Option<Target>>> = OnceLock::new();
static HANDLER_INSTALLED: AtomicBool = AtomicBool::new(false);
static RELAY_SENT: AtomicBool = AtomicBool::new(false);

struct UrlEventHandlerIvars;

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = UrlEventHandlerIvars]
    struct UrlEventHandler;

    unsafe impl NSObjectProtocol for UrlEventHandler {}

    impl UrlEventHandler {
        #[unsafe(method(handleGetURLEvent:withReplyEvent:))]
        #[expect(unsafe_code)]
        fn handle_get_url(
            &self,
            event: &NSAppleEventDescriptor,
            _reply: &NSAppleEventDescriptor,
        ) {
            // SAFETY: `paramDescriptorForKeyword:` is Foundation's documented
            // selector on `NSAppleEventDescriptor` returning an optional descriptor.
            let param: Option<Retained<NSAppleEventDescriptor>> =
                unsafe { msg_send![event, paramDescriptorForKeyword: KEY_DIRECT_OBJECT] };
            let Some(param) = param else {
                return;
            };
            let Some(url) = param.stringValue() else {
                return;
            };
            dispatch_url(&url.to_string());
        }
    }
);

impl UrlEventHandler {
    #[expect(unsafe_code)]
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(UrlEventHandlerIvars);
        // SAFETY: standard `-[NSObject init]` on a freshly allocated subclass.
        unsafe { msg_send![super(this), init] }
    }
}

/// Active Unix-socket listener owned by the primary `wie` instance for an app.
pub(crate) struct UrlBridge {
    socket_path: PathBuf,
    listener: UnixListener,
}

impl Drop for UrlBridge {
    fn drop(&mut self) {
        drop(fs::remove_file(&self.socket_path));
    }
}

/// Outcome of [`try_relay_or_bind`].
pub(crate) enum BridgeStart {
    /// Another `wie` process already owns this app and received the URL; exit cleanly.
    Relayed,
    /// This process owns the per-app Unix socket.
    Primary(UrlBridge),
    /// Could not bind a socket; still run the app normally with in-process `kAEGetURL`.
    Disabled,
}

/// Either relay a URL to an already-running `wie` instance for `exe_path`
/// (`BridgeStart::Relayed`), bind the per-app Unix socket (`BridgeStart::Primary`),
/// or fall back to in-process-only handling (`BridgeStart::Disabled`).
pub(crate) fn try_relay_or_bind(
    bottle_root: Option<&Path>,
    exe_path: &Path,
    guest_args: &[String],
) -> BridgeStart {
    let Some(socket_path) = socket_path_for(bottle_root, exe_path) else {
        return BridgeStart::Disabled;
    };
    if UnixStream::connect(&socket_path).is_ok() {
        // Another `wie` process is already running this app.
        if let Some(url) = guest_args.iter().find(|arg| arg.contains("://")) {
            send_over_socket(&socket_path, url);
            return BridgeStart::Relayed;
        }
        // macOS launched the `.app` bundle to deliver `kAEGetURL`; run AppKit's
        // real `-[NSApplication run]` loop so LaunchServices dispatches the
        // AppleEvent, and exit as soon as it is relayed (or after 3s).
        set_target(Target::Relay(socket_path));
        if let Some(mtm) = MainThreadMarker::new() {
            let app = NSApplication::sharedApplication(mtm);
            install_handler();
            drop(
                std::thread::Builder::new()
                    .name("wie-url-timeout".into())
                    .spawn(|| {
                        std::thread::sleep(Duration::from_secs(3));
                        std::process::exit(0);
                    }),
            );
            app.run();
        }
        return BridgeStart::Relayed;
    }

    drop(fs::remove_file(&socket_path));
    match UnixListener::bind(&socket_path) {
        Ok(listener) => BridgeStart::Primary(UrlBridge {
            socket_path,
            listener,
        }),
        Err(error) => {
            tracing::warn!(target: "wiegui", %error, path = %socket_path.display(), "URL bridge socket bind failed");
            BridgeStart::Disabled
        }
    }
}

/// Attach in-process `kAEGetURL` handling even when no Unix socket was bound.
pub(crate) fn attach_direct(handle: GuestHandle) {
    set_target(Target::Direct(handle));
    install_handler();
}

impl UrlBridge {
    /// Start forwarding both in-process `kAEGetURL` events and incoming Unix
    /// socket URLs into `handle`.
    pub(crate) fn attach(self, handle: GuestHandle) -> Self {
        set_target(Target::Direct(handle.clone()));
        install_handler();
        if let Ok(listener) = self.listener.try_clone() {
            drop(
                std::thread::Builder::new()
                    .name("wie-url-bridge".into())
                    .spawn(move || {
                        for stream in listener.incoming().flatten() {
                            let mut reader = BufReader::new(stream);
                            let mut line = String::new();
                            if reader.read_line(&mut line).is_ok() {
                                let url = line.trim();
                                if !url.is_empty() {
                                    deliver_direct(&handle, url);
                                }
                            }
                        }
                    }),
            );
        }
        self
    }
}

fn socket_path_for(bottle_root: Option<&Path>, exe_path: &Path) -> Option<PathBuf> {
    use std::hash::{Hash as _, Hasher as _};
    let base = bottle_root
        .map(Path::to_path_buf)
        .unwrap_or_else(crate::commands::default_bottle_root);
    let name = exe_path
        .parent()
        .and_then(|dir| dir.file_name())
        .or_else(|| exe_path.file_stem())
        .and_then(|s| s.to_str())?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    base.hash(&mut hasher);
    name.to_ascii_lowercase().hash(&mut hasher);
    let key = hasher.finish();
    // macOS Unix socket paths are capped at 104 bytes (`sun_path`), so keep the
    // socket in `/tmp` with a short deterministic name per `(bottle, app)`.
    Some(PathBuf::from(format!("/tmp/wie-url-{key:016x}.sock")))
}

fn set_target(target: Target) {
    let slot = TARGET.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(target);
    }
}

#[expect(unsafe_code)]
fn install_handler() {
    if HANDLER_INSTALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some(mtm) = MainThreadMarker::new() else {
        HANDLER_INSTALLED.store(false, Ordering::Release);
        return;
    };
    let handler = UrlEventHandler::new(mtm);
    let manager = NSAppleEventManager::sharedAppleEventManager();
    let handler_obj: &AnyObject = &handler;
    // SAFETY: `handler` implements `handleGetURLEvent:withReplyEvent:` and is
    // leaked for the lifetime of the process so AppKit never calls a freed target.
    unsafe {
        let _: () = msg_send![
            &*manager,
            setEventHandler: handler_obj,
            andSelector: sel!(handleGetURLEvent:withReplyEvent:),
            forEventClass: K_INTERNET_EVENT_CLASS,
            andEventID: K_AE_GET_URL
        ];
    }
    std::mem::forget(handler);
}

fn dispatch_url(url: &str) {
    let url = url.trim();
    if url.is_empty() {
        return;
    }
    let Some(slot) = TARGET.get() else {
        return;
    };
    let Ok(guard) = slot.lock() else {
        return;
    };
    match guard.as_ref() {
        Some(Target::Direct(handle)) => deliver_direct(handle, url),
        Some(Target::Relay(socket_path)) => {
            send_over_socket(socket_path, url);
            RELAY_SENT.store(true, Ordering::Release);
            std::process::exit(0);
        }
        None => {}
    }
}

fn deliver_direct(handle: &GuestHandle, url: &str) {
    tracing::info!(target: "wiegui", %url, "delivering macOS URL to running guest");
    queue_open_url(url.to_owned());
    handle.post_message(0, DELIVER_URL_MESSAGE, 0, 0);
}

fn send_over_socket(socket_path: &Path, url: &str) {
    if let Ok(mut stream) = UnixStream::connect(socket_path) {
        drop(writeln!(stream, "{url}"));
    }
}
