//! Unit tests for the Windows Runtime stack.
//!
//! Every test dispatches through the production entry point
//! ([`crate::dispatch_table::dispatch_winapi`]) with real Win64 registers, so a
//! test that passes proves the routing as well as the handler: the library name
//! selects the server, the export or vtable name selects the method, and the
//! argument registers are the ABI the guest will use.
//!
//! Five surfaces carry the weight:
//!
//! * `HSTRING` — creation, length, raw buffer, duplication, ordinal compare.
//! * `RoGetActivationFactory` — one activation per WinRT library, plus the
//!   per-server ownership rule.
//! * `StorageFolder` — a real bottle directory, enumerated through
//!   `GetFilesAsync` into an `IVectorView<StorageFile>`.
//! * `Gamepad`, `DispatcherQueue`, `bcp47langs` — the deterministic hardware and
//!   runtime objects.
//! * the XAML engine — markup parse, then measure and arrange.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use wie_cpu::{CpuEngine, IcedCpu};

use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
use crate::{HandlerContext, WinApiState};

use super::xaml::{self, ElementKind, Rect, Size};
use super::{Payload, Value, hstring, registry};

/// Guest scratch page for HSTRING outputs and out-parameters.
const BUF: u64 = 0x20_000;
/// The guest heap control block whose first qword is the bump cursor.
const HEAP_BASE: u64 = 0x2000;
/// The stack top `test_engine` seeds, and the base of the shadow space.
const STACK_TOP: u64 = 0x100_FF00;
const SHADOW: u64 = 0x28;

// ── Fixtures ───────────────────────────────────────────────────────────

fn setup() -> (IcedCpu, WinApiState) {
    let mut engine = test_engine();
    engine
        .mem_write(HEAP_BASE, &HEAP_BASE.to_le_bytes())
        .expect("seed bump cursor");
    (engine, test_state_with_bump_heap())
}

fn read_u64_at(engine: &mut IcedCpu, address: u64) -> u64 {
    let mut bytes = [0_u8; 8];
    engine.mem_read(address, &mut bytes).expect("read u64");
    u64::from_le_bytes(bytes)
}

fn read_u32_at(engine: &mut IcedCpu, address: u64) -> u32 {
    let mut bytes = [0_u8; 4];
    engine.mem_read(address, &mut bytes).expect("read u32");
    u32::from_le_bytes(bytes)
}

/// Dispatch one name of `library` through the production dispatcher with `args`
/// in Win64 positional order.
fn call(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    library: &str,
    name: &str,
    args: &[u64],
) -> u64 {
    engine.write_rsp(STACK_TOP).expect("reset stack");
    engine
        .mem_write(STACK_TOP, &0_u64.to_le_bytes())
        .expect("return address");
    for slot in 1..=4 {
        engine
            .mem_write(STACK_TOP + SHADOW + slot * 8, &0_u64.to_le_bytes())
            .expect("clear shadow");
    }
    for (index, value) in args.iter().enumerate() {
        match index {
            0 => engine.write_rcx(*value).expect("rcx"),
            1 => engine.write_rdx(*value).expect("rdx"),
            2 => engine.write_r8(*value).expect("r8"),
            3 => engine.write_r9(*value).expect("r9"),
            other => {
                let offset = u64::try_from(other - 4).expect("stack index") * 8;
                engine
                    .mem_write(STACK_TOP + SHADOW + offset, &value.to_le_bytes())
                    .expect("stack argument");
            }
        }
    }
    let environment = test_environment();
    let mut ctx = HandlerContext::new(engine, environment, state);
    crate::dispatch_table::dispatch_winapi(&mut ctx, library, name)
        .expect("dispatch error")
        .return_value
}

/// The name `wie-runtime` builds for an extended-COM vtable slot — the same
/// shape `fake_va::ext_com_method_name` produces, which is what makes the test
/// dispatch the production name and not a test-only one.
fn slot_name(iface: u16, slot: u8) -> String {
    format!("IWinRT_{iface:04X}::Slot{slot:03}")
}

/// Call one vtable slot of the object at `object`.
fn call_slot(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    iface: u16,
    slot: u8,
    args: &[u64],
) -> u64 {
    let name = slot_name(iface, slot);
    call(engine, state, "combase.dll", &name, args)
}

/// `QueryInterface` for an interface with a table of its own.
fn query(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    iface: u16,
    object: u64,
    iid: [u8; 16],
) -> u64 {
    engine.mem_write(BUF + 0x3F0, &iid).expect("write iid");
    let args = [object, BUF + 0x3F0, BUF + 0x3E0];
    assert_eq!(call_slot(engine, state, iface, 0, &args), 0);
    let found = read_u64_at(engine, BUF + 0x3E0);
    assert_ne!(found, object, "another table is another pointer");
    found
}

/// The guest string a `HSTRING` out-parameter slot was filled with.
fn hstring_at(engine: &mut IcedCpu, pointer_slot: u64) -> String {
    let value = read_u64_at(engine, pointer_slot);
    hstring::read(engine, value).expect("HSTRING")
}

/// The first statics object of `class`, through `RoGetActivationFactory` with
/// its documented IID.
fn statics_object(engine: &mut IcedCpu, state: &mut WinApiState, class: &str) -> u64 {
    let spec = registry::find_class(class).expect("class is registered");
    let iid = super::iid(spec.statics.first().expect("class has statics").0);
    statics_object_iid(engine, state, class, iid)
}

/// The statics object of `class` for a specific SDK IID.
fn statics_object_iid(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    class: &str,
    iid: [u8; 16],
) -> u64 {
    let class_hstring = hstr(engine, state, class);
    engine
        .mem_write(BUF + 0x300, &iid)
        .expect("write statics iid");
    assert_eq!(
        call(
            engine,
            state,
            "combase.dll",
            "RoGetActivationFactory",
            &[class_hstring, BUF + 0x300, BUF + 0x320]
        ),
        0
    );
    let object = read_u64_at(engine, BUF + 0x320);
    assert_ne!(object, 0, "{class} has a statics object");
    object
}

/// Create an `HSTRING` for `text` in the guest heap.
fn hstr(engine: &mut IcedCpu, state: &mut WinApiState, text: &str) -> u64 {
    hstring::create(engine, state, text).expect("create HSTRING")
}

// ── HSTRING ────────────────────────────────────────────────────────────

#[test]
fn hstring_create_read_duplicate_and_compare() {
    let (mut engine, mut state) = setup();
    // WindowsCreateString(src, len, &out)
    engine
        .mem_write(
            BUF,
            &"hello\0"
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<u8>>(),
        )
        .expect("write source");
    let created = call(
        &mut engine,
        &mut state,
        "combase.dll",
        "WindowsCreateString",
        &[BUF, 5, BUF + 0x40],
    );
    assert_eq!(created, 0, "WindowsCreateString reports S_OK");
    let value = read_u64_at(&mut engine, BUF + 0x40);
    assert_ne!(value, 0, "a non-empty string has a handle");

    // The handle reads back as the text it was built from.
    assert_eq!(hstring::read(&mut engine, value).expect("read"), "hello");

    // WindowsGetStringLen(HSTRING) answers 5 — the NUL is not counted.
    let length = call(
        &mut engine,
        &mut state,
        "combase.dll",
        "WindowsGetStringLen",
        &[value],
    );
    assert_eq!(length, 5);

    // WindowsGetStringRawBuffer(HSTRING, &len) returns the character pointer the
    // header holds — an owned string keeps its units after the 24-byte header,
    // so the buffer is the handle plus that header, never the handle itself.
    let raw = call(
        &mut engine,
        &mut state,
        "combase.dll",
        "WindowsGetStringRawBuffer",
        &[value, BUF + 0x48],
    );
    assert_eq!(raw, value + 24, "the buffer sits past the handle's header");
    let mut units = [0_u8; 10];
    engine.mem_read(raw, &mut units).expect("read raw buffer");
    assert_eq!(&units, b"h\0e\0l\0l\0o\0", "the buffer holds the units");
    assert_eq!(read_u32_at(&mut engine, BUF + 0x48), 5);

    // WindowsDuplicateString(HSTRING, &copy) copies.
    let duplicated = call(
        &mut engine,
        &mut state,
        "combase.dll",
        "WindowsDuplicateString",
        &[value, BUF + 0x50],
    );
    assert_eq!(duplicated, 0);
    let copy = read_u64_at(&mut engine, BUF + 0x50);
    assert_ne!(copy, 0);
    assert_ne!(copy, value, "a duplicate is its own block");
    assert_eq!(
        hstring::read(&mut engine, copy).expect("read copy"),
        "hello"
    );

    // WindowsCompareStringOrdinal: equal strings are 0, and "hello" < "world".
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "combase.dll",
            "WindowsCompareStringOrdinal",
            &[value, copy, BUF + 0x60]
        ),
        0
    );
    assert_eq!(read_u32_at(&mut engine, BUF + 0x60), 0);
    let other = hstr(&mut engine, &mut state, "world");
    call(
        &mut engine,
        &mut state,
        "combase.dll",
        "WindowsCompareStringOrdinal",
        &[value, other, BUF + 0x68],
    );
    assert_eq!(
        i32::from_le_bytes(read_u32_at(&mut engine, BUF + 0x68).to_le_bytes()),
        -1
    );

    // WindowsDeleteString is a no-op that succeeds.
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "combase.dll",
            "WindowsDeleteString",
            &[value]
        ),
        0
    );
    // A null handle is the empty string, never an error.
    assert_eq!(hstring::read(&mut engine, 0).expect("null"), "");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "combase.dll",
            "WindowsGetStringLen",
            &[0]
        ),
        0
    );
}

/// `UISettings` answers three interface shapes, and only the shape a caller
/// asked for owns the slot numbers: `IUISettings` spends slot 6 on
/// `get_HandPreference`, while `IUISettings2`/`IUISettings3` put
/// `TextScaleFactor`/`GetColorValue` there. `QueryInterface` therefore hands
/// out a sibling object, and a method call on that sibling must reach its own
/// dispatcher instead of stopping at `E_NOINTERFACE`.
#[test]
fn ui_settings_sibling_shapes_answer_their_own_methods() {
    let (mut engine, mut state) = setup();
    let class = hstr(
        &mut engine,
        &mut state,
        "Windows.UI.ViewManagement.UISettings",
    );
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "combase.dll",
            "RoActivateInstance",
            &[class, BUF + 0x320]
        ),
        0
    );
    let instance = read_u64_at(&mut engine, BUF + 0x320);
    assert_ne!(instance, 0, "UISettings activates");

    // IUISettings3: slot 6 is `GetColorValue(UIColorType, Color *)`, so the
    // colour type comes second and the out-parameter third.
    engine
        .mem_write(BUF + 0x340, &super::IID_IUISETTINGS3)
        .expect("write qi iid");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_UI_SETTINGS,
            0,
            &[instance, BUF + 0x340, BUF + 0x350]
        ),
        0
    );
    let colors = read_u64_at(&mut engine, BUF + 0x350);
    assert_ne!(colors, instance, "IUISettings3 is a second shape");
    // `UIColorType::Accent` is 5; the colour is { A, R, G, B } =
    // { 0xff, 0x00, 0x78, 0xd7 }.
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_UI_SETTINGS3,
            6,
            &[colors, 5, BUF + 0x360]
        ),
        0,
        "IUISettings3 slot 6 dispatches"
    );
    assert_eq!(
        read_u32_at(&mut engine, BUF + 0x360).to_le_bytes(),
        [0xFF, 0x00, 0x78, 0xD7],
        "Windows' accent blue"
    );

    // IUISettings2: slot 6 is `get_TextScaleFactor(double *)` — no color type,
    // so the same sibling slot means a different method with a different arity.
    engine
        .mem_write(BUF + 0x340, &super::IID_IUISETTINGS2)
        .expect("write qi iid");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_UI_SETTINGS,
            0,
            &[instance, BUF + 0x340, BUF + 0x350]
        ),
        0
    );
    let scale = read_u64_at(&mut engine, BUF + 0x350);
    assert_ne!(scale, instance, "IUISettings2 is a second shape");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_UI_SETTINGS2,
            6,
            &[scale, BUF + 0x368]
        ),
        0,
        "IUISettings2 slot 6 dispatches"
    );
    assert_eq!(
        f64::from_bits(read_u64_at(&mut engine, BUF + 0x368)),
        1.0,
        "a 100% text scale factor"
    );
}

/// The number of slots of each interface in the SDK's headers.
#[test]
fn tables_are_as_long_as_the_sdks() {
    for (iface, slots) in [
        (super::IFACE_ASYNC_ACTION, 9),
        (super::IFACE_ASYNC_INFO, 11),
        (super::IFACE_VECTOR_VIEW, 10),
        (super::IFACE_MAP_VIEW, 10),
        (super::IFACE_STORAGE_ITEM, 16),
        (super::IFACE_STORAGE_FOLDER, 16),
        (super::IFACE_STORAGE_FILE, 18),
        (super::IFACE_APPLICATION_DATA, 19),
        (super::IFACE_URI, 23),
        (super::IFACE_PROPERTY_VALUE, 45),
        (super::IFACE_HOST_NAME, 12),
        (super::IFACE_CONNECTION_PROFILE, 15),
        (super::IFACE_GAMEPAD, 9),
        (super::IFACE_LANGUAGE, 10),
        (super::IFACE_GEOGRAPHIC_REGION, 13),
        (super::IFACE_UI_SETTINGS, 19),
        (super::IFACE_DISPATCHER_QUEUE, 13),
        (super::IFACE_DISPATCHER_QUEUE2, 7),
        (super::IFACE_DISPATCHER_QUEUE_CONTROLLER, 8),
        (super::IFACE_CORE_WINDOW, 58),
        (super::IFACE_DISPLAY_INFORMATION, 22),
        (super::IFACE_APPLICATION_VIEW, 18),
        (super::IFACE_DEPENDENCY_OBJECT, 12),
        (super::IFACE_UI_ELEMENT, 102),
        (super::IFACE_FRAMEWORK_ELEMENT, 53),
        (super::IFACE_PANEL, 12),
        (super::IFACE_ELEMENT_COLLECTION, 18),
        (super::IFACE_XAML_APPLICATION, 18),
        (super::IFACE_XAML_WINDOW, 22),
    ] {
        assert_eq!(super::vtable_len(iface).unwrap(), slots, "{iface:#06X}");
    }
}

/// `payload` behind a table of shape `iface`.
fn object_of(engine: &mut IcedCpu, state: &mut WinApiState, iface: u16, payload: Payload) -> u64 {
    super::alloc_object(engine, state, iface, "Test", payload).expect("an object")
}

#[test]
fn uri_answers_at_the_sdk_slots() {
    let (mut engine, mut state) = setup();
    let absolute = "https://me@example.com:8080/a/b.txt?q#f".to_owned();
    let uri = object_of(
        &mut engine,
        &mut state,
        super::IFACE_URI,
        Payload::Uri { absolute },
    );
    let mut method = |slot, args: &[u64]| {
        let result = call_slot(&mut engine, &mut state, super::IFACE_URI, slot, args);
        assert_eq!(result, 0, "slot {slot}");
        read_u64_at(&mut engine, BUF)
    };
    let host = method(11, &[uri, BUF]);
    assert_eq!(method(19, &[uri, BUF]) & 0xFFFF_FFFF, 8080, "get_Port");
    assert_eq!(method(20, &[uri, BUF]) & 0xFF, 0, "get_Suspicious");
    assert_eq!(method(21, &[uri, uri, BUF]) & 0xFF, 1, "Equals");
    // CombineUri(relative, IUriRuntimeClass **): an object, not a string.
    let relative = hstr(&mut engine, &mut state, "/c");
    let args = [uri, relative, BUF];
    assert_eq!(
        call_slot(&mut engine, &mut state, super::IFACE_URI, 22, &args),
        0
    );
    let combined = read_u64_at(&mut engine, BUF);
    assert_eq!(hstring::read(&mut engine, host).unwrap(), "example.com");
    assert!(matches!(
        &state.winrt().object(combined).expect("a Uri").payload,
        Payload::Uri { absolute } if absolute == "https://me@example.com:8080/c"
    ));
}

#[test]
fn region_and_view_answer_at_the_sdk_slots() {
    let (mut engine, mut state) = setup();
    let region = object_of(
        &mut engine,
        &mut state,
        super::IFACE_GEOGRAPHIC_REGION,
        Payload::Region("GB".to_owned()),
    );
    for (slot, expected) in [
        (6, "GB"),
        (7, "GB"),
        (8, "GBR"),
        (9, "826"),
        (10, "United Kingdom"),
        (11, "United Kingdom"),
    ] {
        let args = [region, BUF];
        let iface = super::IFACE_GEOGRAPHIC_REGION;
        assert_eq!(call_slot(&mut engine, &mut state, iface, slot, &args), 0);
        assert_eq!(hstring_at(&mut engine, BUF), expected, "slot {slot}");
    }
    let view = object_of(
        &mut engine,
        &mut state,
        super::IFACE_APPLICATION_VIEW,
        Payload::ApplicationView,
    );
    let mut method = |slot, args: &[u64]| {
        engine.mem_write(BUF, &[0xAA; 16]).expect("fill");
        let iface = super::IFACE_APPLICATION_VIEW;
        assert_eq!(call_slot(&mut engine, &mut state, iface, slot, args), 0);
        [
            read_u64_at(&mut engine, BUF),
            read_u64_at(&mut engine, BUF + 8),
        ]
    };
    const UNTOUCHED: u64 = 0xAAAA_AAAA_AAAA_AAAA;
    assert_eq!(method(6, &[view, BUF])[0], 0xAAAA_AAAA_0000_0000);
    assert_eq!(method(9, &[view, BUF])[0], 0xAAAA_AAAA_AAAA_AA00);
    // put_Title(HSTRING) writes nothing; add_Consolidated writes its token.
    assert_eq!(method(13, &[view, BUF]), [UNTOUCHED; 2]);
    assert_eq!(method(16, &[view, BUF, BUF + 8]), [UNTOUCHED, 0]);
}

#[test]
fn map_view_answers_at_the_sdk_slots() {
    let (mut engine, mut state) = setup();
    let entry = (Value::Str("key".to_owned()), Value::U32(7));
    let map = object_of(
        &mut engine,
        &mut state,
        super::IFACE_MAP_VIEW,
        Payload::Map(vec![entry]),
    );
    let key = hstr(&mut engine, &mut state, "key");
    let missing = hstr(&mut engine, &mut state, "other");
    let mut method = |slot, args: &[u64]| {
        let result = call_slot(&mut engine, &mut state, super::IFACE_MAP_VIEW, slot, args);
        (result, read_u32_at(&mut engine, BUF))
    };
    assert_eq!(method(6, &[map, key, BUF]), (0, 7), "Lookup");
    assert_eq!(method(6, &[map, missing, BUF]).0, super::E_BOUNDS);
    assert_eq!(method(7, &[map, BUF]), (0, 1), "get_Size");
    assert_eq!(method(8, &[map, missing, BUF]), (0, 0), "HasKey");
}

/// The slots of the SDK's `windows.ui.core.h`; lengths are `float`s.
#[test]
fn core_window_answers_at_the_sdk_slots() {
    let (mut engine, mut state) = setup();
    (state.display.width, state.display.height) = (1710, 1107);
    let class = hstr(&mut engine, &mut state, "Windows.UI.Core.CoreWindow");
    let activated = call(
        &mut engine,
        &mut state,
        "combase.dll",
        "RoActivateInstance",
        &[class, BUF + 0x320],
    );
    assert_eq!(activated, 0);
    let window = read_u64_at(&mut engine, BUF + 0x320);
    let mut method = |slot, args: [u64; 2]| {
        engine
            .mem_write(BUF + 0x340, &[0xAA; 16])
            .expect("fill the out-parameters");
        let result = call_slot(
            &mut engine,
            &mut state,
            super::IFACE_CORE_WINDOW,
            slot,
            &[window, args[0], args[1]],
        );
        assert_eq!(result, 0, "slot {slot}");
        [0, 4, 8, 12].map(|at| read_u32_at(&mut engine, BUF + 0x340 + at))
    };
    const UNTOUCHED: u32 = 0xAAAA_AAAA;
    let out = BUF + 0x340;
    let bounds = method(7, [out, 0]).map(f32::from_bits);
    assert_eq!(bounds, [0.0, 0.0, 1710.0, 1107.0]);
    // get_PointerPosition: two floats.
    assert_eq!(method(16, [out, 0]), [0, 0, UNTOUCHED, UNTOUCHED]);
    // get_Visible: one byte.
    assert_eq!(method(17, [out, 0])[0], 0xAAAA_AA01);
    // Activate takes nothing, so what the register holds is left alone.
    assert_eq!(method(18, [out, out]), [UNTOUCHED; 4]);
    // GetKeyState(key, state *).
    assert_eq!(method(21, [0x41, out])[..2], [0, UNTOUCHED]);
    // The first and the last event: add_*(handler, token *), remove_*(token).
    for add in [24, 56] {
        assert_eq!(method(add, [out, out + 8]), [UNTOUCHED, UNTOUCHED, 0, 0]);
        assert_eq!(method(add + 1, [out, out]), [UNTOUCHED; 4]);
    }
}

/// The slots of the SDK's `windows.graphics.display.h`.
#[test]
fn display_information_answers_at_the_sdk_slots() {
    let (mut engine, mut state) = setup();
    let class = hstr(
        &mut engine,
        &mut state,
        "Windows.Graphics.Display.DisplayInformation",
    );
    let activated = call(
        &mut engine,
        &mut state,
        "combase.dll",
        "RoActivateInstance",
        &[class, BUF + 0x320],
    );
    assert_eq!(activated, 0);
    let display = read_u64_at(&mut engine, BUF + 0x320);
    let mut method = |slot, args: [u64; 2]| {
        engine
            .mem_write(BUF + 0x340, &[0xAA; 16])
            .expect("fill the out-parameters");
        let result = call_slot(
            &mut engine,
            &mut state,
            super::IFACE_DISPLAY_INFORMATION,
            slot,
            &[display, args[0], args[1]],
        );
        assert_eq!(result, 0, "slot {slot}");
        [0, 4, 8, 12].map(|at| read_u32_at(&mut engine, BUF + 0x340 + at))
    };
    const UNTOUCHED: u32 = 0xAAAA_AAAA;
    let out = BUF + 0x340;
    // get_ResolutionScale, then get_LogicalDpi: four bytes, not eight.
    assert_eq!(method(10, [out, 0])[..2], [100, UNTOUCHED]);
    assert_eq!(method(11, [out, 0])[..2], [96.0_f32.to_bits(), UNTOUCHED]);
    // add_DpiChanged(handler, token *) leaves the handler alone.
    assert_eq!(method(14, [out, out + 8]), [UNTOUCHED, UNTOUCHED, 0, 0]);
}

#[test]
fn hstring_create_string_reference_copies_the_units() {
    let (mut engine, mut state) = setup();
    let units: Vec<u8> = "wie\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
    engine.mem_write(BUF, &units).expect("write source");
    // WindowsCreateStringReference(src, 3, &header, &out)
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "combase.dll",
            "WindowsCreateStringReference",
            &[BUF, 3, BUF + 0x200, BUF + 0x40]
        ),
        0
    );
    let value = read_u64_at(&mut engine, BUF + 0x40);
    assert_eq!(hstring::read(&mut engine, value).expect("read"), "wie");
}

// ── RoInitialize / RoGetActivationFactory ──────────────────────────────

#[test]
fn ro_initialize_tracks_the_apartment() {
    let (mut engine, mut state) = setup();
    assert_eq!(state.winrt().apartment_inits(), 0);
    // RO_INIT_MULTITHREADED
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "combase.dll",
            "RoInitialize",
            &[u64::from(0_u32)]
        ),
        0
    );
    assert_eq!(state.winrt().apartment_inits(), 1);
    assert_eq!(state.winrt().apartment(), 0);
    // RO_INIT_SINGLETHREADED
    call(
        &mut engine,
        &mut state,
        "combase.dll",
        "RoInitialize",
        &[u64::from(1_u32)],
    );
    assert_eq!(state.winrt().apartment(), 1);
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "combase.dll",
            "RoUninitialize",
            &[]
        ),
        0
    );
    assert_eq!(state.winrt().apartment_inits(), 1);
}

/// Every WinRT library answers `DllGetActivationFactory` for at least one of
/// its own classes — 40 libraries, 40 factories.
#[test]
fn every_library_serves_an_activation_factory() {
    let (mut engine, mut state) = setup();
    let mut served = 0_usize;
    for (library, _) in super::census() {
        if library == "combase.dll" {
            // `combase` is the aggregator: it serves every class through
            // RoGetActivationFactory and has no DllGetActivationFactory export.
            continue;
        }
        let Some(spec) = registry::CLASSES
            .iter()
            .find(|spec| spec.library.eq_ignore_ascii_case(library))
        else {
            panic!("{library} owns no class, so it cannot answer a factory");
        };
        let class = hstr(&mut engine, &mut state, spec.name);
        let result = call(
            &mut engine,
            &mut state,
            library,
            "DllGetActivationFactory",
            &[class, BUF],
        );
        assert_eq!(
            result, 0,
            "{library}!DllGetActivationFactory({})",
            spec.name
        );
        let factory = read_u64_at(&mut engine, BUF);
        assert_ne!(factory, 0, "{library} returned a null factory");
        // The factory is a live host object with the recorded class name.
        let object = state.winrt().object(factory).expect("factory is recorded");
        assert_eq!(object.class, spec.name);
        assert!(matches!(object.payload, Payload::Factory(None)));
        served += 1;
    }
    assert_eq!(served, 41, "31 windows.*.dll servers plus 10 companions");
}

#[test]
fn a_server_refuses_another_servers_class() {
    let (mut engine, mut state) = setup();
    let class = hstr(&mut engine, &mut state, "Windows.Gaming.Input.Gamepad");
    // `windows.storage.dll` does not own the Gamepad class.
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "windows.storage.dll",
            "DllGetActivationFactory",
            &[class, BUF]
        ),
        super::CLASS_E_CLASSNOTAVAILABLE
    );
    assert_eq!(read_u64_at(&mut engine, BUF), 0);
    // `combase.dll!RoGetActivationFactory` serves every class.
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "combase.dll",
            "RoGetActivationFactory",
            &[class, 0, BUF + 8]
        ),
        0
    );
    assert_ne!(read_u64_at(&mut engine, BUF + 8), 0);
    // An unknown class name is CLASS_E_CLASSNOTAVAILABLE, not a fake factory.
    let unknown = hstr(&mut engine, &mut state, "Windows.Nope.Missing");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "combase.dll",
            "RoGetActivationFactory",
            &[unknown, 0, BUF + 0x10]
        ),
        super::CLASS_E_CLASSNOTAVAILABLE
    );
}

#[test]
fn activate_instance_builds_an_instance_and_refuses_statics_only_classes() {
    let (mut engine, mut state) = setup();
    let buffer_class = hstr(&mut engine, &mut state, "Windows.Storage.Streams.Buffer");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "combase.dll",
            "RoActivateInstance",
            &[buffer_class, BUF]
        ),
        0
    );
    let buffer = read_u64_at(&mut engine, BUF);
    assert_ne!(buffer, 0);
    assert!(matches!(
        state.winrt().object(buffer).expect("buffer object").payload,
        Payload::Buffer(_)
    ));
    // `PropertyValue` is statics-only: `ActivateInstance` is E_ILLEGAL_STATE_CHANGE.
    let statics_only = hstr(&mut engine, &mut state, "Windows.Foundation.PropertyValue");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "combase.dll",
            "RoActivateInstance",
            &[statics_only, BUF + 8]
        ),
        super::E_ILLEGAL_STATE
    );
}

#[test]
fn query_interface_add_ref_and_release_walk_the_inspectable_slots() {
    let (mut engine, mut state) = setup();
    let class = hstr(&mut engine, &mut state, "Windows.Storage.Streams.Buffer");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "combase.dll",
            "RoActivateInstance",
            &[class, BUF]
        ),
        0
    );
    let object = read_u64_at(&mut engine, BUF);
    let buffer_iface = super::IFACE_BUFFER;

    // QueryInterface(IInspectable) hands back the same pointer and AddRefs it.
    engine
        .mem_write(BUF + 0x20, &super::IID_IINSPECTABLE)
        .expect("iid");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            buffer_iface,
            0,
            &[object, BUF + 0x20, BUF + 0x28]
        ),
        0
    );
    assert_eq!(read_u64_at(&mut engine, BUF + 0x28), object);
    // QI for an IID the object does not answer: E_NOINTERFACE.
    engine.mem_write(BUF + 0x30, &super::IID_IURI).expect("iid");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            buffer_iface,
            0,
            &[object, BUF + 0x30, BUF + 0x38]
        ),
        super::E_NOINTERFACE
    );
    // AddRef then Release returns to one live reference.
    let refs = call_slot(&mut engine, &mut state, buffer_iface, 1, &[object]);
    assert_eq!(
        refs, 3,
        "one from ActivateInstance, one from QI, one from AddRef"
    );
    let refs = call_slot(&mut engine, &mut state, buffer_iface, 2, &[object]);
    assert_eq!(refs, 2);
    // GetRuntimeClassName answers with the class name as an HSTRING.
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            buffer_iface,
            4,
            &[object, BUF + 0x40]
        ),
        0
    );
    let name = read_u64_at(&mut engine, BUF + 0x40);
    assert_eq!(
        hstring::read(&mut engine, name).expect("class name"),
        "Windows.Storage.Streams.Buffer"
    );
    // Release to zero drops the object from the state.
    assert_eq!(
        call_slot(&mut engine, &mut state, buffer_iface, 2, &[object]),
        1
    );
    assert_eq!(
        call_slot(&mut engine, &mut state, buffer_iface, 2, &[object]),
        0
    );
    assert!(state.winrt().object(object).is_none());
}

#[test]
fn the_class_registry_is_consistent() {
    // Every class names a library the router serves, and the library that
    // `DllGetActivationFactory` is called on is the one that owns it.
    for spec in registry::CLASSES {
        assert!(
            super::is_winrt_library(spec.library),
            "{} claims a library the router does not serve: {}",
            spec.name,
            spec.library
        );
        // Every statics method sits inside its interface's declared vtable.
        for statics in spec.statics {
            assert!(
                statics.1 >= 6,
                "{} has a statics table shorter than IInspectable",
                spec.name
            );
            for (slot, method, _) in statics.2 {
                assert!(
                    *slot >= 6 && *slot < statics.1,
                    "{}::{} slot {slot} outside vtable len {}",
                    spec.name,
                    method,
                    statics.1
                );
            }
        }
        assert!(
            spec.name.starts_with("Windows."),
            "{} is not a WinRT runtime class name",
            spec.name
        );
    }
    // Names are unique — a duplicate would make `RoGetActivationFactory` depend
    // on table order.
    let mut names: Vec<&str> = registry::CLASSES.iter().map(|spec| spec.name).collect();
    let before = names.len();
    names.sort_unstable();
    names.dedup();
    assert_eq!(before, names.len(), "duplicate runtime class name");
    // Every one of the 40 libraries owns at least one class, so every server
    // can answer a `DllGetActivationFactory`.
    for library in super::RUNTIME_DLLS {
        if *library == "combase.dll" {
            continue;
        }
        assert!(
            registry::CLASSES
                .iter()
                .any(|spec| spec.library.eq_ignore_ascii_case(library)),
            "{library} owns no runtime class"
        );
    }
}

// ── Storage ────────────────────────────────────────────────────────────

/// A bottle directory that removes itself when the test ends.
struct Bottle {
    root: PathBuf,
}

impl Bottle {
    fn new() -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("wie-winrt-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(root.join("drive_c")).expect("create bottle");
        Self { root }
    }

    /// Write `text` at the guest path `guest`.
    fn write_guest(&self, guest: &str, text: &str) {
        let relative = guest.trim_start_matches(r"C:\").replace('\\', "/");
        let path = self.root.join("drive_c").join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create directory");
        }
        std::fs::write(path, text).expect("write file");
    }

    fn volumes(&self) -> crate::vfs::VolumeConfig {
        crate::vfs::VolumeConfig::from_parts(Some(self.root.clone()), None)
    }
}

impl Drop for Bottle {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.root));
    }
}

#[test]
fn storage_folder_enumerates_the_bottle() {
    let bottle = Bottle::new();
    bottle.write_guest(r"C:\Users\WIE\Documents\notes.txt", "hello");
    bottle.write_guest(r"C:\Users\WIE\Documents\readme.md", "world");
    let (mut engine, mut state) = setup();
    state.set_volumes(bottle.volumes());

    // StorageFolder.GetFolderFromPathAsync(path, &op), called on the class's
    // statics object — slot 6 of the statics interface, with `this` in rcx.
    let folder_statics = statics_object(&mut engine, &mut state, "Windows.Storage.StorageFolder");
    let path = hstr(&mut engine, &mut state, r"C:\Users\WIE\Documents");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            6,
            &[folder_statics, path, BUF]
        ),
        0
    );
    let op = read_u64_at(&mut engine, BUF);
    assert_ne!(op, 0);
    // The operation is already complete, and GetResults yields the folder.
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_ASYNC_OPERATION,
            8,
            &[op, BUF + 8]
        ),
        0
    );
    let folder = read_u64_at(&mut engine, BUF + 8);
    assert_ne!(folder, 0);

    // get_Path / get_Name of its `IStorageItem` describe the real guest path.
    let item = query(
        &mut engine,
        &mut state,
        super::IFACE_STORAGE_FOLDER,
        folder,
        super::IID_ISTORAGE_ITEM,
    );
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STORAGE_ITEM,
            12,
            &[item, BUF + 0x10]
        ),
        0
    );
    assert_eq!(
        hstring_at(&mut engine, BUF + 0x10),
        r"C:\Users\WIE\Documents"
    );
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STORAGE_ITEM,
            11,
            &[item, BUF + 0x18]
        ),
        0
    );
    assert_eq!(hstring_at(&mut engine, BUF + 0x18), "Documents");

    // GetFilesAsync(folder, &op) enumerates the two files, sorted by name.
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STORAGE_FOLDER,
            13,
            &[folder, BUF + 0x20]
        ),
        0
    );
    let files_op = read_u64_at(&mut engine, BUF + 0x20);
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_ASYNC_OPERATION,
            8,
            &[files_op, BUF + 0x28]
        ),
        0
    );
    let files = read_u64_at(&mut engine, BUF + 0x28);
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_VECTOR_VIEW,
            7,
            &[files, BUF + 0x30]
        ),
        0
    );
    assert_eq!(read_u32_at(&mut engine, BUF + 0x30), 2);
    // GetAt(0) is the first file in name order: notes.txt.
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_VECTOR_VIEW,
            6,
            &[files, 0, BUF + 0x38]
        ),
        0
    );
    let first = read_u64_at(&mut engine, BUF + 0x38);
    let item = query(
        &mut engine,
        &mut state,
        super::IFACE_STORAGE_FILE,
        first,
        super::IID_ISTORAGE_ITEM,
    );
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STORAGE_ITEM,
            11,
            &[item, BUF + 0x40]
        ),
        0
    );
    assert_eq!(hstring_at(&mut engine, BUF + 0x40), "notes.txt");
    // A file's content type follows its extension.
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STORAGE_FILE,
            7,
            &[first, BUF + 0x48]
        ),
        0
    );
    assert_eq!(hstring_at(&mut engine, BUF + 0x48), "text/plain");
    // GetAt past the end is E_BOUNDS.
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_VECTOR_VIEW,
            6,
            &[files, 9, BUF + 0x50]
        ),
        super::E_BOUNDS
    );
    // GetMany(start, capacity, items, &written): the second file, and no more.
    engine
        .mem_write(BUF + 0x60, &[0xAA; 24])
        .expect("fill the items");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_VECTOR_VIEW,
            9,
            &[files, 1, 2, BUF + 0x60, BUF + 0x70]
        ),
        0
    );
    assert_eq!(read_u32_at(&mut engine, BUF + 0x70), 1);
    let second = read_u64_at(&mut engine, BUF + 0x60);
    assert_eq!(read_u64_at(&mut engine, BUF + 0x68), 0xAAAA_AAAA_AAAA_AAAA);
    assert_eq!(engine.read_rsp().expect("rsp"), STACK_TOP + 8, "one return");
    // IndexOf finds it again.
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_VECTOR_VIEW,
            8,
            &[files, second, BUF + 0x60, BUF + 0x70]
        ),
        0
    );
    assert_eq!(read_u32_at(&mut engine, BUF + 0x60), 1);
    // A file is no folder, whichever of its interfaces is asked.
    engine
        .mem_write(BUF + 0x3F0, &super::IID_ISTORAGE_FOLDER)
        .expect("write iid");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STORAGE_ITEM,
            0,
            &[item, BUF + 0x3F0, BUF + 0x60]
        ),
        super::E_NOINTERFACE
    );
}

#[test]
fn application_data_hangs_off_the_profile() {
    let bottle = Bottle::new();
    let (mut engine, mut state) = setup();
    state.set_bottle_root(Some(bottle.root.clone()));
    state.set_volumes(bottle.volumes());
    // `DllGetActivationFactory` reaches the class's factory through its own
    // server, and `RoGetActivationFactory` reaches the same class through
    // `combase`; both produce a statics object for slot 6 (`get_Current`).
    let statics = statics_object(&mut engine, &mut state, "Windows.Storage.ApplicationData");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            6,
            &[statics, BUF]
        ),
        0
    );
    let data = read_u64_at(&mut engine, BUF);
    assert_ne!(data, 0);
    assert!(matches!(
        state.winrt().object(data).expect("app data").payload,
        Payload::ApplicationData
    ));
    // get_LocalFolder names a per-app folder under Packages, not the shared
    // AppData\Local.
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_APPLICATION_DATA,
            12,
            &[data, BUF + 8]
        ),
        0
    );
    let folder = read_u64_at(&mut engine, BUF + 8);
    let local_path = match &state.winrt().object(folder).expect("a folder").payload {
        Payload::StorageItem {
            path,
            is_folder: true,
        } => path.clone(),
        other => panic!("expected folder payload, got {other:?}"),
    };
    assert!(
        local_path.starts_with(r"C:\Users\WIE\AppData\Local\Packages\")
            && local_path.ends_with(r"\LocalState"),
        "unexpected local folder path: {local_path}"
    );
    // Creating a file inside LocalFolder and calling ClearAsync(Local) removes it.
    let file_name = hstr(&mut engine, &mut state, "state.dat");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STORAGE_FOLDER,
            6,
            &[folder, file_name, BUF + 0x20]
        ),
        0
    );
    let file_path = format!(r"{local_path}\state.dat");
    assert!(
        super::storage::kind_at(&state, &file_path) == Some(false),
        "file should exist before ClearAsync"
    );
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_APPLICATION_DATA,
            9,
            &[data, 0, BUF + 0x28]
        ),
        0
    );
    assert_eq!(
        super::storage::kind_at(&state, &file_path),
        None,
        "ClearAsync(Local) should remove the file"
    );
    assert_eq!(
        super::storage::kind_at(&state, &local_path),
        Some(true),
        "LocalState folder should still exist after ClearAsync"
    );
    // get_Version is a number.
    engine
        .mem_write(BUF + 0x10, &[0xAA; 8])
        .expect("fill the version");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_APPLICATION_DATA,
            6,
            &[data, BUF + 0x10]
        ),
        0
    );
    assert_eq!(read_u64_at(&mut engine, BUF + 0x10), 0xAAAA_AAAA_0000_0000);
}

// ── Gamepad ────────────────────────────────────────────────────────────

#[test]
fn gamepad_statics_report_one_idle_controller() {
    let (mut engine, mut state) = setup();
    // Gamepad.get_Gamepads(&vector) sits at slot 10 of IGamepadStatics.
    let statics = statics_object(&mut engine, &mut state, "Windows.Gaming.Input.Gamepad");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            10,
            &[statics, BUF]
        ),
        0
    );
    let pads = read_u64_at(&mut engine, BUF);
    assert_ne!(pads, 0);
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_VECTOR_VIEW,
            7,
            &[pads, BUF + 8]
        ),
        0
    );
    assert_eq!(read_u32_at(&mut engine, BUF + 8), 1, "one virtual pad");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_VECTOR_VIEW,
            6,
            &[pads, 0, BUF + 0x10]
        ),
        0
    );
    let pad = read_u64_at(&mut engine, BUF + 0x10);
    // get_Vibration is 32 bytes, GetCurrentReading 64: every button up.
    for (slot, size) in [(6, 32), (8, 64)] {
        engine
            .mem_write(BUF + 0x40, &[0xAA; 72])
            .expect("fill the out-parameter");
        assert_eq!(
            call_slot(
                &mut engine,
                &mut state,
                super::IFACE_GAMEPAD,
                slot,
                &[pad, BUF + 0x40]
            ),
            0
        );
        let mut bytes = [0_u8; 72];
        engine.mem_read(BUF + 0x40, &mut bytes).expect("read back");
        assert!(bytes[..size].iter().all(|byte| *byte == 0));
        assert_eq!(bytes[size], 0xAA);
    }
}

// ── DispatcherQueue ────────────────────────────────────────────────────

#[test]
fn coremessaging_builds_a_dispatcher_queue() {
    let (mut engine, mut state) = setup();
    assert_eq!(state.winrt().dispatcher_queues(), 0);
    // CreateDispatcherQueueController(&options, &controller) — options is null.
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "coremessaging.dll",
            "CreateDispatcherQueueController",
            &[0, BUF]
        ),
        0
    );
    let controller = read_u64_at(&mut engine, BUF);
    assert_ne!(controller, 0);
    assert_eq!(state.winrt().dispatcher_queues(), 1);
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_DISPATCHER_QUEUE_CONTROLLER,
            6,
            &[controller, BUF + 8]
        ),
        0
    );
    let queue = read_u64_at(&mut engine, BUF + 8);
    assert_ne!(queue, 0);
    // get_HasThreadAccess is TRUE: the queue is the guest's own thread.
    let queue2 = query(
        &mut engine,
        &mut state,
        super::IFACE_DISPATCHER_QUEUE,
        queue,
        super::IID_IDISPATCHER_QUEUE2,
    );
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_DISPATCHER_QUEUE2,
            6,
            &[queue2, BUF + 0x10]
        ),
        0
    );
    let mut flag = [0_u8; 1];
    engine.mem_read(BUF + 0x10, &mut flag).expect("read flag");
    assert_eq!(flag[0], 1);
    // TryEnqueue(handler, BOOLEAN *) answers FALSE and leaves the handler alone.
    engine
        .mem_write(BUF + 0x50, &[0xAA; 16])
        .expect("fill the handler");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_DISPATCHER_QUEUE,
            7,
            &[queue, BUF + 0x50, BUF + 0x58]
        ),
        0
    );
    assert_eq!(read_u64_at(&mut engine, BUF + 0x50), 0xAAAA_AAAA_AAAA_AAAA);
    assert_eq!(read_u32_at(&mut engine, BUF + 0x58), 0xAAAA_AA00);
    // The class statics reach the same shape through `combase`.
    let statics = statics_object(&mut engine, &mut state, "Windows.System.DispatcherQueue");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            6,
            &[statics, BUF + 0x20]
        ),
        0
    );
    assert_ne!(read_u64_at(&mut engine, BUF + 0x20), 0);
}

// ── bcp47langs ─────────────────────────────────────────────────────────

#[test]
fn bcp47langs_reports_the_user_language() {
    let (mut engine, mut state) = setup();
    // GetUserLanguages(&count, &languages)
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "bcp47langs.dll",
            "GetUserLanguages",
            &[BUF, BUF + 8]
        ),
        0
    );
    assert_eq!(read_u32_at(&mut engine, BUF), 1, "one language");
    let array = read_u64_at(&mut engine, BUF + 8);
    let text = read_u64_at(&mut engine, array);
    let units: Vec<u16> = (0..5)
        .map(|index| {
            let mut bytes = [0_u8; 2];
            engine
                .mem_read(text + index * 2, &mut bytes)
                .expect("read unit");
            u16::from_le_bytes(bytes)
        })
        .collect();
    assert_eq!(String::from_utf16_lossy(&units), "en-US");

    // Bcp47GetNeutralForm("en-US", buffer, capacity) writes "en".
    let tag: Vec<u8> = "en-US\0"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    engine.mem_write(BUF + 0x40, &tag).expect("write tag");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "bcp47langs.dll",
            "Bcp47GetNeutralForm",
            &[BUF + 0x40, BUF + 0x60, 8]
        ),
        0
    );
    let mut units = [0_u16; 3];
    for (index, unit) in units.iter_mut().enumerate() {
        let mut bytes = [0_u8; 2];
        engine
            .mem_read(
                BUF + 0x60 + u64::try_from(index).expect("index") * 2,
                &mut bytes,
            )
            .expect("read neutral form");
        *unit = u16::from_le_bytes(bytes);
    }
    assert_eq!(&units, &[u16::from(b'e'), u16::from(b'n'), 0]);
    // A buffer that cannot hold the form plus its NUL is E_INSUFFICIENT_BUFFER.
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "bcp47langs.dll",
            "Bcp47GetNeutralForm",
            &[BUF + 0x40, BUF + 0x60, 1]
        ),
        super::E_INSUFFICIENT_BUFFER
    );
    // Bcp47IsValidLanguageTag answers 1 for a well-formed tag and 0 for junk.
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "bcp47langs.dll",
            "Bcp47IsValidLanguageTag",
            &[BUF + 0x40]
        ),
        1
    );
    let junk: Vec<u8> = "!!\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
    engine.mem_write(BUF + 0x80, &junk).expect("write junk");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "bcp47langs.dll",
            "Bcp47IsValidLanguageTag",
            &[BUF + 0x80]
        ),
        0
    );
    // `neutral_form` agrees with the handler on the corpus that matters.
    assert_eq!(super::companions::neutral_form("en-US"), "en");
    assert_eq!(super::companions::neutral_form("de-DE-1996"), "de");
    assert_eq!(super::companions::neutral_form(""), "en");
}

// ── XAML ───────────────────────────────────────────────────────────────

/// The markup the layout tests lay out: a two-row grid whose first row is a
/// stack of a title and a button, and whose second is a canvas.
const PAGE_MARKUP: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<Page x:Name="root" Width="400" Height="300">
  <!-- the header row -->
  <Grid RowDefinitions="Auto,*" ColumnDefinitions="*">
    <StackPanel Grid.Row="0" Orientation="Vertical">
      <TextBlock x:Name="title" Text="Hello" />
      <Button x:Name="go" Text="Go" />
    </StackPanel>
    <Canvas Grid.Row="1">
      <Border x:Name="frame" Canvas.Left="10" Canvas.Top="20" Width="50" Height="40" />
      <Image Canvas.Left="100" Canvas.Top="0" Width="30" Height="30" />
      <SwapChainPanel Canvas.Left="0" Canvas.Top="0" Width="400" Height="120" />
    </Canvas>
  </Grid>
</Page>"#;

#[test]
fn xaml_parser_builds_the_element_tree() {
    let mut engine_state = xaml::XamlState::default();
    let root = engine_state.load(PAGE_MARKUP).expect("parse the page");
    let page = engine_state.element(root).expect("root element");
    assert_eq!(page.kind, ElementKind::Page);
    assert_eq!(page.name, "root");
    assert_eq!(
        engine_state.get(root, xaml::properties::WIDTH),
        Some(&super::Value::F64(400.0))
    );
    let grid = *engine_state.children(root).first().expect("grid child");
    assert_eq!(
        engine_state.element(grid).expect("grid").kind,
        ElementKind::Grid
    );
    assert_eq!(
        engine_state.get(grid, xaml::properties::ROW_DEFINITIONS),
        Some(&super::Value::Str("Auto,*".to_owned()))
    );
    let panel = *engine_state.children(grid).first().expect("stack panel");
    assert_eq!(
        engine_state.element(panel).expect("panel").kind,
        ElementKind::StackPanel
    );
    let title = *engine_state.children(panel).first().expect("title");
    assert_eq!(
        engine_state.get(title, xaml::properties::TEXT),
        Some(&super::Value::Str("Hello".to_owned()))
    );
    let canvas = *engine_state.children(grid).get(1).expect("canvas");
    assert_eq!(
        engine_state.element(canvas).expect("canvas").kind,
        ElementKind::Canvas
    );
    let frame = *engine_state.children(canvas).first().expect("border");
    assert_eq!(
        engine_state.get(frame, xaml::properties::CANVAS_LEFT),
        Some(&super::Value::F64(10.0))
    );
    // An unknown type is refused by name rather than silently skipped.
    let error = engine_state
        .load("<Grid><UnknownThing /></Grid>")
        .expect_err("unknown types must fail");
    assert!(error.to_string().contains("UnknownThing"), "{error}");
}

#[test]
fn xaml_measure_and_arrange_lay_out_the_page() {
    let mut tree = xaml::XamlState::default();
    let root = tree.load(PAGE_MARKUP).expect("parse the page");
    let desired = tree.measure(root, Size::new(400.0, 300.0));
    assert_eq!(desired, Size::new(400.0, 300.0), "the page is 400x300");

    tree.arrange(root, Rect::new(0.0, 0.0, 400.0, 300.0));
    assert_eq!(tree.arranged(root), Rect::new(0.0, 0.0, 400.0, 300.0));

    let grid = *tree.children(root).first().expect("grid");
    let panel = *tree.children(grid).first().expect("stack panel");
    let title = *tree.children(panel).first().expect("title");
    let button = *tree.children(panel).get(1).expect("button");
    // The stack packs vertically: the title first, the button under it.
    let title_rect = tree.arranged(title);
    let button_rect = tree.arranged(button);
    assert_eq!(title_rect.y, 0.0);
    assert_eq!(title_rect.height, xaml::LINE_HEIGHT);
    assert_eq!(button_rect.y, xaml::LINE_HEIGHT);
    // A vertical stack stretches its children across its full width, and a
    // button's *desired* size is its text plus padding with the control minimum.
    assert_eq!(button_rect.width, 400.0, "the stack stretches the button");
    assert!(
        button_rect.height >= 23.0,
        "button keeps its minimum height"
    );
    // "Go" is two characters: 16px of text, so the 75px minimum wins.
    assert_eq!(tree.desired(button).width, 75.0);

    // The canvas row starts below the auto-sized header row.
    let canvas = *tree.children(grid).get(1).expect("canvas");
    let canvas_rect = tree.arranged(canvas);
    assert_eq!(canvas_rect.y, xaml::LINE_HEIGHT + button_rect.height);
    assert_eq!(canvas_rect.x, 0.0);
    // Canvas children sit at their explicit offsets.
    let frame = *tree.children(canvas).first().expect("border");
    let frame_rect = tree.arranged(frame);
    assert_eq!(frame_rect.x, canvas_rect.x + 10.0);
    assert_eq!(frame_rect.y, canvas_rect.y + 20.0);
    assert_eq!(frame_rect.width, 50.0);
    assert_eq!(frame_rect.height, 40.0);
    // The swap-chain panel is what a D3D guest parents its surface to.
    let panel_rect = tree.arranged(*tree.children(canvas).get(2).expect("swapchain"));
    assert_eq!(panel_rect.width, 400.0);
    assert_eq!(panel_rect.height, 120.0);
}

#[test]
fn xaml_reader_load_reaches_the_engine_through_the_statics() {
    let (mut engine, mut state) = setup();
    let markup = hstr(
        &mut engine,
        &mut state,
        "<StackPanel><TextBlock Text=\"hi\" /></StackPanel>",
    );
    // XamlReader.Load(xml, &object)
    let statics = statics_object(&mut engine, &mut state, "Windows.UI.Xaml.Markup.XamlReader");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            6,
            &[statics, markup, BUF]
        ),
        0
    );
    let root = read_u64_at(&mut engine, BUF);
    assert_ne!(root, 0);
    // Root is a StackPanel: QueryInterface for IPanel, get_Children, get_Size, GetAt(0).
    let panel = query(
        &mut engine,
        &mut state,
        super::IFACE_DEPENDENCY_OBJECT,
        root,
        super::IID_IPANEL,
    );
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_PANEL,
            6,
            &[panel, BUF + 8]
        ),
        0
    );
    let children = read_u64_at(&mut engine, BUF + 8);
    assert_ne!(children, 0);
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_ELEMENT_COLLECTION,
            7,
            &[children, BUF + 0x10]
        ),
        0
    );
    assert_eq!(read_u32_at(&mut engine, BUF + 0x10), 1);
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_ELEMENT_COLLECTION,
            6,
            &[children, 0, BUF + 0x18]
        ),
        0
    );
    let child = read_u64_at(&mut engine, BUF + 0x18);
    assert_ne!(child, 0);
    // TextBlock is not a Panel: QueryInterface for IPanel must return E_NOINTERFACE.
    engine
        .mem_write(BUF + 0x3F0, &super::IID_IPANEL)
        .expect("write ipanel iid");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_UI_ELEMENT,
            0,
            &[child, BUF + 0x3F0, BUF + 0x18]
        ),
        super::E_NOINTERFACE
    );
    // IUIElement::Measure(Size{300.0, 200.0}) at slot 91, then get_DesiredSize at slot 6.
    let size_arg = u64::from(300.0_f32.to_bits()) | (u64::from(200.0_f32.to_bits()) << 32);
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_UI_ELEMENT,
            91,
            &[child, size_arg]
        ),
        0
    );
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_UI_ELEMENT,
            6,
            &[child, BUF + 0x20]
        ),
        0
    );
    let mut desired = [0_u8; 8];
    engine
        .mem_read(BUF + 0x20, &mut desired)
        .expect("read desired");
    let width = f32::from_le_bytes(desired[0..4].try_into().expect("width"));
    assert_eq!(f64::from(width), 2.0 * xaml::CHAR_WIDTH);
    // Malformed markup is E_INVALIDARG, not a half-built tree.
    let broken = hstr(&mut engine, &mut state, "<Grid>");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            6,
            &[statics, broken, BUF + 0x40]
        ),
        super::E_INVALIDARG
    );
}

// ── Async operations ───────────────────────────────────────────────────

#[test]
fn async_operation_reports_status_result_and_info() {
    let (mut engine, mut state) = setup();
    // `StorageFile.GetFileFromPathAsync(path, &op)`.
    let statics = statics_object(&mut engine, &mut state, "Windows.Storage.StorageFile");
    let path = hstr(&mut engine, &mut state, r"C:\Users\WIE\Documents\notes.txt");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            6,
            &[statics, path, BUF]
        ),
        0
    );
    let op = read_u64_at(&mut engine, BUF);
    // The operation's own table has other methods at these slots.
    let op = query(
        &mut engine,
        &mut state,
        super::IFACE_ASYNC_OPERATION,
        op,
        super::IID_IASYNC_INFO,
    );
    // IAsyncInfo: 6 get_Id, 7 get_Status, 8 get_ErrorCode.
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_ASYNC_INFO,
            7,
            &[op, BUF + 8]
        ),
        0
    );
    assert_eq!(
        read_u32_at(&mut engine, BUF + 8),
        1,
        "AsyncStatus::Completed"
    );
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_ASYNC_INFO,
            8,
            &[op, BUF + 0x10]
        ),
        0
    );
    assert_eq!(read_u32_at(&mut engine, BUF + 0x10), 0, "no error");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_ASYNC_INFO,
            6,
            &[op, BUF + 0x18]
        ),
        0
    );
    assert_ne!(read_u32_at(&mut engine, BUF + 0x18), 0, "a non-zero id");
    // Cancelling a finished operation is E_ILLEGAL_STATE_CHANGE.
    assert_eq!(
        call_slot(&mut engine, &mut state, super::IFACE_ASYNC_INFO, 9, &[op]),
        super::E_ILLEGAL_STATE
    );
    assert_eq!(
        call_slot(&mut engine, &mut state, super::IFACE_ASYNC_INFO, 10, &[op]),
        0
    );
}

#[test]
fn put_completed_invokes_delegate_slot_3() {
    let (mut engine, mut state) = setup();
    let op = super::async_op::alloc_async(
        &mut engine,
        &mut state,
        super::IFACE_ASYNC_ACTION,
        super::async_op::AsyncOp::completed(0, false, super::Value::Empty),
    )
    .expect("alloc async action");
    // Build a guest COM delegate whose vtable slot 3 (Invoke) is 0xDEAD_BEEF.
    let handler_obj = BUF + 0x400;
    let handler_vtable = BUF + 0x420;
    let invoke_addr = 0xDEAD_BEEF_u64;
    engine
        .mem_write(handler_obj, &handler_vtable.to_le_bytes())
        .expect("vtable ptr");
    engine
        .mem_write(handler_vtable + 3 * 8, &invoke_addr.to_le_bytes())
        .expect("slot 3");

    let export_va = 0x7FFF_0000_u64;
    let caller_ret = 0x1111_2222_u64;
    engine.write_rip(export_va).expect("rip");
    engine.write_rsp(STACK_TOP).expect("reset stack");
    engine
        .mem_write(STACK_TOP, &caller_ret.to_le_bytes())
        .expect("return address");
    engine.write_rcx(op).expect("rcx");
    engine.write_rdx(handler_obj).expect("rdx");
    let environment = test_environment();
    let name = slot_name(super::IFACE_ASYNC_ACTION, 6);
    let result = {
        let mut ctx = HandlerContext::new(&mut engine, environment, &mut state);
        crate::dispatch_table::dispatch_winapi(&mut ctx, "combase.dll", &name)
            .expect("put_Completed dispatch")
    };
    assert_eq!(
        result.return_address, invoke_addr,
        "must enter slot 3 Invoke"
    );
    assert_eq!(
        engine.read_rcx().expect("rcx"),
        handler_obj,
        "rcx = delegate"
    );
    assert_eq!(engine.read_rdx().expect("rdx"), op, "rdx = async action");
    assert_eq!(
        engine.read_r8().expect("r8"),
        u64::from(super::async_op::STATUS_COMPLETED),
        "r8 = AsyncStatus::Completed"
    );
    // Simulate the delegate executing `ret` back into the export VA.
    let planted_rsp = engine.read_rsp().expect("planted rsp");
    let planted_ret = read_u64_at(&mut engine, planted_rsp);
    assert_eq!(planted_ret, export_va, "delegate returns to put_Completed");
    engine.write_rsp(planted_rsp + 8).expect("pop return addr");
    engine.write_rip(export_va).expect("re-enter export");
    engine.write_rax(0).expect("delegate return");
    let done = {
        let mut ctx = HandlerContext::new(&mut engine, environment, &mut state);
        crate::dispatch_table::dispatch_winapi(&mut ctx, "combase.dll", &name)
            .expect("put_Completed completion")
    };
    assert_eq!(done.return_address, caller_ret);
    assert_eq!(done.return_value, super::S_OK);
}

#[test]
fn storage_mutations_create_rename_delete_and_protect_roots() {
    let bottle = Bottle::new();
    let (mut engine, mut state) = setup();
    state.set_bottle_root(Some(bottle.root.clone()));
    state.set_volumes(bottle.volumes());
    let docs =
        super::services::storage_object(&mut engine, &mut state, r"C:\Users\WIE\Documents", true)
            .expect("docs folder");

    // CreateFileAsync("hello.txt") creates a real file in the bottle.
    let hello = hstr(&mut engine, &mut state, "hello.txt");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STORAGE_FOLDER,
            6,
            &[docs, hello, BUF]
        ),
        0
    );
    let op = read_u64_at(&mut engine, BUF);
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_ASYNC_OPERATION,
            8,
            &[op, BUF + 8]
        ),
        0
    );
    let file = read_u64_at(&mut engine, BUF + 8);
    assert_eq!(
        super::storage::kind_at(&state, r"C:\Users\WIE\Documents\hello.txt"),
        Some(false)
    );

    // RenameAsync("world.txt") moves it on disk and updates get_Name.
    let item = query(
        &mut engine,
        &mut state,
        super::IFACE_STORAGE_FILE,
        file,
        super::IID_ISTORAGE_ITEM,
    );
    let world = hstr(&mut engine, &mut state, "world.txt");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STORAGE_ITEM,
            6,
            &[item, world, BUF + 0x10]
        ),
        0
    );
    let rename_op = read_u64_at(&mut engine, BUF + 0x10);
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_ASYNC_ACTION,
            8,
            &[rename_op]
        ),
        0
    );
    assert_eq!(
        super::storage::kind_at(&state, r"C:\Users\WIE\Documents\hello.txt"),
        None
    );
    assert_eq!(
        super::storage::kind_at(&state, r"C:\Users\WIE\Documents\world.txt"),
        Some(false)
    );
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STORAGE_ITEM,
            11,
            &[item, BUF + 0x18]
        ),
        0
    );
    assert_eq!(hstring_at(&mut engine, BUF + 0x18), "world.txt");

    // DeleteAsync() deletes the file on disk.
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STORAGE_ITEM,
            8,
            &[item, BUF + 0x20]
        ),
        0
    );
    let del_op = read_u64_at(&mut engine, BUF + 0x20);
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_ASYNC_ACTION,
            8,
            &[del_op]
        ),
        0
    );
    assert_eq!(
        super::storage::kind_at(&state, r"C:\Users\WIE\Documents\world.txt"),
        None
    );

    // Deleting a drive root or synthetic Windows folder must fail.
    let root = super::services::storage_object(&mut engine, &mut state, r"C:\", true)
        .expect("root folder");
    let root_item = query(
        &mut engine,
        &mut state,
        super::IFACE_STORAGE_FOLDER,
        root,
        super::IID_ISTORAGE_ITEM,
    );
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STORAGE_ITEM,
            8,
            &[root_item, BUF + 0x28]
        ),
        0
    );
    let root_del_op = read_u64_at(&mut engine, BUF + 0x28);
    assert_ne!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_ASYNC_ACTION,
            8,
            &[root_del_op]
        ),
        0,
        "deleting drive root must fail"
    );
}

#[test]
fn statics_read_sdk_arguments_and_refuse_unknown_iids() {
    let (mut engine, mut state) = setup();

    // Unknown statics IID returns E_NOINTERFACE.
    let class_hstring = hstr(&mut engine, &mut state, "Windows.UI.Colors");
    engine
        .mem_write(BUF + 0x300, &[0x99_u8; 16])
        .expect("write unknown iid");
    assert_eq!(
        call(
            &mut engine,
            &mut state,
            "combase.dll",
            "RoGetActivationFactory",
            &[class_hstring, BUF + 0x300, BUF + 0x320]
        ),
        super::E_NOINTERFACE
    );

    // Colors.Black (slot 13 of IColorsStatics): { A=0xFF, R=0, G=0, B=0 }.
    let colors = statics_object(&mut engine, &mut state, "Windows.UI.Colors");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            13,
            &[colors, BUF]
        ),
        0
    );
    let mut black = [0_u8; 4];
    engine.mem_read(BUF, &mut black).expect("read black");
    assert_eq!(black, [0xFF, 0x00, 0x00, 0x00]);

    // ColorHelper.FromArgb (slot 6): (this, a, r, g, b, out).
    let helper = statics_object(&mut engine, &mut state, "Windows.UI.ColorHelper");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            6,
            &[helper, 0x80, 0x11, 0x22, 0x33, BUF + 8]
        ),
        0
    );
    let mut argb = [0_u8; 4];
    engine.mem_read(BUF + 8, &mut argb).expect("read argb");
    assert_eq!(argb, [0x80, 0x11, 0x22, 0x33]);

    // PropertyValue.CreateUInt32 (slot 11) reads arg 1, not arg 0.
    let pv_statics = statics_object(&mut engine, &mut state, "Windows.Foundation.PropertyValue");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            11,
            &[pv_statics, 42, BUF + 0x10]
        ),
        0
    );
    let pv = read_u64_at(&mut engine, BUF + 0x10);
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_PROPERTY_VALUE,
            12,
            &[pv, BUF + 0x18]
        ),
        0
    );
    assert_eq!(read_u32_at(&mut engine, BUF + 0x18), 42);

    // PropertyValue.CreateDouble (slot 15) reads XMM1.
    let mut ctx = engine.snapshot_thread_context();
    ctx.xmm[1] = u128::from(3.5_f64.to_bits());
    engine.restore_thread_context(&ctx);
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            15,
            &[pv_statics, 0, BUF + 0x20]
        ),
        0
    );
    let pv_f64 = read_u64_at(&mut engine, BUF + 0x20);
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_PROPERTY_VALUE,
            16,
            &[pv_f64, BUF + 0x28]
        ),
        0
    );
    assert_eq!(f64::from_bits(read_u64_at(&mut engine, BUF + 0x28)), 3.5);

    // CryptographicBuffer.CreateFromByteArray (slot 9): (this, len, ptr, out).
    let crypto = statics_object(
        &mut engine,
        &mut state,
        "Windows.Security.Cryptography.CryptographicBuffer",
    );
    engine
        .mem_write(BUF + 0x40, &[1, 2, 3, 4, 5])
        .expect("write input bytes");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            9,
            &[crypto, 5, BUF + 0x40, BUF + 0x50]
        ),
        0
    );
    let buf = read_u64_at(&mut engine, BUF + 0x50);
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_BUFFER,
            7,
            &[buf, BUF + 0x58]
        ),
        0
    );
    assert_eq!(read_u32_at(&mut engine, BUF + 0x58), 5);

    // HostName.CreateHostName (slot 6) writes to arg 2 and exposes IHostName.
    let hn_factory = statics_object(&mut engine, &mut state, "Windows.Networking.HostName");
    let ip = hstr(&mut engine, &mut state, "127.0.0.1");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            6,
            &[hn_factory, ip, BUF + 0x60]
        ),
        0
    );
    let hn = read_u64_at(&mut engine, BUF + 0x60);
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_HOST_NAME,
            9,
            &[hn, BUF + 0x68]
        ),
        0
    );
    assert_eq!(hstring_at(&mut engine, BUF + 0x68), "127.0.0.1");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_HOST_NAME,
            10,
            &[hn, BUF + 0x70]
        ),
        0
    );
    assert_eq!(
        read_u32_at(&mut engine, BUF + 0x70),
        1,
        "HostNameType::Ipv4"
    );

    // Package.Current returns APPMODEL_ERROR_NO_PACKAGE.
    let pkg = statics_object(&mut engine, &mut state, "Windows.ApplicationModel.Package");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            6,
            &[pkg, BUF + 0x78]
        ),
        super::E_NO_PACKAGE
    );
    assert_eq!(read_u64_at(&mut engine, BUF + 0x78), 0);

    // Geolocator.RequestAccessAsync returns GeolocationAccessStatus::Denied (2).
    let geo = statics_object(
        &mut engine,
        &mut state,
        "Windows.Devices.Geolocation.Geolocator",
    );
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            6,
            &[geo, BUF + 0x80]
        ),
        0
    );
    let geo_op = read_u64_at(&mut engine, BUF + 0x80);
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_ASYNC_OPERATION,
            8,
            &[geo_op, BUF + 0x88]
        ),
        0
    );
    assert_eq!(read_u32_at(&mut engine, BUF + 0x88), 2);
}

#[test]
fn xaml_framework_element_and_window_follow_sdk_slots() {
    let (mut engine, mut state) = setup();
    let markup = hstr(&mut engine, &mut state, "<TextBlock Text=\"ok\" />");
    let reader = statics_object(&mut engine, &mut state, "Windows.UI.Xaml.Markup.XamlReader");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            6,
            &[reader, markup, BUF]
        ),
        0
    );
    let dep = read_u64_at(&mut engine, BUF);
    let fe = query(
        &mut engine,
        &mut state,
        super::IFACE_DEPENDENCY_OBJECT,
        dep,
        super::IID_IFRAMEWORK_ELEMENT,
    );
    let ui = query(
        &mut engine,
        &mut state,
        super::IFACE_DEPENDENCY_OBJECT,
        dep,
        super::IID_IUI_ELEMENT,
    );

    // put_Width(120.0) in XMM1 (slot 16), then get_Width (slot 15).
    let mut ctx = engine.snapshot_thread_context();
    ctx.xmm[1] = u128::from(120.0_f64.to_bits());
    engine.restore_thread_context(&ctx);
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_FRAMEWORK_ELEMENT,
            16,
            &[fe, 0]
        ),
        0
    );
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_FRAMEWORK_ELEMENT,
            15,
            &[fe, BUF + 8]
        ),
        0
    );
    assert_eq!(f64::from_bits(read_u64_at(&mut engine, BUF + 8)), 120.0);

    // IUIElement::Arrange(Rect{0, 0, 120, 40}) at slot 92, then get_ActualWidth/Height (13/14).
    let mut rect = [0_u8; 16];
    rect[8..12].copy_from_slice(&120.0_f32.to_le_bytes());
    rect[12..16].copy_from_slice(&40.0_f32.to_le_bytes());
    engine.mem_write(BUF + 0x10, &rect).expect("write rect");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_UI_ELEMENT,
            92,
            &[ui, BUF + 0x10]
        ),
        0
    );
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_FRAMEWORK_ELEMENT,
            13,
            &[fe, BUF + 0x20]
        ),
        0
    );
    assert_eq!(f64::from_bits(read_u64_at(&mut engine, BUF + 0x20)), 120.0);

    // Window.Current.get_Bounds returns floats, not integers.
    let win_statics = statics_object(&mut engine, &mut state, "Windows.UI.Xaml.Window");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            6,
            &[win_statics, BUF + 0x30]
        ),
        0
    );
    let win = read_u64_at(&mut engine, BUF + 0x30);
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_XAML_WINDOW,
            6,
            &[win, BUF + 0x40]
        ),
        0
    );
    let mut bounds = [0_u8; 16];
    engine
        .mem_read(BUF + 0x40, &mut bounds)
        .expect("read bounds");
    let w = f32::from_le_bytes(bounds[8..12].try_into().expect("w"));
    let h = f32::from_le_bytes(bounds[12..16].try_into().expect("h"));
    assert!(
        w > 100.0 && h > 100.0,
        "expected float display bounds, got {w}x{h}"
    );
}

#[test]
fn toast_notification_flow_emits_desktop_notification() {
    let (mut engine, mut state) = setup();
    let mgr = statics_object(
        &mut engine,
        &mut state,
        "Windows.UI.Notifications.ToastNotificationManager",
    );

    // GetTemplateContent(ToastText02 = 5) -> IXmlDocument
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            8,
            &[mgr, 5, BUF]
        ),
        0
    );
    let doc = read_u64_at(&mut engine, BUF);
    assert_ne!(doc, 0);

    // GetElementsByTagName("text") -> IXmlNodeList (2 elements)
    let tag_text = hstr(&mut engine, &mut state, "text");
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_XML_DOCUMENT,
            16,
            &[doc, tag_text, BUF + 0x10]
        ),
        0
    );
    let list = read_u64_at(&mut engine, BUF + 0x10);
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_XML_NODE_LIST,
            6,
            &[list, BUF + 0x18]
        ),
        0
    );
    assert_eq!(read_u32_at(&mut engine, BUF + 0x18), 2);

    // Populate first and second <text> elements via CreateTextNode + AppendChild.
    for (idx, content) in [
        (0_u64, "Pull Request Merged"),
        (1_u64, "main is up to date"),
    ] {
        assert_eq!(
            call_slot(
                &mut engine,
                &mut state,
                super::IFACE_XML_NODE_LIST,
                7,
                &[list, idx, BUF + 0x20]
            ),
            0
        );
        let elem_node = read_u64_at(&mut engine, BUF + 0x20);
        let text_hstr = hstr(&mut engine, &mut state, content);
        assert_eq!(
            call_slot(
                &mut engine,
                &mut state,
                super::IFACE_XML_DOCUMENT,
                11,
                &[doc, text_hstr, BUF + 0x28]
            ),
            0
        );
        let text_node = read_u64_at(&mut engine, BUF + 0x28);
        assert_eq!(
            call_slot(
                &mut engine,
                &mut state,
                super::IFACE_XML_NODE,
                22,
                &[elem_node, text_node, BUF + 0x30]
            ),
            0
        );
    }

    // CreateToastNotification(doc)
    let toast_factory = statics_object(
        &mut engine,
        &mut state,
        "Windows.UI.Notifications.ToastNotification",
    );
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            6,
            &[toast_factory, doc, BUF + 0x38]
        ),
        0
    );
    let toast = read_u64_at(&mut engine, BUF + 0x38);
    assert_ne!(toast, 0);

    // CreateToastNotifierWithId("com.squirrel.GitHubDesktop.GitHubDesktop")
    let app_id = hstr(
        &mut engine,
        &mut state,
        "com.squirrel.GitHubDesktop.GitHubDesktop",
    );
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_STATICS,
            7,
            &[mgr, app_id, BUF + 0x40]
        ),
        0
    );
    let notifier = read_u64_at(&mut engine, BUF + 0x40);
    assert_ne!(notifier, 0);

    // get_Setting -> Enabled (0)
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_TOAST_NOTIFIER,
            8,
            &[notifier, BUF + 0x48]
        ),
        0
    );
    assert_eq!(read_u32_at(&mut engine, BUF + 0x48), 0);

    // Show(toast) -> DesktopRequest::Notification
    assert_eq!(
        call_slot(
            &mut engine,
            &mut state,
            super::IFACE_TOAST_NOTIFIER,
            6,
            &[notifier, toast]
        ),
        0
    );
    let requests = state.present().channel.take_desktop_requests();
    assert!(
        requests.contains(&crate::desktop::DesktopRequest::Notification {
            title: "Pull Request Merged".to_owned(),
            text: "main is up to date".to_owned(),
        }),
        "expected Notification desktop request, got {requests:?}"
    );
}
