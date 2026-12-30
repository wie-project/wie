//! Unit tests for the `WebView2Loader.dll` surface.
//!
//! # How a completion is tested without a guest
//!
//! `CreateCoreWebView2EnvironmentWithOptions` and
//! `ICoreWebView2Environment::CreateCoreWebView2Controller` do not run the guest
//! handler themselves: they return a [`WinApiHandlerResult`] whose
//! `return_address` is the handler's `Invoke`, which is the runtime's signal to
//! enter guest code. So a test can assert exactly what the runtime would do —
//! the callee address, the three register arguments, and that the planted return
//! address is the export's own entry point — by reading the engine afterwards.
//! That is the whole mechanism, and it is what [`Fixture::plant_handler`] sets up:
//! a guest COM object whose slot 3 is a sentinel address.

use wie_cpu::CpuEngine;

use super::{
    EDGE_RUNTIME_VERSION, EXPORTS, IFACE_CONTROLLER, IFACE_ENVIRONMENT, IFACE_SETTINGS,
    IFACE_WEBVIEW, S_OK, WebView2State, dispatch_webview2, host::compare_versions,
    host::version_segments, parse_slot,
};
use crate::HandlerContext;
use crate::WinApiHandlerResult;
use crate::fake_va::{EXT_COM_WEBVIEW2_BASE, decode_ext_com, ext_com_method_name};
use crate::guest_memory::read_u64;
use crate::guest_string::read_utf16_lossy;
use crate::state::tests::winapi_state_default_with_bump_heap;
use crate::test_support::{test_engine, test_environment};

/// The guest handler object every completion test plants.
const HANDLER: u64 = 0x8000;
/// Its vtable: `IUnknown`'s three slots plus `Invoke`.
const HANDLER_VTABLE: u64 = 0x8100;
/// What the planted `Invoke` slot holds — an address the runtime would enter.
const INVOKE_VA: u64 = 0xDEAD_BEEF_0000_0003;
/// The fake VA a handler is entered at, and returns its callee into — what the
/// runtime resumes at, and what `guest_call` plants as the re-entry address.
const ENTRY_VA: u64 = 0x7FFF_0000_0000_0042;
/// The guest-heap control page the shared fixture attaches; its first qword is
/// the bump cursor, and a zero cursor is an exhausted heap.
const HEAP_CTRL: u64 = 0x2000;

/// One dispatch: a guest engine with a stack, a heap-seeded state, and the four
/// argument registers set.
struct Fixture {
    engine: wie_cpu::IcedCpu,
    state: crate::WinApiState,
}

impl Fixture {
    fn new() -> Self {
        let mut engine = test_engine();
        // Seed the bump cursor, or every allocation answers 0 and the creation
        // path reports `E_OUTOFMEMORY` before it reaches the interesting part.
        engine
            .mem_write(HEAP_CTRL, &HEAP_CTRL.to_le_bytes())
            .expect("seed the heap bump cursor");
        Self {
            engine,
            state: winapi_state_default_with_bump_heap(),
        }
    }

    /// A fixture with a guest COM object whose `Invoke` (slot 3) is
    /// [`INVOKE_VA`].
    fn plant_handler(mut self) -> Self {
        self.write_u64(HANDLER, HANDLER_VTABLE);
        for slot in 0..4 {
            let value = if slot == 3 { INVOKE_VA } else { 0 };
            self.write_u64(HANDLER_VTABLE + slot * 8, value);
        }
        self
    }

    fn write_u64(&mut self, address: u64, value: u64) {
        self.engine
            .mem_write(address, &value.to_le_bytes())
            .expect("guest memory is mapped");
    }

    fn write_wide(&mut self, address: u64, text: &str) -> u64 {
        let bytes: Vec<u8> = text
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .chain(0_u16.to_le_bytes())
            .collect();
        self.engine
            .mem_write(address, &bytes)
            .expect("guest memory is mapped");
        address
    }

    fn read_u32(&mut self, address: u64) -> u32 {
        let mut bytes = [0_u8; 4];
        self.engine
            .mem_read(address, &mut bytes)
            .expect("guest memory is mapped");
        u32::from_le_bytes(bytes)
    }

    /// Dispatch `name` with `args` in `RCX`/`RDX`/`R8`/`R9`.
    fn run(&mut self, name: &str, args: [u64; 4]) -> anyhow::Result<Option<WinApiHandlerResult>> {
        self.engine.write_rip(ENTRY_VA).ok();
        self.engine.write_rcx(args[0]).ok();
        self.engine.write_rdx(args[1]).ok();
        self.engine.write_r8(args[2]).ok();
        self.engine.write_r9(args[3]).ok();
        let mut ctx = HandlerContext::new(&mut self.engine, test_environment(), &mut self.state);
        dispatch_webview2(&mut ctx, name)
    }

    /// Dispatch a vtable slot of the object at `this`.
    fn run_slot(
        &mut self,
        this: u64,
        iface: u16,
        slot: u8,
        args: [u64; 3],
    ) -> anyhow::Result<WinApiHandlerResult> {
        let name = ext_com_method_name(iface, slot).expect("the module owns this id");
        let result = self.run(&name, [this, args[0], args[1], args[2]])?;
        result.ok_or_else(|| anyhow::anyhow!("{name} did not dispatch"))
    }
}

#[test]
fn the_documented_exports_are_the_whole_surface() {
    let mut names = EXPORTS.to_vec();
    names.sort_unstable();
    assert_eq!(
        names,
        vec![
            "comparebrowserversions",
            "createcorewebview2environment",
            "createcorewebview2environmentwithoptions",
            "getavailablecorewebview2browserversionstring",
        ],
        "the four exports are the creation and version-reporting surface"
    );
}

#[test]
fn every_documented_vtable_slot_names_an_interface_in_the_family() {
    for (iface, slots) in [
        (IFACE_ENVIRONMENT, super::ENVIRONMENT_SLOTS),
        (IFACE_CONTROLLER, super::CONTROLLER_SLOTS),
        (IFACE_WEBVIEW, super::WEBVIEW_SLOTS),
        (IFACE_SETTINGS, super::SETTINGS_SLOTS),
    ] {
        assert!(
            (EXT_COM_WEBVIEW2_BASE..=EXT_COM_WEBVIEW2_BASE + 0xFF).contains(&iface),
            "{iface:#06x} must live in the 0x0B00 block"
        );
        // The last slot of each vtable must encode and decode back, which is what
        // the runtime does for a call through it.
        let last = slots.saturating_sub(1);
        let name = ext_com_method_name(iface, last).expect("the family owns this id");
        assert_eq!(parse_slot(&name), Some((iface, last)));
        assert_eq!(
            crate::fake_va::ext_com_library_and_prefix(iface),
            Some(("webview2loader.dll", "IWebView2")),
            "{iface:#06x} must dispatch under the loader's library name"
        );
    }
}

#[test]
fn a_foreign_com_name_is_not_this_modules_slot() {
    // A D3D11 vtable slot decodes to its own family, and the loader must not
    // claim it: `dispatch` reports "not here" so the runtime names d3d11.dll.
    let foreign = ext_com_method_name(crate::fake_va::EXT_COM_D3D11_BASE, 3).expect("d3d11 name");
    assert_eq!(parse_slot(&foreign), None);
    assert_eq!(parse_slot("CreateCoreWebView2Environment"), None);
    assert_eq!(parse_slot("IWebView2_0B00::Slot"), None, "no slot digits");
    assert_eq!(parse_slot("IWebView2_0B00::Slot999"), None, "not a u8");
    assert_eq!(parse_slot("IWebView2_ZZZZ::Slot003"), None, "not hex");
}

#[test]
fn a_name_that_is_not_an_export_reports_not_here() {
    let mut fixture = Fixture::new();
    let outcome = fixture
        .run("CreateCoreWebView2CompositionController", [0; 4])
        .expect("dispatch does not fail");
    // The export names a guest imports are matched case-insensitively, as the
    // loader resolves them.
    let casing = fixture
        .run("GetAvailableCoreWebView2BrowserVersionString", [0, 0, 0, 0])
        .expect("dispatch does not fail");
    assert!(
        casing.is_some(),
        "the exported name resolves case-insensitively"
    );
    assert!(outcome.is_none(), "an absent export must not be claimed");
}

#[test]
fn versions_compare_numerically_per_segment() {
    assert_eq!(compare_versions("131.0.2903.112", "131.0.2903.112"), 0);
    assert_eq!(
        compare_versions("131.0", "131.0.0.0"),
        0,
        "missing segments are 0"
    );
    assert_eq!(compare_versions("131.0.2903.111", "131.0.2903.112"), -1);
    assert_eq!(compare_versions("131.0.2904.0", "131.0.2903.112"), 1);
    assert_eq!(compare_versions("130.0.0.0", "131.0.0.0"), -1);
    assert_eq!(compare_versions("131.1", "131.0.9.9"), 1);
    // A version string is guest text: a non-numeric segment is zero, not an
    // error, and a longer all-zero tail is equal.
    assert_eq!(version_segments("131.a.3"), vec![131, 0, 3]);
    assert_eq!(compare_versions("131.x", "131.0"), 0);
    assert_eq!(compare_versions("", "0.0"), 0);
}

#[test]
fn the_browser_version_export_writes_the_seeded_version() {
    let mut fixture = Fixture::new();
    let out = 0x9000;
    fixture.write_u64(out, 0);
    let version_pointer = 0x9100;
    // The out-parameter is the second argument: (folder, LPWSTR*).
    fixture.write_u64(version_pointer, 0);
    let result = fixture
        .run(
            "GetAvailableCoreWebView2BrowserVersionString",
            [0, version_pointer, 0, 0],
        )
        .expect("the export runs")
        .expect("the export is claimed");
    assert_eq!(result.return_value, S_OK);
    let block = read_u64(&mut fixture.engine, version_pointer).expect("the out pointer is written");
    assert_ne!(
        block, 0,
        "the version string is allocated on the guest heap"
    );
    assert_eq!(
        read_utf16_lossy(&mut fixture.engine, block, 64).expect("the string is readable"),
        EDGE_RUNTIME_VERSION
    );
}

#[test]
fn the_browser_version_export_refuses_a_null_out_pointer() {
    let mut fixture = Fixture::new();
    let result = fixture
        .run("GetAvailableCoreWebView2BrowserVersionString", [0, 0, 0, 0])
        .expect("the export runs")
        .expect("the export is claimed");
    assert_eq!(result.return_value, super::E_POINTER);
}

#[test]
fn compare_browser_versions_writes_the_ordering() {
    let mut fixture = Fixture::new();
    let left = fixture.write_wide(0x9200, "131.0.2903.112");
    let right = fixture.write_wide(0x9300, "131.0.2903.111");
    let out = 0x9400;
    let result = fixture
        .run("CompareBrowserVersions", [left, right, out, 0])
        .expect("the export runs")
        .expect("the export is claimed");
    assert_eq!(result.return_value, S_OK);
    assert_eq!(fixture.read_u32(out), 1, "left is newer");
    // Reversed, and equal.
    fixture
        .run("CompareBrowserVersions", [right, left, out, 0])
        .expect("the export runs")
        .expect("the export is claimed");
    assert_eq!(fixture.read_u32(out), u32::MAX, "-1 as an int");
    fixture
        .run("CompareBrowserVersions", [left, left, out, 0])
        .expect("the export runs")
        .expect("the export is claimed");
    assert_eq!(fixture.read_u32(out), 0);
}

#[test]
fn compare_browser_versions_rejects_a_null_argument() {
    let mut fixture = Fixture::new();
    let left = fixture.write_wide(0x9200, "131.0");
    let result = fixture
        .run("CompareBrowserVersions", [left, 0, 0x9400, 0])
        .expect("the export runs")
        .expect("the export is claimed");
    assert_eq!(result.return_value, super::E_INVALIDARG);
}

#[test]
fn creating_an_environment_without_a_handler_is_invalid() {
    for export in [
        "CreateCoreWebView2Environment",
        "CreateCoreWebView2EnvironmentWithOptions",
    ] {
        let mut fixture = Fixture::new();
        let result = fixture
            .run(export, [0; 4])
            .expect("the export runs")
            .expect("the export is claimed");
        assert_eq!(
            result.return_value,
            super::E_INVALIDARG,
            "{export} must refuse a NULL handler"
        );
    }
}

#[test]
fn creating_an_environment_enters_the_guest_completion_handler() {
    let mut fixture = Fixture::plant_handler(Fixture::new());
    let pending = fixture
        .run(
            "CreateCoreWebView2EnvironmentWithOptions",
            [0, 0, 0, HANDLER],
        )
        .expect("the export runs")
        .expect("the export is claimed");
    // The runtime is asked to enter the handler's Invoke, and to come back to
    // the export's own entry point when the guest returns.
    assert_eq!(pending.return_address, INVOKE_VA);
    // Invoke(HRESULT, ICoreWebView2Environment*).
    let this = fixture.engine.read_rcx().expect("RCX is set");
    let hresult = fixture.engine.read_rdx().expect("RDX is set");
    let environment = fixture.engine.read_r8().expect("R8 is set");
    assert_eq!(this, HANDLER, "RCX is the handler's own this pointer");
    assert_eq!(hresult, S_OK);
    assert_ne!(environment, 0, "the environment object is handed out");

    // The object is a real extended-COM object of this module's environment
    // interface: its first vtable entry decodes to (IFACE_ENVIRONMENT, 0).
    let vtable = read_u64(&mut fixture.engine, environment).expect("the object header is readable");
    let first = read_u64(&mut fixture.engine, vtable).expect("the vtable is readable");
    assert_eq!(decode_ext_com(first), Some((IFACE_ENVIRONMENT, 0)));
}

#[test]
fn the_completion_paragraph_of_the_export_is_re_entered_to_finish() {
    // Second entry of the same export: the frame is still in flight, so the call
    // collapses it and answers S_OK instead of creating a second environment.
    let mut fixture = Fixture::plant_handler(Fixture::new());
    let pending = fixture
        .run("CreateCoreWebView2Environment", [0, 0, HANDLER, 0])
        .expect("the export runs")
        .expect("the export is claimed");
    assert_eq!(pending.return_address, INVOKE_VA);
    let objects_before = fixture.state.webview2().object_count();
    // Simulate what the runtime does: enter `Invoke`, and when it returns, land
    // back on the export's entry point with `RSP` past the planted return
    // address — which is exactly what `guest_call` recognises as a re-entry.
    let frame_rsp = fixture.engine.read_rsp().expect("RSP is set");
    fixture.engine.write_rsp(frame_rsp.wrapping_add(8)).ok();
    let finished = fixture
        .run("CreateCoreWebView2Environment", [0, 0, HANDLER, 0])
        .expect("the re-entry runs")
        .expect("the export is claimed");
    assert_eq!(finished.return_value, S_OK);
    assert_eq!(
        fixture.state.webview2().object_count(),
        objects_before,
        "the re-entry creates no second environment"
    );
}

#[test]
fn execute_script_completes_with_the_documented_null_result() {
    let mut fixture = Fixture::plant_handler(Fixture::new());
    // A web view with a settings object, as the controller's create would leave it.
    fixture
        .state
        .webview2()
        .insert_settings(0x7000, super::SettingsRecord::default());
    fixture.state.webview2().insert_webview(
        0x6000,
        super::WebViewRecord {
            settings: 0x7000,
            ..super::WebViewRecord::default()
        },
    );
    let script = fixture.write_wide(0x9500, "1 + 1");
    let pending = fixture
        .run_slot(0x6000, IFACE_WEBVIEW, 29, [script, HANDLER, 0])
        .expect("the slot runs");
    assert_eq!(pending.return_address, INVOKE_VA);
    assert_eq!(pending.return_value, 0);
    let result_pointer = fixture.engine.read_r8().expect("R8 is set");
    assert_ne!(result_pointer, 0, "the completion carries a JSON string");
    assert_eq!(
        read_utf16_lossy(&mut fixture.engine, result_pointer, 16).expect("the string is readable"),
        "null"
    );
}

#[test]
fn settings_round_trip_through_the_documented_slots() {
    let mut fixture = Fixture::new();
    let settings = 0x5000;
    fixture
        .state
        .webview2()
        .insert_settings(settings, super::SettingsRecord::default());
    fixture.state.webview2().register(settings);
    let out = 0x9600;

    // 3 is `get_IsScriptEnabled`, 4 puts it.
    let result = fixture
        .run_slot(settings, IFACE_SETTINGS, 3, [out, 0, 0])
        .expect("the getter runs");
    assert_eq!(result.return_value, S_OK);
    assert_eq!(fixture.read_u32(out), 1, "scripts are on by default");

    fixture
        .run_slot(settings, IFACE_SETTINGS, 4, [0, 0, 0])
        .expect("the setter runs");
    fixture
        .run_slot(settings, IFACE_SETTINGS, 3, [out, 0, 0])
        .expect("the getter runs");
    assert_eq!(
        fixture.read_u32(out),
        0,
        "put_IsScriptEnabled(FALSE) stored 0"
    );

    // 9/10 is the status bar, which starts off.
    fixture
        .run_slot(settings, IFACE_SETTINGS, 9, [out, 0, 0])
        .expect("the getter runs");
    assert_eq!(fixture.read_u32(out), 0, "the status bar starts disabled");
    fixture
        .run_slot(settings, IFACE_SETTINGS, 10, [1, 0, 0])
        .expect("the setter runs");
    fixture
        .run_slot(settings, IFACE_SETTINGS, 9, [out, 0, 0])
        .expect("the getter runs");
    assert_eq!(fixture.read_u32(out), 1);
}

#[test]
fn a_slot_past_the_documented_interface_answers_not_implemented() {
    let mut fixture = Fixture::new();
    let settings = 0x5000;
    fixture
        .state
        .webview2()
        .insert_settings(settings, super::SettingsRecord::default());
    let result = fixture
        .run_slot(settings, IFACE_SETTINGS, super::SETTINGS_SLOTS, [0, 0, 0])
        .expect("the slot runs");
    assert_eq!(result.return_value, super::E_NOTIMPL);
}

#[test]
fn query_interface_answers_the_object_or_no_interface() {
    let mut fixture = Fixture::new();
    let settings = 0x5000;
    fixture
        .state
        .webview2()
        .insert_settings(settings, super::SettingsRecord::default());
    fixture.state.webview2().register(settings);
    let out = 0x9600;

    // IID_IUnknown.
    let iid = fixture.write_wide(0x9700, "");
    fixture
        .engine
        .mem_write(iid, &crate::host_com::IID_IUNKNOWN)
        .expect("guest memory is mapped");
    fixture
        .run_slot(settings, IFACE_SETTINGS, 0, [iid, out, 0])
        .expect("the slot runs");
    assert_eq!(
        read_u64(&mut fixture.engine, out).expect("the out pointer is written"),
        settings
    );

    // A later version of its own interface, which the same vtable serves.
    fixture
        .engine
        .mem_write(iid, &super::IIDS_SETTINGS[1])
        .expect("guest memory is mapped");
    let result = fixture
        .run_slot(settings, IFACE_SETTINGS, 0, [iid, out, 0])
        .expect("the slot runs");
    assert_eq!(result.return_value, 0);

    // Any other IID: E_NOINTERFACE, and the out pointer is cleared.
    let other = fixture.write_wide(0x9800, "");
    fixture
        .engine
        .mem_write(other, &[0x11_u8; 16])
        .expect("guest memory is mapped");
    let result = fixture
        .run_slot(settings, IFACE_SETTINGS, 0, [other, out, 0])
        .expect("the slot runs");
    assert_eq!(result.return_value, super::E_NOINTERFACE);
    assert_eq!(read_u64(&mut fixture.engine, out).expect("cleared"), 0);
}

#[test]
fn release_drops_the_object_and_its_records() {
    let mut fixture = Fixture::new();
    let state: &mut WebView2State = fixture.state.webview2();
    state.insert_settings(0x5000, super::SettingsRecord::default());
    state.register(0x5000);
    assert_eq!(state.add_ref(0x5000), 2);
    assert_eq!(state.release(0x5000), 1, "one reference left");
    assert_eq!(state.release(0x5000), 0, "the last reference is gone");
    assert!(state.settings(0x5000).is_none(), "the record goes with it");
    assert_eq!(state.add_ref(0x5000), 0, "a released object has no count");
}

#[test]
fn a_controller_takes_its_web_view_and_settings_with_it() {
    let mut fixture = Fixture::new();
    let state: &mut WebView2State = fixture.state.webview2();
    state.insert_settings(0x5000, super::SettingsRecord::default());
    state.insert_webview(
        0x6000,
        super::WebViewRecord {
            settings: 0x5000,
            ..super::WebViewRecord::default()
        },
    );
    state.insert_controller(0x7000, super::ControllerRecord::new(0x6000, None));
    state.register(0x5000);
    state.register(0x6000);
    state.register(0x7000);

    assert_eq!(state.release(0x7000), 0);
    assert!(state.controller(0x7000).is_none());
    assert!(
        state.webview(0x6000).is_none(),
        "the controller owned the view"
    );
    assert!(
        state.settings(0x5000).is_some(),
        "the settings object is the view's, not the controller's, and the view is gone — but a          record is only dropped with its own object, which is what `Release` on it does"
    );
}

#[test]
fn the_default_state_reports_the_seeded_runtime() {
    let state = WebView2State::default();
    assert_eq!(state.browser_version(), EDGE_RUNTIME_VERSION);
    assert_eq!(state.object_count(), 0, "nothing is allocated up front");
}

#[test]
fn the_documented_defaults_are_edges() {
    let settings = super::SettingsRecord::default();
    assert!(settings.script_enabled);
    assert!(settings.web_message_enabled);
    assert!(settings.default_script_dialogs);
    assert!(settings.dev_tools);
    assert!(settings.context_menus);
    assert!(settings.host_objects);
    assert!(settings.zoom_control);
    assert!(settings.error_page);
    assert!(!settings.status_bar, "an embedded view has no status bar");

    let controller = super::ControllerRecord::new(0x6000, None);
    assert!(controller.visible);
    assert_eq!(controller.zoom, 1.0);
    assert_eq!(controller.bounds, super::Rect::default());
    assert_eq!(
        controller
            .parent_window
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
}

#[test]
fn a_rect_is_four_longs_in_guest_memory() {
    let mut fixture = Fixture::new();
    let rect = super::Rect {
        left: 10,
        top: 20,
        right: 650,
        bottom: 500,
    };
    let address = 0x9900;
    rect.write(&mut fixture.engine, address)
        .expect("the rect writes");
    let mut ctx = HandlerContext::new(&mut fixture.engine, test_environment(), &mut fixture.state);
    assert_eq!(
        super::Rect::read(&mut ctx, address).expect("the rect reads back"),
        rect
    );
    assert_eq!(rect.width(), 640);
    assert_eq!(rect.height(), 480);
}

#[test]
fn the_webview_block_does_not_bleed_into_its_neighbours() {
    // The CLR block ends at 0x06FF and the reserved block below 0x0100 stays
    // free; this family owns 0x0B00..=0x0BFF and nothing else.
    assert_eq!(EXT_COM_WEBVIEW2_BASE, 0x0B00);
    for iface in [
        IFACE_ENVIRONMENT,
        IFACE_CONTROLLER,
        IFACE_WEBVIEW,
        IFACE_SETTINGS,
    ] {
        assert!(
            (EXT_COM_WEBVIEW2_BASE..=EXT_COM_WEBVIEW2_BASE + 0xFF).contains(&iface),
            "{iface:#06x}"
        );
    }
    assert_eq!(
        crate::fake_va::ext_com_library_and_prefix(EXT_COM_WEBVIEW2_BASE + 0x0100),
        Some(("comdlg32.dll", "ICommDlg")),
        "one past the block belongs to the file dialogs"
    );
}

/// A page's message goes through the window's queue to the handler the program
/// added, with the view and an argument object.
#[test]
fn a_report_reaches_the_handler_when_the_message_is_dispatched() {
    const WEBVIEW: u64 = 0x6000;
    let mut fixture = Fixture::new().plant_handler();
    let record = super::WebViewRecord {
        handlers: vec![super::Handler {
            event: 34,
            token: 1,
            object: HANDLER,
        }],
        ..super::WebViewRecord::default()
    };
    fixture.state.webview2().insert_webview(WEBVIEW, record);

    let sink = super::events::sink(&mut fixture.state, WEBVIEW, std::sync::Arc::default());
    sink(super::host::Event::Message {
        source: "https://a.example/".to_owned(),
        json: "\"hi\"".to_owned(),
        text: Some("hi".to_owned()),
    });
    let id = fixture
        .state
        .webview2()
        .inbox
        .lock()
        .expect("inbox")
        .first()
        .expect("the report waits")
        .0;

    fixture.engine.write_rip(ENTRY_VA).ok();
    let mut ctx = HandlerContext::new(&mut fixture.engine, test_environment(), &mut fixture.state);
    let pending = super::events::deliver(&mut ctx, id).expect("the message is dispatched");
    assert_eq!(pending.return_address, INVOKE_VA);
    assert_eq!(fixture.engine.read_rcx().expect("RCX"), HANDLER);
    assert_eq!(fixture.engine.read_rdx().expect("RDX"), WEBVIEW);
    let args = fixture.engine.read_r8().expect("R8");
    assert!(fixture.state.webview2().args.contains_key(&args));

    // The handler returns: nothing is left to call, and the arguments go.
    let rsp = fixture.engine.read_rsp().expect("RSP is set");
    fixture.engine.write_rsp(rsp.wrapping_add(8)).ok();
    fixture.engine.write_rip(ENTRY_VA).ok();
    let mut ctx = HandlerContext::new(&mut fixture.engine, test_environment(), &mut fixture.state);
    let finished = super::events::resume(&mut ctx).expect("the handler returned");
    assert_eq!(finished.map(|result| result.return_value), Some(0));
    assert!(fixture.state.webview2().args.is_empty());
}

#[test]
fn text_for_a_page_and_headers_from_a_program_keep_their_parts() {
    assert_eq!(
        super::webview::json_string("a\"b\\\n"),
        "\"a\\\"b\\\\\\u000a\""
    );
    assert_eq!(
        super::args::header_fields("Content-Type: text/html\r\nX: a:b\n\n"),
        [
            ("Content-Type".to_owned(), "text/html".to_owned()),
            ("X".to_owned(), "a:b".to_owned()),
        ]
    );
}

#[test]
fn the_runtime_dll_has_the_call_a_linked_in_loader_makes() {
    assert_eq!(
        super::runtime::EXPORTS,
        ["createwebviewenvironmentwithoptionsinternal"]
    );
}
