//! Kernel32 handler tests: critical sections, interlocked ops, error state, locale-aware resource resolution, RegisterWindowMessage, and the mock-data-free handler batch.
use super::*;

// --- Kernel32 ---

#[test]
fn test_critical_section_reenter_single_thread() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // `test_engine` maps [0x1000, 0x101000); place CS there.
    let cs = 0x3000_u64;
    write_regs(&mut engine, cs, 0, 0, 0, 0);
    kernel32::handle_initialize_critical_section(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("init");
    write_regs(&mut engine, cs, 0, 0, 0, 0);
    kernel32::handle_enter_critical_section(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("enter1");
    write_regs(&mut engine, cs, 0, 0, 0, 0);
    kernel32::handle_enter_critical_section(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("enter2");
    let mut recursion_count_bytes = [0_u8; 4];
    engine
        .mem_read(cs + 12, &mut recursion_count_bytes)
        .expect("read recursion");
    assert_eq!(u32::from_le_bytes(recursion_count_bytes), 2);
    let mut owner_tid_bytes = [0_u8; 8];
    engine
        .mem_read(cs + 16, &mut owner_tid_bytes)
        .expect("read owner");
    assert_eq!(
        u64::from_le_bytes(owner_tid_bytes),
        u64::from(PRIMARY_THREAD_ID)
    );
    write_regs(&mut engine, cs, 0, 0, 0, 0);
    kernel32::handle_leave_critical_section(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("leave1");
    write_regs(&mut engine, cs, 0, 0, 0, 0);
    kernel32::handle_leave_critical_section(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("leave2");
    engine
        .mem_read(cs + 16, &mut owner_tid_bytes)
        .expect("read owner unlocked");
    assert_eq!(u64::from_le_bytes(owner_tid_bytes), 0);
    assert_eq!(state.kernel.threads.current_tid(), PRIMARY_THREAD_ID);
}

#[test]
fn test_interlocked_ops_host_atomics() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let cell = 0x4000_u64;
    // Zero cell.
    engine.mem_write(cell, &0_i32.to_le_bytes()).expect("zero");

    // Increment → 1
    write_regs(&mut engine, cell, 0, 0, 0, 0);
    let interlocked_increment_result = {
        let mut ctx = HandlerContext::new(&mut engine, default_env(), &mut state);
        kernel32::dispatch_kernel32_extra(&mut ctx, "InterlockedIncrement")
    }
    .expect("dispatch")
    .expect("handled");
    assert_eq!(rax_low_i32(interlocked_increment_result.return_value), 1);

    // ExchangeAdd(+5) returns previous 1, cell becomes 6
    write_regs(&mut engine, cell, 5, 0, 0, 0);
    let interlocked_exchange_add_result = {
        let mut ctx = HandlerContext::new(&mut engine, default_env(), &mut state);
        kernel32::dispatch_kernel32_extra(&mut ctx, "InterlockedExchangeAdd")
    }
    .expect("dispatch")
    .expect("handled");
    assert_eq!(rax_low_i32(interlocked_exchange_add_result.return_value), 1);

    // CompareExchange success 6→99
    write_regs(&mut engine, cell, 99, 6, 0, 0);
    let interlocked_compare_exchange_result = {
        let mut ctx = HandlerContext::new(&mut engine, default_env(), &mut state);
        kernel32::dispatch_kernel32_extra(&mut ctx, "InterlockedCompareExchange")
    }
    .expect("dispatch")
    .expect("handled");
    assert_eq!(
        rax_low_i32(interlocked_compare_exchange_result.return_value),
        6
    );

    // CompareExchange fail (expect 6, still 99)
    write_regs(&mut engine, cell, 1, 6, 0, 0);
    let compare_exchange_miss_result = {
        let mut ctx = HandlerContext::new(&mut engine, default_env(), &mut state);
        kernel32::dispatch_kernel32_extra(&mut ctx, "InterlockedCompareExchange")
    }
    .expect("dispatch")
    .expect("handled");
    assert_eq!(rax_low_i32(compare_exchange_miss_result.return_value), 99);

    let mut bytes = [0_u8; 4];
    engine.mem_read(cell, &mut bytes).expect("read");
    assert_eq!(i32::from_le_bytes(bytes), 99);

    // 64-bit Increment64
    let cell64 = 0x4010_u64;
    engine
        .mem_write(cell64, &10_i64.to_le_bytes())
        .expect("zero64");
    write_regs(&mut engine, cell64, 0, 0, 0, 0);
    let interlocked_increment64_result = {
        let mut ctx = HandlerContext::new(&mut engine, default_env(), &mut state);
        kernel32::dispatch_kernel32_extra(&mut ctx, "InterlockedIncrement64")
    }
    .expect("dispatch")
    .expect("handled");
    assert_eq!(
        i64::from_le_bytes(interlocked_increment64_result.return_value.to_le_bytes()),
        11
    );
}

#[test]
fn test_free_library_valid_handle() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0x6100_0001, 0, 0, 0, 0);
    assert_return_value!(
        kernel32::handle_free_library(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
    assert_eq!(state.process.last_error, 0);
}

#[test]
fn test_free_library_null_handle() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0, 0, 0, 0, 0);
    assert_return_value!(
        kernel32::handle_free_library(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
    assert_eq!(state.process.last_error, 6); // ERROR_INVALID_HANDLE
}

#[test]
fn test_get_last_error() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.process.last_error = 123;
    let get_last_error_result = kernel32::handle_get_last_error(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("GetLastError");
    assert_eq!(get_last_error_result.return_value, 123);
}

#[test]
fn test_set_last_error() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.process.last_error = 0;
    write_regs(&mut engine, 456, 0, 0, 0, 0);
    let _ = kernel32::handle_set_last_error(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("SetLastError");
    assert_eq!(state.process.last_error, 456);
}

#[test]
fn test_get_startup_info_w_writes_startupinfow() {
    // Full dispatch path: name resolution (names.rs) → dense id → handler arm.
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let info_va = 0x5000;
    // Pre-fill so field writes are observable (STARTUPINFOW is 104 bytes).
    engine
        .mem_write(info_va, &[0xAA_u8; 104])
        .expect("prefill STARTUPINFOW");
    write_regs(&mut engine, info_va, 0, 0, 0, 0);
    // Sentinel return address so the handler's pop is observable (test_engine
    // defaults to 0).
    engine
        .mem_write(STACK_TOP, &0x1234_5678_u64.to_le_bytes())
        .expect("write sentinel return address");
    let id = crate::resolve_winapi_id("kernel32.dll", "GetStartupInfoW")
        .expect("GetStartupInfoW must resolve to a WinApiId");
    let dispatch_result = crate::dispatch_winapi_id(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        id,
    )
    .expect("GetStartupInfoW must dispatch");
    assert_eq!(
        dispatch_result.return_address, 0x1234_5678,
        "handler must return past the call"
    );
    // GetStartupInfoW is VOID; RAX mirrors the A variant (unspecified, 0).
    assert_eq!(dispatch_result.return_value, 0);
    // Mirror of GetStartupInfoA: cb = 104, dwFlags = 0, wShowWindow = 1.
    let mut cb = [0_u8; 4];
    engine.mem_read(info_va, &mut cb).expect("read cb");
    assert_eq!(u32::from_le_bytes(cb), 104);
    let mut flags = [0_u8; 4];
    engine
        .mem_read(info_va + 60, &mut flags)
        .expect("read dwFlags");
    assert_eq!(u32::from_le_bytes(flags), 0);
    let mut show_window = [0_u8; 2];
    engine
        .mem_read(info_va + 64, &mut show_window)
        .expect("read wShowWindow");
    assert_eq!(u16::from_le_bytes(show_window), 1);
    // Windows zero-fills the whole struct: the caller's 0xAA pre-fill must
    // not leak into the untouched fields. Only the cb low byte (offset 0,
    // cb = 104 = 0x68 LE) and the wShowWindow low byte (offset 64, value 1)
    // may be nonzero; dwFlags (60..64) is written as 0.
    let mut startup_info_bytes = [0_u8; 104];
    engine
        .mem_read(info_va, &mut startup_info_bytes)
        .expect("read full STARTUPINFOW");
    let mut nonzero_offsets: Vec<usize> = Vec::new();
    for (offset, &byte) in startup_info_bytes.iter().enumerate() {
        if byte != 0 {
            nonzero_offsets.push(offset);
        }
    }
    assert_eq!(
        nonzero_offsets,
        vec![0, 64],
        "only cb and wShowWindow may be nonzero; the rest must be zeroed"
    );
}

#[test]
fn test_get_user_default_ui_language_returns_lang_id() {
    // Full dispatch path: name resolution (names.rs) → dense id → handler arm.
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // GetUserDefaultUILanguage takes no arguments.
    write_regs(&mut engine, 0, 0, 0, 0, 0);
    // Sentinel return address so the handler's pop is observable (test_engine
    // defaults to 0).
    engine
        .mem_write(STACK_TOP, &0x1234_5678_u64.to_le_bytes())
        .expect("write sentinel return address");
    let id = crate::resolve_winapi_id("kernel32.dll", "GetUserDefaultUILanguage")
        .expect("GetUserDefaultUILanguage must resolve to a WinApiId");
    let dispatch_result = crate::dispatch_winapi_id(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        id,
    )
    .expect("GetUserDefaultUILanguage must dispatch");
    assert_eq!(
        dispatch_result.return_address, 0x1234_5678,
        "handler must return past the call"
    );
    // UI language LANGID comes from the process-wide OnceLock, derived from
    // the host locale (whatever it is on the test machine). The handler reads
    // the same value the locale-aware resolvers use.
    assert_eq!(
        dispatch_result.return_value,
        u64::from(crate::user32::lang::ui_language()),
        "UI language must be the process-wide host-derived LANGID"
    );
}

// ── Locale-aware resource resolution ────────────────────────────────

/// Push one parsed `RT_STRING` block of `lang` into the main-module table.
fn push_string_block(state: &mut WinApiState, lang: u16, block: u16, strings: &[&str]) {
    use wie_pe::resources::StringBlock;
    let mut slots: [String; 16] = std::array::from_fn(|_| String::new());
    for (i, text) in strings.iter().enumerate() {
        slots[i] = (*text).to_owned();
    }
    state.process.main_module_strings.push(StringBlock {
        block,
        lang,
        strings: slots,
    });
}

/// Seed a notepad-like string block in two locales: German 0x0007 first
/// (resource-directory order — notepad lists 39 locales ascending) and en-US
/// 0x0409 second. "Untitled" lives at id 0x174 (block 24, slot 4) and the
/// file-type filter at id 0x176 (block 24, slot 6).
fn push_locale_string_blocks(state: &mut WinApiState) {
    push_string_block(
        state,
        0x0007,
        24,
        &["", "", "", "", "Unbenannt", "", "Textdateien (*.txt)"],
    );
    push_string_block(
        state,
        0x0409,
        24,
        &["", "", "", "", "Untitled", "", "Text files (*.txt)"],
    );
}

/// Dispatch `LoadStringW` for `id` and return the copied guest buffer.
fn load_string_w(engine: &mut IcedCpu, state: &mut WinApiState, id: u16) -> String {
    let image_base = default_env().image_base;
    let string_va = 0x3000;
    write_regs(engine, image_base, u64::from(id), string_va, 64, 0);
    dispatch_user32(engine, state, "LoadStringW");
    read_guest_utf16_raw(engine, string_va, 64)
}

/// The `(title, filter)` texts the resolution chain must pick for the process
/// UI language: the German block when its primary language is German (exact
/// LANGID or neutral), the en-US block otherwise (exact 0x0409 or the en-US
/// fallback). Keeps the handler-path assertions host-independent.
fn expected_locale_text() -> (&'static str, &'static str) {
    if crate::user32::lang::ui_language() & 0xFF == 0x0007 {
        ("Unbenannt", "Textdateien (*.txt)")
    } else {
        ("Untitled", "Text files (*.txt)")
    }
}

#[test]
fn test_load_string_w_picks_ui_language_locale() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    push_locale_string_blocks(&mut state);

    // The handler resolves through the process-wide UI language (OnceLock,
    // host-derived), so the en-US block beats the German first block on any
    // non-German host — and the German block on a German host.
    let (title, filter) = expected_locale_text();
    assert_eq!(load_string_w(&mut engine, &mut state, 0x174), title);
    assert_eq!(load_string_w(&mut engine, &mut state, 0x176), filter);
}

#[test]
fn test_load_menu_w_picks_ui_language_locale() {
    use wie_pe::resources::{MenuItemTemplate, MenuTemplate};
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // Same menu id in two locales: German first, en-US second.
    let template = |lang: u16, text: &str| MenuTemplate {
        id: 0x201,
        lang,
        items: vec![MenuItemTemplate {
            flags: 0x00,
            id: 0x0100,
            text: Some(text.to_owned()),
            sub: Vec::new(),
        }],
    };
    state
        .process
        .main_module_menus
        .push(template(0x0007, "Unbenannt"));
    state
        .process
        .main_module_menus
        .push(template(0x0409, "Untitled"));

    // The 0x0409 template wins over the first (German) block for any
    // non-German UI language; the German one wins on a German host.
    let (title, _) = expected_locale_text();
    let image_base = default_env().image_base;
    write_regs(&mut engine, image_base, 0x201, 0, 0, 0);
    let handle = dispatch_user32(&mut engine, &mut state, "LoadMenuW");
    assert_ne!(handle, 0, "known menu id must return a nonzero HMENU");
    let menu_record = state
        .window_state()
        .menus
        .iter()
        .find(|m| m.handle == crate::handles::Hmenu::from(handle))
        .expect("menu record exists");
    assert!(
        matches!(
            menu_record.items.first(),
            Some(crate::user32::menu::MenuEntry::Item { text, .. }) if text == title
        ),
        "UI language must resolve the locale-matching menu template"
    );
}

#[test]
fn test_create_font_indirect_w_resolves_logfontw() {
    // Full dispatch path: name resolution (names.rs) → dense id → handler arm.
    // W mirror of CreateFontIndirectA: the LOGFONTW face name is UTF-16LE and
    // must survive the round trip through the font record table.
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let logfont_va = 0x5000;
    // LOGFONTW header fields (layout shared with LOGFONTA until lfFaceName).
    let height = 16_i32.to_le_bytes();
    engine
        .mem_write(logfont_va, &height)
        .expect("write LOGFONTW.lfHeight");
    let weight = 700_i32.to_le_bytes();
    engine
        .mem_write(logfont_va + 16, &weight)
        .expect("write LOGFONTW.lfWeight");
    let italic_byte = [1_u8];
    engine
        .mem_write(logfont_va + 20, &italic_byte)
        .expect("write LOGFONTW.lfItalic");
    let charset_byte = [1_u8]; // DEFAULT_CHARSET
    engine
        .mem_write(logfont_va + 23, &charset_byte)
        .expect("write LOGFONTW.lfCharSet");
    // lfFaceName is wchar_t[32] at offset 28 (64 bytes, UTF-16LE).
    write_guest_utf16(&mut engine, logfont_va + 28, "Segoe UI");
    write_regs(&mut engine, logfont_va, 0, 0, 0, 0);
    // Sentinel return address so the handler's pop is observable (test_engine
    // defaults to 0).
    engine
        .mem_write(STACK_TOP, &0x1234_5678_u64.to_le_bytes())
        .expect("write sentinel return address");
    let id = crate::resolve_winapi_id("gdi32.dll", "CreateFontIndirectW")
        .expect("CreateFontIndirectW must resolve to a WinApiId");
    let dispatch_result = crate::dispatch_winapi_id(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        id,
    )
    .expect("CreateFontIndirectW must dispatch");
    assert_eq!(
        dispatch_result.return_address, 0x1234_5678,
        "handler must return past the call"
    );
    // Nonzero HFONT that resolves through the font record table.
    assert_ne!(
        dispatch_result.return_value, 0,
        "CreateFontIndirectW must return an HFONT"
    );
    let font = state
        .gdi_state()
        .find_font(crate::handles::Hfont::from(dispatch_result.return_value))
        .expect("returned HFONT must resolve to a font record");
    assert_eq!(font.family, "Segoe UI", "UTF-16 face name round trip");
    assert_eq!(font.height, 16);
    assert_eq!(font.weight, 700);
    assert!(font.italic);
    assert_eq!(font.charset, 1);
}

#[test]
fn test_load_icon_w_make_int_resource_returns_icon() {
    // Full dispatch path: name resolution (names.rs) → dense id → handler arm.
    // MAKEINTRESOURCEW(id) is a pointer whose high 16 bits are zero; the low
    // word is the resource id. Icons are not parsed yet, so any request
    // resolves to the shared fake icon handle.
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // rcx = hinst, rdx = MAKEINTRESOURCEW(0x7F00) → raw value 0x7F00.
    write_regs(&mut engine, 0x1400_0000, 0x7F00, 0, 0, 0);
    // Sentinel return address so the handler's pop is observable (test_engine
    // defaults to 0).
    engine
        .mem_write(STACK_TOP, &0x1234_5678_u64.to_le_bytes())
        .expect("write sentinel return address");
    let id = crate::resolve_winapi_id("user32.dll", "LoadIconW")
        .expect("LoadIconW must resolve to a WinApiId");
    let dispatch_result = crate::dispatch_winapi_id(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        id,
    )
    .expect("LoadIconW must dispatch");
    assert_eq!(
        dispatch_result.return_address, 0x1234_5678,
        "handler must return past the call"
    );
    assert_eq!(
        dispatch_result.return_value,
        user32::FAKE_ICON_HANDLE,
        "LoadIconW(MAKEINTRESOURCEW) must return the shared fake icon handle"
    );
}

#[test]
fn test_load_cursor_w_make_int_resource_returns_cursor() {
    // Full dispatch path: name resolution (names.rs) → dense id → handler arm.
    // MAKEINTRESOURCEW(id) is a pointer whose high 16 bits are zero; the low
    // word is the resource id. Cursors are not parsed yet, so any request
    // resolves to the shared fake cursor handle.
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // rcx = hinst, rdx = MAKEINTRESOURCEW(0x7F00) → raw value 0x7F00.
    write_regs(&mut engine, 0x1400_0000, 0x7F00, 0, 0, 0);
    // Sentinel return address so the handler's pop is observable (test_engine
    // defaults to 0).
    engine
        .mem_write(STACK_TOP, &0x1234_5678_u64.to_le_bytes())
        .expect("write sentinel return address");
    let id = crate::resolve_winapi_id("user32.dll", "LoadCursorW")
        .expect("LoadCursorW must resolve to a WinApiId");
    let dispatch_result = crate::dispatch_winapi_id(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        id,
    )
    .expect("LoadCursorW must dispatch");
    assert_eq!(
        dispatch_result.return_address, 0x1234_5678,
        "handler must return past the call"
    );
    assert_eq!(
        dispatch_result.return_value,
        user32::FAKE_CURSOR_HANDLE,
        "LoadCursorW(MAKEINTRESOURCEW) must return the shared fake cursor handle"
    );
}

#[test]
fn test_load_cursor_w_string_name_decodes_utf16() {
    // Full dispatch path for a name-based cursor: rdx points at a UTF-16LE
    // string (not a MAKEINTRESOURCE — the address must have nonzero high 16
    // bits), which the W handler must decode before resolving the cursor.
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let name_addr = 0x1_0000; // high 16 bits nonzero → string, not a resource id
    write_guest_utf16(&mut engine, name_addr, "IDC_ARROW");
    write_regs(&mut engine, 0x1400_0000, name_addr, 0, 0, 0);
    engine
        .mem_write(STACK_TOP, &0x1234_5678_u64.to_le_bytes())
        .expect("write sentinel return address");
    let id = crate::resolve_winapi_id("user32.dll", "LoadCursorW")
        .expect("LoadCursorW must resolve to a WinApiId");
    let dispatch_result = crate::dispatch_winapi_id(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        id,
    )
    .expect("LoadCursorW must dispatch");
    assert_eq!(
        dispatch_result.return_value,
        user32::FAKE_CURSOR_HANDLE,
        "name-based LoadCursorW must resolve to the shared fake cursor handle"
    );
}

#[test]
fn test_load_icon_w_string_name_decodes_utf16() {
    // Full dispatch path for a name-based icon: rdx points at a UTF-16LE
    // string (not a MAKEINTRESOURCE — the address must have nonzero high 16
    // bits), which the W handler must decode before resolving the icon.
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let name_addr = 0x1_0000; // high 16 bits nonzero → string, not a resource id
    write_guest_utf16(&mut engine, name_addr, "IDI_MAIN");
    write_regs(&mut engine, 0x1400_0000, name_addr, 0, 0, 0);
    engine
        .mem_write(STACK_TOP, &0x1234_5678_u64.to_le_bytes())
        .expect("write sentinel return address");
    let id = crate::resolve_winapi_id("user32.dll", "LoadIconW")
        .expect("LoadIconW must resolve to a WinApiId");
    let dispatch_result = crate::dispatch_winapi_id(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        id,
    )
    .expect("LoadIconW must dispatch");
    assert_eq!(
        dispatch_result.return_value,
        user32::FAKE_ICON_HANDLE,
        "name-based LoadIconW must resolve to the shared fake icon handle"
    );
}

/// Write a NUL-terminated UTF-16LE guest string at `addr`.
fn write_guest_utf16(engine: &mut IcedCpu, addr: u64, s: &str) {
    let mut bytes: Vec<u8> = Vec::new();
    for unit in s.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes.extend_from_slice(&0_u16.to_le_bytes());
    engine
        .mem_write(addr, &bytes)
        .expect("write guest UTF-16 string");
}

/// Write a NUL-terminated ANSI/UTF-8 guest string at `addr`.
fn write_guest_ansi(engine: &mut IcedCpu, addr: u64, s: &str) {
    let mut bytes = s.as_bytes().to_vec();
    bytes.push(0);
    engine
        .mem_write(addr, &bytes)
        .expect("write guest ANSI string");
}

/// Run `RegisterWindowMessageA/W` through the full dispatch path and return
/// the handler's return value.
fn register_window_message(
    library: &str,
    name: &str,
    state: &mut WinApiState,
    engine: &mut IcedCpu,
) -> u64 {
    let id = crate::resolve_winapi_id(library, name).expect("must resolve to a WinApiId");
    let dispatch_result = crate::dispatch_winapi_id(
        &mut HandlerContext::new(engine, test_environment(), state),
        id,
    )
    .expect("RegisterWindowMessage must dispatch");
    dispatch_result.return_value
}

#[test]
fn test_register_window_message_w_first_id_is_c000() {
    // Full dispatch path: name resolution (names.rs) → dense id → handler arm.
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let name_addr = 0x5000;
    write_guest_utf16(&mut engine, name_addr, "FINDMSGSTRING");
    write_regs(&mut engine, name_addr, 0, 0, 0, 0);
    let value = register_window_message(
        "user32.dll",
        "RegisterWindowMessageW",
        &mut state,
        &mut engine,
    );
    // First registration allocates 0xC000, the start of the reserved range.
    assert_eq!(value, 0xC000);
    assert!(
        (0xC000..=0xFFFF).contains(&value),
        "registered-message id must be in the 0xC000–0xFFFF range, got {value:#x}"
    );
}

#[test]
fn test_register_window_message_same_name_stable_id() {
    // A second call with the same name returns the SAME id (stable per
    // session), including across case variants (Windows matches case-insensitively).
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let name_addr = 0x5000;
    write_guest_utf16(&mut engine, name_addr, "FINDMSGSTRING");
    write_regs(&mut engine, name_addr, 0, 0, 0, 0);
    let first = register_window_message(
        "user32.dll",
        "RegisterWindowMessageW",
        &mut state,
        &mut engine,
    );
    write_guest_utf16(&mut engine, name_addr, "findmsgstring");
    write_regs(&mut engine, name_addr, 0, 0, 0, 0);
    let second = register_window_message(
        "user32.dll",
        "RegisterWindowMessageW",
        &mut state,
        &mut engine,
    );
    assert_eq!(second, first, "same name must map to the same id");
    // A third name must NOT collide with the registered one.
    write_guest_utf16(&mut engine, name_addr, "MY_PRIVATE_MSG");
    write_regs(&mut engine, name_addr, 0, 0, 0, 0);
    let other = register_window_message(
        "user32.dll",
        "RegisterWindowMessageW",
        &mut state,
        &mut engine,
    );
    assert_ne!(other, first, "different names must map to different ids");
}

#[test]
fn test_register_window_message_ids_allocate_sequentially() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let name_addr = 0x5000;
    for (index, name) in ["MSG_A", "MSG_B", "MSG_C"].iter().enumerate() {
        write_guest_utf16(&mut engine, name_addr, name);
        write_regs(&mut engine, name_addr, 0, 0, 0, 0);
        let value = register_window_message(
            "user32.dll",
            "RegisterWindowMessageW",
            &mut state,
            &mut engine,
        );
        let expected = 0xC000 + index as u64;
        assert_eq!(value, expected, "sequential id allocation");
    }
}

#[test]
fn test_register_window_message_a_and_w_share_cache() {
    // RegisterWindowMessageA and RegisterWindowMessageW with the same name
    // return the SAME id (shared per-session cache).
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let name_addr = 0x5000;
    write_guest_utf16(&mut engine, name_addr, "FINDMSGSTRING");
    write_regs(&mut engine, name_addr, 0, 0, 0, 0);
    let wide = register_window_message(
        "user32.dll",
        "RegisterWindowMessageW",
        &mut state,
        &mut engine,
    );
    // A fresh address holds the ANSI copy of the same name.
    write_guest_ansi(&mut engine, name_addr, "FINDMSGSTRING");
    write_regs(&mut engine, name_addr, 0, 0, 0, 0);
    let ansi = register_window_message(
        "user32.dll",
        "RegisterWindowMessageA",
        &mut state,
        &mut engine,
    );
    assert_eq!(ansi, wide, "A and W with the same name must share one id");
    // A distinct name still gets the next sequential id — the shared cache
    // must not have consumed an extra slot for the A call.
    write_guest_ansi(&mut engine, name_addr, "OTHER_MSG");
    write_regs(&mut engine, name_addr, 0, 0, 0, 0);
    let other = register_window_message(
        "user32.dll",
        "RegisterWindowMessageA",
        &mut state,
        &mut engine,
    );
    assert_eq!(other, 0xC001, "next distinct name allocates 0xC001");
}

#[test]
fn test_heap_free_double_free_returns_false() {
    let mut engine = test_engine();
    let mut state = winapi_state_default();
    let allocation = state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .alloc(64);
    assert_ne!(allocation, 0);

    // `0x1` is the process heap's handle in this fixture, so the environment has
    // to say so: `HeapFree` now dispatches on the handle it is given.
    write_regs(&mut engine, 0x1, 0, allocation, 0, 0);
    let heap_free_result = kernel32::handle_heap_free(&mut HandlerContext::new(
        &mut engine,
        test_environment_with_process_heap(),
        &mut state,
    ))
    .expect("HeapFree");
    assert_eq!(heap_free_result.return_value, 1, "first free must succeed");

    state.process.last_error = 0;
    write_regs(&mut engine, 0x1, 0, allocation, 0, 0);
    let heap_free_result = kernel32::handle_heap_free(&mut HandlerContext::new(
        &mut engine,
        test_environment_with_process_heap(),
        &mut state,
    ))
    .expect("HeapFree double");
    assert_eq!(
        heap_free_result.return_value, 0,
        "double free must return FALSE"
    );
    // Windows reports a double free, an unknown block and a free into the wrong
    // heap the same way: FALSE with ERROR_INVALID_PARAMETER.
    assert_eq!(state.process.last_error, 87, "ERROR_INVALID_PARAMETER");
}

// ── Kernel32: new mock-data-free handlers ─────────────────────────

#[test]
fn test_is_debugger_present() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    assert_return_value!(
        kernel32::handle_is_debugger_present(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
}

#[test]
fn test_debug_break() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    assert_return_value!(
        kernel32::handle_debug_break(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
}

#[test]
fn test_output_debug_string_a() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0x3000, 0, 0, 0, STACK_TOP);
    engine.mem_write(0x3000, b"hello\0").ok();
    assert_return_value!(
        kernel32::handle_output_debug_string_a(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
}

#[test]
fn test_set_error_mode() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.process.error_mode = 0;
    write_regs(&mut engine, 0x02, 0, 0, 0, STACK_TOP);
    let set_error_mode_result = kernel32::handle_set_error_mode(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("SetErrorMode");
    // Previous mode was 0.
    assert_eq!(set_error_mode_result.return_value, 0);
    assert_eq!(state.process.error_mode, 2);
}

#[test]
fn test_set_thread_error_mode() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.process.error_mode = 1;
    let prev_va = 0x4000;
    write_regs(&mut engine, 0x03, prev_va, 0, 0, STACK_TOP);
    let set_thread_error_mode_result = kernel32::handle_set_thread_error_mode(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
    )
    .expect("SetThreadErrorMode");
    assert_eq!(set_thread_error_mode_result.return_value, 1); // TRUE
    assert_eq!(state.process.error_mode, 3);
    let mut previous_mode_bytes = [0_u8; 4];
    engine.mem_read(prev_va, &mut previous_mode_bytes).ok();
    assert_eq!(u32::from_le_bytes(previous_mode_bytes), 1); // previous mode written back
}

#[test]
fn test_get_long_path_name_w_returns_input() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let source_va = 0x3000;
    let dest_va = 0x4000;
    let wide_units: Vec<u16> = "C:\\test".encode_utf16().collect();
    let mut bytes = Vec::new();
    for unit in &wide_units {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes.push(0);
    bytes.push(0); // NUL terminator
    engine.mem_write(source_va, &bytes).ok();
    write_regs(&mut engine, source_va, dest_va, 260, 0, STACK_TOP);
    let get_long_path_name_result = kernel32::handle_get_long_path_name_w(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
    )
    .expect("GetLongPathNameW");
    assert_eq!(get_long_path_name_result.return_value, 7); // "C:\test" = 7 chars
}

#[test]
fn test_create_job_object_w() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0, 0, 0, 0, STACK_TOP);
    let create_job_object_result = kernel32::handle_create_job_object_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateJobObjectW");
    assert!(create_job_object_result.return_value != 0);
}

#[test]
fn test_assign_process_to_job_object() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0x8000_0001, 0, 0, 0, STACK_TOP);
    assert_return_value!(
        kernel32::handle_assign_process_to_job_object(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
}

/// `TerminateProcess(GetCurrentProcess(), code)` never returns: it is a
/// control signal, not a return value.
///
/// Returning was the bug: Chromium's
/// `Process::TerminateCurrentProcessImmediately` follows the call with an
/// `int3` backstop, so a deliberate exit surfaced as
/// `[FAULT] exc=0x80000003` plus an unhandled-exception log and the parent
/// read a GPU-process crash instead of the exit code it was given.
#[test]
fn test_terminate_process_of_the_current_process_never_returns() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.kernel.sync.process_dying = false;
    write_regs(&mut engine, u64::MAX, 7, 0, 0, STACK_TOP);
    let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
    let error = kernel32::handle_terminate_process(&mut ctx)
        .expect_err("terminating the current process has no return path");
    let signal = error
        .downcast_ref::<crate::WinApiControlSignal>()
        .expect("the exit travels as a control signal the session settles");
    match signal {
        crate::WinApiControlSignal::TerminateProcess { code } => assert_eq!(*code, 7),
        other => panic!("expected TerminateProcess, got {other:?}"),
    }
}

/// The other half: a handle to a CHILD process ends that child for the parent's
/// purposes — the kernel object finishes with the code, so `GetExitCodeProcess`
/// and `WaitForSingleObject` report it — and the call returns TRUE.
#[test]
fn test_terminate_process_of_a_child_reports_its_code_to_the_parent() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let (handle, child) = state.kernel.sync.register_process(0x1235);
    assert!(
        !child.is_finished(),
        "a freshly spawned child is still running"
    );
    write_regs(&mut engine, handle, 3, 0, 0, STACK_TOP);
    assert_return_value!(
        kernel32::handle_terminate_process(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
    assert!(child.is_finished(), "the waitable object must signal");
    assert_eq!(
        child.exit_code.load(std::sync::atomic::Ordering::Acquire),
        3,
        "the parent must see the code it asked for, not STILL_ACTIVE"
    );
}

/// `CREATE_SUSPENDED` is real state: the child's process object and its
/// primary-thread object share ONE start gate held at suspend count 1, and
/// `ResumeThread` on the thread handle is what opens it.
///
/// This is the contract Chromium's sandbox is written against: the child is
/// fully created (image, PEB/TEB, `PROCESS_INFORMATION`) but executes nothing
/// until the parent resumes it, which is what makes a failed setup able to kill
/// it — and what stopped a failed launch from leaving orphan GPU processes,
/// each burning a vCPU while it initialized.
#[test]
fn test_suspended_child_starts_only_when_resume_thread_opens_its_gate() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let gate = std::sync::Arc::new(crate::port::StartGate::suspended());
    let (_process, child) = state
        .kernel
        .sync
        .register_process_with_gate(0x1235, std::sync::Arc::clone(&gate));
    let (thread_handle, thread) = state
        .kernel
        .sync
        .register_detached_thread_with_gate(0x1235, std::sync::Arc::clone(&gate));
    assert!(std::sync::Arc::ptr_eq(
        &child.start_gate,
        &thread.start_gate
    ));
    assert_eq!(
        child.start_gate.suspend_count(),
        1,
        "a suspended child's primary thread is created at suspend count 1"
    );

    write_regs(&mut engine, thread_handle, 0, 0, 0, 0);
    let resumed = kernel32::handle_resume_thread(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("ResumeThread");
    assert_eq!(
        resumed.return_value, 1,
        "the previous suspend count of a CREATE_SUSPENDED thread is 1"
    );
    assert!(
        child.start_gate.wait_for_start().is_none(),
        "the count reaching zero releases the parked child thread's wait"
    );
    write_regs(&mut engine, thread_handle, 0, 0, 0, 0);
    let resumed = kernel32::handle_resume_thread(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("ResumeThread");
    assert_eq!(
        resumed.return_value, 0,
        "a running child's previous count is 0"
    );
    assert_eq!(state.process.last_error, 0);
}

/// `TerminateProcess` on a `CREATE_SUSPENDED` child ends it without it ever
/// running: the gate carries the exit code to the child's parked host thread
/// (which then drops the session), the process object signals, and
/// `GetExitCodeProcess` reports the code the parent asked for.
///
/// The alternative — what the child did before — is the child running to its own
/// exit, which for a Chromium child means a full GPU-process init per failed
/// launch.
#[test]
fn test_terminate_process_of_a_suspended_child_never_starts_it() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let gate = std::sync::Arc::new(crate::port::StartGate::suspended());
    let (process_handle, child) = state
        .kernel
        .sync
        .register_process_with_gate(0x1236, std::sync::Arc::clone(&gate));
    let (_thread_handle, thread) = state
        .kernel
        .sync
        .register_detached_thread_with_gate(0x1236, std::sync::Arc::clone(&gate));

    write_regs(&mut engine, process_handle, 5, 0, 0, 0);
    assert_return_value!(
        kernel32::handle_terminate_process(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
    assert_eq!(
        gate.wait_for_start(),
        Some(5),
        "the parked child's wait has to end with the code the parent set, not by starting"
    );
    assert!(
        child.wait_until_finished(0),
        "WaitForSingleObject on the process handle is signaled"
    );

    // `GetExitCodeProcess` reports it, not STILL_ACTIVE.
    let out = 0x3000_u64;
    write_regs(&mut engine, process_handle, out, 0, 0, 0);
    assert_return_value!(
        kernel32::handle_get_exit_code_process(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
    let mut code = [0_u8; 4];
    engine.mem_read(out, &mut code).expect("read exit code");
    assert_eq!(u32::from_le_bytes(code), 5);
    // The child's own host thread reports the same code on the thread handle
    // when it drops the session (`child_spawn`), so a
    // `WaitForSingleObject(pi.hThread)` does not hang.
    assert!(!thread.is_finished(), "nothing has finished it yet");
    thread.finish(5);
    assert!(thread.wait_until_finished(0));
}

/// A handle that names nothing fails the call instead of killing the process.
#[test]
fn test_terminate_process_rejects_an_unknown_handle() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.kernel.sync.process_dying = false;
    write_regs(&mut engine, 0x8000_0001, 7, 0, 0, STACK_TOP);
    assert_return_value!(
        kernel32::handle_terminate_process(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
    assert!(
        !state.kernel.sync.process_dying,
        "a bad handle must not end the process"
    );
}

/// `GetThreadTimes` answers from the thread object: a creation time in the
/// recent past, no exit time while the thread runs, and CPU time that is the
/// lifetime approximation (kernel 0, user = elapsed).
///
/// Chromium's `base::ThreadTicks::Now()` calls this on the thread it is
/// measuring, and the unimplemented call used to kill the worker outright.
#[test]
fn test_get_thread_times_reports_the_thread_lifetime() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let (handle, _thread) = state
        .kernel
        .sync
        .register_thread(PRIMARY_THREAD_ID, wie_cpu::ThreadContext::default());
    const CREATION_VA: u64 = 0x2000;
    const EXIT_VA: u64 = 0x2010;
    const KERNEL_VA: u64 = 0x2020;
    const USER_VA: u64 = 0x2030;
    write_regs(
        &mut engine,
        handle,
        CREATION_VA,
        EXIT_VA,
        KERNEL_VA,
        STACK_TOP,
    );
    engine
        .mem_write(STACK_TOP + 0x28, &USER_VA.to_le_bytes())
        .expect("write lpUserTime argument");
    assert_return_value!(
        kernel32::handle_get_thread_times(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );

    let read = |engine: &mut wie_cpu::IcedCpu, va: u64| {
        let mut bytes = [0_u8; 8];
        engine.mem_read(va, &mut bytes).expect("read FILETIME");
        u64::from_le_bytes(bytes)
    };
    let creation = read(&mut engine, CREATION_VA);
    let exit = read(&mut engine, EXIT_VA);
    let kernel = read(&mut engine, KERNEL_VA);
    let user = read(&mut engine, USER_VA);
    let now = crate::kernel32::clock::system_time_filetime();
    assert_eq!(exit, 0, "a running thread has no exit time");
    assert_eq!(kernel, 0, "host CPU time is not attributable to the thread");
    assert!(creation != 0, "a real creation time, not zero");
    assert!(
        creation <= now && now - creation < 10_000_000,
        "creation time must be within the last second: creation={creation} now={now}"
    );
    assert!(
        now.saturating_sub(creation) <= user + 1_000_000,
        "creation time and elapsed time come from the same reading: creation={creation} user={user}"
    );
}

/// A thread handle that names nothing fails the call, like
/// `GetExitCodeThread` on the same handle.
#[test]
fn test_get_thread_times_rejects_an_unknown_handle() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0x8000_0001, 0x2000, 0x2010, 0x2020, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x28, &0x2030_u64.to_le_bytes())
        .expect("write lpUserTime argument");
    assert_return_value!(
        kernel32::handle_get_thread_times(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
}

/// The stop request the process exit raises is the *same* signal the runtime
/// installs on every engine.
///
/// `SyncState` owns it and `WinApiState::stop_signal` hands the runtime a clone
/// at session init; the exit path raises it through the state. If those two were
/// separate signals the request would go nowhere and peers would keep running
/// guest code through the detach notifications — the `dll_lifecycle` exit 41.
#[test]
fn the_engine_stop_signal_is_the_one_the_exit_raises() {
    let mut state = default_winapi_state();
    let installed = state.stop_signal();
    assert!(
        !installed.is_requested(),
        "a session starts with no stop requested"
    );

    let waited = state.kernel.sync.claim_exit(7);
    assert!(
        waited < std::time::Duration::from_secs(1),
        "the first claim is immediate, got {waited:?}"
    );
    state.kernel.sync.request_guest_stop();

    assert!(
        installed.is_requested(),
        "the exit's request must reach the signal the engines poll"
    );
    assert!(
        state.stop_signal().is_requested(),
        "and read back the same way"
    );
}

#[test]
fn test_open_thread_creates_handle() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0x1000, 0, 0x5678, 0, STACK_TOP);
    let open_thread_result = kernel32::handle_open_thread(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("OpenThread");
    assert!(open_thread_result.return_value != 0);
}

#[test]
fn test_get_file_attributes_ex_w_not_found() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // "Not found" needs a concrete root so the probe does not hit the real
    // global app-data bottle. The root need not exist — the probe path does
    // not exist under any root, which is exactly the case under test.
    state.file_io.volumes.bottle_root = Some(std::path::PathBuf::from("/tmp/wie-bottle"));
    let path_va = 0x3000;
    engine
        .mem_write(
            path_va,
            &"C:\\nonexistent"
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .ok();
    engine.mem_write(path_va.wrapping_add(26), &[0, 0]).ok();
    write_regs(
        &mut engine,
        path_va,
        1, /* GetFileExInfoStandard */
        0x4000,
        0,
        STACK_TOP,
    );
    let get_file_attributes_result = kernel32::handle_get_file_attributes_ex_w(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
    )
    .expect("GetFileAttributesExW");
    assert_eq!(get_file_attributes_result.return_value, 0); // FALSE
    assert_eq!(state.process.last_error, 2); // ERROR_FILE_NOT_FOUND
}

#[test]
fn test_backup_read_invalid_handle() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0xDEAD, 0x4000, 64, 0x5000, STACK_TOP);
    let backup_read_result = kernel32::handle_backup_read(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("BackupRead");
    assert_eq!(backup_read_result.return_value, 0); // FALSE
    assert_eq!(state.process.last_error, 6); // ERROR_INVALID_HANDLE
}

#[test]
fn test_suspend_thread_invalid_handle() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0xDEAD, 0, 0, 0, STACK_TOP);
    let _suspend_result = kernel32::handle_suspend_thread(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("SuspendThread");
    assert_eq!(state.process.last_error, 6); // ERROR_INVALID_HANDLE
}

#[test]
fn test_lock_file_validates_handle() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0xDEAD, 0, 0, 0, STACK_TOP);
    let lock_file_result = kernel32::handle_lock_file(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("LockFile");
    assert_eq!(lock_file_result.return_value, 0); // FALSE — invalid handle
    assert_eq!(state.process.last_error, 6); // ERROR_INVALID_HANDLE
}

/// `LockFileEx` on a range another handle holds exclusively must report
/// `ERROR_LOCK_VIOLATION` under `LOCKFILE_FAIL_IMMEDIATELY`, grant a shared
/// range that does not conflict, and release what `UnlockFileEx` names.
#[test]
fn test_lock_file_ex_reports_conflicts_and_releases() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let lock_first = 0x1234_u64;
    let lock_second = 0x5678_u64;
    let overlapped_va = 0x8000_u64;
    let first = crate::OpenGuestFile {
        handle: lock_first,
        path: Arc::from(r"C:\lockme.dat"),
        bytes: Vec::new(),
        cursor: 0,
        host_path: None,
        streaming: false,
        guest_slot_index: None,
        host_dirty: false,
        delete_on_close: false,
        granted_access: 0,
        null_device: false,
        append_only: false,
        host_id: None,
    };
    let second = crate::OpenGuestFile {
        handle: lock_second,
        ..first.clone()
    };
    state.file_io.open_files.insert(lock_first, first);
    state.file_io.open_files.insert(lock_second, second);
    // OVERLAPPED at 0x8000: offset 0, no high half.
    engine
        .mem_write(overlapped_va + 0x10, &0_u32.to_le_bytes())
        .expect("OVERLAPPED.Offset");
    engine
        .mem_write(overlapped_va + 0x14, &0_u32.to_le_bytes())
        .expect("OVERLAPPED.OffsetHigh");

    // First handle: exclusive, whole file (length 0 = to EOF).
    write_regs(&mut engine, lock_first, 0x2, 0, 0, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x28, &0_u64.to_le_bytes())
        .expect("length high");
    engine
        .mem_write(STACK_TOP + 0x30, &overlapped_va.to_le_bytes())
        .expect("lpOverlapped");
    let exclusive = kernel32::handle_lock_file_ex(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("LockFileEx");
    assert_eq!(exclusive.return_value, 1);
    assert_eq!(state.process.last_error, 0);

    // Second handle, same range, FAIL_IMMEDIATELY: the conflict is reported.
    write_regs(&mut engine, lock_second, 0x1, 0, 0, STACK_TOP);
    let conflicted = kernel32::handle_lock_file_ex(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("LockFileEx");
    assert_eq!(conflicted.return_value, 0);
    assert_eq!(state.process.last_error, 33, "ERROR_LOCK_VIOLATION");

    // A shared lock on the same range still conflicts with an exclusive one.
    write_regs(&mut engine, lock_second, 0x1, 0, 0, STACK_TOP);
    let shared = kernel32::handle_lock_file_ex(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("LockFileEx");
    assert_eq!(shared.return_value, 0);
    assert_eq!(state.process.last_error, 33);

    // Unlocking a range nobody locked reports ERROR_NOT_LOCKED (158).
    write_regs(&mut engine, lock_second, 0, 0, 0, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x28, &overlapped_va.to_le_bytes())
        .expect("lpOverlapped");
    let not_locked = kernel32::handle_unlock_file_ex(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("UnlockFileEx");
    assert_eq!(not_locked.return_value, 0);
    assert_eq!(state.process.last_error, 158, "ERROR_NOT_LOCKED");

    // The owner releases it, and the range is free again.
    write_regs(&mut engine, lock_first, 0, 0, 0, STACK_TOP);
    let released = kernel32::handle_unlock_file_ex(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("UnlockFileEx");
    assert_eq!(released.return_value, 1);
    assert!(state.file_io.file_locks.is_empty());

    write_regs(&mut engine, lock_second, 0x3, 0, 0, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x30, &overlapped_va.to_le_bytes())
        .expect("lpOverlapped");
    let granted = kernel32::handle_lock_file_ex(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("LockFileEx");
    assert_eq!(granted.return_value, 1);
}

#[test]
fn test_set_file_valid_data_validates_handle() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0xDEAD, 0, 0, 0, STACK_TOP);
    let set_file_valid_data_result = kernel32::handle_set_file_valid_data(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
    )
    .expect("SetFileValidData");
    assert_eq!(set_file_valid_data_result.return_value, 0); // FALSE — invalid handle
    assert_eq!(state.process.last_error, 6);
}

/// CreateFileMappingW on an open handle must register a mapping object; a
/// bogus handle must fail with ERROR_INVALID_HANDLE.
#[test]
fn test_create_file_mapping_w_registers_and_validates() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    // Mount a real host file so CreateFileW can open it with content.
    let host = std::env::temp_dir().join(format!("wie-map-unit-{}.txt", std::process::id()));
    std::fs::write(&host, b"mapped bytes").expect("write host file");
    // Give the test an explicit root so the mount lands under a real bottle
    // rather than the global app-data default.
    let bottle = std::env::temp_dir().join(format!("wie-map-unit-bottle-{}", std::process::id()));
    std::fs::create_dir_all(bottle.join("drive_c")).expect("create bottle");
    state.file_io.bottle_root = Some(bottle.clone());
    state.file_io.volumes = VolumeConfig {
        bottle_root: Some(bottle),
        drive_d_root: None,
    };
    kernel32::mount_host_file(&mut state, r"C:\mapped.txt", &host).expect("mount");

    // CreateFileW(C:\mapped.txt) → a valid open-file handle.
    let name_va = 0x3000;
    write_guest_utf16(&mut engine, name_va, r"C:\mapped.txt");
    write_regs(&mut engine, name_va, 0x8000_0000, 0, 0, STACK_TOP); // GENERIC_READ
    engine
        .mem_write(STACK_TOP + 0x28, &3_u32.to_le_bytes())
        .ok(); // OPEN_EXISTING
    let create_file_result = kernel32::handle_create_file_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateFileW");
    let file_handle = create_file_result.return_value;
    assert_ne!(file_handle, u64::MAX, "valid file handle");

    // CreateFileMappingW(hFile, 0, PAGE_READONLY=2, 0, 0, 0): size 0 → file size.
    write_regs(&mut engine, file_handle, 0, 2, 0, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x28, &0_u64.to_le_bytes())
        .ok(); // dwMaximumSizeLow
    let create_mapping_result = kernel32::handle_create_file_mapping_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateFileMappingW");
    let mapping_handle = create_mapping_result.return_value;
    assert_ne!(mapping_handle, 0, "mapping handle must be non-zero");

    // The mapping object exists in the kernel table and carries the file size.
    let kernel_object = state
        .kernel
        .sync
        .object(mapping_handle)
        .cloned()
        .expect("mapping registered");
    let crate::KernelObject::FileMapping(mapping) = kernel_object else {
        panic!("expected a FileMapping kernel object");
    };
    assert_eq!(mapping.size, 12, "size matches the mounted file's bytes");
    assert_eq!(mapping.guest_path, r"C:\mapped.txt");

    // Bogus source handle → ERROR_INVALID_HANDLE.
    write_regs(&mut engine, 0xDEAD_BEEF, 0, 2, 0, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x28, &0_u64.to_le_bytes())
        .ok();
    let bogus_mapping_result = kernel32::handle_create_file_mapping_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateFileMappingW bogus");
    assert_eq!(bogus_mapping_result.return_value, 0, "bogus handle → NULL");
    assert_eq!(state.process.last_error, 6, "ERROR_INVALID_HANDLE");

    let _cleanup = std::fs::remove_file(&host);
}

/// The full read path: MapViewOfFile must copy the mapped file's bytes into a
/// guest region the guest can read, and UnmapViewOfFile must free it.
#[test]
fn test_map_view_of_file_copies_bytes_into_guest_memory() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    let host = std::env::temp_dir().join(format!("wie-mapview-unit-{}.txt", std::process::id()));
    std::fs::write(&host, b"0123456789ab").expect("write host file");
    let bottle =
        std::env::temp_dir().join(format!("wie-mapview-unit-bottle-{}", std::process::id()));
    std::fs::create_dir_all(bottle.join("drive_c")).expect("create bottle");
    state.file_io.bottle_root = Some(bottle.clone());
    state.file_io.volumes = VolumeConfig {
        bottle_root: Some(bottle),
        drive_d_root: None,
    };
    kernel32::mount_host_file(&mut state, r"C:\mapped.txt", &host).expect("mount");

    // CreateFileW → handle.
    let name_va = 0x3000;
    write_guest_utf16(&mut engine, name_va, r"C:\mapped.txt");
    write_regs(&mut engine, name_va, 0x8000_0000, 0, 0, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x28, &3_u32.to_le_bytes())
        .ok();
    let create_file_result = kernel32::handle_create_file_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateFileW");
    let file_handle = create_file_result.return_value;

    // CreateFileMappingW → mapping handle.
    write_regs(&mut engine, file_handle, 0, 2, 0, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x28, &0_u64.to_le_bytes())
        .ok();
    let create_mapping_result = kernel32::handle_create_file_mapping_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateFileMappingW");
    let mapping_handle = create_mapping_result.return_value;

    // MapViewOfFile(mapping, FILE_MAP_READ=4, offsetHigh=0, offsetLow=0, 0=whole file).
    write_regs(&mut engine, mapping_handle, 4, 0, 0, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x28, &0_u64.to_le_bytes())
        .ok(); // dwNumberOfBytesToMap
    let map_view_result = kernel32::handle_map_view_of_file(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("MapViewOfFile");
    let view_va = map_view_result.return_value;
    assert_ne!(view_va, 0, "view must be a guest VA");

    // The guest reads the mapped file's bytes at view_va.
    let mut read_back = [0_u8; 12];
    engine
        .mem_read(view_va, &mut read_back)
        .expect("read mapped view");
    assert_eq!(
        &read_back, b"0123456789ab",
        "bytes copied into guest memory"
    );
    assert!(
        state.file_io.file_views[&view_va].snapshot.is_none(),
        "a read-only view keeps no second copy"
    );

    // A partial map at an offset reads the tail.
    write_regs(&mut engine, mapping_handle, 4, 0, 4, STACK_TOP); // offset 4
    engine
        .mem_write(STACK_TOP + 0x28, &4_u64.to_le_bytes())
        .ok(); // 4 bytes
    let partial_view_result = kernel32::handle_map_view_of_file(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("MapViewOfFile partial");
    let partial_view_va = partial_view_result.return_value;
    assert_ne!(partial_view_va, 0);
    let mut tail = [0_u8; 4];
    engine
        .mem_read(partial_view_va, &mut tail)
        .expect("read partial view");
    assert_eq!(&tail, b"4567", "offset + length respected");

    // UnmapViewOfFile frees both views.
    write_regs(&mut engine, view_va, 0, 0, 0, STACK_TOP);
    kernel32::handle_unmap_view_of_file(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("UnmapViewOfFile");
    write_regs(&mut engine, partial_view_va, 0, 0, 0, STACK_TOP);
    kernel32::handle_unmap_view_of_file(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("UnmapViewOfFile second");

    // CloseHandle on the mapping removes the kernel object.
    write_regs(&mut engine, mapping_handle, 0, 0, 0, STACK_TOP);
    kernel32::handle_close_handle(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CloseHandle mapping");
    assert!(
        state.kernel.sync.object(mapping_handle).is_none(),
        "CloseHandle removes the mapping object"
    );

    let _cleanup = std::fs::remove_file(&host);
}

/// `MapViewOfFileEx` is `MapViewOfFile` with a base hint WIE cannot honour: the
/// bytes land in the same kind of guest region and the hint is ignored rather
/// than refused.
#[test]
fn test_map_view_of_file_ex_ignores_the_base_hint() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    let host = std::env::temp_dir().join(format!("wie-mapviewex-unit-{}.txt", std::process::id()));
    std::fs::write(&host, b"hint-ignored").expect("write host file");
    let bottle =
        std::env::temp_dir().join(format!("wie-mapviewex-unit-bottle-{}", std::process::id()));
    std::fs::create_dir_all(bottle.join("drive_c")).expect("create bottle");
    state.file_io.bottle_root = Some(bottle.clone());
    state.file_io.volumes = VolumeConfig {
        bottle_root: Some(bottle),
        drive_d_root: None,
    };
    kernel32::mount_host_file(&mut state, r"C:\mappedex.txt", &host).expect("mount");

    let name_va = 0x3000;
    write_guest_utf16(&mut engine, name_va, r"C:\mappedex.txt");
    write_regs(&mut engine, name_va, 0x8000_0000, 0, 0, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x28, &3_u32.to_le_bytes())
        .ok();
    let file_handle = kernel32::handle_create_file_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateFileW")
    .return_value;

    write_regs(&mut engine, file_handle, 0, 2, 0, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x28, &0_u64.to_le_bytes())
        .ok();
    let mapping_handle = kernel32::handle_create_file_mapping_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateFileMappingW")
    .return_value;

    // MapViewOfFileEx(mapping, FILE_MAP_READ=4, 0, 0, 0, address 0x40000000).
    const BASE_HINT: u64 = 0x4000_0000;
    write_regs(&mut engine, mapping_handle, 4, 0, 0, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x28, &0_u64.to_le_bytes())
        .ok(); // dwNumberOfBytesToMap
    engine
        .mem_write(STACK_TOP + 0x30, &BASE_HINT.to_le_bytes())
        .ok(); // lpBaseAddress
    let view_va = kernel32::handle_map_view_of_file_ex(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("MapViewOfFileEx")
    .return_value;
    assert_ne!(view_va, 0, "view must be a guest VA");
    assert_ne!(view_va, BASE_HINT, "the base hint is not honoured");

    let mut read_back = [0_u8; 12];
    engine
        .mem_read(view_va, &mut read_back)
        .expect("read mapped view");
    assert_eq!(
        &read_back, b"hint-ignored",
        "bytes copied into guest memory"
    );

    write_regs(&mut engine, view_va, 0, 0, 0, STACK_TOP);
    kernel32::handle_unmap_view_of_file(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("UnmapViewOfFile");

    let _cleanup = std::fs::remove_file(&host);
}

/// NO `--root` and NO `WIE_ROOT` succeeds — guest `C:\…` maps to the default
/// app-data bottle, which the op creates on demand.
#[test]
fn test_file_op_without_root_creates_and_writes_the_global_bottle() {
    let mut engine = test_engine();
    // `default_winapi_state` uses `VolumeConfig::default()`: no override, so
    // resolution falls back to the global app-data bottle.
    let mut state = default_winapi_state();

    let unique = format!("global-bottle-{}.txt", std::process::id());
    let guest_path = format!(r"C:\wie-global-bottle-e2e\{unique}");
    let name_va = 0x3000;
    write_guest_utf16(&mut engine, name_va, &guest_path);
    // CreateFileW(ptr, GENERIC_WRITE=0x40000000, 0, 0, CREATE_ALWAYS=2, ...).
    write_regs(&mut engine, name_va, 0x4000_0000, 0, 0, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x28, &2_u32.to_le_bytes())
        .ok();
    let create_file_result = kernel32::handle_create_file_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateFileW without a root must not error");
    let file_handle = create_file_result.return_value;
    assert_ne!(
        file_handle,
        u64::MAX,
        "valid file handle via the global bottle"
    );

    // WriteFile(h, buf, 5, &written, 0).
    const DATA: &[u8] = b"GLOBAL";
    engine.mem_write(0x5000, DATA).expect("stage write buffer");
    // CreateFileW's fifth argument sits where WriteFile reads `lpOverlapped`.
    engine
        .mem_write(STACK_TOP + 0x28, &0_u64.to_le_bytes())
        .expect("clear lpOverlapped");
    write_regs(
        &mut engine,
        file_handle,
        0x5000,
        DATA.len() as u64,
        0x6000,
        STACK_TOP,
    );
    let write_file_result = kernel32::handle_write_file(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("WriteFile");
    assert_eq!(write_file_result.return_value, 1, "WriteFile succeeds");
    let mut written_count_bytes = [0_u8; 4];
    engine
        .mem_read(0x6000, &mut written_count_bytes)
        .expect("read written count");
    assert_eq!(u32::from_le_bytes(written_count_bytes), DATA.len() as u32);

    write_regs(&mut engine, file_handle, 0, 0, 0, STACK_TOP);
    kernel32::handle_close_handle(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CloseHandle");

    // The global bottle now exists and holds the written bytes.
    let host = crate::vfs::global_bottle_root()
        .join("drive_c")
        .join("wie-global-bottle-e2e")
        .join(&unique);
    assert!(
        host.is_file(),
        "file must exist under the global bottle: {}",
        host.display()
    );
    assert_eq!(
        std::fs::read(&host).expect("read back"),
        DATA,
        "bytes round-trip through the global bottle"
    );

    let _cleanup = std::fs::remove_file(&host);
}

/// `FILE_FLAG_DELETE_ON_CLOSE` (Microsoft Learn: "deleted immediately after
/// all of its handles are closed"). The CRT opens every `tmpfile()` this way,
/// so a dropped flag leaks one temp file per call — DOOM Retro's bottle held
/// 84 of them, and each run walked a longer `ERROR_FILE_EXISTS` retry chain.
#[test]
fn test_create_file_delete_on_close_unlinks_at_close() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // Production seeds file handles at 0x6700_0001 (state/mod.rs); the bare test
    // state starts at 0, and CloseHandle rejects 0 as an invalid handle.
    state.file_io.next_file_handle = crate::FileHandle::from(0x6700_0001);

    let unique = format!("delete-on-close-{}.tmp", std::process::id());
    let guest_path = format!(r"C:\wie-delete-on-close\{unique}");
    let name_va = 0x3000;
    write_guest_utf16(&mut engine, name_va, &guest_path);
    // CreateFileW(ptr, GENERIC_READ|GENERIC_WRITE|DELETE = 0xC0010000, 0, 0,
    //             CREATE_NEW = 1, FILE_FLAG_DELETE_ON_CLOSE = 0x04000000).
    write_regs(&mut engine, name_va, 0xC001_0000, 0, 0, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x28, &1_u32.to_le_bytes())
        .ok();
    engine
        .mem_write(STACK_TOP + 0x30, &0x0400_0000_u32.to_le_bytes())
        .ok();
    let create_file_result = kernel32::handle_create_file_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateFileW with FILE_FLAG_DELETE_ON_CLOSE");
    let file_handle = create_file_result.return_value;
    assert_ne!(file_handle, u64::MAX, "handle created");
    assert!(
        state
            .file_io
            .open_files
            .get(&file_handle)
            .is_some_and(|f| f.delete_on_close),
        "flag recorded on the open record"
    );

    // Write bytes first: the close resolves the deletion AFTER the write-back,
    // so a wrong ordering would recreate the file it just unlinked.
    const DATA: &[u8] = b"TEMP";
    engine.mem_write(0x5000, DATA).expect("stage write buffer");
    // CreateFileW's fifth argument sits where WriteFile reads `lpOverlapped`.
    engine
        .mem_write(STACK_TOP + 0x28, &0_u64.to_le_bytes())
        .expect("clear lpOverlapped");
    write_regs(
        &mut engine,
        file_handle,
        0x5000,
        DATA.len() as u64,
        0x6000,
        STACK_TOP,
    );
    kernel32::handle_write_file(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("WriteFile");

    let host = crate::vfs::global_bottle_root()
        .join("drive_c")
        .join("wie-delete-on-close")
        .join(&unique);
    assert!(host.is_file(), "file exists while the handle is open");

    write_regs(&mut engine, file_handle, 0, 0, 0, STACK_TOP);
    kernel32::handle_close_handle(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CloseHandle");
    assert!(
        !host.exists(),
        "FILE_FLAG_DELETE_ON_CLOSE must unlink at close: {}",
        host.display()
    );
}

/// libuv's `lstat` (so Node's `realpath`, which walks every component from the
/// drive root) opens directories with `FILE_FLAG_BACKUP_SEMANTICS` and queries
/// the handle. Failing `\\?\C:\` with ERROR_FILE_NOT_FOUND made Electron
/// decide its app could not load and exit 1.
#[test]
fn test_create_file_backup_semantics_opens_a_directory() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.file_io.next_file_handle = crate::FileHandle::from(0x6700_0001);

    let name_va = 0x3000;
    write_guest_utf16(&mut engine, name_va, r"\\?\C:\");
    // CreateFileW(ptr, FILE_READ_ATTRIBUTES = 0x80, share all = 7, 0,
    //             OPEN_EXISTING = 3, FILE_FLAG_BACKUP_SEMANTICS = 0x02000000).
    write_regs(&mut engine, name_va, 0x80, 7, 0, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x28, &3_u32.to_le_bytes())
        .ok();
    engine
        .mem_write(STACK_TOP + 0x30, &0x0200_0000_u32.to_le_bytes())
        .ok();
    let handle = kernel32::handle_create_file_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateFileW on the drive root")
    .return_value;
    assert_ne!(
        handle,
        u64::MAX,
        "the drive root opens as a directory handle"
    );
    let attributes = state
        .file_io
        .open_files
        .get(&handle)
        .map(OpenGuestFile::attributes);
    assert_eq!(attributes, Some(crate::vfs::FILE_ATTRIBUTE_DIRECTORY));
}

/// A guest may seek past the end and read there: `SetFilePointerEx` rejects
/// only a *negative* position, and Windows answers the following read with TRUE
/// and 0 bytes. DOOM Retro walks WAD lumps that way — seek to `position`, read
/// `size`, the last lump's size being `file_size - position` — and the buffered
/// `ReadFile` used to fail it as "slice out of range", which the pump treats as
/// a fatal unsupported API and stops the session.
#[test]
fn test_read_file_past_end_of_file_reads_zero_bytes() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    let host = std::env::temp_dir().join(format!("wie-past-eof-{}.bin", std::process::id()));
    std::fs::write(&host, b"0123456789abcdef").expect("write host file");
    let bottle = std::env::temp_dir().join(format!("wie-past-eof-bottle-{}", std::process::id()));
    std::fs::create_dir_all(bottle.join("drive_c")).expect("create bottle");
    state.file_io.bottle_root = Some(bottle.clone());
    state.file_io.volumes = VolumeConfig {
        bottle_root: Some(bottle),
        drive_d_root: None,
    };
    kernel32::mount_host_file(&mut state, r"C:\past-eof.bin", &host).expect("mount");

    let name_va = 0x3000;
    write_guest_utf16(&mut engine, name_va, r"C:\past-eof.bin");
    write_regs(&mut engine, name_va, 0x8000_0000, 0, 0, STACK_TOP); // GENERIC_READ
    engine
        .mem_write(STACK_TOP + 0x28, &3_u32.to_le_bytes())
        .ok(); // OPEN_EXISTING
    let create_file_result = kernel32::handle_create_file_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateFileW");
    let file_handle = create_file_result.return_value;
    assert_ne!(file_handle, u64::MAX, "valid file handle");

    // SetFilePointerEx(hFile, 32, NULL, FILE_BEGIN): 16 bytes past a 16-byte file.
    write_regs(&mut engine, file_handle, 32, 0, 0, STACK_TOP);
    let set_file_pointer_result = kernel32::handle_set_file_pointer_ex(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("SetFilePointerEx");
    assert_eq!(
        set_file_pointer_result.return_value, 1,
        "a seek past EOF is legal"
    );

    const BUF_VA: u64 = 0x5000;
    const GOT_VA: u64 = 0x6000;
    write_regs(&mut engine, file_handle, BUF_VA, 8, GOT_VA, STACK_TOP);
    // lpOverlapped = NULL: the slot still holds CreateFileW's disposition.
    engine
        .mem_write(STACK_TOP + 0x28, &0_u64.to_le_bytes())
        .ok();
    let read_file_result = kernel32::handle_read_file(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("ReadFile past EOF is not an error");
    assert_eq!(
        read_file_result.return_value, 1,
        "ReadFile reports success at EOF"
    );
    let mut bytes_read_bytes = [0_u8; 4];
    engine
        .mem_read(GOT_VA, &mut bytes_read_bytes)
        .expect("read bytes-read");
    assert_eq!(
        u32::from_le_bytes(bytes_read_bytes),
        0,
        "zero bytes read past the end"
    );
    assert_eq!(state.process.last_error, 0, "no error past the end");

    drop(std::fs::remove_file(&host));
}

/// A synchronous handle read with an `OVERLAPPED` reads at its offset, not at
/// the file pointer. libuv restores the pointer after each positional read, so
/// ignoring the offset re-read the head of `package.json` forever.
#[test]
fn test_read_file_with_overlapped_reads_at_its_offset() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    let host = std::env::temp_dir().join(format!("wie-ovl-read-{}.bin", std::process::id()));
    std::fs::write(&host, b"0123456789abcdef").expect("write host file");
    let bottle = std::env::temp_dir().join(format!("wie-ovl-read-bottle-{}", std::process::id()));
    std::fs::create_dir_all(bottle.join("drive_c")).expect("create bottle");
    state.file_io.bottle_root = Some(bottle.clone());
    state.file_io.volumes = VolumeConfig {
        bottle_root: Some(bottle),
        drive_d_root: None,
    };
    kernel32::mount_host_file(&mut state, r"C:\ovl-read.bin", &host).expect("mount");

    let name_va = 0x3000;
    write_guest_utf16(&mut engine, name_va, r"C:\ovl-read.bin");
    write_regs(&mut engine, name_va, 0x8000_0000, 0, 0, STACK_TOP); // GENERIC_READ
    engine
        .mem_write(STACK_TOP + 0x28, &3_u32.to_le_bytes())
        .ok(); // OPEN_EXISTING
    let file_handle = kernel32::handle_create_file_w(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("CreateFileW")
    .return_value;
    assert_ne!(file_handle, u64::MAX, "valid file handle");

    const BUF_VA: u64 = 0x5000;
    const GOT_VA: u64 = 0x6000;
    const OVL_VA: u64 = 0x7000;
    // OVERLAPPED { Internal, InternalHigh, Offset = 10, OffsetHigh = 0, hEvent }.
    engine
        .mem_write(OVL_VA, &[0_u8; 32])
        .expect("zero OVERLAPPED");
    engine
        .mem_write(OVL_VA + 16, &10_u32.to_le_bytes())
        .expect("OVERLAPPED.Offset");
    write_regs(&mut engine, file_handle, BUF_VA, 4, GOT_VA, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x28, &OVL_VA.to_le_bytes())
        .expect("lpOverlapped");
    let result = kernel32::handle_read_file(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("ReadFile");
    assert_eq!(result.return_value, 1);
    let mut got = [0_u8; 4];
    engine.mem_read(BUF_VA, &mut got).expect("read buffer");
    assert_eq!(&got, b"abcd", "read starts at OVERLAPPED.Offset");

    drop(std::fs::remove_file(&host));
}

/// Dispatch one fixed-dir handler (`GetWindowsDirectory*`, `GetSystemDirectory*`,
/// `GetTempPath*`) and return its return value.
fn dispatch_fixed_dir_handler(engine: &mut IcedCpu, state: &mut WinApiState, name: &str) -> u64 {
    let handler_result = {
        let mut ctx = HandlerContext::new(engine, default_env(), state);
        match name {
            "GetWindowsDirectoryW" => kernel32::handle_get_windows_directory_w(&mut ctx),
            "GetWindowsDirectoryA" => kernel32::handle_get_windows_directory_a(&mut ctx),
            "GetSystemDirectoryW" => kernel32::handle_get_system_directory_w(&mut ctx),
            "GetSystemDirectoryA" => kernel32::handle_get_system_directory_a(&mut ctx),
            "GetTempPathW" => kernel32::handle_get_temp_path_w(&mut ctx),
            "GetTempPathA" => kernel32::handle_get_temp_path_a(&mut ctx),
            other => panic!("unknown fixed-dir handler {other}"),
        }
    }
    .expect("fixed-dir handler must dispatch");
    handler_result.return_value
}

/// The path-returning kernel32 handlers must point INTO the seeded default
/// skeleton: after a temp-root bottle is seeded, every returned directory
/// exists on the host under `{root}/drive_c/…`.
#[test]
fn test_windows_system_and_temp_dir_handlers_return_seeded_paths() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // Seed a fresh temp-root bottle so the fixed dirs exist on the host.
    let root = std::env::temp_dir().join(format!("wie-fixed-dirs-{}", std::process::id()));
    let _unused = std::fs::remove_dir_all(&root);
    crate::vfs::seed_default_skeleton(&root).expect("seed skeleton");
    state.file_io.volumes = VolumeConfig {
        bottle_root: Some(root.clone()),
        drive_d_root: None,
    };

    // GetTempPath* appends a trailing backslash (Microsoft Learn).
    let cases: &[(&str, u64, &str)] = &[
        ("GetWindowsDirectoryW", 0x6000, r"C:\Windows"),
        ("GetWindowsDirectoryA", 0x6100, r"C:\Windows"),
        ("GetSystemDirectoryW", 0x6200, r"C:\Windows\System32"),
        ("GetSystemDirectoryA", 0x6300, r"C:\Windows\System32"),
        ("GetTempPathW", 0x6400, r"C:\Users\WIE\AppData\Local\Temp\"),
        ("GetTempPathA", 0x6500, r"C:\Users\WIE\AppData\Local\Temp\"),
    ];
    for &(name, buf_va, expected) in cases {
        // GetTempPath* takes (nBufferLength, lpBuffer); the directory getters
        // take (lpBuffer, uSize) — the opposite argument order.
        if name.starts_with("GetTempPath") {
            write_regs(&mut engine, 260, buf_va, 0, 0, STACK_TOP);
        } else {
            write_regs(&mut engine, buf_va, 260, 0, 0, STACK_TOP);
        }
        let returned_length = dispatch_fixed_dir_handler(&mut engine, &mut state, name);
        assert!(returned_length > 0, "{name} must return a length");
        let returned_path = if name.ends_with('W') {
            read_guest_utf16_raw(&mut engine, buf_va, 260)
        } else {
            read_guest_ansi_raw(&mut engine, buf_va, 260)
        };
        assert_eq!(returned_path, expected, "{name} must return the seeded dir");
        // The returned path maps into the seeded skeleton and exists on disk.
        let mapped_path = crate::vfs::guest_path_to_host(
            &state.file_io.volumes,
            returned_path.trim_end_matches('\\'),
        )
        .unwrap_or_else(|| panic!("{name}: returned path must map into the bottle"));
        assert!(
            mapped_path.host.is_dir(),
            "{name}: {} must exist on the host",
            mapped_path.host.display()
        );
    }
    let _unused = std::fs::remove_dir_all(&root);
}

// --- CreateProcess process-wait surface (GetExitCodeProcess / OpenProcess) ---

#[test]
fn get_exit_code_process_reports_still_active_then_code() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let (handle, process_object) = state.kernel.sync.register_process(0x2000);
    let out_va = 0x5000_u64;

    // Running child → TRUE + STILL_ACTIVE.
    write_regs(&mut engine, handle, out_va, 0, 0, STACK_TOP);
    kernel32::handle_get_exit_code_process(&mut HandlerContext::new(
        &mut engine,
        default_env(),
        &mut state,
    ))
    .expect("get exit code while running");
    assert_eq!(engine.read_rax().expect("rax"), 1, "returns TRUE");
    let mut exit_code_bytes = [0_u8; 4];
    engine
        .mem_read(out_va, &mut exit_code_bytes)
        .expect("read exit code");
    assert_eq!(
        u32::from_le_bytes(exit_code_bytes),
        crate::STILL_ACTIVE,
        "STILL_ACTIVE while the child runs"
    );

    // Finished child → the stored exit code.
    process_object.finish(42);
    write_regs(&mut engine, handle, out_va, 0, 0, STACK_TOP);
    kernel32::handle_get_exit_code_process(&mut HandlerContext::new(
        &mut engine,
        default_env(),
        &mut state,
    ))
    .expect("get exit code after finish");
    engine
        .mem_read(out_va, &mut exit_code_bytes)
        .expect("read exit code 2");
    assert_eq!(
        u32::from_le_bytes(exit_code_bytes),
        42,
        "the stored exit code"
    );

    // Unknown handle → FALSE + ERROR_INVALID_HANDLE (6).
    write_regs(&mut engine, 0xdead_beef, out_va, 0, 0, STACK_TOP);
    kernel32::handle_get_exit_code_process(&mut HandlerContext::new(
        &mut engine,
        default_env(),
        &mut state,
    ))
    .expect("get exit code invalid handle");
    assert_eq!(engine.read_rax().expect("rax"), 0, "invalid handle → FALSE");
    assert_eq!(state.process.last_error, 6, "ERROR_INVALID_HANDLE");
}

#[test]
fn get_exit_code_process_pseudohandle_always_still_active() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let out_va = 0x5000_u64;

    write_regs(&mut engine, u64::MAX, out_va, 0, 0, STACK_TOP);
    kernel32::handle_get_exit_code_process(&mut HandlerContext::new(
        &mut engine,
        default_env(),
        &mut state,
    ))
    .expect("get exit code pseudohandle");
    let mut exit_code_bytes = [0_u8; 4];
    engine
        .mem_read(out_va, &mut exit_code_bytes)
        .expect("read exit code");
    assert_eq!(
        u32::from_le_bytes(exit_code_bytes),
        crate::STILL_ACTIVE,
        "the (HANDLE)-1 pseudohandle is always STILL_ACTIVE"
    );
}

#[test]
fn open_process_resolves_pid_map_pseudohandle_and_unknown() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let pid = 0x2000_u32;
    let (handle, _) = state.kernel.sync.register_process(pid);

    // OpenProcess on a child's pid returns a handle of the OPENER's own to the
    // same process object: closing it must not destroy the creator's handle.
    write_regs(&mut engine, 0x1f0fff, 0, u64::from(pid), 0, STACK_TOP);
    kernel32::handle_open_process(&mut HandlerContext::new(
        &mut engine,
        default_env(),
        &mut state,
    ))
    .expect("open process known pid");
    let opened = engine.read_rax().expect("rax");
    assert_ne!(opened, handle, "the opener gets its own handle value");
    assert_eq!(
        state.kernel.sync.process_by_handle(opened).map(|p| p.pid),
        Some(pid),
        "the opened handle names the same child process"
    );
    assert!(
        state.kernel.sync.process_by_handle(handle).is_some(),
        "the creator's handle survives the open"
    );

    // Unknown pid → NULL + ERROR_INVALID_PARAMETER (87).
    write_regs(&mut engine, 0x1f0fff, 0, u64::from(pid + 1), 0, STACK_TOP);
    kernel32::handle_open_process(&mut HandlerContext::new(
        &mut engine,
        default_env(),
        &mut state,
    ))
    .expect("open process unknown pid");
    assert_eq!(engine.read_rax().expect("rax"), 0, "unknown pid → NULL");
    assert_eq!(state.process.last_error, 87, "ERROR_INVALID_PARAMETER");

    // The current process's own pid → a real handle naming this process, not
    // the (HANDLE)-1 pseudohandle: Crashpad passes it to its handler on the
    // command line, where -1 is rejected as INVALID_HANDLE_VALUE.
    write_regs(&mut engine, 0x1f0fff, 0, 0x1234, 0, STACK_TOP);
    kernel32::handle_open_process(&mut HandlerContext::new(
        &mut engine,
        default_env(),
        &mut state,
    ))
    .expect("open process self pid");
    let own = engine.read_rax().expect("rax");
    assert_ne!(own, u64::MAX, "a real handle, not the pseudohandle");
    assert_eq!(
        state.kernel.sync.process_by_handle(own).map(|p| p.pid),
        Some(0x1234),
        "the handle names this process"
    );
}

/// A failed MultiByteToWideChar (output buffer too small) returns 0 and
/// publishes `ERROR_INSUFFICIENT_BUFFER` — the pump's fast-sync tail writes it
/// to the guest TEB so a following GetLastError stub observes it.
#[test]
fn multi_byte_to_wide_char_insufficient_buffer_sets_last_error() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let input_va = 0x6000_u64;
    let output_va = 0x7000_u64;
    write_guest_ansi(&mut engine, input_va, "hello");
    state.process.last_error = 0;

    // cbMultiByte = 5 (no NUL), cchWideChar = 2 — too small for 5 units.
    write_regs(&mut engine, 0, 0, input_va, 5, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x28, &output_va.to_le_bytes())
        .expect("write lpWideCharStr");
    engine
        .mem_write(STACK_TOP + 0x30, &2_u64.to_le_bytes())
        .expect("write cchWideChar");
    let wide_char_result = kernel32::handle_multi_byte_to_wide_char(&mut HandlerContext::new(
        &mut engine,
        default_env(),
        &mut state,
    ))
    .expect("MultiByteToWideChar fails cleanly");
    assert_eq!(
        wide_char_result.return_value, 0,
        "too-small buffer must fail"
    );
    assert_eq!(state.process.last_error, 122, "ERROR_INSUFFICIENT_BUFFER");
}

/// A successful MultiByteToWideChar writes the wide units and must not leave
/// `ERROR_INSUFFICIENT_BUFFER` behind.
#[test]
fn multi_byte_to_wide_char_success_writes_units() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let input_va = 0x6000_u64;
    let output_va = 0x7000_u64;
    write_guest_ansi(&mut engine, input_va, "hello");
    engine
        .mem_write(output_va, &[0_u8; 16])
        .expect("zero the output buffer");
    state.process.last_error = 0;

    write_regs(&mut engine, 0, 0, input_va, 5, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x28, &output_va.to_le_bytes())
        .expect("write lpWideCharStr");
    engine
        .mem_write(STACK_TOP + 0x30, &5_u64.to_le_bytes())
        .expect("write cchWideChar");
    let wide_char_result = kernel32::handle_multi_byte_to_wide_char(&mut HandlerContext::new(
        &mut engine,
        default_env(),
        &mut state,
    ))
    .expect("MultiByteToWideChar succeeds");
    assert_eq!(wide_char_result.return_value, 5, "5 units written");
    assert_eq!(
        read_guest_utf16_raw(&mut engine, output_va, 8),
        "hello",
        "guest buffer holds the widened text"
    );
    assert_eq!(
        state.process.last_error, 0,
        "success must not publish ERROR_INSUFFICIENT_BUFFER"
    );
}

/// The size query (NULL output, zero length) returns the required unit count
/// without touching last error — Windows treats it as a success.
#[test]
fn multi_byte_to_wide_char_size_query_keeps_last_error() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let input_va = 0x6000_u64;
    write_guest_ansi(&mut engine, input_va, "hello");
    state.process.last_error = 99; // pre-existing error, not this API's business

    write_regs(&mut engine, 0, 0, input_va, 5, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x28, &0_u64.to_le_bytes())
        .expect("write lpWideCharStr (NULL)");
    engine
        .mem_write(STACK_TOP + 0x30, &0_u64.to_le_bytes())
        .expect("write cchWideChar (0)");
    let wide_char_result = kernel32::handle_multi_byte_to_wide_char(&mut HandlerContext::new(
        &mut engine,
        default_env(),
        &mut state,
    ))
    .expect("MultiByteToWideChar size query");
    assert_eq!(
        wide_char_result.return_value, 5,
        "size query returns the required unit count"
    );
    assert_eq!(
        state.process.last_error, 99,
        "size query must not clobber last error"
    );
}

/// A handle opened with `FILE_APPEND_DATA` alone writes at the end of the file
/// whatever its pointer says, and an `OVERLAPPED` offset of all ones means the
/// same. Node's `fs.appendFile` opens this way; honouring the pointer made
/// every append overwrite the start of the file.
#[test]
fn test_write_file_appends() {
    const FILE_WRITE_DATA: u64 = 0x2;
    const FILE_APPEND_DATA: u64 = 0x4;
    const OVERLAPPED_VA: u64 = 0x7000;
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.file_io.next_file_handle = crate::FileHandle::from(0x6700_0001);
    let unique = format!("append-{}.txt", std::process::id());
    write_guest_utf16(&mut engine, 0x3000, &format!(r"C:\wie-append\{unique}"));
    engine
        .mem_write(OVERLAPPED_VA, &[0xFF; 32])
        .expect("OVERLAPPED");

    for (access, overlapped, data) in [
        (FILE_APPEND_DATA, 0, b"one"),
        (FILE_APPEND_DATA, 0, b"two"),
        (FILE_WRITE_DATA, OVERLAPPED_VA, b"end"),
    ] {
        // OPEN_ALWAYS = 4.
        write_regs(&mut engine, 0x3000, access, 0, 0, STACK_TOP);
        engine
            .mem_write(STACK_TOP + 0x28, &4_u64.to_le_bytes())
            .expect("disposition");
        engine
            .mem_write(STACK_TOP + 0x30, &0_u64.to_le_bytes())
            .expect("flags");
        let handle = kernel32::handle_create_file_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("CreateFileW")
        .return_value;
        engine.mem_write(0x5000, data).expect("data");
        write_regs(&mut engine, handle, 0x5000, 3, 0x6000, STACK_TOP);
        engine
            .mem_write(STACK_TOP + 0x28, &overlapped.to_le_bytes())
            .expect("lpOverlapped");
        kernel32::handle_write_file(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("WriteFile");
        write_regs(&mut engine, handle, 0, 0, 0, STACK_TOP);
        kernel32::handle_close_handle(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("CloseHandle");
    }

    let host = crate::vfs::global_bottle_root()
        .join("drive_c")
        .join("wie-append")
        .join(&unique);
    let written = std::fs::read(&host).expect("read back");
    let _cleanup = std::fs::remove_file(&host);
    assert_eq!(written, b"onetwoend");
}
