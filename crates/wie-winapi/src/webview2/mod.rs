//! Handles `WebView2Loader.dll` — the host edge runtime for embedded web
//! content: the four loader exports, the four `ICoreWebView2*` objects they
//! create, and the registry key that says which Edge build is installed.
//!
//! # What a WebView2 host is
//!
//! A program that wants a web view links `WebView2Loader.dll`, calls
//! `CreateCoreWebView2EnvironmentWithOptions`, and receives an
//! `ICoreWebView2Environment` through a completion handler. From the
//! environment it creates an `ICoreWebView2Controller` (the window-side object)
//! which owns an `ICoreWebView2` (the browser-side object) that carries
//! `Navigate`, `ExecuteScript` and the event surface, plus an
//! `ICoreWebView2Settings`. On Windows those objects are backed by an Edge
//! subprocess reached over a named pipe.
//!
//! # What WIE backs them with
//!
//! The object graph is real: four extended-COM interfaces in the `0x0B00` block,
//! with the documented vtable layouts ([`IFACE_SLOTS`]) and one guest object per
//! instance, exactly as `d3d11` and `d2d1` do it. What is *not* an Edge
//! subprocess is the engine: on macOS the controller asks `safe-webkit` for a
//! `WKWebView` and every navigation, geometry change and history verb is
//! forwarded to it (see [`host`]); elsewhere, or when the creation call is not
//! on the main thread, the objects keep their state and report it back without a
//! renderer. Both are the same object graph — only [`host`] differs — so a guest
//! that probes `CanGoBack` or reads `DocumentTitle` gets the same shape either
//! way.
//!
//! # Completion handlers are synchronous, and why
//!
//! Real WebView2 completes `CreateCoreWebView2Environment*` and
//! `CreateCoreWebView2Controller` on a later message-loop turn; the loaded page
//! is what makes that asynchrony observable. Here the environment, controller
//! and web view object already exist when the export runs, so the handler is
//! invoked **inline** through WIE's guest-call bridge
//! ([`crate::guest_call`]): the handler's `Invoke` runs as guest code and this
//! handler is re-entered when it returns. A guest that only uses the handler to
//! receive the pointer — which is every guest, because the alternative is a
//! race with its own message loop — sees no difference; a guest that assumes the
//! call returns before the handler runs also sees no difference, because it
//! does.
//!
//! The one place this is visible is `ICoreWebView2::ExecuteScript`: the host
//! engine's answer arrives on the main thread later, and this stack has no
//! cross-thread completion queue to park it in, so the completion handler is
//! invoked inline with the JSON text `null`. The script is *not* evaluated. That
//! is the documented gap — see [`webview::dispatch`] — and it is narrower than it
//! sounds: scripts a guest uses to *drive* a page are the ones that need a
//! result, and a page that renders in a `WKWebView` runs its own scripts
//! normally.
//!
//! # The installed-runtime key
//!
//! `GetAvailableCoreWebView2BrowserVersionString` answers from
//! [`EDGE_RUNTIME_VERSION`], and `crate::registry` seeds the same string into
//! `HKLM\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-…}`'s `pv`
//! value, which is where the real loader reads it. Both answer
//! `131.0.2903.112`: a fixed version is the honest answer for a host that ships
//! its own engine rather than one that updates under it.

use anyhow::{Context as _, Result};
use foldhash::HashMap;

use crate::fake_va::EXT_COM_WEBVIEW2_BASE;
use crate::guest_memory::write_u64;
use crate::host_com::{ComRefCounter, IID_IUNKNOWN, alloc_ext_com_object, guid};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

mod controller;
mod environment;
mod host;
mod settings;
mod webview;

#[cfg(test)]
mod tests;

// ── HRESULTs ────────────────────────────────────────────────────────────
//
// Every export and every vtable slot answers an HRESULT, and the loader's own
// documented failures are a small, specific set. Named here so a handler never
// spells a code out.

/// `S_OK`.
pub(crate) const S_OK: u64 = 0x0000_0000;
/// `E_NOTIMPL`.
pub(crate) const E_NOTIMPL: u64 = 0x8000_4001;
/// `E_NOINTERFACE`.
pub(crate) const E_NOINTERFACE: u64 = 0x8000_4002;
/// `E_POINTER` — a NULL out-parameter.
pub(crate) const E_POINTER: u64 = 0x8000_4003;
/// `E_FAIL`.
pub(crate) const E_FAIL: u64 = 0x8000_4005;
/// `E_INVALIDARG` — a NULL required argument, or a version string that is not
/// one.
pub(crate) const E_INVALIDARG: u64 = 0x8007_0057;
/// `E_OUTOFMEMORY` — the guest heap refused the COM block.
pub(crate) const E_OUTOFMEMORY: u64 = 0x8007_000E;

/// The Edge runtime version this host reports, from
/// `GetAvailableCoreWebView2BrowserVersionString`, `ICoreWebView2Environment::
/// get_BrowserVersionString` and the seeded `EdgeUpdate\Clients` key.
///
/// One constant, so the three cannot disagree: a guest that reads the registry
/// key and the environment string sees one engine.
pub(crate) const EDGE_RUNTIME_VERSION: &str = "131.0.2903.112";

/// `CLSID`-free prefix of this block's expected-COM dispatch names, matching
/// [`crate::fake_va::ext_com_method_name`].
const NAME_PREFIX: &str = "IWebView2_";

/// `IDispatch::Invoke` is slot 3 of every `ICoreWebView2…CompletedHandler`
/// (`IUnknown` + `Invoke`).
///
/// A `u64` because that is what `guest_call::Step::Call` carries: the script is a
/// `const`, so the value cannot be converted at the call site.
pub(crate) const INVOKE_SLOT: u64 = 3;

// ── Extended-COM interface ids ──────────────────────────────────────────
//
// One id per interface, all offsets from `EXT_COM_WEBVIEW2_BASE` so the family
// layout is visible at a glance, mirroring `d3d11`'s and `d2d1`'s tables.

/// `ICoreWebView2Environment`.
pub(crate) const IFACE_ENVIRONMENT: u16 = EXT_COM_WEBVIEW2_BASE;
/// `ICoreWebView2Controller`.
pub(crate) const IFACE_CONTROLLER: u16 = EXT_COM_WEBVIEW2_BASE + 0x01;
/// `ICoreWebView2`.
pub(crate) const IFACE_WEBVIEW: u16 = EXT_COM_WEBVIEW2_BASE + 0x02;
/// `ICoreWebView2Settings`.
pub(crate) const IFACE_SETTINGS: u16 = EXT_COM_WEBVIEW2_BASE + 0x03;

// ── Vtable sizes ────────────────────────────────────────────────────────
//
// The documented interface sizes from WebView2 SDK 1.0.2903.40's WebView2.h.
// A vtable only has to cover the slots a handler answers; these cover every
// documented method, so a guest calling one this module does not implement gets
// `E_NOTIMPL` from a real slot rather than an unreachable address.

/// `ICoreWebView2Environment`: `IUnknown` + 5 methods.
pub(crate) const ENVIRONMENT_SLOTS: u8 = 8;
/// `ICoreWebView2Controller`: `IUnknown` + 23 methods.
pub(crate) const CONTROLLER_SLOTS: u8 = 26;
/// `ICoreWebView2`: `IUnknown` + 58 methods.
pub(crate) const WEBVIEW_SLOTS: u8 = 61;
/// `ICoreWebView2Settings`: `IUnknown` + 18 accessors.
pub(crate) const SETTINGS_SLOTS: u8 = 21;

/// The interface ids this module hands out, with the vtable size of each.
///
/// One table so a `QueryInterface` and the object a creation call allocates can
/// never disagree about the size.
pub(crate) const IFACE_SLOTS: &[(u16, u8)] = &[
    (IFACE_ENVIRONMENT, ENVIRONMENT_SLOTS),
    (IFACE_CONTROLLER, CONTROLLER_SLOTS),
    (IFACE_WEBVIEW, WEBVIEW_SLOTS),
    (IFACE_SETTINGS, SETTINGS_SLOTS),
];

/// The interface ids of `WebView2.h`, for `query_interface`.
const IID_ENVIRONMENT: [u8; 16] = guid(0xb96d_755e, 0x0319, 0x4e92, 0xa296_2343_6f46_a1fc);
const IID_CONTROLLER: [u8; 16] = guid(0x4d00_c0d1, 0x9434, 0x4eb6, 0x8078_8697_a560_334f);
const IID_WEBVIEW: [u8; 16] = guid(0x76ec_eacb, 0x0462, 0x4d94, 0xac83_423a_6793_775e);
const IID_SETTINGS: [u8; 16] = guid(0xe562_e4f0, 0xc7fa, 0x43ac, 0x8d71_c051_5049_9f00);

/// The vtable size of `iface`, or `None` for an id this module does not own.
pub(crate) fn iface_slots(iface: u16) -> Option<u8> {
    IFACE_SLOTS
        .iter()
        .find(|(entry, _)| *entry == iface)
        .map(|(_, slots)| *slots)
}

// ── Exports ─────────────────────────────────────────────────────────────

// One row per loader export: the row list *is* the dispatch table and the census
// (`crate::soft_dispatch::soft_exports!`), so an export cannot be advertised
// without a handler or dispatched without being advertised — and lookup is
// case-insensitive, as the loader's own export resolution is.
crate::soft_dispatch::soft_exports! {
    ("createcorewebview2environmentwithoptions", environment::create_with_options),
    ("createcorewebview2environment", environment::create),
    (
        "getavailablecorewebview2browserversionstring",
        environment::browser_version
    ),
    ("comparebrowserversions", environment::compare_versions_export),
}

/// Dispatch one of this module's four exports by name.
///
/// `Ok(None)` is the "not here" answer `dispatch_winapi` turns into the
/// unsupported-API bail, which is what an export this host does not implement
/// must produce.
fn dispatch_export(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

/// Dispatch a `webview2loader.dll` name.
///
/// Handles both shapes a guest reaches this module through: an export name, and
/// an extended-COM vtable slot (whose name `wie-runtime` builds from the stop
/// address, so it never appears in an import table).
pub fn dispatch_webview2(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    let Some((iface, slot)) = parse_slot(name) else {
        return dispatch_export(ctx, name);
    };
    if !(EXT_COM_WEBVIEW2_BASE..=EXT_COM_WEBVIEW2_BASE + 0xFF).contains(&iface) {
        // Another stack's interface: report "not here" so the runtime names the
        // DLL that owns it instead of dispatching a call to nothing.
        return Ok(None);
    }
    let result = match iface {
        IFACE_ENVIRONMENT => environment::dispatch(ctx, slot)?,
        IFACE_CONTROLLER => controller::dispatch(ctx, slot)?,
        IFACE_WEBVIEW => webview::dispatch(ctx, slot)?,
        IFACE_SETTINGS => settings::dispatch(ctx, slot)?,
        // An id inside the block that names no interface: the address is
        // decodable but there is nothing behind it, which is what `E_NOTIMPL`
        // says.
        _ => ctx.finish(E_NOTIMPL)?,
    };
    Ok(Some(result))
}

/// Split `"IWebView2_0B01::Slot003"` into `(0x0B01, 3)`.
///
/// The name shape is [`crate::fake_va::ext_com_method_name`]'s, so this is the
/// inverse of the encoder rather than a second convention.
pub(crate) fn parse_slot(name: &str) -> Option<(u16, u8)> {
    let (prefix, rest) = name.split_once("::Slot")?;
    let hex = prefix.strip_prefix(NAME_PREFIX)?;
    let iface = u16::from_str_radix(hex, 16).ok()?;
    let slot = rest.parse::<u8>().ok()?;
    Some((iface, slot))
}

// ── Shared object plumbing ──────────────────────────────────────────────

/// Allocate a `webview2loader.dll` COM object for `iface` and register its first
/// reference.
///
/// `Ok(None)` when the guest heap refused the block, which the caller reports as
/// [`E_OUTOFMEMORY`].
pub(crate) fn alloc_object(ctx: &mut HandlerContext<'_>, iface: u16) -> Result<Option<u64>> {
    let Some(slots) = iface_slots(iface) else {
        return Ok(None);
    };
    let object = alloc_ext_com_object(&mut *ctx.engine, ctx.state, iface, slots)?;
    if object == 0 {
        return Ok(None);
    }
    ctx.state.webview2().register(object);
    Ok(Some(object))
}

/// Hand an allocated object to the guest through `out`.
pub(crate) fn hand_out(
    ctx: &mut HandlerContext<'_>,
    object: Option<u64>,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let Some(object) = object else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// `IUnknown::QueryInterface` for an object of this module.
///
/// `IID_IUnknown` and `own` answer the object itself; every other IID is
/// [`E_NOINTERFACE`], for the reason `crate::d3d11` states: WIE's tables are
/// keyed by interface id, not by GUID, so claiming an id it cannot name would
/// hand the guest a pointer it cannot call.
pub(crate) fn query_interface(
    ctx: &mut HandlerContext<'_>,
    own: &[u8; 16],
) -> Result<WinApiHandlerResult> {
    let riid = ctx.engine.read_rdx()?;
    let ppv = ctx.engine.read_r8()?;
    if ppv == 0 {
        return ctx.finish(E_POINTER);
    }
    let mut iid = [0_u8; 16];
    if riid != 0 {
        crate::guest_memory::read_bytes(&mut *ctx.engine, riid, &mut iid)?;
    }
    if riid != 0 && iid != IID_IUNKNOWN && iid != *own {
        write_u64(&mut *ctx.engine, ppv, 0)?;
        return ctx.finish(E_NOINTERFACE);
    }
    let this = ctx.engine.read_rcx()?;
    ctx.state.webview2().add_ref(this);
    write_u64(&mut *ctx.engine, ppv, this)?;
    ctx.finish(S_OK)
}

/// Read an out-parameter pointer from the `index`th argument, as an `HRESULT`
/// when it is NULL.
///
/// Returns `Ok(Err(hr))` for the caller to `finish` — the shape every getter in
/// this module shares, so a NULL out pointer is one line per slot.
pub(crate) fn out_pointer(ctx: &mut HandlerContext<'_>, index: usize) -> Result<Result<u64, u64>> {
    let pointer = arg(&mut *ctx.engine, index).context("read an out-parameter pointer")?;
    Ok(if pointer == 0 {
        Err(E_POINTER)
    } else {
        Ok(pointer)
    })
}

/// The 8-byte `double` argument at `index`.
pub(crate) fn read_f64_arg(ctx: &mut HandlerContext<'_>, index: usize) -> Result<f64> {
    let bits = arg(&mut *ctx.engine, index).context("read a double argument")?;
    Ok(f64::from_bits(bits))
}

/// A rectangle in the guest's `RECT` layout: four `LONG`s.
///
/// WebView2 documents `Bounds` as a `RECT` in physical pixels, so this is the
/// same 16-byte record with the same field order — and, like every other WIE
/// rect, it is written as one block so a guest reading it cannot observe a
/// half-updated rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Rect {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
}

impl Rect {
    /// The `RECT` at `address`, as four `LONG`s.
    pub(crate) fn read(ctx: &mut HandlerContext<'_>, address: u64) -> Result<Self> {
        let mut bytes = [0_u8; 16];
        crate::guest_memory::read_bytes(&mut *ctx.engine, address, &mut bytes)?;
        Ok(Self {
            left: i32::from_le_bytes(bytes[0..4].try_into().unwrap_or_default()),
            top: i32::from_le_bytes(bytes[4..8].try_into().unwrap_or_default()),
            right: i32::from_le_bytes(bytes[8..12].try_into().unwrap_or_default()),
            bottom: i32::from_le_bytes(bytes[12..16].try_into().unwrap_or_default()),
        })
    }

    /// Write this rectangle as a `RECT` at `address`.
    pub(crate) fn write(&self, engine: &mut dyn wie_cpu::CpuEngine, address: u64) -> Result<()> {
        let mut bytes = [0_u8; 16];
        bytes[0..4].copy_from_slice(&self.left.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.top.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.right.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.bottom.to_le_bytes());
        crate::guest_memory::write_bytes(engine, address, &bytes)
    }

    /// The rectangle's width.
    pub(crate) const fn width(self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    /// The rectangle's height.
    pub(crate) const fn height(self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }
}

/// Write `text` as a guest UTF-16 string on the guest heap and store its
/// address through the out pointer `out`.
///
/// This is the `LPWSTR*` shape every string out-parameter of this module has
/// (`get_Source`, `get_DocumentTitle`, `get_BrowserVersionString`,
/// `GetAvailableCoreWebView2BrowserVersionString`). The guest owns the block
/// afterwards, as with the real loader's `CoTaskMemAlloc` — a guest that frees
/// it through its own allocator frees the same heap it was given.
pub(crate) fn write_out_wide_string(
    ctx: &mut HandlerContext<'_>,
    out: u64,
    text: &str,
) -> Result<u64> {
    let block = alloc_wide_string(ctx, text)?;
    if block == 0 {
        return Ok(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, block)?;
    Ok(S_OK)
}

/// Copy `text` into a fresh guest-heap UTF-16 string and return its address, or
/// 0 when the heap refused the block.
///
/// The allocating half of [`write_out_wide_string`], split out because
/// `ICoreWebView2::ExecuteScript` needs a string *argument* to hand to a
/// completion handler rather than an out-parameter to store it through.
pub(crate) fn alloc_wide_string(ctx: &mut HandlerContext<'_>, text: &str) -> Result<u64> {
    let units = text.encode_utf16().count() + 1;
    let bytes = u64::try_from(units.saturating_mul(2)).context("string size overflow")?;
    let block = ctx
        .state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .alloc_coherent(&mut *ctx.engine, bytes);
    if block == 0 {
        return Ok(0);
    }
    crate::guest_string::write_utf16_c_string(&mut *ctx.engine, block, units, text)?;
    Ok(block)
}

// ── State ───────────────────────────────────────────────────────────────

/// The host-side state of one `WebView2Loader.dll` session.
///
/// Lives in its own [`crate::state::DllId`] slot, so a guest that never touches
/// WebView2 pays one nullable pointer. Objects are keyed by their guest VA,
/// which is unique per allocation and is also what the guest passes back as
/// `this`.
#[derive(Debug)]
pub struct WebView2State {
    /// Every object handed out: guest VA → reference count.
    objects: HashMap<u64, ComRefCounter>,
    /// The controllers, by object VA.
    controllers: HashMap<u64, ControllerRecord>,
    /// The browser-side objects, by object VA.
    webviews: HashMap<u64, WebViewRecord>,
    /// The settings objects, by object VA.
    settings: HashMap<u64, SettingsRecord>,
    /// The version string this session reports.
    browser_version: String,
}

impl Default for WebView2State {
    fn default() -> Self {
        Self {
            objects: HashMap::default(),
            controllers: HashMap::default(),
            webviews: HashMap::default(),
            settings: HashMap::default(),
            browser_version: EDGE_RUNTIME_VERSION.to_owned(),
        }
    }
}

/// One `ICoreWebView2Controller`'s state.
#[derive(Debug, Clone)]
pub(crate) struct ControllerRecord {
    /// The `ICoreWebView2` this controller owns.
    pub(crate) webview: u64,
    /// `get_IsVisible` / `put_IsVisible`.
    pub(crate) visible: bool,
    /// `get_Bounds` / `put_Bounds`, in physical pixels.
    pub(crate) bounds: Rect,
    /// `get_ZoomFactor` / `put_ZoomFactor`.
    pub(crate) zoom: f64,
    /// `get_ParentWindow` / `put_ParentWindow`.
    pub(crate) parent_window: u64,
    /// The `safe-webkit` handle this controller forwards to, when the host has a
    /// renderer for it.
    pub(crate) view: Option<u32>,
}

impl ControllerRecord {
    /// A controller's documented defaults: zero bounds, visible, zoom 1.0.
    pub(crate) const fn new(webview: u64, view: Option<u32>) -> Self {
        Self {
            webview,
            visible: true,
            bounds: Rect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            zoom: 1.0,
            parent_window: 0,
            view,
        }
    }
}

/// One `ICoreWebView2`'s state.
#[derive(Debug, Clone)]
pub(crate) struct WebViewRecord {
    /// The `ICoreWebView2Settings` this view hands out.
    pub(crate) settings: u64,
    /// `get_Source`: the document URL, once a navigation assigned one.
    pub(crate) source: String,
    /// `get_DocumentTitle`.
    pub(crate) title: String,
    /// The `safe-webkit` handle, when the host has a renderer for it.
    pub(crate) view: Option<u32>,
}

/// One `ICoreWebView2Settings`' state.
///
/// The documented defaults are Edge's: everything on except the status bar. Each
/// `BOOL` below is one `put_`/`get_` pair of the interface.
#[derive(Debug, Clone)]
pub(crate) struct SettingsRecord {
    /// `get_IsScriptEnabled` / `put_IsScriptEnabled`.
    pub(crate) script_enabled: bool,
    /// `get_IsWebMessageEnabled` / `put_IsWebMessageEnabled`.
    pub(crate) web_message_enabled: bool,
    /// `get_AreDefaultScriptDialogsEnabled` / `put_…`.
    pub(crate) default_script_dialogs: bool,
    /// `get_IsStatusBarEnabled` / `put_…`.
    pub(crate) status_bar: bool,
    /// `get_AreDevToolsEnabled` / `put_…`.
    pub(crate) dev_tools: bool,
    /// `get_AreDefaultContextMenusEnabled` / `put_…`.
    pub(crate) context_menus: bool,
    /// `get_AreHostObjectsAllowed` / `put_…`.
    pub(crate) host_objects: bool,
    /// `get_IsZoomControlEnabled` / `put_…`.
    pub(crate) zoom_control: bool,
    /// `get_IsBuiltInErrorPageEnabled` / `put_…`.
    pub(crate) error_page: bool,
}

impl Default for SettingsRecord {
    fn default() -> Self {
        Self {
            script_enabled: true,
            web_message_enabled: true,
            default_script_dialogs: true,
            status_bar: false,
            dev_tools: true,
            context_menus: true,
            host_objects: true,
            zoom_control: true,
            error_page: true,
        }
    }
}

impl WebView2State {
    /// Every live object's guest address, for the tests and the trace.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn object_count(&self) -> usize {
        self.objects.len()
    }

    /// The version string this session reports.
    #[must_use]
    pub(crate) fn browser_version(&self) -> &str {
        &self.browser_version
    }

    /// Record a freshly allocated object at one reference.
    pub(crate) fn register(&mut self, object: u64) {
        self.objects.insert(object, ComRefCounter::new());
    }

    /// `AddRef`: the object's new count (saturating), or 0 for an object this
    /// module never handed out.
    pub(crate) fn add_ref(&mut self, object: u64) -> u32 {
        self.objects
            .get_mut(&object)
            .map_or(0, ComRefCounter::add_ref)
    }

    /// `Release`: the object's remaining count. 0 means it is gone, and its
    /// records go with it — a controller takes its web view and settings with
    /// it, exactly as the real object graph does.
    pub(crate) fn release(&mut self, object: u64) -> u32 {
        let last = self
            .objects
            .get_mut(&object)
            .is_some_and(ComRefCounter::release);
        if !last {
            return self
                .objects
                .get(&object)
                .map_or(0, |counter| counter.count());
        }
        self.objects.remove(&object);
        self.drop_object(object);
        0
    }

    /// Drop every record that belongs to `object`.
    fn drop_object(&mut self, object: u64) {
        if let Some(controller) = self.controllers.remove(&object) {
            // The web view and the settings object are the controller's: the
            // real graph drops them when the controller closes, and a guest that
            // kept a pointer past `Close` gets `E_NOINTERFACE`-style silence
            // rather than a live view.
            for owned in [controller.webview] {
                if self.objects.remove(&owned).is_some() {
                    self.webviews.remove(&owned);
                }
            }
            host::release_view(controller.view);
        }
        if let Some(webview) = self.webviews.remove(&object) {
            host::release_view(webview.view);
        }
        self.settings.remove(&object);
    }

    /// The controller record, if `object` is a controller.
    pub(crate) fn controller(&self, object: u64) -> Option<&ControllerRecord> {
        self.controllers.get(&object)
    }

    /// The controller record for mutation, if `object` is a controller.
    pub(crate) fn controller_mut(&mut self, object: u64) -> Option<&mut ControllerRecord> {
        self.controllers.get_mut(&object)
    }

    /// Insert a controller record.
    pub(crate) fn insert_controller(&mut self, object: u64, record: ControllerRecord) {
        self.controllers.insert(object, record);
    }

    /// The web view record, if `object` is a web view.
    pub(crate) fn webview(&self, object: u64) -> Option<&WebViewRecord> {
        self.webviews.get(&object)
    }

    /// The web view record for mutation, if `object` is a web view.
    pub(crate) fn webview_mut(&mut self, object: u64) -> Option<&mut WebViewRecord> {
        self.webviews.get_mut(&object)
    }

    /// Insert a web view record.
    pub(crate) fn insert_webview(&mut self, object: u64, record: WebViewRecord) {
        self.webviews.insert(object, record);
    }

    /// The settings record, if `object` is a settings object.
    pub(crate) fn settings(&self, object: u64) -> Option<&SettingsRecord> {
        self.settings.get(&object)
    }

    /// The settings record for mutation, if `object` is a settings object.
    pub(crate) fn settings_mut(&mut self, object: u64) -> Option<&mut SettingsRecord> {
        self.settings.get_mut(&object)
    }

    /// Insert a settings record.
    pub(crate) fn insert_settings(&mut self, object: u64, record: SettingsRecord) {
        self.settings.insert(object, record);
    }
}

// ── Guest-side reading ──────────────────────────────────────────────────

/// The guest `this` pointer of the current vtable call (`RCX`).
pub(crate) fn this_pointer(ctx: &mut HandlerContext<'_>) -> Result<u64> {
    ctx.engine.read_rcx().context("read the COM this pointer")
}

/// The guest string argument at `index`, as Rust text.
///
/// A NULL pointer reads as `""` — the loader's own behaviour for the optional
/// folder arguments, and the reason this is not an error.
pub(crate) fn wide_arg(ctx: &mut HandlerContext<'_>, index: usize) -> Result<String> {
    let pointer = arg(&mut *ctx.engine, index).context("read a string argument")?;
    if pointer == 0 {
        return Ok(String::new());
    }
    crate::guest_string::read_arg_string(&mut *ctx.engine, pointer, true)
}

// ── Completion handlers ─────────────────────────────────────────────────

// The three words the completion script reads out of its private frame. The
// offsets only have to be inside the scratch block and clear of each other; the
// numbers are above the 8-byte return address and the 0x20-byte shadow space of
// the frame, which is what `guest_call::SCRATCH_OFFSET` leaves room for.
const SCRATCH_HANDLER: u64 = 0x08;
const SCRATCH_HRESULT: u64 = 0x10;
const SCRATCH_OBJECT: u64 = 0x18;

/// One `Invoke(HRESULT, object)` on the guest's completion handler.
///
/// `Step::Call` resolves the callee from the object at `SCRATCH_HANDLER` — the
/// handler itself — and passes `RCX` = handler, `RDX` = the HRESULT, `R8` = the
/// object, which is the Win64 signature `Invoke` has.
const COMPLETION_SCRIPT: &[crate::guest_call::Step] = &[crate::guest_call::Step::Call {
    object: SCRATCH_HANDLER,
    slot: INVOKE_SLOT,
    args: [
        crate::guest_call::Arg::Scratch(SCRATCH_HANDLER),
        crate::guest_call::Arg::Scratch(SCRATCH_HRESULT),
        crate::guest_call::Arg::Scratch(SCRATCH_OBJECT),
        crate::guest_call::Arg::Value(0),
    ],
    check: crate::guest_call::Check::Ignore,
}];

/// Hand `object` to the guest's completion handler and run it.
///
/// The first entry writes the handler's arguments into the private frame and
/// enters `Invoke`; the re-entry (after the guest handler returns) is
/// [`finish_completion`]. Both end in [`finish_completion`] so the frame is
/// collapsed exactly once either way.
pub(crate) fn deliver_completion(
    ctx: &mut HandlerContext<'_>,
    handler: u64,
    object: u64,
) -> Result<WinApiHandlerResult> {
    let frame = crate::guest_call::open(ctx, [0; crate::guest_call::SEED_SLOTS])?;
    write_u64(&mut *ctx.engine, frame.scratch + SCRATCH_HANDLER, handler)?;
    write_u64(&mut *ctx.engine, frame.scratch + SCRATCH_HRESULT, S_OK)?;
    write_u64(&mut *ctx.engine, frame.scratch + SCRATCH_OBJECT, object)?;
    finish_completion(ctx)
}

/// Whether this handler entry is the re-entry after a completion handler ran,
/// and if so report the creation as complete.
///
/// `Ok(None)` means "not a re-entry — go and do the work".
pub(crate) fn completion_reentry(
    ctx: &mut HandlerContext<'_>,
) -> Result<Option<WinApiHandlerResult>> {
    if crate::guest_call::in_flight(ctx)?.is_none() {
        return Ok(None);
    }
    finish_completion(ctx).map(Some)
}

/// Drive the completion script to its end and answer the creation call.
///
/// On the first entry this runs `Invoke` and returns its [`WinApiHandlerResult`]
/// so the runtime enters the guest handler; on the re-entry the script is
/// already spent, so the frame collapses and the call answers `S_OK`.
fn finish_completion(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    match crate::guest_call::drive(ctx, COMPLETION_SCRIPT)? {
        crate::guest_call::Outcome::Pending(pending) => Ok(pending),
        crate::guest_call::Outcome::Done { failed } => ctx.finish(failed.unwrap_or(S_OK)),
    }
}
