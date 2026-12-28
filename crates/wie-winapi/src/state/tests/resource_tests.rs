//! `FindResourceA/W` → `LoadResource` / `LockResource` / `SizeofResource`
//! against a real guest DLL's own `.rsrc` section.
//!
//! The bytes come from `guest-dlls/wine/comdlg32.dll` — the module the Wine
//! common dialogs resolve their templates from (`FindResourceW(hInstance,
//! MAKEINTRESOURCE(id), RT_DIALOG)`). The pinned DLL lists its dialog
//! templates both numerically (1540, 1541, 1546, …) and by name
//! (`OPEN_FILE`, `CHOOSE_COLOR`, …), which is what the two lookups below
//! exercise. The suite exports `WIE_GUEST_DLLS`; without it the tests skip.

use super::*;
use crate::WinApiHandlerResult;

/// `RT_DIALOG` (`MAKEINTRESOURCE(5)` in winuser.h; 16 is `RT_VERSION`).
const RT_DIALOG: u64 = 5;

/// A numeric dialog template id that exists in the pinned comdlg32.dll.
const OPEN_FILE_ID: u64 = 1540;

/// The same template's resource name.
const OPEN_FILE_NAME: &str = "OPEN_FILE";

/// `dlgtemplate.H` `DLGTEMPLATE` fixed header: style, exStyle, cDlgItems, x,
/// y, cx, cy.
const DLGTEMPLATE_HEADER: usize = 18;

/// `DLGTEMPLATEEX` fixed header: dlgVer, signature, helpID, exStyle, style,
/// cDlgItems, x, y, cx, cy.
const DLGTEMPLATEEX_HEADER: usize = 26;

/// Guest address for resource-name strings.
///
/// Must be at or above 0x10000: `FindResource` treats any lower pointer as
/// `MAKEINTRESOURCE`, so a string further down would never be read as one.
/// `test_engine` maps `[0x1000, 0x101000)`, so the tests map this page too.
const NAME_STRING_VA: u64 = 0x20_0000;

/// The pinned guest DLL, or `None` when the suite runs without
/// `WIE_GUEST_DLLS`.
fn guest_dll(name: &str) -> Option<std::path::PathBuf> {
    let dir = std::env::var_os("WIE_GUEST_DLLS")?;
    let path = std::path::PathBuf::from(dir).join(name);
    path.is_file().then_some(path)
}

/// Load `comdlg32.dll` into the test engine, returning the mapped image base.
///
/// Every import resolves to one placeholder address: the module is mapped and
/// its resources are read, none of its code runs.
fn load_comdlg32(engine: &mut IcedCpu, state: &mut WinApiState) -> Option<u64> {
    let path = guest_dll("comdlg32.dll")?;
    let module = dll_loader::load_dll(
        engine,
        state,
        &path,
        "C:\\windows\\system32\\comdlg32.dll",
        &mut |_, _, _| Ok(0x1000),
    )
    .expect("the pinned comdlg32.dll loads");
    Some(module.image_base)
}

/// Start the resource-handle range where a session does.
///
/// The unit fixture leaves `next_resource_handle` at 0, which would make the
/// first `FindResource` handle indistinguishable from the NULL failure return.
fn seed_resource_handles(state: &mut WinApiState) {
    state.file_io.next_resource_handle = crate::ResourceHandle::from(0x0000_0000_6300_0000);
}

/// Write `text` as a NUL-terminated UTF-16 string at [`NAME_STRING_VA`].
fn write_wide_name(engine: &mut IcedCpu, text: &str) -> u64 {
    engine
        .mem_map(NAME_STRING_VA, 0x1000, wie_cpu::RwxPerms::ALL)
        .expect("map the resource-name page");
    let mut bytes = Vec::new();
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes.extend_from_slice(&0_u16.to_le_bytes());
    engine
        .mem_write(NAME_STRING_VA, &bytes)
        .expect("write the resource name");
    NAME_STRING_VA
}

/// Dispatch one kernel32 handler with `(rcx, rdx, r8)` and return RAX.
fn dispatch_handler(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    handler: fn(&mut HandlerContext<'_>) -> Result<WinApiHandlerResult>,
    rcx: u64,
    rdx: u64,
    r8: u64,
) -> u64 {
    write_regs(engine, rcx, rdx, r8, 0, 0);
    handler(&mut HandlerContext::new(engine, test_environment(), state))
        .expect("handler must dispatch")
        .return_value
}

/// Assert `bytes` starts with a `DLGTEMPLATE` or `DLGTEMPLATEEX` header.
fn assert_dialog_template_header(bytes: &[u8]) {
    assert!(
        bytes.len() >= DLGTEMPLATE_HEADER,
        "a dialog template is at least {DLGTEMPLATE_HEADER} bytes, got {}",
        bytes.len()
    );
    let word = |offset: usize| u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
    // DLGTEMPLATEEX: dlgVer == 1 and signature == 0xFFFF.
    if word(0) == 1 && word(2) == 0xFFFF {
        assert!(
            bytes.len() >= DLGTEMPLATEEX_HEADER,
            "a DLGTEMPLATEEX template is at least {DLGTEMPLATEEX_HEADER} bytes, got {}",
            bytes.len()
        );
        return;
    }
    // Plain DLGTEMPLATE: style, exStyle, cDlgItems. A real dialog has at least
    // one item and never an absurd count.
    let items = word(8);
    assert!(
        items > 0 && items <= 200,
        "DLGTEMPLATE cDlgItems {items} is not a plausible control count"
    );
}

#[test]
fn find_resource_w_reads_a_guest_dlls_own_dialog_template() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let Some(image_base) = load_comdlg32(&mut engine, &mut state) else {
        eprintln!("skipping: WIE_GUEST_DLLS holds no comdlg32.dll");
        return;
    };
    seed_resource_handles(&mut state);

    // FindResourceW(COMDLG32_hInstance, MAKEINTRESOURCE(1540), RT_DIALOG).
    let handle = dispatch_handler(
        &mut engine,
        &mut state,
        kernel32::handle_find_resource_w,
        image_base,
        OPEN_FILE_ID,
        RT_DIALOG,
    );
    assert_ne!(handle, 0, "the DLL's own dialog template must be found");
    assert_eq!(state.process.last_error, 0, "a hit clears the last error");

    let loaded = dispatch_handler(
        &mut engine,
        &mut state,
        kernel32::handle_load_resource,
        image_base,
        handle,
        0,
    );
    let size = dispatch_handler(
        &mut engine,
        &mut state,
        kernel32::handle_sizeof_resource,
        image_base,
        handle,
        0,
    );
    let locked = dispatch_handler(
        &mut engine,
        &mut state,
        kernel32::handle_lock_resource,
        handle,
        0,
        0,
    );
    // On Win64 the HGLOBAL LoadResource returns is the resource's own address.
    assert_eq!(loaded, locked, "LoadResource must equal LockResource");
    assert_ne!(locked, 0, "LockResource must return the data address");
    assert!(
        locked >= image_base,
        "the data pointer is inside the mapped image ({locked:#x} < {image_base:#x})"
    );

    let size = usize::try_from(size).expect("size fits usize");
    assert!(size > 0, "SizeofResource must report the real size");
    let mut bytes = vec![0_u8; size];
    engine
        .mem_read(locked, &mut bytes)
        .expect("the template bytes are mapped");
    assert_dialog_template_header(&bytes);
}

#[test]
fn find_resource_w_resolves_named_and_hash_names_and_reports_misses() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let Some(image_base) = load_comdlg32(&mut engine, &mut state) else {
        eprintln!("skipping: WIE_GUEST_DLLS holds no comdlg32.dll");
        return;
    };
    seed_resource_handles(&mut state);

    // A guest wide string names the same template.
    let name_va = write_wide_name(&mut engine, OPEN_FILE_NAME);
    let by_name = dispatch_handler(
        &mut engine,
        &mut state,
        kernel32::handle_find_resource_w,
        image_base,
        name_va,
        RT_DIALOG,
    );
    assert_ne!(by_name, 0, "{OPEN_FILE_NAME} must be found by name");

    // The `#123` form of a string argument names the numeric id.
    let hash_va = write_wide_name(&mut engine, "#1540");
    let by_hash = dispatch_handler(
        &mut engine,
        &mut state,
        kernel32::handle_find_resource_w,
        image_base,
        hash_va,
        RT_DIALOG,
    );
    assert_ne!(by_hash, 0, "#1540 must be found as id 1540");

    // A named template and a numeric one are different resources, but the
    // `#id` form must resolve to exactly what `MAKEINTRESOURCE(id)` does.
    let by_id = dispatch_handler(
        &mut engine,
        &mut state,
        kernel32::handle_find_resource_w,
        image_base,
        OPEN_FILE_ID,
        RT_DIALOG,
    );
    let hash_size = dispatch_handler(
        &mut engine,
        &mut state,
        kernel32::handle_sizeof_resource,
        image_base,
        by_hash,
        0,
    );
    let id_size = dispatch_handler(
        &mut engine,
        &mut state,
        kernel32::handle_sizeof_resource,
        image_base,
        by_id,
        0,
    );
    assert_eq!(
        hash_size, id_size,
        "#{OPEN_FILE_ID} names id {OPEN_FILE_ID}"
    );
    // FindResourceExW takes the type before the name.
    let by_type_first = dispatch_handler(
        &mut engine,
        &mut state,
        kernel32::handle_find_resource_ex_w,
        image_base,
        RT_DIALOG,
        OPEN_FILE_ID,
    );
    let ex_size = dispatch_handler(
        &mut engine,
        &mut state,
        kernel32::handle_sizeof_resource,
        image_base,
        by_type_first,
        0,
    );
    assert_eq!(ex_size, id_size, "both functions find one resource");
    let name_size = dispatch_handler(
        &mut engine,
        &mut state,
        kernel32::handle_sizeof_resource,
        image_base,
        by_name,
        0,
    );
    assert!(name_size > 0, "{OPEN_FILE_NAME} has a size");

    // A name the type has no entry for: ERROR_RESOURCE_NAME_NOT_FOUND.
    let missing_name = dispatch_handler(
        &mut engine,
        &mut state,
        kernel32::handle_find_resource_w,
        image_base,
        60000,
        RT_DIALOG,
    );
    assert_eq!(missing_name, 0, "an absent name returns NULL");
    assert_eq!(state.process.last_error, 1814);

    // A type the module has no directory for: ERROR_RESOURCE_TYPE_NOT_FOUND.
    // comdlg32 carries WINE_REGISTRY, 2, 3, 5, 6, 14, 16 and 24 only.
    let missing_type = dispatch_handler(
        &mut engine,
        &mut state,
        kernel32::handle_find_resource_w,
        image_base,
        OPEN_FILE_ID,
        40,
    );
    assert_eq!(missing_type, 0, "an absent type returns NULL");
    assert_eq!(state.process.last_error, 1813);
}
