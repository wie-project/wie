//! Host open/save file-panel bridge tests: `GetOpenFileNameA/W` and
//! `GetSaveFileNameA/W` through a scripted panel result.
//!
//! No AppKit is involved: the "panel" is a test bridge that answers a canned
//! pick, so these tests pin the parts the guest can see — the `OPENFILENAME`
//! round-trip, the guest↔host path translation, the Explorer multi-select form,
//! the buffer-too-small contract and the cancel.
use super::*;

use std::path::PathBuf;

use crate::comdlg32::file::{
    handle_comm_dlg_extended_error, handle_get_open_file_name_w, handle_get_save_file_name_a,
};
use crate::comdlg32::{CDERR_NONE, FNERR_BUFFERTOOSMALL, FNERR_INVALIDFILENAME};
use crate::guest_layout::OpenFileName;
use crate::present::FileDialogBridge;
use crate::state::{FileDialogPick, FileDialogRequest};

// Guest layout for one test: the OPENFILENAME, the result buffer, the file
// title buffer, the filter multi-string and the small string fields. All below
// the 1 MiB test mapping and clear of the bump heap's control block at 0x2000.
const OFN_VA: u64 = 0x3000;
const FILE_BUFFER_VA: u64 = 0x4000;
const FILE_BUFFER_CHARS: usize = 0x1000;
const FILE_TITLE_VA: u64 = 0x8000;
const FILTER_VA: u64 = 0x9000;
const INITIAL_DIR_VA: u64 = 0xA000;
const TITLE_VA: u64 = 0xB000;
const DEF_EXT_VA: u64 = 0xC000;

/// `OFN_ALLOWMULTISELECT` (`commdlg.h`).
const OFN_ALLOWMULTISELECT: u32 = 0x0000_0200;

/// What one test wants in its `OPENFILENAME`.
struct OfnSpec<'a> {
    /// Guest string pre-filling `lpstrFile` (the caller's suggestion).
    initial_file: &'a str,
    /// `nMaxFile`, in guest characters.
    max_file: u32,
    /// `lpstrFilter` components (`name`, `pattern`, …), or `None` for NULL.
    filter: Option<&'a [&'a str]>,
    /// `lpstrInitialDir` (empty = NULL).
    initial_dir: &'a str,
    /// `lpstrDefExt` (empty = NULL).
    def_ext: &'a str,
    /// `lpstrTitle` (empty = NULL).
    title: &'a str,
    /// `Flags`.
    flags: u32,
    /// The W variant (UTF-16 strings) rather than the A variant (ANSI).
    wide: bool,
}

impl Default for OfnSpec<'_> {
    fn default() -> Self {
        Self {
            initial_file: "",
            max_file: 260,
            filter: None,
            initial_dir: "",
            def_ext: "",
            title: "",
            flags: 0,
            wide: true,
        }
    }
}

/// Build a temp bottle (`{root}/drive_c` with a `Games` subdirectory) and the
/// volume config pointing at it.
fn temp_bottle(tag: &str) -> (PathBuf, VolumeConfig) {
    let root = std::env::temp_dir().join(format!("wie-file-dialog-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(root.join("drive_c").join("Games")).expect("create bottle drive_c");
    let volumes = VolumeConfig {
        bottle_root: Some(root.clone()),
        drive_d_root: None,
    };
    (root, volumes)
}

/// A state whose volumes point at a fresh temp bottle.
fn state_with_bottle(tag: &str) -> (PathBuf, VolumeConfig, WinApiState) {
    let (root, volumes) = temp_bottle(tag);
    let mut state = default_winapi_state();
    state.file_io.bottle_root = Some(root.clone());
    state.file_io.volumes = volumes.clone();
    (root, volumes, state)
}

/// Write a `OPENFILENAME` (and the buffers it points at) for `spec`.
fn write_ofn(engine: &mut IcedCpu, spec: &OfnSpec<'_>) {
    fn guest_string(engine: &mut IcedCpu, va: u64, text: &str, wide: bool) -> u64 {
        if text.is_empty() {
            return 0;
        }
        if wide {
            write_guest_utf16(engine, va, text);
        } else {
            write_guest_ansi(engine, va, text);
        }
        va
    }

    guest_string(engine, FILE_BUFFER_VA, spec.initial_file, spec.wide);
    let initial_dir_va = guest_string(engine, INITIAL_DIR_VA, spec.initial_dir, spec.wide);
    let def_ext_va = guest_string(engine, DEF_EXT_VA, spec.def_ext, spec.wide);
    let title_va = guest_string(engine, TITLE_VA, spec.title, spec.wide);
    let filter_va = match spec.filter {
        Some(components) => {
            // The multi-string: every component NUL-terminated, then the empty
            // component that ends the list.
            let mut bytes: Vec<u8> = Vec::new();
            for component in components {
                if spec.wide {
                    for unit in component.encode_utf16() {
                        bytes.extend_from_slice(&unit.to_le_bytes());
                    }
                    bytes.extend_from_slice(&0_u16.to_le_bytes());
                } else {
                    bytes.extend_from_slice(component.as_bytes());
                    bytes.push(0);
                }
            }
            if spec.wide {
                bytes.extend_from_slice(&0_u16.to_le_bytes());
            } else {
                bytes.push(0);
            }
            engine.mem_write(FILTER_VA, &bytes).expect("write filter");
            FILTER_VA
        }
        None => 0,
    };

    let size = u32::try_from(std::mem::size_of::<OpenFileName>()).expect("size fits u32");
    let mut ofn = vec![0_u8; std::mem::size_of::<OpenFileName>()];
    ofn[0..4].copy_from_slice(&size.to_le_bytes());
    ofn[24..32].copy_from_slice(&filter_va.to_le_bytes()); // lpstrFilter
    ofn[48..56].copy_from_slice(&FILE_BUFFER_VA.to_le_bytes()); // lpstrFile
    ofn[56..60].copy_from_slice(&spec.max_file.to_le_bytes()); // nMaxFile
    ofn[64..72].copy_from_slice(&FILE_TITLE_VA.to_le_bytes()); // lpstrFileTitle
    ofn[72..76].copy_from_slice(&260_u32.to_le_bytes()); // nMaxFileTitle
    ofn[80..88].copy_from_slice(&initial_dir_va.to_le_bytes()); // lpstrInitialDir
    ofn[88..96].copy_from_slice(&title_va.to_le_bytes()); // lpstrTitle
    ofn[96..100].copy_from_slice(&spec.flags.to_le_bytes()); // Flags
    ofn[104..112].copy_from_slice(&def_ext_va.to_le_bytes()); // lpstrDefExt
    engine.mem_write(OFN_VA, &ofn).expect("write OPENFILENAME");
    // Win64: the OPENFILENAME pointer is the first (RCX) argument.
    write_regs(engine, OFN_VA, 0, 0, 0, 0);
}

/// Read the guest `OPENFILENAME` back off the guest's memory.
fn read_ofn(engine: &mut IcedCpu) -> OpenFileName {
    crate::guest_memory::read_typed_copy::<OpenFileName>(engine, OFN_VA).expect("read OPENFILENAME")
}

/// The NUL-separated components currently in `lpstrFile` (UTF-16).
fn file_buffer_components(engine: &mut IcedCpu) -> Vec<String> {
    let mut bytes = vec![0_u8; FILE_BUFFER_CHARS * 2];
    engine
        .mem_read(FILE_BUFFER_VA, &mut bytes)
        .expect("read lpstrFile");
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    let mut components = Vec::new();
    for group in units.split(|unit| *unit == 0) {
        if group.is_empty() {
            // The empty component either separates nothing or ends the list.
            if !components.is_empty() {
                break;
            }
            continue;
        }
        components.push(String::from_utf16_lossy(group));
    }
    components
}

/// Register a scripted panel bridge answering `pick`.
fn register_panel(state: &mut WinApiState, pick: Option<Vec<PathBuf>>) {
    let bridge: FileDialogBridge =
        Box::new(move |_request| pick.clone().map(|host_paths| FileDialogPick { host_paths }));
    state.present().file_dialog_bridge = Some(bridge);
}

/// Drive one file-dialog handler through the two-entry bridge flow, returning
/// the API's return value and the request the panel received.
///
/// The real flow is two entries around the bridge: the first records the
/// pending panel and returns `FileDialogBridgeRequested`; the runtime runs the
/// bridge WITHOUT the shared lock and stores the pick; the engine's
/// re-execution of the fake API re-enters the handler, which writes the result
/// back. This simulates exactly that (no runtime involved).
fn run_dialog(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    handler: fn(&mut HandlerContext<'_>) -> anyhow::Result<kernel32::WinApiHandlerResult>,
) -> (u64, FileDialogRequest) {
    let first_entry = handler(&mut HandlerContext::new(engine, test_environment(), state))
        .expect_err("the first entry parks the guest on the host panel");
    let signal = first_entry
        .downcast_ref::<WinApiControlSignal>()
        .expect("a control signal");
    let WinApiControlSignal::FileDialogBridgeRequested { request } = signal else {
        panic!("expected a file-dialog bridge request");
    };
    let request = request.clone();
    // What the runtime does between the two entries: take the bridge out, run
    // it without the shared lock, restore it, record the pick.
    let bridge = state
        .present()
        .file_dialog_bridge
        .take()
        .expect("the handler only parks when a bridge is registered");
    let picked = bridge(&request);
    state.present().file_dialog_bridge = Some(bridge);
    state
        .window_state()
        .pending_native_file_dialog
        .as_mut()
        .expect("pending panel recorded")
        .pick = picked;
    let result = handler(&mut HandlerContext::new(engine, test_environment(), state))
        .expect("the re-entry writes the panel result back");
    (result.return_value, request)
}

/// Call `CommDlgExtendedError` and return what the guest would see.
fn extended_error(engine: &mut IcedCpu, state: &mut WinApiState) -> u32 {
    let result =
        handle_comm_dlg_extended_error(&mut HandlerContext::new(engine, test_environment(), state))
            .expect("CommDlgExtendedError must dispatch");
    u32::try_from(result.return_value).expect("error code fits u32")
}

// ── Accept ──────────────────────────────────────────────────────────────

/// An Open pick inside the bottle comes back as the guest path, with the title
/// buffer and both offsets filled as Windows documents.
#[test]
fn open_pick_in_bottle_writes_guest_path_title_and_offsets() {
    let (root, _volumes, mut state) = state_with_bottle("open-inside");
    let mut engine = test_engine();
    let host_file = root.join("drive_c").join("Games").join("doom.wad");
    std::fs::write(&host_file, b"wad").expect("create the picked file");
    write_ofn(
        &mut engine,
        &OfnSpec {
            initial_file: "doom.wad",
            ..OfnSpec::default()
        },
    );
    register_panel(&mut state, Some(vec![host_file]));

    let (return_value, request) = run_dialog(&mut engine, &mut state, handle_get_open_file_name_w);

    assert_eq!(return_value, 1, "an accepted pick returns TRUE");
    assert_eq!(
        file_buffer_components(&mut engine),
        vec![r"C:\Games\doom.wad"],
        "lpstrFile holds the guest path"
    );
    assert_eq!(
        read_guest_utf16_raw(&mut engine, FILE_TITLE_VA, 260),
        "doom.wad",
        "lpstrFileTitle holds the basename"
    );
    let ofn = read_ofn(&mut engine);
    assert_eq!(ofn.n_file_offset, 9, "nFileOffset points at the basename");
    assert_eq!(
        ofn.n_file_extension, 14,
        "nFileExtension points just past the dot"
    );
    assert_eq!(
        extended_error(&mut engine, &mut state),
        CDERR_NONE,
        "a successful pick leaves no extended error"
    );
    assert_eq!(request.default_file_name.as_deref(), Some("doom.wad"));
    assert!(!request.is_save, "GetOpenFileName is an open panel");
    assert!(!request.allow_multiple);
    assert!(
        request
            .initial_host_dir
            .as_deref()
            .is_some_and(|dir| dir.starts_with(&root)),
        "the panel starts inside the bottle"
    );
}

/// The A variant writes ANSI bytes and honours `lpstrDefExt` on a save pick
/// that names a file with no extension.
#[test]
fn save_pick_appends_default_extension_and_writes_ansi() {
    let (root, _volumes, mut state) = state_with_bottle("save-defext");
    let mut engine = test_engine();
    write_ofn(
        &mut engine,
        &OfnSpec {
            def_ext: "sav",
            wide: false,
            ..OfnSpec::default()
        },
    );
    let host_pick = root.join("drive_c").join("Games").join("quicksave");
    register_panel(&mut state, Some(vec![host_pick]));

    let (return_value, request) = run_dialog(&mut engine, &mut state, handle_get_save_file_name_a);

    assert_eq!(return_value, 1);
    assert!(request.is_save, "GetSaveFileName is a save panel");
    assert_eq!(
        read_guest_ansi_raw(&mut engine, FILE_BUFFER_VA, FILE_BUFFER_CHARS),
        r"C:\Games\quicksave.sav",
        "lpstrDefExt is appended for a dotless name, in ANSI"
    );
    assert_eq!(extended_error(&mut engine, &mut state), CDERR_NONE);
}

/// A D: bridge pick maps back to the guest's `D:` path, not to a mount.
#[test]
fn drive_d_pick_maps_to_the_guest_d_path() {
    let (root, mut volumes, mut state) = state_with_bottle("drive-d");
    let drive_d = root.join("shared");
    std::fs::create_dir_all(&drive_d).expect("create the D: bridge root");
    let host_file = drive_d.join("level.wad");
    std::fs::write(&host_file, b"wad").expect("create the picked file");
    volumes.drive_d_root = Some(drive_d);
    state.file_io.volumes = volumes;
    let mut engine = test_engine();
    write_ofn(&mut engine, &OfnSpec::default());
    register_panel(&mut state, Some(vec![host_file]));

    let (return_value, _request) = run_dialog(&mut engine, &mut state, handle_get_open_file_name_w);

    assert_eq!(return_value, 1);
    assert_eq!(
        file_buffer_components(&mut engine),
        vec![r"D:\level.wad"],
        "a D: pick maps through the bridge"
    );
}

/// `OFN_ALLOWMULTISELECT` with several picks produces Explorer's form: the
/// directory, one name per pick, then the empty name that ends the list.
#[test]
fn multiselect_writes_the_explorer_multi_nul_form() {
    let (root, _volumes, mut state) = state_with_bottle("multiselect");
    let mut engine = test_engine();
    let games = root.join("drive_c").join("Games");
    let first = games.join("a.wad");
    let second = games.join("b.wad");
    std::fs::write(&first, b"a").expect("create a.wad");
    std::fs::write(&second, b"b").expect("create b.wad");
    write_ofn(
        &mut engine,
        &OfnSpec {
            flags: OFN_ALLOWMULTISELECT,
            ..OfnSpec::default()
        },
    );
    register_panel(&mut state, Some(vec![first, second]));

    let (return_value, request) = run_dialog(&mut engine, &mut state, handle_get_open_file_name_w);

    assert_eq!(return_value, 1);
    assert!(
        request.allow_multiple,
        "OFN_ALLOWMULTISELECT reaches the panel"
    );
    assert_eq!(
        file_buffer_components(&mut engine),
        vec![r"C:\Games", "a.wad", "b.wad"],
        "directory, then one name per pick"
    );
    let ofn = read_ofn(&mut engine);
    assert_eq!(
        ofn.n_file_offset, 0,
        "the offsets are unused in the multi form"
    );
    assert_eq!(ofn.n_file_extension, 0);
}

/// `lpstrFilter` reaches the panel as filter groups, and `lpstrTitle` as its
/// caption.
#[test]
fn filter_list_and_title_reach_the_panel() {
    let (root, _volumes, mut state) = state_with_bottle("filters");
    let mut engine = test_engine();
    let filter = ["WAD files", "*.wad;*.pk3", "Everything", "*.*"];
    write_ofn(
        &mut engine,
        &OfnSpec {
            filter: Some(&filter),
            title: "Choose a WAD",
            ..OfnSpec::default()
        },
    );
    register_panel(
        &mut state,
        Some(vec![root.join("drive_c").join("Games").join("x.wad")]),
    );

    let (_return_value, request) = run_dialog(&mut engine, &mut state, handle_get_open_file_name_w);

    assert_eq!(request.title, "Choose a WAD");
    assert_eq!(
        request.filters.len(),
        1,
        "the `*.*` catch-all group is dropped"
    );
    assert_eq!(request.filters[0].name, "WAD files");
    assert_eq!(request.filters[0].patterns, vec!["*.wad", "*.pk3"]);
}

/// `lpstrInitialDir` maps guest → host, so the panel opens where the guest
/// asked rather than at the bottle root.
#[test]
fn initial_dir_maps_through_the_bottle() {
    let (root, _volumes, mut state) = state_with_bottle("initial-dir");
    let mut engine = test_engine();
    write_ofn(
        &mut engine,
        &OfnSpec {
            initial_dir: r"C:\Games",
            ..OfnSpec::default()
        },
    );
    register_panel(
        &mut state,
        Some(vec![root.join("drive_c").join("Games").join("x.wad")]),
    );

    let (_return_value, request) = run_dialog(&mut engine, &mut state, handle_get_open_file_name_w);

    assert_eq!(
        request.initial_host_dir.as_deref(),
        Some(root.join("drive_c").join("Games").as_path()),
        "lpstrInitialDir wins when it is guest-visible"
    );
}

// ── Refusals ────────────────────────────────────────────────────────────

/// A cancel is FALSE with `CommDlgExtendedError() == 0` and the buffers
/// untouched — never a silent buffer rewrite.
#[test]
fn cancel_returns_false_and_leaves_the_buffer_alone() {
    let (_root, _volumes, mut state) = state_with_bottle("cancel");
    let mut engine = test_engine();
    write_ofn(
        &mut engine,
        &OfnSpec {
            initial_file: r"C:\Games\keep.wad",
            ..OfnSpec::default()
        },
    );
    register_panel(&mut state, None);

    let (return_value, _request) = run_dialog(&mut engine, &mut state, handle_get_open_file_name_w);

    assert_eq!(return_value, 0, "a cancel returns FALSE");
    assert_eq!(
        read_guest_utf16_raw(&mut engine, FILE_BUFFER_VA, 260),
        r"C:\Games\keep.wad",
        "lpstrFile keeps the caller's suggestion"
    );
    assert_eq!(
        extended_error(&mut engine, &mut state),
        CDERR_NONE,
        "a cancel is not an error"
    );
    assert!(
        state.window_state().pending_native_file_dialog.is_none(),
        "the pending panel is cleared on the re-entry"
    );
}

/// Too small an `lpstrFile` is `FNERR_BUFFERTOOSMALL`: FALSE, the best-effort
/// first name in the buffer, and the code visible through
/// `CommDlgExtendedError`.
#[test]
fn small_buffer_reports_fnerr_buffer_too_small() {
    let (root, _volumes, mut state) = state_with_bottle("too-small");
    let mut engine = test_engine();
    let host_file = root.join("drive_c").join("Games").join("doom.wad");
    std::fs::write(&host_file, b"wad").expect("create the picked file");
    write_ofn(
        &mut engine,
        &OfnSpec {
            max_file: 8,
            ..OfnSpec::default()
        },
    );
    register_panel(&mut state, Some(vec![host_file]));

    let (return_value, _request) = run_dialog(&mut engine, &mut state, handle_get_open_file_name_w);

    assert_eq!(return_value, 0, "a buffer that cannot hold the pick fails");
    assert_eq!(
        read_guest_utf16_raw(&mut engine, FILE_BUFFER_VA, 260),
        r"C:\Game",
        "the truncated first name is the best effort Windows leaves behind"
    );
    assert_eq!(
        extended_error(&mut engine, &mut state),
        FNERR_BUFFERTOOSMALL,
        "the failure is reported, not passed off as a cancel"
    );
}

/// A pick outside every guest volume is mounted as a single host file under a
/// synthetic `Z:` path, so the guest's later `CreateFile` reaches the real file.
#[test]
fn out_of_bottle_pick_is_mounted_and_returns_a_guest_path() {
    let (_root, _volumes, mut state) = state_with_bottle("mount");
    let mut engine = test_engine();
    let outside = std::env::temp_dir().join(format!("wie-outside-{}.txt", std::process::id()));
    std::fs::write(&outside, b"hi").expect("create the out-of-bottle file");
    write_ofn(&mut engine, &OfnSpec::default());
    register_panel(&mut state, Some(vec![outside.clone()]));

    let (return_value, _request) = run_dialog(&mut engine, &mut state, handle_get_open_file_name_w);

    assert_eq!(return_value, 1, "a mounted pick is accepted");
    let components = file_buffer_components(&mut engine);
    assert_eq!(components.len(), 1, "one path");
    let guest_path = components.first().cloned().unwrap_or_default();
    assert!(
        guest_path.starts_with(r"Z:\pick"),
        "an out-of-bottle pick maps to a synthetic mount, got {guest_path}"
    );
    let mounts = &state.file_io.host_file_mounts;
    assert_eq!(mounts.len(), 1, "exactly one mount is registered");
    assert_eq!(
        mounts.first().map(|mount| mount.host_path.clone()),
        Some(outside),
        "the mount points at the real host file"
    );
    assert_eq!(
        mounts.first().map(|mount| mount.guest_path.clone()),
        Some(guest_path.clone()),
        "the returned guest path is the mount's"
    );
    // The mount is what the guest filesystem resolves, so the guest's follow-up
    // CreateFile on the returned path reaches the real host file.
    assert_ne!(
        crate::kernel32::file_io::file_attributes_for_path(&state, &guest_path),
        0xffff_ffff,
        "the mounted pick stats as an existing file"
    );
}

/// An Open pick of a file that no longer exists cannot be mounted, so the call
/// fails with `FNERR_INVALIDFILENAME` rather than looking like a cancel.
#[test]
fn out_of_bottle_open_pick_of_a_missing_file_is_fnerr() {
    let (_root, _volumes, mut state) = state_with_bottle("missing");
    let mut engine = test_engine();
    let gone = std::env::temp_dir().join(format!("wie-gone-{}.txt", std::process::id()));
    drop(std::fs::remove_file(&gone));
    write_ofn(&mut engine, &OfnSpec::default());
    register_panel(&mut state, Some(vec![gone]));

    let (return_value, _request) = run_dialog(&mut engine, &mut state, handle_get_open_file_name_w);

    assert_eq!(return_value, 0);
    assert_eq!(
        extended_error(&mut engine, &mut state),
        FNERR_INVALIDFILENAME,
        "an unservable pick is a failure, not a cancel"
    );
    assert!(
        state.file_io.host_file_mounts.is_empty(),
        "no mount is registered for a file that is gone"
    );
}

/// Without a registered panel the handler answers "cancelled" immediately: no
/// park, no pending record, no hang (headless runs and `trace`).
#[test]
fn without_a_panel_the_dialog_cancels_immediately() {
    let (_root, _volumes, mut state) = state_with_bottle("no-bridge");
    let mut engine = test_engine();
    write_ofn(&mut engine, &OfnSpec::default());

    let result = handle_get_open_file_name_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("without a bridge the handler answers instead of parking");

    assert_eq!(result.return_value, 0, "no panel = FALSE");
    assert!(
        state.window_state().pending_native_file_dialog.is_none(),
        "nothing is parked"
    );
    assert_eq!(extended_error(&mut engine, &mut state), CDERR_NONE);
}

/// A guest that passes no result buffer gets FALSE with no extended error —
/// there is nowhere to put a pick, and real Windows fails the same way.
#[test]
fn missing_result_buffer_cancels() {
    let (root, _volumes, mut state) = state_with_bottle("no-buffer");
    let mut engine = test_engine();
    write_ofn(&mut engine, &OfnSpec::default());
    // nMaxFile = 0 makes the buffer invalid even though lpstrFile is set.
    write_ofn(
        &mut engine,
        &OfnSpec {
            max_file: 0,
            ..OfnSpec::default()
        },
    );
    register_panel(
        &mut state,
        Some(vec![root.join("drive_c").join("Games").join("x.wad")]),
    );

    let result = handle_get_open_file_name_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("the handler must answer");

    assert_eq!(result.return_value, 0);
    assert_eq!(extended_error(&mut engine, &mut state), CDERR_NONE);
}

// ── IFileOpenDialog ─────────────────────────────────────────────────────

const OUT_VA: u64 = 0xD000;
const GUID_VA: u64 = 0xD100;
/// `CLSID_FileOpenDialog` and `IID_IFileOpenDialog` as they lie in memory.
const CLSID_OPEN: [u8; 16] = [
    0x9C, 0x5A, 0x1C, 0xDC, 0x8A, 0xE8, 0xDE, 0x4D, 0xA5, 0xA1, 0x60, 0xF8, 0x2A, 0x20, 0xAE, 0xF7,
];
const IID_OPEN: [u8; 16] = [
    0x88, 0x72, 0x7C, 0xD5, 0xAD, 0xD4, 0x68, 0x47, 0xBE, 0x02, 0x9D, 0x96, 0x95, 0x32, 0xD9, 0x60,
];

/// Call vtable slot `slot` of the COM object at `object`, through the address
/// its vtable holds.
fn call_com(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    object: u64,
    slot: u8,
    args: [u64; 3],
) -> anyhow::Result<u64> {
    let vtable = crate::guest_memory::read_u64(engine, object).expect("vtable pointer");
    let entry =
        crate::guest_memory::read_u64(engine, vtable + u64::from(slot) * 8).expect("vtable slot");
    let (iface, slot) = crate::fake_va::decode_ext_com(entry).expect("an extended COM address");
    let name = crate::fake_va::ext_com_method_name(iface, slot).expect("a named interface");
    engine.write_rcx(object).ok();
    engine.write_rdx(args[0]).ok();
    engine.write_r8(args[1]).ok();
    engine.write_r9(args[2]).ok();
    let mut ctx = HandlerContext::new(engine, test_environment(), state);
    crate::comdlg32::dispatch(&mut ctx, &name)
        .map(|result| result.expect("the slot belongs to comdlg32").return_value)
}

/// `FileOpenDialog` with `options`, shown once with the panel answering `pick`;
/// the `HRESULT` of `Show` and the dialog object.
fn show_open_dialog(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    options: u64,
    pick: Option<Vec<PathBuf>>,
) -> (u64, u64, FileDialogRequest) {
    register_panel(state, pick);
    let read_out =
        |engine: &mut IcedCpu| crate::guest_memory::read_u64(engine, OUT_VA).expect("out pointer");
    engine.mem_write(GUID_VA, &CLSID_OPEN).expect("clsid");
    engine
        .mem_write(GUID_VA + 16, &crate::host_com::IID_ICLASSFACTORY)
        .expect("iid");
    engine.write_rcx(GUID_VA).ok();
    engine.write_rdx(GUID_VA + 16).ok();
    engine.write_r8(OUT_VA).ok();
    let result = crate::comdlg32::dispatch(
        &mut HandlerContext::new(engine, test_environment(), state),
        "DllGetClassObject",
    );
    assert_eq!(result.expect("dispatch").expect("served").return_value, 0);
    let factory = read_out(engine);
    engine.mem_write(GUID_VA, &IID_OPEN).expect("iid");
    let created = call_com(engine, state, factory, 3, [0, GUID_VA, OUT_VA]);
    assert_eq!(created.expect("CreateInstance"), 0);
    let dialog = read_out(engine);
    assert_eq!(
        call_com(engine, state, dialog, 9, [options, 0, 0]).expect("SetOptions"),
        0
    );

    let parked = call_com(engine, state, dialog, 3, [0; 3]).expect_err("Show parks the guest");
    let Some(WinApiControlSignal::FileDialogBridgeRequested { request }) = parked.downcast_ref()
    else {
        panic!("expected a file-dialog bridge request");
    };
    let request = request.clone();
    let picked = state
        .present()
        .file_dialog_bridge
        .as_ref()
        .and_then(|bridge| bridge(&request));
    state
        .window_state()
        .pending_native_file_dialog
        .as_mut()
        .expect("pending panel recorded")
        .pick = picked;
    let shown = call_com(engine, state, dialog, 3, [0; 3]).expect("the re-entry completes");
    (shown, dialog, request)
}

/// `GetResult` then `GetDisplayName(SIGDN_FILESYSPATH)`.
fn picked_path(engine: &mut IcedCpu, state: &mut WinApiState, dialog: u64) -> String {
    let read_out =
        |engine: &mut IcedCpu| crate::guest_memory::read_u64(engine, OUT_VA).expect("out pointer");
    assert_eq!(
        call_com(engine, state, dialog, 20, [OUT_VA, 0, 0]).expect("GetResult"),
        0
    );
    let item = read_out(engine);
    let named = call_com(engine, state, item, 5, [0x8005_8000, OUT_VA, 0]);
    assert_eq!(named.expect("GetDisplayName"), 0);
    let text = read_out(engine);
    crate::guest_string::read_utf16_lossy(engine, text, 260).expect("path text")
}

#[test]
fn com_open_dialog_returns_the_picked_file_as_a_shell_item() {
    let (root, _volumes, mut state) = state_with_bottle("com-file");
    let mut engine = test_engine();
    let file = root.join("drive_c").join("Games").join("doom.wad");
    std::fs::write(&file, b"wad").expect("create the picked file");
    let (shown, dialog, request) = show_open_dialog(&mut engine, &mut state, 0, Some(vec![file]));
    assert_eq!(shown, 0);
    assert!(!request.pick_folders && !request.is_save);
    assert_eq!(
        picked_path(&mut engine, &mut state, dialog),
        r"C:\Games\doom.wad"
    );
    std::fs::remove_dir_all(root).ok();
}

/// A folder outside the bottle becomes drive `D:`; a second one has no drive.
#[test]
fn com_open_dialog_mounts_an_outside_folder_once() {
    let (root, _volumes, mut state) = state_with_bottle("com-folder");
    let mut engine = test_engine();
    let (first, second) = (root.join("first"), root.join("second"));
    std::fs::create_dir_all(&first).expect("create a folder");
    std::fs::create_dir_all(&second).expect("create a folder");
    let pick_folders = 0x20;
    let (shown, dialog, request) =
        show_open_dialog(&mut engine, &mut state, pick_folders, Some(vec![first]));
    assert_eq!(shown, 0);
    assert!(request.pick_folders);
    assert_eq!(picked_path(&mut engine, &mut state, dialog), r"D:\");
    let (shown, _, _) = show_open_dialog(&mut engine, &mut state, pick_folders, Some(vec![second]));
    assert_eq!(shown, 0x8000_4005, "E_FAIL, not a wrong path");
    std::fs::remove_dir_all(root).ok();
}

#[test]
fn com_open_dialog_reports_a_cancel() {
    let (root, _volumes, mut state) = state_with_bottle("com-cancel");
    let mut engine = test_engine();
    let (shown, dialog, _) = show_open_dialog(&mut engine, &mut state, 0, None);
    assert_eq!(shown, 0x8007_04C7);
    assert_eq!(
        call_com(&mut engine, &mut state, dialog, 20, [OUT_VA, 0, 0]).expect("GetResult"),
        0x8000_FFFF
    );
    std::fs::remove_dir_all(root).ok();
}

/// Qt takes the picked files in `OnFileOk` and never asks after `Show`, so the
/// guest's listener must be called with the pick already in the dialog.
#[test]
fn com_open_dialog_tells_its_listener_about_the_pick() {
    const EVENTS_VA: u64 = 0xD200;
    const ON_FILE_OK: u64 = 0x1_4000_3000;
    let (root, _volumes, mut state) = state_with_bottle("com-events");
    let mut engine = test_engine();
    let file = root.join("drive_c").join("Games").join("doom.wad");
    std::fs::write(&file, b"wad").expect("create the picked file");
    let pick = Some(vec![file]);
    let (_, dialog, _) = show_open_dialog(&mut engine, &mut state, 0, pick.clone());

    // The object, then its vtable: QueryInterface, AddRef, Release, OnFileOk.
    for (index, value) in (0_u64..).zip([EVENTS_VA + 8, 0, 0x1_4000_1000, 0, ON_FILE_OK]) {
        engine
            .mem_write(EVENTS_VA + index * 8, &value.to_le_bytes())
            .expect("listener");
    }
    let advised = call_com(&mut engine, &mut state, dialog, 7, [EVENTS_VA, OUT_VA, 0]);
    assert!(advised.is_err(), "Advise takes a reference first");

    call_com(&mut engine, &mut state, dialog, 3, [0; 3]).expect_err("Show parks the guest");
    state
        .window_state()
        .pending_native_file_dialog
        .as_mut()
        .expect("pending panel recorded")
        .pick = pick.map(|host_paths| crate::state::FileDialogPick { host_paths });
    let told = call_com(&mut engine, &mut state, dialog, 3, [0; 3]).expect_err("OnFileOk runs");
    let Some(WinApiControlSignal::EnumerationCallbackRequested { request, .. }) =
        told.downcast_ref()
    else {
        panic!("expected a call into the guest");
    };
    assert_eq!(request.callback_address, ON_FILE_OK);
    assert_eq!(
        (request.window_handle, request.word_parameter),
        (EVENTS_VA, dialog)
    );
    let outer_return = request.outer_return;
    assert_eq!(
        picked_path(&mut engine, &mut state, dialog),
        r"C:\Games\doom.wad"
    );

    crate::port::callback_follow_up(&mut state, &mut engine, outer_return, 0).expect("closes");
    assert_eq!(crate::port::file_dialog_show_result(0), 0);
    assert_eq!(crate::port::file_dialog_show_result(1), 0x8007_04C7);
    std::fs::remove_dir_all(root).ok();
}
