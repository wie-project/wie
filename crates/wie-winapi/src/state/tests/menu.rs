//! User32 menu tests: GetMenu, AppendMenuA, menu item state / enable / check, the menu_dirty flag, LoadMenuA/W from RT_MENU resources, and class-menu inheritance.
use super::*;

// ── USER32 ────────────────────────────────────────────────────────

#[test]
fn test_get_menu_returns_zero_for_unknown_window() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0xDEAD, 0, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_get_menu(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
}

#[test]
fn test_get_menu_returns_menu_handle() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let hwnd = 0x100;
    let hmenu = 0x200;
    state.window_state().windows.push(crate::WindowRecord {
        handle: crate::handles::Hwnd::from(hwnd),
        menu_handle: hmenu,
        ..Default::default()
    });
    write_regs(&mut engine, hwnd, 0, 0, 0, STACK_TOP);
    let get_menu_result = user32::handle_get_menu(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("GetMenu");
    assert_eq!(get_menu_result.return_value, hmenu);
}

// ── USER32 menu tree (P1): MenuRecord / MenuEntry / menu_dirty ─────

/// Invoke `CreateMenu` and return the allocated handle.
fn create_menu(state: &mut WinApiState) -> u64 {
    let mut engine = test_engine();
    write_regs(&mut engine, 0, 0, 0, 0, STACK_TOP);
    let create_menu_result = user32::handle_create_menu(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        state,
    ))
    .expect("CreateMenu");
    create_menu_result.return_value
}

/// Invoke `AppendMenuA(menu, flags, item_id, text_va)`, writing `text`
/// into guest memory first (empty text uses a null pointer).
fn append_menu_a(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    menu: u64,
    flags: u32,
    item_id: u32,
    text: &str,
) {
    let text_va = if text.is_empty() {
        0
    } else {
        engine
            .mem_write(0x2000, text.as_bytes())
            .expect("write menu text");
        0x2000
    };
    write_regs(
        engine,
        menu,
        u64::from(flags),
        u64::from(item_id),
        text_va,
        0,
    );
    assert_return_value!(
        user32::handle_append_menu_a(&mut HandlerContext::new(engine, test_environment(), state)),
        1
    );
}

/// A menu with `Item(100, "Exit")`, a `Separator`, and `Item(200, "About")`.
fn push_two_item_menu(state: &mut WinApiState) -> u64 {
    let menu = create_menu(state);
    let mut engine = test_engine();
    append_menu_a(&mut engine, state, menu, 0x0000, 100, "Exit");
    append_menu_a(&mut engine, state, menu, crate::user32::MF_SEPARATOR, 0, "");
    append_menu_a(&mut engine, state, menu, 0x0000, 200, "About");
    menu
}

#[test]
fn test_append_menu_builds_native_tree() {
    let mut state = default_winapi_state();
    let menu = create_menu(&mut state);
    assert!(
        !state.window_state().menu_dirty,
        "CreateMenu alone must not dirty the tree (empty menu changes nothing)"
    );
    let popup = create_menu(&mut state);
    let mut engine = test_engine();
    append_menu_a(&mut engine, &mut state, menu, 0x0000, 100, "Exit");
    append_menu_a(
        &mut engine,
        &mut state,
        menu,
        crate::user32::MF_SEPARATOR,
        0,
        "",
    );
    append_menu_a(
        &mut engine,
        &mut state,
        menu,
        crate::user32::MF_POPUP,
        u32::try_from(popup).expect("popup handle"),
        "File",
    );

    assert!(state.window_state().menu_dirty, "AppendMenu must dirty");
    let record = state
        .window_state()
        .menus
        .iter()
        .find(|menu_record| menu_record.handle == crate::handles::Hmenu::from(menu))
        .expect("menu record exists");
    assert_eq!(record.items.len(), 3);
    assert!(
        matches!(
            record.items.first(),
            Some(crate::user32::menu::MenuEntry::Item { id, text, enabled: true, checked: false })
                if *id == 100 && text == "Exit"
        ),
        "first entry must be the Exit item"
    );
    assert!(
        matches!(
            record.items.get(1),
            Some(crate::user32::menu::MenuEntry::Separator)
        ),
        "second entry must be a separator"
    );
    assert!(
        matches!(
            record.items.get(2),
            Some(crate::user32::menu::MenuEntry::Popup { text, submenu })
                if text == "File" && submenu.as_u64() == popup
        ),
        "third entry must be the File popup linking the submenu handle"
    );
}

#[test]
fn test_get_menu_state_by_command_and_position() {
    let mut state = default_winapi_state();
    let menu = push_two_item_menu(&mut state);
    let mut engine = test_engine();

    // By command: an enabled, unchecked item reports flag 0.
    write_regs(&mut engine, menu, 100, 0, 0, 0);
    assert_return_value!(
        user32::handle_get_menu_state(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );

    // By position: index 1 is the separator.
    write_regs(&mut engine, menu, 1, 0x0400, 0, 0); // MF_BYPOSITION
    assert_return_value!(
        user32::handle_get_menu_state(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        u64::from(crate::user32::MF_SEPARATOR)
    );

    // Unknown command id returns -1.
    write_regs(&mut engine, menu, 999, 0, 0, 0);
    assert_return_value!(
        user32::handle_get_menu_state(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        u64::from(u32::MAX)
    );
}

#[test]
fn test_enable_menu_item_mutates_item_state() {
    let mut state = default_winapi_state();
    let menu = push_two_item_menu(&mut state);
    let mut engine = test_engine();

    // First enable returns the previous state (0 = enabled) and grays it.
    write_regs(&mut engine, menu, 100, 0x0001, 0, 0); // MF_GRAYED
    assert_return_value!(
        user32::handle_enable_menu_item(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
    assert!(
        matches!(
            state
                .window_state()
                .menus
                .iter()
                .find(|menu_record| menu_record.handle == crate::handles::Hmenu::from(menu))
                .expect("record")
                .items
                .first(),
            Some(crate::user32::menu::MenuEntry::Item { enabled: false, .. })
        ),
        "MF_GRAYED must disable the item in the tree"
    );

    // GetMenuState now reports MF_GRAYED.
    write_regs(&mut engine, menu, 100, 0, 0, 0);
    assert_return_value!(
        user32::handle_get_menu_state(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0x0001
    );

    // Re-enabling returns the previous MF_GRAYED state.
    write_regs(&mut engine, menu, 100, 0x0000, 0, 0); // MF_ENABLED
    assert_return_value!(
        user32::handle_enable_menu_item(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0x0001
    );

    // A missing item returns -1 and does not mutate.
    let dirty_before = state.window_state().menu_dirty;
    write_regs(&mut engine, menu, 999, 0x0001, 0, 0);
    assert_return_value!(
        user32::handle_enable_menu_item(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        u64::from(u32::MAX)
    );
    assert_eq!(state.window_state().menu_dirty, dirty_before);
}

#[test]
fn test_check_menu_item_mutates_item_state() {
    let mut state = default_winapi_state();
    let menu = push_two_item_menu(&mut state);
    let mut engine = test_engine();

    write_regs(&mut engine, menu, 200, 0x0008, 0, 0); // MF_CHECKED
    assert_return_value!(
        user32::handle_check_menu_item(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
    write_regs(&mut engine, menu, 200, 0, 0, 0);
    assert_return_value!(
        user32::handle_get_menu_state(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0x0008
    );

    // Unchecking returns the previous MF_CHECKED state.
    write_regs(&mut engine, menu, 200, 0x0000, 0, 0);
    assert_return_value!(
        user32::handle_check_menu_item(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0x0008
    );
    write_regs(&mut engine, menu, 200, 0, 0, 0);
    assert_return_value!(
        user32::handle_get_menu_state(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
}

#[test]
fn test_menu_dirty_flag_semantics() {
    let mut state = default_winapi_state();
    assert!(!state.window_state().menu_dirty);

    // SetMenu to a new menu handle dirties (the window's menu changed).
    let menu = create_menu(&mut state);
    state.window_state().windows.push(crate::WindowRecord {
        handle: crate::handles::Hwnd::from(0x100),
        ..Default::default()
    });
    state.window_state().menu_dirty = false;
    let mut engine = test_engine();
    write_regs(&mut engine, 0x100, menu, 0, 0, 0);
    assert_return_value!(
        user32::handle_set_menu(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
    assert!(state.window_state().menu_dirty, "SetMenu must dirty");

    // DestroyMenu removes the record and dirties.
    state.window_state().menu_dirty = false;
    write_regs(&mut engine, menu, 0, 0, 0, 0);
    assert_return_value!(
        user32::handle_destroy_menu(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
    assert!(state.window_state().menu_dirty, "DestroyMenu must dirty");
    assert!(
        state
            .window_state()
            .menus
            .iter()
            .all(|menu_record| menu_record.handle != crate::handles::Hmenu::from(menu)),
        "DestroyMenu must drop the record"
    );

    // GetMenuState on the destroyed menu now returns -1.
    write_regs(&mut engine, menu, 100, 0, 0, 0);
    assert_return_value!(
        user32::handle_get_menu_state(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        u64::from(u32::MAX)
    );
}

// ── LoadMenuA/W from RT_MENU resources ─────────────────────────────

/// Seed the main-module menu templates with notepad-like entries: menu id
/// 0x201 (the resource notepad's window class names via `lpszMenuName`), a
/// File popup with Exit/separator/About and an Edit popup with Paste.
fn push_menu_templates(state: &mut WinApiState) {
    use wie_pe::resources::{MenuItemTemplate, MenuTemplate};
    state.process.main_module_menus.push(MenuTemplate {
        id: 0x201,
        lang: 0x0409,
        items: vec![
            MenuItemTemplate {
                flags: crate::user32::MF_POPUP,
                id: 0,
                text: Some("File".to_owned()),
                sub: vec![
                    MenuItemTemplate {
                        flags: 0x00,
                        id: 0x0100,
                        text: Some("Exit".to_owned()),
                        sub: Vec::new(),
                    },
                    MenuItemTemplate {
                        // The windres separator: option 0 + id 0 + empty
                        // text, NOT the MF_SEPARATOR bit — the parser keeps
                        // it as flags 0 / text None (real notepad's bytes).
                        flags: 0x00,
                        id: 0,
                        text: None,
                        sub: Vec::new(),
                    },
                    MenuItemTemplate {
                        flags: 0x00,
                        id: 0x0101,
                        text: Some("About".to_owned()),
                        sub: Vec::new(),
                    },
                ],
            },
            MenuItemTemplate {
                flags: crate::user32::MF_POPUP,
                id: 0,
                text: Some("Edit".to_owned()),
                sub: vec![MenuItemTemplate {
                    flags: 0x00,
                    id: 0x0110,
                    text: Some("Paste".to_owned()),
                    sub: Vec::new(),
                }],
            },
        ],
    });
}

#[test]
fn test_load_menu_w_returns_handle_for_known_resource() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    push_menu_templates(&mut state);
    let image_base = default_env().image_base;
    // MAKEINTRESOURCEW(0x201): hinst = image base, low word = menu id.
    write_regs(&mut engine, image_base, 0x201, 0, 0, 0);
    let first_hmenu = dispatch_user32(&mut engine, &mut state, "LoadMenuW");
    assert_ne!(first_hmenu, 0, "known menu id must return a nonzero HMENU");

    // Repeated loads of the same id cache to the same handle.
    write_regs(&mut engine, image_base, 0x201, 0, 0, 0);
    let second_hmenu = dispatch_user32(&mut engine, &mut state, "LoadMenuW");
    assert_eq!(
        first_hmenu, second_hmenu,
        "the same menu id must return the same HMENU"
    );

    // The bar records the two top-level popups, each with a submenu.
    let record = state
        .window_state()
        .menus
        .iter()
        .find(|menu_record| menu_record.handle == crate::handles::Hmenu::from(first_hmenu))
        .expect("menu record exists");
    assert_eq!(record.items.len(), 2, "File + Edit top-level popups");
    assert!(
        matches!(
            record.items.first(),
            Some(crate::user32::menu::MenuEntry::Popup { text, submenu })
                if text == "File" && submenu.as_u64() != 0
        ),
        "first top-level entry must be the File popup with a submenu"
    );

    // RNotepad's real MAIN_MENU separators survive the template→tree
    // conversion as `Separator` entries even though windres emitted them
    // with a zero option word (no MF_SEPARATOR bit).
    let file_submenu = match record.items.first() {
        Some(crate::user32::menu::MenuEntry::Popup { submenu, .. }) => *submenu,
        _ => panic!("first entry must be the File popup"),
    };
    let file = state
        .window_state()
        .menus
        .iter()
        .find(|menu_record| menu_record.handle == file_submenu)
        .expect("File submenu record");
    assert_eq!(file.items.len(), 3, "Exit / separator / About");
    assert!(
        matches!(
            file.items.get(1),
            Some(crate::user32::menu::MenuEntry::Separator)
        ),
        "a windres separator (flags 0, empty text) must map to MenuEntry::Separator"
    );

    // GetMenuState answers by command for an item nested in the File popup.
    write_regs(&mut engine, first_hmenu, 0x0100, 0, 0, 0); // MF_BYCOMMAND
    let flags = dispatch_user32(&mut engine, &mut state, "GetMenuState");
    assert_eq!(flags, 0, "Exit is enabled + unchecked → flag 0");
}

#[test]
fn test_load_menu_w_unknown_id_returns_zero() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    push_menu_templates(&mut state);
    let image_base = default_env().image_base;
    // Menu id 0x999 is not in the parsed set.
    write_regs(&mut engine, image_base, 0x999, 0, 0, 0);
    let handle = dispatch_user32(&mut engine, &mut state, "LoadMenuW");
    assert_eq!(handle, 0, "unknown menu id must return NULL");
}

#[test]
fn test_load_menu_w_unknown_name_returns_zero() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    push_menu_templates(&mut state);
    let image_base = default_env().image_base;
    // A name is looked up in the module's image, and none is mapped here.
    const NAME: u64 = 0x2_0000;
    engine.mem_write(NAME, b"M\0\0\0").expect("write the name");
    write_regs(&mut engine, image_base, NAME, 0, 0, 0);
    let handle = dispatch_user32(&mut engine, &mut state, "LoadMenuW");
    assert_eq!(handle, 0, "an unknown name must return NULL");
}

#[test]
fn test_load_menu_a_mirrors_w() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    push_menu_templates(&mut state);
    let image_base = default_env().image_base;
    write_regs(&mut engine, image_base, 0x201, 0, 0, 0);
    let handle = dispatch_user32(&mut engine, &mut state, "LoadMenuA");
    assert_ne!(handle, 0, "known menu id must return a nonzero HMENU via A");
    write_regs(&mut engine, handle, 0x0110, 0, 0, 0); // Edit → Paste
    let flags = dispatch_user32(&mut engine, &mut state, "GetMenuState");
    assert_eq!(flags, 0, "Paste is enabled + unchecked → flag 0");
}

#[test]
fn test_create_window_inherits_class_menu_name() {
    let mut state = default_winapi_state();
    push_menu_templates(&mut state);
    let image_base = default_env().image_base;
    // A class whose lpszMenuName is MAKEINTRESOURCE(0x201), registered by the
    // main module (notepad's pattern: RegisterClassExW + CreateWindowExW with
    // hMenu = NULL).
    let atom = crate::user32::register_window_class(
        &mut state,
        WindowClassRecord {
            atom: 0,
            class_name: "NotepadClass".to_owned(),
            window_proc: 0x7000_0000,
            style: 0,
            instance_handle: image_base,
            icon_handle: 0,
            cursor_handle: 0,
            background_brush: 0,
            small_icon_handle: 0,
            unicode: true,
            menu_name: 0x201,
        },
    )
    .expect("register class");
    assert_ne!(atom, 0);

    let (hwnd, _, _) = crate::user32::create_window_record(
        &mut state,
        crate::user32::CreateWindowRequest {
            class_identifier: crate::user32::WindowClassIdentifier::Name("NotepadClass".to_owned()),
            title: "Untitled - Notepad".to_owned(),
            style: 0,
            extended_style: 0,
            parent_handle: 0,
            menu_handle: 0, // NULL → the class menu must be used
            instance_handle: image_base,
            x: 0,
            y: 0,
            width: 640,
            height: 480,
        },
        true,
    )
    .expect("create window");
    assert_ne!(hwnd, 0);

    let window = state
        .window_state()
        .windows
        .iter()
        .find(|window| window.handle == crate::handles::Hwnd::from(hwnd))
        .expect("window record exists");
    assert_ne!(
        window.menu_handle, 0,
        "a window without an explicit hMenu must inherit the class menu"
    );
    assert!(
        state.window_state().menu_dirty,
        "attaching a menu must dirty"
    );
}

#[test]
fn test_register_class_ex_w_class_menu_end_to_end() {
    // The full guest path: a WNDCLASSEXW struct in guest memory whose
    // lpszMenuName is MAKEINTRESOURCEW(0x201) is read by RegisterClassExW,
    // and a CreateWindowExW with hMenu = NULL inherits the class menu.
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    push_menu_templates(&mut state);
    let image_base = default_env().image_base;
    // Prime the guest heap control block so CreateWindowExW's CREATESTRUCT
    // allocation (a coherent LocalAlloc-style block) succeeds.
    engine
        .mem_write(0x2000, &0x2000_u64.to_le_bytes())
        .expect("guest heap bump cursor");

    // WNDCLASSEXW at 0x4000 (misc.rs layout: cbSize@0, style@4, lpfnWndProc@8,
    // cbClsExtra@0x10, cbWndExtra@0x14, hInstance@0x18, hIcon@0x20,
    // hCursor@0x28, hbrBackground@0x30, lpszMenuName@0x38, lpszClassName@0x40,
    // hIconSm@0x48).
    let wc = 0x4000_u64;
    engine
        .mem_write(wc, &80_u32.to_le_bytes())
        .expect("WNDCLASSEXW.cbSize");
    engine
        .mem_write(wc + 4, &0_u32.to_le_bytes())
        .expect("WNDCLASSEXW.style");
    engine
        .mem_write(wc + 8, &0x7000_0000_u64.to_le_bytes())
        .expect("WNDCLASSEXW.lpfnWndProc");
    engine
        .mem_write(wc + 0x10, &0_i32.to_le_bytes())
        .expect("WNDCLASSEXW.cbClsExtra");
    engine
        .mem_write(wc + 0x14, &0_i32.to_le_bytes())
        .expect("WNDCLASSEXW.cbWndExtra");
    engine
        .mem_write(wc + 0x18, &image_base.to_le_bytes())
        .expect("WNDCLASSEXW.hInstance");
    engine
        .mem_write(wc + 0x20, &0_u64.to_le_bytes())
        .expect("WNDCLASSEXW.hIcon");
    engine
        .mem_write(wc + 0x28, &0_u64.to_le_bytes())
        .expect("WNDCLASSEXW.hCursor");
    engine
        .mem_write(wc + 0x30, &0_u64.to_le_bytes())
        .expect("WNDCLASSEXW.hbrBackground");
    engine
        .mem_write(wc + 0x38, &0x201_u64.to_le_bytes())
        .expect("WNDCLASSEXW.lpszMenuName");
    write_guest_utf16(&mut engine, 0x5000, "NotepadClass");
    engine
        .mem_write(wc + 0x40, &0x5000_u64.to_le_bytes())
        .expect("WNDCLASSEXW.lpszClassName");
    engine
        .mem_write(wc + 0x48, &0_u64.to_le_bytes())
        .expect("WNDCLASSEXW.hIconSm");

    // RegisterClassExW through the full dispatch path (names.rs → dense id).
    write_regs(&mut engine, wc, 0, 0, 0, 0);
    let atom = dispatch_user32(&mut engine, &mut state, "RegisterClassExW");
    assert_ne!(atom, 0, "the class must register");

    // CreateWindowExW(0, <class atom>, L"Untitled", 0, ..., hMenu = NULL).
    // The class has a guest WndProc, so the handler returns the WM_NCCREATE
    // bridge; the hwnd and the CREATESTRUCT arrive in its OuterReturn, and the
    // runtime chains WM_CREATE after it.
    write_guest_utf16(&mut engine, 0x6000, "Untitled - Notepad");
    write_regs(&mut engine, 0, atom, 0x6000, 0, 0x3000);
    for (slot, bytes) in [
        (0x3028_u64, 0_i32.to_le_bytes()), // X
        (0x3030, 0_i32.to_le_bytes()),     // Y
        (0x3038, 640_i32.to_le_bytes()),   // nWidth
        (0x3040, 480_i32.to_le_bytes()),   // nHeight
    ] {
        engine
            .mem_write(slot, &bytes)
            .expect("CreateWindowExW int arg");
    }
    engine
        .mem_write(0x3048, &0_u64.to_le_bytes())
        .expect("hWndParent");
    engine
        .mem_write(0x3050, &0_u64.to_le_bytes())
        .expect("hMenu NULL");
    engine
        .mem_write(0x3058, &image_base.to_le_bytes())
        .expect("hInstance");
    engine
        .mem_write(0x3060, &0_u64.to_le_bytes())
        .expect("lpParam");
    let id = crate::resolve_winapi_id("user32.dll", "CreateWindowExW")
        .expect("CreateWindowExW must resolve to a WinApiId");
    let result = crate::dispatch_winapi_id(
        &mut HandlerContext::new(&mut engine, default_env(), &mut state),
        id,
    );
    let error = result.expect_err("CreateWindowExW with a guest WndProc requests WM_NCCREATE");
    let signal = error
        .downcast_ref::<WinApiControlSignal>()
        .expect("control signal");
    let WinApiControlSignal::GuestCallbackRequested { request } = signal else {
        panic!("expected the WM_NCCREATE callback, got {signal:?}");
    };
    assert_eq!(
        request.message,
        crate::user32::WM_NCCREATE,
        "the first creation message is WM_NCCREATE, not WM_CREATE"
    );
    let OuterReturn::NcCreateThenCreate {
        hwnd,
        callback_address,
        cs_va,
        unicode,
    } = request.outer_return
    else {
        panic!("expected OuterReturn::NcCreateThenCreate");
    };
    assert_ne!(hwnd, 0);
    assert_eq!(
        callback_address, 0x7000_0000,
        "the follow-up WM_CREATE goes to the class WndProc"
    );
    assert_ne!(cs_va, 0, "WM_NCCREATE carries the in-guest CREATESTRUCT");
    assert!(unicode, "the class was registered through the W variant");

    let window = state
        .window_state()
        .windows
        .iter()
        .find(|window| window.handle == crate::handles::Hwnd::from(hwnd))
        .expect("window record exists");
    assert_ne!(
        window.menu_handle, 0,
        "a window without an explicit hMenu must inherit the class menu"
    );
    assert!(
        state.window_state().menu_dirty,
        "attaching a menu must dirty"
    );
}

// ── GetSubMenu / InsertMenuItem / SetMenuItemInfo / TrackPopupMenuEx ──

/// Guest VA the item text of a test `MENUITEMINFO` lives at.
const MII_TEXT: u64 = 0x4000;
/// Guest VA the test `MENUITEMINFO` itself lives at (80 bytes on Win64).
const MII: u64 = 0x4100;

/// The `MENUITEMINFO` fields a test sets; every other field stays zero.
#[derive(Default, Clone, Copy)]
struct TestMenuItemInfo {
    f_mask: u32,
    f_type: u32,
    f_state: u32,
    id: u32,
    submenu: u64,
    text_va: u64,
}

/// Write a Win64 `MENUITEMINFO` at `va` from `info`.
///
/// Offsets are the pinned ones from `crate::guest_layout::MenuItemInfo`:
/// `cbSize` @0, `fMask` @4, `fType` @8, `fState` @12, `wID` @16, `hSubMenu`
/// @24, `dwTypeData` @56, `cch` @64.
fn write_menu_item_info(engine: &mut IcedCpu, va: u64, info: TestMenuItemInfo) {
    let mut bytes = [0_u8; 80];
    bytes[0..4].copy_from_slice(&80_u32.to_le_bytes());
    bytes[4..8].copy_from_slice(&info.f_mask.to_le_bytes());
    bytes[8..12].copy_from_slice(&info.f_type.to_le_bytes());
    bytes[12..16].copy_from_slice(&info.f_state.to_le_bytes());
    bytes[16..20].copy_from_slice(&info.id.to_le_bytes());
    bytes[24..32].copy_from_slice(&info.submenu.to_le_bytes());
    bytes[56..64].copy_from_slice(&info.text_va.to_le_bytes());
    engine.mem_write(va, &bytes).expect("write MENUITEMINFO");
}

/// The `MENUITEMINFO` `fMask` bits the tests name.
const MIIM_STATE: u32 = 0x0001;
const MIIM_ID: u32 = 0x0002;
const MIIM_SUBMENU: u32 = 0x0004;
const MIIM_TYPE: u32 = 0x0010;

#[test]
fn test_get_sub_menu_returns_the_popup_handle() {
    let mut state = default_winapi_state();
    let mut engine = test_engine();
    let parent = create_menu(&mut state);
    let popup = create_menu(&mut state);
    append_menu_a(
        &mut engine,
        &mut state,
        parent,
        crate::user32::MF_POPUP,
        u32::try_from(popup).expect("popup handle fits u32"),
        "File",
    );
    append_menu_a(&mut engine, &mut state, parent, 0, 100, "Exit");

    write_regs(&mut engine, parent, 0, 0, 0, 0);
    assert_return_value!(
        user32::handle_get_sub_menu(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        popup
    );

    // Position 1 is the command item, not a popup.
    write_regs(&mut engine, parent, 1, 0, 0, 0);
    assert_return_value!(
        user32::handle_get_sub_menu(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );

    // Past the end.
    write_regs(&mut engine, parent, 9, 0, 0, 0);
    assert_return_value!(
        user32::handle_get_sub_menu(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
}

#[test]
fn test_insert_menu_item_a_inserts_at_a_position() {
    let mut state = default_winapi_state();
    let mut engine = test_engine();
    let menu = push_two_item_menu(&mut state);

    write_guest_ansi(&mut engine, MII_TEXT, "Paste");
    write_menu_item_info(
        &mut engine,
        MII,
        TestMenuItemInfo {
            f_mask: MIIM_ID | MIIM_TYPE,
            id: 300,
            text_va: MII_TEXT,
            ..Default::default()
        },
    );
    write_regs(&mut engine, menu, 1, 1, MII, 0);
    assert_return_value!(
        user32::handle_insert_menu_item_a(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );

    let items = &state
        .window_state()
        .menus
        .iter()
        .find(|record| record.handle == crate::handles::Hmenu::from(menu))
        .expect("menu record")
        .items;
    assert_eq!(items.len(), 4, "one item was inserted");
    let Some(user32::MenuEntry::Item { id, text, .. }) = items.get(1) else {
        panic!("position 1 must be the inserted command item");
    };
    assert_eq!(*id, 300);
    assert_eq!(text, "Paste");
    assert!(
        state.window_state().menu_dirty,
        "an insert must dirty the menu tree"
    );
}

#[test]
fn test_insert_menu_item_w_reads_a_wide_label() {
    let mut state = default_winapi_state();
    let mut engine = test_engine();
    let menu = create_menu(&mut state);

    write_guest_utf16(&mut engine, MII_TEXT, "Öffnen");
    write_menu_item_info(
        &mut engine,
        MII,
        TestMenuItemInfo {
            f_mask: MIIM_ID | MIIM_TYPE,
            id: 400,
            text_va: MII_TEXT,
            ..Default::default()
        },
    );
    write_regs(&mut engine, menu, 0, 1, MII, 0);
    assert_return_value!(
        user32::handle_insert_menu_item_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );

    let record = state
        .window_state()
        .menus
        .iter()
        .find(|record| record.handle == crate::handles::Hmenu::from(menu))
        .expect("menu record");
    let Some(crate::user32::MenuEntry::Item { text, .. }) = record.items.first() else {
        panic!("the wide insert created a command item");
    };
    assert_eq!(text, "Öffnen");
}

#[test]
fn test_insert_menu_item_by_id_lands_before_the_matching_item() {
    let mut state = default_winapi_state();
    let mut engine = test_engine();
    let menu = push_two_item_menu(&mut state);

    write_guest_ansi(&mut engine, MII_TEXT, "Before about");
    write_menu_item_info(
        &mut engine,
        MII,
        TestMenuItemInfo {
            f_mask: MIIM_ID | MIIM_TYPE,
            id: 250,
            text_va: MII_TEXT,
            ..Default::default()
        },
    );
    // fByPosition = 0, uItem = 200 (the "About" command id).
    write_regs(&mut engine, menu, 200, 0, MII, 0);
    assert_return_value!(
        user32::handle_insert_menu_item_a(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );

    let items = &state
        .window_state()
        .menus
        .iter()
        .find(|record| record.handle == crate::handles::Hmenu::from(menu))
        .expect("menu record")
        .items;
    let Some(crate::user32::MenuEntry::Item { id, .. }) = items.get(2) else {
        panic!("the item before the separator's follow-up is the insert");
    };
    assert_eq!(*id, 250, "inserted directly before the id-200 item");
}

#[test]
fn test_insert_menu_item_with_a_submenu_builds_a_popup() {
    let mut state = default_winapi_state();
    let mut engine = test_engine();
    let menu = create_menu(&mut state);
    let submenu = create_menu(&mut state);

    write_guest_ansi(&mut engine, MII_TEXT, "Edit");
    write_menu_item_info(
        &mut engine,
        MII,
        TestMenuItemInfo {
            f_mask: MIIM_SUBMENU | MIIM_TYPE,
            submenu,
            text_va: MII_TEXT,
            ..Default::default()
        },
    );
    write_regs(&mut engine, menu, 0, 1, MII, 0);
    assert_return_value!(
        user32::handle_insert_menu_item_a(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );

    // The tree and the reader agree: GetSubMenu finds what InsertMenuItem built.
    write_regs(&mut engine, menu, 0, 0, 0, 0);
    assert_return_value!(
        user32::handle_get_sub_menu(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        submenu
    );
}

#[test]
fn test_set_menu_item_info_mutates_state_and_label() {
    let mut state = default_winapi_state();
    let mut engine = test_engine();
    let menu = push_two_item_menu(&mut state);

    write_guest_ansi(&mut engine, MII_TEXT, "Renamed");
    // MF_CHECKED | MF_GRAYED in MENUITEMINFO.fState, plus a new label.
    write_menu_item_info(
        &mut engine,
        MII,
        TestMenuItemInfo {
            f_mask: MIIM_STATE | MIIM_TYPE,
            // MF_CHECKED | MF_GRAYED
            f_state: 0x0008 | 0x0001,
            text_va: MII_TEXT,
            ..Default::default()
        },
    );
    // fByPosition = 0, uItem = 100 (the "Exit" command id).
    write_regs(&mut engine, menu, 100, 0, MII, 0);
    assert_return_value!(
        user32::handle_set_menu_item_info_a(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );

    let Some(crate::user32::MenuEntry::Item {
        text,
        enabled,
        checked,
        ..
    }) = state
        .window_state()
        .menus
        .iter()
        .find(|record| record.handle == crate::handles::Hmenu::from(menu))
        .and_then(|record| record.items.first())
    else {
        panic!("the first item is the command item");
    };
    assert_eq!(text, "Renamed");
    assert!(!enabled, "MF_GRAYED clears the enabled flag");
    assert!(*checked, "MF_CHECKED sets the checked flag");
    assert!(state.window_state().menu_dirty);
}

#[test]
fn test_set_menu_item_info_w_keeps_the_label_when_the_mask_has_no_text() {
    let mut state = default_winapi_state();
    let mut engine = test_engine();
    let menu = push_two_item_menu(&mut state);

    // fMask = MIIM_STATE only: the label must survive untouched.
    write_menu_item_info(
        &mut engine,
        MII,
        TestMenuItemInfo {
            f_mask: MIIM_STATE,
            f_state: 0x0008, // MF_CHECKED
            ..Default::default()
        },
    );
    write_regs(&mut engine, menu, 0, 1, MII, 0);
    assert_return_value!(
        user32::handle_set_menu_item_info_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );

    let Some(crate::user32::MenuEntry::Item { text, checked, .. }) = state
        .window_state()
        .menus
        .iter()
        .find(|record| record.handle == crate::handles::Hmenu::from(menu))
        .and_then(|record| record.items.first())
    else {
        panic!("the first item is the command item");
    };
    assert_eq!(text, "Exit", "a state-only update must not blank the label");
    assert!(*checked);
}

#[test]
fn test_set_menu_item_info_unknown_item_answers_zero() {
    let mut state = default_winapi_state();
    let mut engine = test_engine();
    let menu = push_two_item_menu(&mut state);

    write_menu_item_info(
        &mut engine,
        MII,
        TestMenuItemInfo {
            f_mask: MIIM_STATE,
            ..Default::default()
        },
    );
    write_regs(&mut engine, menu, 999, 0, MII, 0);
    assert_return_value!(
        user32::handle_set_menu_item_info_a(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
}

#[test]
fn test_track_popup_menu_ex_selects_nothing() {
    let mut state = default_winapi_state();
    let mut engine = test_engine();
    let menu = push_two_item_menu(&mut state);

    write_regs(&mut engine, menu, 0x0100, 10, 10, 0);
    assert_return_value!(
        user32::handle_track_popup_menu_ex(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
}

/// The system menu is one menu per window: a state the guest sets is still
/// there at the next call, and it goes away with the window.
#[test]
fn test_get_system_menu_is_the_same_menu_each_time() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let hwnd = 0x100;
    state.window_state().windows.push(crate::WindowRecord {
        handle: crate::handles::Hwnd::from(hwnd),
        ..Default::default()
    });
    let mut call = |state: &mut WinApiState, name: &str, args: [u64; 3]| {
        write_regs(&mut engine, args[0], args[1], args[2], 0, STACK_TOP);
        dispatch_user32(&mut engine, state, name)
    };
    let menu = call(&mut state, "GetSystemMenu", [hwnd, 0, 0]);
    assert_ne!(menu, 0);
    let (sc_close, grayed) = (0xF060, 1);
    assert_eq!(
        call(&mut state, "GetMenuState", [menu, sc_close, 0]) & grayed,
        0
    );
    call(&mut state, "EnableMenuItem", [menu, sc_close, grayed]);
    assert_eq!(call(&mut state, "GetSystemMenu", [hwnd, 0, 0]), menu);
    assert_ne!(
        call(&mut state, "GetMenuState", [menu, sc_close, 0]) & grayed,
        0
    );
    assert_eq!(call(&mut state, "GetSystemMenu", [0xDEAD, 0, 0]), 0);
}
