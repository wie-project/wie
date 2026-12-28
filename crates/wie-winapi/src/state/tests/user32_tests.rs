//! User32 tests: keyboard state, system colors, the message loop (PeekMessage / GetMessage), and GetWindowTextLength.
use super::*;

// --- User32 ---

#[test]
fn test_get_async_key_state_default() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // VK_RETURN = 0x0D, keyboard_state starts all zero.
    write_regs(&mut engine, 0x0D, 0, 0, 0, 0);
    assert_return_value!(
        user32::handle_get_async_key_state(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
}

#[test]
fn test_get_async_key_state_down() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // VK_RETURN high bit set — index is a compile-time constant in bounds.
    state.window_state().keyboard_state.set(0x0D, 0x80);
    write_regs(&mut engine, 0x0D, 0, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_get_async_key_state(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0x8001
    );
}

/// GetCursorPos with no host push yet reports the legacy (0, 0) and TRUE.
/// POINT is 8 bytes, x @0, y @4 (see `guest_layout::WinPoint`).
#[test]
fn test_get_cursor_pos_default_without_host_push() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let point_va = 0x4000_u64;
    write_regs(&mut engine, point_va, 0, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_get_cursor_pos(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
    let read_i32 = |engine: &mut IcedCpu, addr: u64| -> i32 {
        let mut bytes = [0_u8; 4];
        engine.mem_read(addr, &mut bytes).expect("read POINT i32");
        i32::from_le_bytes(bytes)
    };
    assert_eq!(read_i32(&mut engine, point_va), 0, "POINT.x fallback");
    assert_eq!(read_i32(&mut engine, point_va + 4), 0, "POINT.y fallback");
}

/// GetCursorPos returns the host-pushed mirror position. Level-triggered:
/// two consecutive calls report the same position (no drain).
#[test]
fn test_get_cursor_pos_returns_mirrored_position() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.present().channel.push_cursor_pos(321, 234);
    let point_va = 0x4000_u64;
    let read_i32 = |engine: &mut IcedCpu, addr: u64| -> i32 {
        let mut bytes = [0_u8; 4];
        engine.mem_read(addr, &mut bytes).expect("read POINT i32");
        i32::from_le_bytes(bytes)
    };
    for _ in 0..2 {
        write_regs(&mut engine, point_va, 0, 0, 0, STACK_TOP);
        assert_return_value!(
            user32::handle_get_cursor_pos(&mut HandlerContext::new(
                &mut engine,
                test_environment(),
                &mut state
            )),
            1
        );
        assert_eq!(read_i32(&mut engine, point_va), 321, "POINT.x mirrors host");
        assert_eq!(
            read_i32(&mut engine, point_va + 4),
            234,
            "POINT.y mirrors host"
        );
    }
}

/// A NULL out-pointer still returns TRUE (the tolerant write-skip).
#[test]
fn test_get_cursor_pos_null_pointer_returns_true() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0, 0, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_get_cursor_pos(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
}

/// `SetCursor(NULL)` is the documented hide — SDL2's way of hiding the
/// pointer — and the presenter-side mirror must carry that answer. It returns
/// the PREVIOUS handle (NULL before the first call) and `GetCursor` reads the
/// new one back.
#[test]
fn test_set_cursor_null_hides_and_returns_previous() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    write_regs(&mut engine, 0, 0, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_set_cursor(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
    assert!(state.cursor_hidden(), "SetCursor(NULL) asks for no pointer");
    assert!(
        state.present().channel.cursor_hidden(),
        "the presenter mirror carries the hide"
    );

    write_regs(&mut engine, 0x6600_0004, 0, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_set_cursor(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
    assert!(
        !state.cursor_hidden(),
        "a real cursor shows the pointer again"
    );
    assert!(
        !state.present().channel.cursor_hidden(),
        "the mirror follows the restore"
    );

    write_regs(&mut engine, 0, 0, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_get_cursor(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0x6600_0004
    );
    // Hiding again reports the restored handle as the previous one, and the
    // thread's current cursor reads back as NULL.
    write_regs(&mut engine, 0, 0, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_set_cursor(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0x6600_0004
    );
    assert_return_value!(
        user32::handle_get_cursor(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
}

/// The four cursor APIs an SDL2 guest imports must resolve from the import
/// name to a handler (names.rs → dense id → arm) — a handler body that no
/// import can reach would leave `SetCursor(NULL)` landing nowhere, which is
/// exactly how this guest's hide went missing.
#[test]
fn test_cursor_apis_resolve_through_the_dispatch_table() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let dispatch = |engine: &mut IcedCpu, state: &mut WinApiState, name: &str| -> u64 {
        let id = crate::resolve_winapi_id("user32.dll", name)
            .unwrap_or_else(|| panic!("user32!{name} must resolve to a WinApiId"));
        crate::dispatch_winapi_id(&mut HandlerContext::new(engine, default_env(), state), id)
            .expect("dispatch")
            .return_value
    };

    // SDL2 hides with SetCursor(NULL) and restores with SetCursor(cursor).
    write_regs(&mut engine, 0, 0, 0, 0, STACK_TOP);
    assert_eq!(dispatch(&mut engine, &mut state, "SetCursor"), 0);
    assert!(state.cursor_hidden());
    write_regs(&mut engine, 0x6600_0006, 0, 0, 0, STACK_TOP);
    assert_eq!(dispatch(&mut engine, &mut state, "SetCursor"), 0);
    assert!(!state.cursor_hidden());

    assert_eq!(dispatch(&mut engine, &mut state, "GetCursor"), 0x6600_0006);

    write_regs(&mut engine, 0, 0, 0, 0, STACK_TOP);
    assert_eq!(
        dispatch(&mut engine, &mut state, "ShowCursor"),
        0xFFFF_FFFF,
        "ShowCursor(FALSE) returns the new count"
    );

    write_regs(&mut engine, 0, 0, 0, 0, STACK_TOP);
    assert_eq!(dispatch(&mut engine, &mut state, "ClipCursor"), 1);
    assert_eq!(
        state.window_state().clip_cursor_rect,
        None,
        "ClipCursor(NULL) clears the clip"
    );
}

/// `GWL_STYLE` (-16) as the zero-extended `u64` a Win64 `Set/GetWindowLongPtr`
/// index register carries it (MSVC emits `mov edx, -16`).
const GWL_STYLE_RAW: u64 = 0xFFFF_FFF0;

/// A guest window: `WS_OVERLAPPEDWINDOW | WS_VISIBLE` — captioned, resizable.
const WS_OVERLAPPEDWINDOW_VISIBLE: u32 = 0x10CF_0000;

/// A borderless fullscreen guest window, the shape SDL creates for a
/// `SDL_WINDOW_BORDERLESS` fullscreen window:
/// `WS_CLIPSIBLINGS|WS_CLIPCHILDREN|WS_POPUP|WS_VISIBLE` — no caption, no
/// thick frame, which is exactly what the host must mirror.
const WS_POPUP_VISIBLE: u32 = 0x9600_0000;

/// The style fields answer from the window record: `GetWindowLongPtr(hwnd,
/// GWL_STYLE)` reports the style the window was CREATED with (not a slot that
/// starts at zero), a write returns the previous style and updates the record,
/// and the presenter mirror carries the new bits so the host can re-decorate.
#[test]
fn test_window_style_round_trips_and_reaches_the_mirror() {
    const HWND: u64 = 0x0000_0000_0001_0002;
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.window_state().windows.push(WindowRecord {
        handle: crate::handles::Hwnd::from(HWND),
        style: WS_OVERLAPPEDWINDOW_VISIBLE,
        ..Default::default()
    });

    // Read: the created style, not 0.
    write_regs(&mut engine, HWND, GWL_STYLE_RAW, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_get_window_long_ptr_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        u64::from(WS_OVERLAPPEDWINDOW_VISIBLE)
    );

    // Write: previous style back, record updated, mirror republished.
    write_regs(
        &mut engine,
        HWND,
        GWL_STYLE_RAW,
        u64::from(WS_POPUP_VISIBLE),
        0,
        STACK_TOP,
    );
    assert_return_value!(
        user32::handle_set_window_long_ptr_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        u64::from(WS_OVERLAPPEDWINDOW_VISIBLE)
    );
    let record_style = state
        .window_state()
        .windows
        .iter()
        .find(|window| window.handle == crate::handles::Hwnd::from(HWND))
        .map(|window| window.style);
    assert_eq!(
        record_style,
        Some(WS_POPUP_VISIBLE),
        "the style write lands on the window record"
    );
    let mirrored = state.present().channel.mirror_windows(|windows| {
        windows
            .iter()
            .find(|window| window.handle == crate::handles::Hwnd::from(HWND))
            .map(|window| window.style)
    });
    assert_eq!(
        mirrored,
        Some(Some(WS_POPUP_VISIBLE)),
        "the presenter mirror carries the new style bits"
    );

    // And a read after the write reports the new value.
    write_regs(&mut engine, HWND, GWL_STYLE_RAW, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_get_window_long_ptr_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        u64::from(WS_POPUP_VISIBLE)
    );
}

/// `SetWindowLongW(hwnd, GWL_STYLE, …)` is the call a Win32 caller actually
/// makes for a style (the value is not a pointer), and it must land on the
/// record too: returning 0 while storing nothing is how a guest's borderless
/// switch used to disappear.
#[test]
fn test_set_window_long_w_writes_the_style() {
    const HWND: u64 = 0x0000_0000_0001_0003;
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.window_state().windows.push(WindowRecord {
        handle: crate::handles::Hwnd::from(HWND),
        style: WS_OVERLAPPEDWINDOW_VISIBLE,
        ..Default::default()
    });

    write_regs(
        &mut engine,
        HWND,
        GWL_STYLE_RAW,
        u64::from(WS_POPUP_VISIBLE),
        0,
        STACK_TOP,
    );
    assert_return_value!(
        user32::handle_set_window_long_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        u64::from(WS_OVERLAPPEDWINDOW_VISIBLE)
    );
    let style = state
        .window_state()
        .windows
        .iter()
        .find(|window| window.handle == crate::handles::Hwnd::from(HWND))
        .map(|window| window.style);
    assert_eq!(
        style,
        Some(WS_POPUP_VISIBLE),
        "SetWindowLongW writes the style field the host mirrors"
    );
}

/// The host's frame decision comes from those bits: a `WS_POPUP` window has no
/// caption and no resize border, `WS_OVERLAPPEDWINDOW` has both, and a
/// caption-without-thick-frame window is a fixed-size dialog.
#[test]
fn test_frame_style_reads_caption_and_thick_frame() {
    let popup = crate::user32::FrameStyle::from_guest_style(WS_POPUP_VISIBLE);
    assert!(!popup.decorated, "WS_POPUP has no WS_CAPTION");
    assert!(!popup.resizable, "WS_POPUP has no WS_THICKFRAME");

    let overlapped = crate::user32::FrameStyle::from_guest_style(WS_OVERLAPPEDWINDOW_VISIBLE);
    assert!(overlapped.decorated);
    assert!(overlapped.resizable);

    // WS_CAPTION (0x00C0_0000) without WS_THICKFRAME (0x0004_0000): a dialog.
    let dialog = crate::user32::FrameStyle::from_guest_style(0x10C8_0000);
    assert!(dialog.decorated);
    assert!(!dialog.resizable);
}

/// A guest that never calls `SetCursor` must NOT read as "hidden": `None`
/// (never selected) is not `Some(NULL)` (asked for no cursor), and the
/// pointer shows until the guest says otherwise.
#[test]
fn test_cursor_is_visible_before_any_set_cursor() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    assert!(!state.cursor_hidden(), "nothing selected yet");
    assert!(
        !state.present().channel.cursor_hidden(),
        "the mirror defaults to visible"
    );
    write_regs(&mut engine, 0, 0, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_get_cursor(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
}

/// `ShowCursor` returns the new display count (INT in EAX) and the pointer is
/// displayed while the count is `>= 0`; the count is per-thread, like the
/// cursor it gates.
#[test]
fn test_show_cursor_counts_and_hides_below_zero() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    write_regs(&mut engine, 0, 0, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_show_cursor(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0xFFFF_FFFF
    );
    assert!(state.cursor_hidden(), "-1 hides the pointer");
    assert!(state.present().channel.cursor_hidden());

    write_regs(&mut engine, 1, 0, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_show_cursor(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
    assert!(!state.cursor_hidden(), "count 0 shows the pointer");
}

/// The cursor is per-thread (`SetCursor` sets it "for the current thread"), so
/// a worker's hide must not become the primary's cursor — while the composed
/// host answer still reports the hide, because the pointer is one system
/// object.
#[test]
fn test_set_cursor_is_per_thread_but_the_host_projection_is_not() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let primary_tid = state.kernel.threads.current_tid();
    let worker = state.kernel.threads.alloc_worker();

    state.kernel.threads.activate(worker);
    write_regs(&mut engine, 0, 0, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_set_cursor(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
    state.kernel.threads.save_active();

    // The worker's own slot holds the hide...
    state.kernel.threads.activate(worker);
    assert_eq!(state.kernel.threads.active.cursor, Some(0));
    assert!(state.cursor_hidden(), "some thread wants no pointer");

    // ...and the primary's slot is untouched.
    state.kernel.threads.activate(primary_tid);
    assert_eq!(
        state.kernel.threads.active.cursor, None,
        "the primary never selected a cursor"
    );
    assert_return_value!(
        user32::handle_get_cursor(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
}

/// `ClipCursor` records the rect and `ClipCursor(NULL)` releases it, so
/// `GetClipCursor` answers the guest's own clip instead of always claiming the
/// whole screen.
#[test]
fn test_clip_cursor_round_trips_through_get_clip_cursor() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let display = state.display;
    let read_rect = |engine: &mut IcedCpu, addr: u64| -> (i32, i32, i32, i32) {
        let read_i32 = |engine: &mut IcedCpu, addr: u64| -> i32 {
            let mut bytes = [0_u8; 4];
            engine.mem_read(addr, &mut bytes).expect("read RECT i32");
            i32::from_le_bytes(bytes)
        };
        (
            read_i32(engine, addr),
            read_i32(engine, addr + 4),
            read_i32(engine, addr + 8),
            read_i32(engine, addr + 12),
        )
    };

    // No clip yet: the whole display, as before.
    let rect_va = 0x4000_u64;
    write_regs(&mut engine, rect_va, 0, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_get_clip_cursor(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
    assert_eq!(
        read_rect(&mut engine, rect_va),
        (0, 0, display.width, display.height),
        "an unclipped cursor reports the full screen"
    );

    // Set a rect (LEFT/TOP/RIGHT/BOTTOM at +0/+4/+8/+12), then read it back.
    let clip_va = 0x4010_u64;
    for (offset, value) in [10_i32, 20, 300, 400].into_iter().enumerate() {
        #[allow(clippy::as_conversions)]
        let field_va = clip_va + (offset as u64 * 4);
        engine
            .mem_write(field_va, &value.to_le_bytes())
            .expect("write RECT");
    }
    write_regs(&mut engine, clip_va, 0, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_clip_cursor(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
    write_regs(&mut engine, rect_va, 0, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_get_clip_cursor(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
    assert_eq!(
        read_rect(&mut engine, rect_va),
        (10, 20, 300, 400),
        "GetClipCursor reports the recorded clip"
    );

    // NULL releases it.
    write_regs(&mut engine, 0, 0, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_clip_cursor(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
    write_regs(&mut engine, rect_va, 0, 0, 0, STACK_TOP);
    user32::handle_get_clip_cursor(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("GetClipCursor");
    assert_eq!(
        read_rect(&mut engine, rect_va),
        (0, 0, display.width, display.height),
        "ClipCursor(NULL) restores the full screen"
    );
}

/// EnumDisplaySettingsA mirrors EnumDisplaySettingsW: mode 0 (and
/// ENUM_CURRENT_SETTINGS) fills a single 1920×1080@60, 32-bpp DEVMODEA and
/// returns TRUE; any other mode is exhausted (FALSE).
#[test]
fn test_enum_display_settings_a_returns_a_single_default_mode() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    // mode 0 at buffer 0x4000 (device string is ignored).
    write_regs(&mut engine, 0, 0, 0x4000, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_enum_display_settings_a(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
    let read_u32 = |engine: &mut IcedCpu, addr: u64| -> u32 {
        let mut bytes = [0_u8; 4];
        engine.mem_read(addr, &mut bytes).expect("read DEVMODE u32");
        u32::from_le_bytes(bytes)
    };
    let read_u16 = |engine: &mut IcedCpu, addr: u64| -> u16 {
        let mut bytes = [0_u8; 2];
        engine.mem_read(addr, &mut bytes).expect("read DEVMODE u16");
        u16::from_le_bytes(bytes)
    };
    // Win64 DEVMODEA: CHAR name fields make every post-name offset 0x20 less
    // than DEVMODEW (dmSize @0x24 = 156, bits @0x68, width @0x6C, height @0x70,
    // frequency @0x78).
    assert_eq!(read_u16(&mut engine, 0x4024), 156, "dmSize");
    assert_eq!(read_u32(&mut engine, 0x4068), 32, "dmBitsPerPel");
    assert_eq!(read_u32(&mut engine, 0x406C), 1920, "dmPelsWidth");
    assert_eq!(read_u32(&mut engine, 0x4070), 1080, "dmPelsHeight");
    assert_eq!(read_u32(&mut engine, 0x4078), 60, "dmDisplayFrequency");

    // A mode beyond the single entry is exhausted (FALSE).
    write_regs(&mut engine, 0, 1, 0x4000, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_enum_display_settings_a(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
}

/// EnumDisplayMonitors must invoke the guest `MONITORENUMPROC` exactly once,
/// forwarding `(hMonitor, hdcMonitor, lprcMonitor, dwData)` and — via
/// `Passthrough` — returning the callback's BOOL as the outer API's result.
///
/// SDL2's windows video driver depends on this: `WIN_InitModes` enumerates
/// displays through `EnumDisplayMonitors`, so a handler that never calls back
/// makes the driver see zero displays and `SDL_InitSubSystem(SDL_INIT_VIDEO)`
/// fail.
#[test]
fn test_enum_display_monitors_bridges_to_guest_callback() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let second = crate::monitors::Monitor {
        rect: (-800, 0, 0, 600),
        work: (-800, 0, 0, 600),
    };
    state.display.others[0] = Some(second);
    let walk;
    // Seed the guest-control bump cursor (ctrl_va 0x2000, bump offset 0) so the
    // handler's coherent heap alloc for the fake RECT returns a valid address in
    // this thin harness; the real runtime seeds the same cursor at startup.
    engine
        .mem_write(0x2000, &0x3000_u64.to_le_bytes())
        .expect("seed guest heap bump cursor");
    // RCX=hdc, RDX=clip-rect, R8=MONITORENUMPROC, R9=dwData.
    write_regs(&mut engine, 0, 0, 0x9000, 0x1234, STACK_TOP);
    let result = user32::handle_enum_display_monitors(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ));
    let error = result.expect_err("EnumDisplayMonitors must bridge to the guest callback");
    let signal = error
        .downcast_ref::<crate::WinApiControlSignal>()
        .expect("control signal");
    match signal {
        crate::WinApiControlSignal::EnumerationCallbackRequested {
            request,
            enumeration_id,
        } => {
            walk = *enumeration_id;
            assert_eq!(
                request.callback_address, 0x9000,
                "the guest MONITORENUMPROC"
            );
            assert_eq!(
                request.window_handle,
                user32::FAKE_MONITOR_HANDLE,
                "hMonitor goes in RCX"
            );
            assert_eq!(
                u64::from(request.message),
                user32::FAKE_DEVICE_CONTEXT_HANDLE,
                "hdcMonitor in RDX (fits in 32 bits)"
            );
            assert_eq!(request.long_parameter, 0x1234, "dwData in R9");
            assert_eq!(request.outer_return, crate::OuterReturn::Passthrough);
            // lprcMonitor must point at a real 1920×1080 RECT (not NULL) — other
            // callers besides SDL may dereference it.
            let rect_va = request.word_parameter;
            let read_i32 = |engine: &mut IcedCpu, addr: u64| -> i32 {
                let mut bytes = [0_u8; 4];
                engine.mem_read(addr, &mut bytes).expect("read RECT i32");
                i32::from_le_bytes(bytes)
            };
            assert_eq!(read_i32(&mut engine, rect_va), 0, "lprcMonitor.left");
            assert_eq!(read_i32(&mut engine, rect_va + 4), 0, "lprcMonitor.top");
            assert_eq!(
                read_i32(&mut engine, rect_va + 8),
                1920,
                "lprcMonitor.right"
            );
            assert_eq!(
                read_i32(&mut engine, rect_va + 12),
                1080,
                "lprcMonitor.bottom"
            );
        }
        other => panic!("unexpected signal: {other:?}"),
    }

    // The callback answered TRUE: the second display follows, then the end.
    let mut next = || crate::gdi32::enumerate::advance_enumeration(&mut engine, &mut state, walk);
    let request = next().expect("advance").expect("a second display");
    assert_eq!(request.window_handle, user32::FAKE_MONITOR_HANDLE + 1);
    assert!(next().expect("advance").is_none());
    let mut left = [0_u8; 4];
    engine
        .mem_read(request.word_parameter, &mut left)
        .expect("lprcMonitor.left");
    assert_eq!(i32::from_le_bytes(left), -800);
    assert!(state.window_state().monitor_walks.is_empty());
}

/// A NULL `MONITORENUMPROC` (invalid per Win32) bails out with success rather
/// than faulting or bridging into a null pointer.
#[test]
fn test_enum_display_monitors_null_callback_succeeds() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0, 0, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_enum_display_monitors(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
}

/// GetDCEx returns NULL (0) for an unknown window instead of a fake DC handle,
/// honoring GetDCEx's documented failure mode (GetDC's fake-handle fallback is
/// not reused here).
#[test]
fn test_get_dc_ex_returns_zero_for_an_unknown_window() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0x1234, 0, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_get_dc_ex(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
}

#[test]
fn test_keyboard_state_shift_update_path() {
    // Mirrors the host input seam (app.rs set_key_state): pressing the
    // Shift key sets bit 0x80 on VK_SHIFT (0x10) and releasing clears it,
    // which is exactly what IsDialogMessage's Shift+Tab and
    // GetAsyncKeyState/GetKeyState read.
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    // Press: app.rs set_key_state(0x10, true).
    let held = state.window_state().keyboard_state.get(0x10) | 0x80;
    state.window_state().keyboard_state.set(0x10, held);
    write_regs(&mut engine, 0x10, 0, 0, 0, 0);
    assert_return_value!(
        user32::handle_get_async_key_state(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0x8001
    );

    // Release: app.rs set_key_state(0x10, false).
    let released = state.window_state().keyboard_state.get(0x10) & !0x80;
    state.window_state().keyboard_state.set(0x10, released);
    write_regs(&mut engine, 0x10, 0, 0, 0, 0);
    assert_return_value!(
        user32::handle_get_async_key_state(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
}

/// The five mouse virtual-key slots resolve from the presenter mirror's live
/// `MK_*` mask — the same single source of truth `GetDeviceState` reads — so a
/// click cannot read "down" through DirectInput and "up" through `GetKeyState`.
#[test]
fn test_get_key_state_reports_mirrored_mouse_buttons() {
    // Win32 `MK_*` bits (winuser.h).
    const MK_LBUTTON: u16 = 0x0001;
    // (VK code, MK bit) for all five mouse buttons.
    const MOUSE: [(u64, u16); 5] = [
        (0x01, MK_LBUTTON),
        (0x02, 0x0002),
        (0x04, 0x0010),
        (0x05, 0x0020),
        (0x06, 0x0040),
    ];

    let mut engine = test_engine();
    let mut state = default_winapi_state();

    // Nothing pressed: every mouse VK reads up.
    for (vk, _) in MOUSE {
        write_regs(&mut engine, vk, 0, 0, 0, STACK_TOP);
        assert_return_value!(
            user32::handle_get_key_state(&mut HandlerContext::new(
                &mut engine,
                test_environment(),
                &mut state
            )),
            0
        );
    }

    // One host push per button, each read back through the public handler.
    for (vk, mk) in MOUSE {
        state.present().channel.push_mouse_buttons(mk);
        write_regs(&mut engine, vk, 0, 0, 0, STACK_TOP);
        assert_return_value!(
            user32::handle_get_key_state(&mut HandlerContext::new(
                &mut engine,
                test_environment(),
                &mut state
            )),
            // 0xFF80 and not 0xFF81: the high-order bit is the pressed state,
            // the low-order bit is the toggle state, and a mouse button has no
            // toggle.
            0xFF80
        );
    }

    // Release: the same slot reads up again, for every button.
    state.present().channel.push_mouse_buttons(0);
    for (vk, _) in MOUSE {
        write_regs(&mut engine, vk, 0, 0, 0, STACK_TOP);
        assert_return_value!(
            user32::handle_get_key_state(&mut HandlerContext::new(
                &mut engine,
                test_environment(),
                &mut state
            )),
            0
        );
    }
}

/// `GetAsyncKeyState` reads the same five mouse slots from the mirror, with its
/// own bit convention: `0x8001` (sign bit down, "pressed since last call" set)
/// while held, `0` once released.
#[test]
fn test_get_async_key_state_reports_mirrored_mouse_buttons() {
    // (VK code, MK bit) for all five mouse buttons (winuser.h).
    const MOUSE: [(u64, u16); 5] = [
        (0x01, 0x0001), // VK_LBUTTON / MK_LBUTTON
        (0x02, 0x0002), // VK_RBUTTON / MK_RBUTTON
        (0x04, 0x0010), // VK_MBUTTON / MK_MBUTTON
        (0x05, 0x0020), // VK_XBUTTON1 / MK_XBUTTON1
        (0x06, 0x0040), // VK_XBUTTON2 / MK_XBUTTON2
    ];

    let mut engine = test_engine();
    let mut state = default_winapi_state();

    for (vk, mk) in MOUSE {
        state.present().channel.push_mouse_buttons(mk);
        write_regs(&mut engine, vk, 0, 0, 0, STACK_TOP);
        assert_return_value!(
            user32::handle_get_async_key_state(&mut HandlerContext::new(
                &mut engine,
                test_environment(),
                &mut state
            )),
            0x8001
        );
    }

    // Release: a mouse slot reads 0, unlike a real key's stale transition bit.
    state.present().channel.push_mouse_buttons(0);
    for (vk, _) in MOUSE {
        write_regs(&mut engine, vk, 0, 0, 0, STACK_TOP);
        assert_return_value!(
            user32::handle_get_async_key_state(&mut HandlerContext::new(
                &mut engine,
                test_environment(),
                &mut state
            )),
            0
        );
    }
}

/// `GetKeyboardState` projects the mirror's mouse mask into the five mouse
/// rows of the returned array, and leaves every real key row alone: a mouse-only
/// host event must not move `VK_SHIFT` or any other keyboard row.
#[test]
fn test_get_keyboard_state_projects_mouse_rows_and_keeps_key_rows() {
    // (VK code, MK bit) for all five mouse buttons (winuser.h).
    const MOUSE: [(usize, u16); 5] = [
        (0x01, 0x0001), // VK_LBUTTON / MK_LBUTTON
        (0x02, 0x0002), // VK_RBUTTON / MK_RBUTTON
        (0x04, 0x0010), // VK_MBUTTON / MK_MBUTTON
        (0x05, 0x0020), // VK_XBUTTON1 / MK_XBUTTON1
        (0x06, 0x0040), // VK_XBUTTON2 / MK_XBUTTON2
    ];
    const VK_SHIFT: usize = 0x10;
    const BUFFER_VA: u64 = 0x4000;

    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // The host key seam, so `drain_key_writes` is exercised too.
    state.window_state().keyboard_state.set(VK_SHIFT, 0x80);

    let read_state = |engine: &mut IcedCpu, state: &mut WinApiState| -> [u8; 256] {
        let mut buffer = [0_u8; 256];
        write_regs(engine, BUFFER_VA, 0, 0, 0, STACK_TOP);
        assert_return_value!(
            user32::handle_get_keyboard_state(&mut HandlerContext::new(
                engine,
                test_environment(),
                state
            )),
            1
        );
        engine
            .mem_read(BUFFER_VA, &mut buffer)
            .expect("read the GetKeyboardState buffer");
        buffer
    };

    let baseline = read_state(&mut engine, &mut state);
    for (vk, _) in MOUSE {
        assert_eq!(baseline.get(vk), Some(&0), "a mouse row starts up");
    }

    // Left button down: the VK_LBUTTON row goes down, every other row is
    // untouched — including the held Shift and the four still-up mouse rows.
    state.present().channel.push_mouse_buttons(0x0001);
    let pressed = read_state(&mut engine, &mut state);
    assert_eq!(pressed.get(0x01), Some(&0x80), "VK_LBUTTON reads down");
    assert_eq!(pressed.get(VK_SHIFT), Some(&0x80), "VK_SHIFT is unaffected");
    for (vk, _) in MOUSE.iter().filter(|(vk, _)| *vk != 0x01) {
        assert_eq!(pressed.get(*vk), Some(&0), "only the pressed row moved");
    }
    for vk in 0x07_usize..256 {
        assert_eq!(
            pressed.get(vk),
            baseline.get(vk),
            "a mouse-only change must not touch keyboard row {vk}"
        );
    }

    // Middle button added, then everything released.
    state.present().channel.push_mouse_buttons(0x0001 | 0x0010);
    let both = read_state(&mut engine, &mut state);
    assert_eq!(both.get(0x01), Some(&0x80), "VK_LBUTTON still down");
    assert_eq!(
        both.get(0x04),
        Some(&0x80),
        "VK_MBUTTON reads down from MK_MBUTTON 0x0010, not from bit 2"
    );
    state.present().channel.push_mouse_buttons(0);
    let released = read_state(&mut engine, &mut state);
    assert_eq!(
        released, baseline,
        "releasing every button restores the keyboard rows exactly"
    );

    // The array is a copy: the projection never writes the stored array, so the
    // single-slot readers and this buffer cannot drift apart over time.
    assert_eq!(state.window_state().keyboard_state.get(0x01), 0);
}

#[test]
fn test_get_sys_color_highlight_is_a_colorref() {
    // COLOR_HIGHLIGHT (13) and COLOR_ACTIVECAPTION (2) are #0078D7, which a
    // `COLORREF` holds with blue in the high byte.
    for index in [13_u64, 2] {
        let mut engine = test_engine();
        let mut state = default_winapi_state();
        write_regs(&mut engine, index, 0, 0, 0, 0);
        assert_return_value!(
            user32::handle_get_sys_color(&mut HandlerContext::new(
                &mut engine,
                test_environment(),
                &mut state
            )),
            0x00D7_7800
        );
    }
}

#[test]
fn test_get_sys_color_3d_edge_colors() {
    // COLOR_BTNHIGHLIGHT (20) = white; COLOR_3DDKSHADOW (21) = dark gray
    // (both previously fell through to the BTNFACE fallback).
    let cases = [(20_u64, 0x00FF_FFFF_u64), (21, 0x0069_6969)];
    for (index, expected) in cases {
        let mut engine = test_engine();
        let mut state = default_winapi_state();
        write_regs(&mut engine, index, 0, 0, 0, 0);
        assert_return_value!(
            user32::handle_get_sys_color(&mut HandlerContext::new(
                &mut engine,
                test_environment(),
                &mut state
            )),
            expected
        );
    }
}

/// Qt asks for the left and right key of each modifier, never for `VK_CONTROL`.
#[test]
fn a_held_modifier_also_reads_as_its_left_key() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    for (pressed, expected) in [(true, 0xFF80), (false, 0)] {
        state.present().channel.push_key_write(0x11, pressed);
        write_regs(&mut engine, 0xA2, 0, 0, 0, STACK_TOP);
        assert_return_value!(
            user32::handle_get_key_state(&mut HandlerContext::new(
                &mut engine,
                test_environment(),
                &mut state
            )),
            expected
        );
    }
}

/// `TranslateMessage` makes a character from a key press the guest has read, so
/// a peek for characters must not find the one of a press still in the queue.
#[test]
fn a_character_is_not_there_before_its_key_press_is_read() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let tid = state.kernel.threads.current_tid();
    for (message, word_parameter) in [
        (user32::WM_CHAR, 0x61),
        (user32::WM_KEYDOWN, 0x0D),
        (user32::WM_CHAR, 0x0D),
    ] {
        state
            .lock_message_queue()
            .queues
            .queue_for(tid)
            .push(crate::QueuedWindowMessage {
                window_handle: crate::handles::Hwnd::from(0x1234_u64),
                message,
                word_parameter,
                long_parameter: 0,
                time: 0,
                point_x: 0,
                point_y: 0,
            });
    }
    let mut peek = |minimum: u32, maximum: u32| {
        write_regs(
            &mut engine,
            0x4000,
            0,
            u64::from(minimum),
            u64::from(maximum),
            STACK_TOP,
        );
        engine
            .mem_write(STACK_TOP + 0x28, &1_u64.to_le_bytes())
            .expect("write PM_REMOVE");
        user32::handle_peek_message_a(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("PeekMessage")
        .return_value
    };
    let char_range = (user32::WM_CHAR, user32::WM_CHAR);
    assert_eq!(
        peek(char_range.0, char_range.1),
        1,
        "the character of a read key"
    );
    assert_eq!(peek(char_range.0, char_range.1), 0, "Enter is not read yet");
    assert_eq!(peek(user32::WM_KEYDOWN, user32::WM_KEYDOWN), 1);
    assert_eq!(peek(char_range.0, char_range.1), 1, "now it is");
}

#[test]
fn test_peek_message_a_empty_queue() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // Write a valid MSG struct address (doesn't matter since queue is empty).
    write_regs(&mut engine, 0x1000, 0, 0, 0, 0x2000);
    assert_return_value!(
        user32::handle_peek_message_a(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
}

#[test]
fn test_peek_message_a_with_message() {
    use crate::QueuedWindowMessage;
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let msg_va = 0x4000;
    // Map memory for the MSG struct.
    engine
        .mem_map(msg_va, 0x1000, wie_cpu::RwxPerms::ALL)
        .expect("map msg struct");
    // Push a WM_PAINT message for any window.
    state
        .message_queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .queues
        .queue_for(PRIMARY_THREAD_ID)
        .push(QueuedWindowMessage {
            window_handle: crate::handles::Hwnd::from(0x100),
            message: 15, // WM_PAINT
            word_parameter: 0,
            long_parameter: 0,
            time: 1,
            point_x: 0,
            point_y: 0,
        });
    // PeekMessageA(msg_va=msg_va, hwnd=0, min=0, max=0, wRemoveMsg=1)
    // wRemoveMsg is on the stack at RSP+0x28.
    write_regs(&mut engine, msg_va, 0, 0, 0, 0x3000);
    // Write wRemoveMsg=1 (PM_REMOVE) at RSP+0x28.
    engine.mem_write(0x3028, &1_u32.to_le_bytes()).ok();
    assert_return_value!(
        user32::handle_peek_message_a(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
    // WM_PAINT should have been removed from the queue.
    assert_eq!(
        state
            .lock_message_queue()
            .queues
            .messages(PRIMARY_THREAD_ID)
            .len(),
        0
    );
}

#[test]
fn test_peek_message_a_noremove() {
    use crate::QueuedWindowMessage;
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let msg_va = 0x4000;
    engine
        .mem_map(msg_va, 0x1000, wie_cpu::RwxPerms::ALL)
        .expect("map msg struct");
    state
        .message_queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .queues
        .queue_for(PRIMARY_THREAD_ID)
        .push(QueuedWindowMessage {
            window_handle: crate::handles::Hwnd::from(0x100),
            message: 15,
            word_parameter: 0,
            long_parameter: 0,
            time: 1,
            point_x: 0,
            point_y: 0,
        });
    write_regs(&mut engine, msg_va, 0, 0, 0, 0x3000);
    // wRemoveMsg=0 (PM_NOREMOVE) at RSP+0x28.
    engine.mem_write(0x3028, &0_u32.to_le_bytes()).ok();
    assert_return_value!(
        user32::handle_peek_message_a(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
    // Message should still be in the queue.
    assert_eq!(
        state
            .lock_message_queue()
            .queues
            .messages(PRIMARY_THREAD_ID)
            .len(),
        1
    );
}

#[test]
fn test_get_message_wm_quit_bypasses_window_filter() {
    use crate::QueuedWindowMessage;
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let msg_va = 0x4000;
    engine
        .mem_map(msg_va, 0x1000, wie_cpu::RwxPerms::ALL)
        .expect("map msg struct");
    // WM_QUIT addressed to a window that does NOT match the filter.
    state
        .message_queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .queues
        .queue_for(PRIMARY_THREAD_ID)
        .push(QueuedWindowMessage {
            window_handle: crate::handles::Hwnd::from(0x1234),
            message: 0x12, // WM_QUIT
            word_parameter: 7,
            long_parameter: 0,
            time: 1,
            point_x: 0,
            point_y: 0,
        });
    // GetMessageA(msg_va, hWnd=0x5678 filter, min=0, max=0).
    write_regs(&mut engine, msg_va, 0x5678, 0, 0, 0x3000);
    let get_message_result = user32::handle_get_message_a(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("GetMessageA");
    // GetMessage returns 0 (FALSE) for WM_QUIT regardless of the filter.
    assert_eq!(get_message_result.return_value, 0);
    // The returned MSG carries the WM_QUIT and its wParam.
    let mut bytes = [0_u8; 4];
    engine
        .mem_read(msg_va + 8, &mut bytes)
        .expect("read MSG.message");
    assert_eq!(u32::from_le_bytes(bytes), 0x12);
    engine
        .mem_read(msg_va + 16, &mut bytes)
        .expect("read MSG.wParam");
    assert_eq!(u32::from_le_bytes(bytes), 7);
}

#[test]
fn test_get_message_dialog_filter_matches_descendants() {
    use crate::QueuedWindowMessage;
    use crate::WindowRecord;
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let msg_va = 0x4000;
    engine
        .mem_map(msg_va, 0x1000, wie_cpu::RwxPerms::ALL)
        .expect("map msg struct");
    // Owner (parentless) → dialog (parent = owner) → button (parent = dialog).
    let owner = 0x6610_0001_u64;
    let dialog = 0x6610_0002_u64;
    let child = 0x6610_0003_u64;
    let window_state = state.window_state();
    window_state.windows.push(WindowRecord {
        handle: crate::handles::Hwnd::from(owner),
        title: "Owner".to_owned(),
        width: 100,
        height: 100,
        ..Default::default()
    });
    window_state.windows.push(WindowRecord {
        handle: crate::handles::Hwnd::from(dialog),
        parent_handle: crate::handles::Hwnd::from(owner),
        title: "Dialog".to_owned(),
        dialog_proc: 0x7000_0001,
        width: 80,
        height: 60,
        ..Default::default()
    });
    window_state.windows.push(WindowRecord {
        handle: crate::handles::Hwnd::from(child),
        parent_handle: crate::handles::Hwnd::from(dialog),
        control_kind: Some(crate::user32::controls::ControlClassKind::Button),
        control_text: "OK".to_owned(),
        menu_handle: 1,
        visible: true,
        width: 40,
        height: 20,
        ..Default::default()
    });
    // A message addressed to the button inside the dialog.
    state
        .message_queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .queues
        .queue_for(PRIMARY_THREAD_ID)
        .push(QueuedWindowMessage {
            window_handle: crate::handles::Hwnd::from(child),
            message: 0x0100, // WM_KEYDOWN
            word_parameter: 0x09,
            long_parameter: 0,
            time: 1,
            point_x: 0,
            point_y: 0,
        });
    // GetMessageA(msg_va, hWnd=dialog, min=0, max=0): the child's message
    // must match through the dialog's descendant rule.
    write_regs(&mut engine, msg_va, dialog, 0, 0, 0x3000);
    let get_message_result = user32::handle_get_message_a(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("GetMessageA");
    assert_eq!(get_message_result.return_value, 1);
    let mut bytes = [0_u8; 8];
    engine.mem_read(msg_va, &mut bytes).expect("read MSG.hwnd");
    assert_eq!(u64::from_le_bytes(bytes), child);
}

#[test]
fn test_empty_queue_yields_while_dialog_open_under_exit_on_idle() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.window_state().message_queue_idle_policy = MessageQueueIdlePolicy::ExitOnIdle;
    // An open modal dialog must never see the synthetic regression WM_QUIT.
    state.lock_message_queue().dialog_depth = 1;
    write_regs(&mut engine, 0x1000, 0, 0, 0, 0x2000);
    let result = user32::handle_get_message_a(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ));
    assert!(
        result.is_err(),
        "empty queue under an open dialog must yield"
    );
    let error = result.expect_err("expected the WaitingForMessage signal");
    assert!(
        error
            .downcast_ref::<WinApiControlSignal>()
            .is_some_and(|signal| matches!(signal, WinApiControlSignal::WaitingForMessage)),
        "expected WaitingForMessage, got {error:?}"
    );
    // No WM_QUIT was synthesized into the queue.
    assert!(
        state
            .lock_message_queue()
            .queues
            .messages(PRIMARY_THREAD_ID)
            .iter()
            .all(|m| m.message != 0x12)
    );
    // With no dialog open, ExitOnIdle still synthesizes WM_QUIT (regression
    // path) and GetMessage returns 0.
    state.lock_message_queue().dialog_depth = 0;
    let get_message_result = user32::handle_get_message_a(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("GetMessageA");
    assert_eq!(get_message_result.return_value, 0);
}

#[test]
fn test_get_window_text_length_w_reports_text_length() {
    // Full dispatch path: name resolution (names.rs) → dense id → handler arm.
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.window_state().window_title = "Hello".to_string();
    write_regs(&mut engine, user32::FAKE_WINDOW_HANDLE, 0, 0, 0, 0);
    let id = crate::resolve_winapi_id("user32.dll", "GetWindowTextLengthW")
        .expect("GetWindowTextLengthW must resolve to a WinApiId");
    let dispatch_result = crate::dispatch_winapi_id(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        id,
    )
    .expect("GetWindowTextLengthW must dispatch");
    assert_eq!(
        dispatch_result.return_value, 5,
        "\"Hello\" is 5 UTF-16 units excluding the NUL"
    );
}

#[test]
fn test_get_window_text_length_w_empty_is_zero() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, user32::FAKE_WINDOW_HANDLE, 0, 0, 0, 0);
    let id = crate::resolve_winapi_id("user32.dll", "GetWindowTextLengthW")
        .expect("GetWindowTextLengthW must resolve to a WinApiId");
    let dispatch_result = crate::dispatch_winapi_id(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        id,
    )
    .expect("GetWindowTextLengthW must dispatch");
    assert_eq!(
        dispatch_result.return_value, 0,
        "empty title must report length 0"
    );
}

#[test]
fn test_get_window_text_length_w_unknown_hwnd_is_zero() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0x1234, 0, 0, 0, 0);
    let id = crate::resolve_winapi_id("user32.dll", "GetWindowTextLengthW")
        .expect("GetWindowTextLengthW must resolve to a WinApiId");
    let dispatch_result = crate::dispatch_winapi_id(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        id,
    )
    .expect("GetWindowTextLengthW must dispatch");
    assert_eq!(
        dispatch_result.return_value, 0,
        "unknown hwnd must report length 0"
    );
}

#[test]
fn test_get_window_text_length_a_matches_ascii() {
    // ANSI mirror: for ASCII text the byte count equals the UTF-16 unit count.
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.window_state().window_title = "Hello".to_string();
    write_regs(&mut engine, user32::FAKE_WINDOW_HANDLE, 0, 0, 0, 0);
    let id = crate::resolve_winapi_id("user32.dll", "GetWindowTextLengthA")
        .expect("GetWindowTextLengthA must resolve to a WinApiId");
    let dispatch_result = crate::dispatch_winapi_id(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        id,
    )
    .expect("GetWindowTextLengthA must dispatch");
    assert_eq!(
        dispatch_result.return_value, 5,
        "ASCII \"Hello\" is 5 ANSI chars excluding the NUL"
    );
}

#[test]
fn test_get_window_text_length_a_counts_cp1252_chars() {
    // Windows ANSI length counts CP1252 characters, not UTF-8 bytes:
    // "café" is 5 UTF-8 bytes but 4 CP1252 chars (é encodes to one byte).
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.window_state().window_title = "café".to_string();
    write_regs(&mut engine, user32::FAKE_WINDOW_HANDLE, 0, 0, 0, 0);
    let id = crate::resolve_winapi_id("user32.dll", "GetWindowTextLengthA")
        .expect("GetWindowTextLengthA must resolve to a WinApiId");
    let dispatch_result = crate::dispatch_winapi_id(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        id,
    )
    .expect("GetWindowTextLengthA must dispatch");
    assert_eq!(
        dispatch_result.return_value, 4,
        "\"café\" is 4 CP1252 chars, not 5 UTF-8 bytes"
    );
}

/// With a non-default `DisplayMetrics` (a 1728×1117 logical-point monitor),
/// `GetMonitorInfoW` fills rcMonitor AND rcWork with that geometry: the work
/// area equals the full monitor because WIE emulates no taskbar strip.
#[test]
fn test_get_monitor_info_w_reports_custom_display_metrics() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.display = crate::DisplayMetrics::new(1728, 1117);
    // RCX=hMonitor, RDX=MONITORINFO buffer.
    write_regs(
        &mut engine,
        user32::FAKE_MONITOR_HANDLE,
        0x4000,
        0,
        0,
        STACK_TOP,
    );
    assert_return_value!(
        user32::handle_get_monitor_info_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
    let read_i32 = |engine: &mut IcedCpu, addr: u64| -> i32 {
        let mut bytes = [0_u8; 4];
        engine
            .mem_read(addr, &mut bytes)
            .expect("read MONITORINFO i32");
        i32::from_le_bytes(bytes)
    };
    // MONITORINFO at 0x4000: rcMonitor @+4..20, rcWork @+20..36, dwFlags @36.
    assert_eq!(read_i32(&mut engine, 0x4004), 0, "rcMonitor.left");
    assert_eq!(read_i32(&mut engine, 0x4008), 0, "rcMonitor.top");
    assert_eq!(read_i32(&mut engine, 0x400C), 1728, "rcMonitor.right");
    assert_eq!(read_i32(&mut engine, 0x4010), 1117, "rcMonitor.bottom");
    assert_eq!(read_i32(&mut engine, 0x4014), 0, "rcWork.left");
    assert_eq!(read_i32(&mut engine, 0x4018), 0, "rcWork.top");
    assert_eq!(read_i32(&mut engine, 0x401C), 1728, "rcWork.right");
    assert_eq!(read_i32(&mut engine, 0x4020), 1117, "rcWork.bottom");
    assert_eq!(read_i32(&mut engine, 0x4024), 1, "MONITORINFOF_PRIMARY");
}

/// Every width/height-shaped SM_* metric follows the session's
/// `DisplayMetrics`, so GetSystemMetrics cannot disagree with the monitor
/// info or the device caps on a non-default display.
#[test]
fn test_get_system_metrics_follow_custom_display_metrics() {
    for (index, expected) in [
        (0_u64, 1728_u64), // SM_CXSCREEN
        (1, 1117),         // SM_CYSCREEN
        (16, 1728),        // SM_CXFULLSCREEN
        (17, 1117),        // SM_CYFULLSCREEN (no emulated taskbar)
        (60, 1117),        // SM_CYMAXTRACK
        (62, 1117),        // SM_CYMAXIMIZED
        (78, 1728),        // SM_CXVIRTUALSCREEN
        (79, 1117),        // SM_CYVIRTUALSCREEN
    ] {
        let mut engine = test_engine();
        let mut state = default_winapi_state();
        state.display = crate::DisplayMetrics::new(1728, 1117);
        write_regs(&mut engine, index, 0, 0, 0, STACK_TOP);
        assert_return_value!(
            user32::handle_get_system_metrics(&mut HandlerContext::new(
                &mut engine,
                test_environment(),
                &mut state
            )),
            expected
        );
    }
}

/// `EnumDisplaySettingsW` reports the session's `DisplayMetrics` resolution
/// (not a hardcoded desktop) so SDL's mode enumeration agrees with the rest
/// of the fake surface.
#[test]
fn test_enum_display_settings_w_reports_custom_display_metrics() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.display = crate::DisplayMetrics::new(1728, 1117);
    // DEVMODEW at 0x5000: dmPelsWidth @+0xAC, dmPelsHeight @+0xB0.
    write_regs(&mut engine, 0, 0, 0x5000, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_enum_display_settings_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
    let read_u32 = |engine: &mut IcedCpu, addr: u64| -> u32 {
        let mut bytes = [0_u8; 4];
        engine.mem_read(addr, &mut bytes).expect("read DEVMODE u32");
        u32::from_le_bytes(bytes)
    };
    assert_eq!(read_u32(&mut engine, 0x50AC), 1728, "dmPelsWidth");
    assert_eq!(read_u32(&mut engine, 0x50B0), 1117, "dmPelsHeight");
}

// ── Per-thread (multi-queue) message pump ───────────────────────────
//
// Windows gives every guest thread its own message queue. These pin the
// routing: `PostThreadMessageW` targets a queue by tid, `PostMessage` targets
// the queue that owns the window, and `GetMessage`/`PeekMessage` only ever
// dequeue the CALLING thread's messages.

/// Messages queued for `tid` right now (the whole per-thread sub-queue).
fn queued_for(state: &WinApiState, tid: u32) -> Vec<crate::QueuedWindowMessage> {
    state.lock_message_queue().queues.messages(tid).to_vec()
}

/// A minimal window record owned by `owner_tid` (enough for the routing and
/// the window filter; no WndProc so the pump dispatches it host-side).
fn push_owned_window(state: &mut WinApiState, hwnd: u64, owner_tid: u32) {
    state.window_state().windows.push(crate::WindowRecord {
        handle: crate::handles::Hwnd::from(hwnd),
        title: "Owned".to_owned(),
        owner_tid,
        width: 10,
        height: 10,
        ..Default::default()
    });
    state
        .lock_message_queue()
        .queues
        .register_window_owner(hwnd, owner_tid);
}

/// Map the guest MSG struct the pump handlers write into.
fn map_msg_struct(engine: &mut IcedCpu) -> u64 {
    let msg_va = 0x4000;
    engine
        .mem_map(msg_va, 0x1000, wie_cpu::RwxPerms::ALL)
        .expect("map msg struct");
    msg_va
}

/// PeekMessage with `PM_REMOVE`, returning the handler's return value.
fn peek_remove(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    msg_va: u64,
    window_filter: u64,
) -> Result<u64> {
    write_regs(engine, msg_va, window_filter, 0, 0, STACK_TOP);
    engine
        .mem_write(STACK_TOP + 0x28, &1_u32.to_le_bytes())
        .expect("write PM_REMOVE");
    Ok(
        user32::handle_peek_message_a(&mut HandlerContext::new(engine, test_environment(), state))?
            .return_value,
    )
}

/// `PostThreadMessageW` to a foreign tid lands in THAT thread's queue and is
/// invisible to the posting thread's own pump.
#[test]
fn post_thread_message_w_routes_to_the_target_thread_queue() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let msg_va = map_msg_struct(&mut engine);
    let worker = state.kernel.threads.alloc_worker();
    assert_ne!(worker, PRIMARY_THREAD_ID, "worker must be a distinct tid");

    // PostThreadMessageW(tid = worker, WM_KEYDOWN, wParam = 0x41).
    write_regs(&mut engine, u64::from(worker), 0x0100, 0x41, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_post_thread_message_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );

    // The posting (primary) thread cannot see it.
    assert_eq!(
        peek_remove(&mut engine, &mut state, msg_va, 0).expect("primary PeekMessage"),
        0
    );
    assert!(
        queued_for(&state, PRIMARY_THREAD_ID).is_empty(),
        "the primary queue stays empty"
    );

    // The target thread's own pump sees it.
    state.kernel.threads.activate(worker);
    assert_eq!(
        peek_remove(&mut engine, &mut state, msg_va, 0).expect("worker PeekMessage"),
        1
    );
    let mut bytes = [0_u8; 4];
    engine
        .mem_read(msg_va + 8, &mut bytes)
        .expect("read MSG.message");
    assert_eq!(u32::from_le_bytes(bytes), 0x0100);
    assert!(
        queued_for(&state, worker).is_empty(),
        "PM_REMOVE dequeued it"
    );
}

/// `PostMessage(hwnd)` targets the queue that owns the window, not the
/// posting thread's queue.
#[test]
fn post_message_routes_to_the_window_owning_thread_queue() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let msg_va = map_msg_struct(&mut engine);
    let worker = state.kernel.threads.alloc_worker();
    let hwnd = 0x6610_00A1_u64;
    push_owned_window(&mut state, hwnd, worker);

    // PostMessageA(hwnd, WM_COMMAND, 0x1234, 0) from the PRIMARY thread.
    write_regs(&mut engine, hwnd, 0x0111, 0x1234, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_post_message_a(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );

    assert_eq!(
        peek_remove(&mut engine, &mut state, msg_va, 0).expect("primary PeekMessage"),
        0
    );

    state.kernel.threads.activate(worker);
    assert_eq!(
        peek_remove(&mut engine, &mut state, msg_va, 0).expect("worker PeekMessage"),
        1
    );
    let mut bytes = [0_u8; 4];
    engine
        .mem_read(msg_va + 8, &mut bytes)
        .expect("read MSG.message");
    assert_eq!(u32::from_le_bytes(bytes), 0x0111, "WM_COMMAND");
    engine
        .mem_read(msg_va + 16, &mut bytes)
        .expect("read MSG.wParam");
    assert_eq!(
        u32::from_le_bytes(bytes),
        0x1234,
        "wParam survives the route"
    );
}

/// A window with no recorded owner (never a real tid, e.g. a `Default`
/// record) falls back to the posting thread's own queue.
#[test]
fn post_message_to_an_unowned_window_uses_the_posting_thread_queue() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let msg_va = map_msg_struct(&mut engine);
    let hwnd = 0x6610_00A2_u64;
    push_owned_window(&mut state, hwnd, 0);

    write_regs(&mut engine, hwnd, 0x0100, 0, 0, STACK_TOP);
    assert_return_value!(
        user32::handle_post_message_a(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
    assert_eq!(
        peek_remove(&mut engine, &mut state, msg_va, 0).expect("PeekMessage"),
        1
    );
}

/// `GetMessage` on one thread never drains the other thread's queue, in
/// either direction.
#[test]
fn get_message_only_dequeues_the_calling_thread_queue() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let msg_va = map_msg_struct(&mut engine);
    let worker = state.kernel.threads.alloc_worker();

    // One message per thread, straight into the queues.
    {
        let mut queue = state.lock_message_queue();
        queue
            .push_to(
                PRIMARY_THREAD_ID,
                crate::handles::Hwnd::NULL,
                0x0111,
                0xAA,
                0,
            )
            .expect("push primary");
        queue
            .push_to(worker, crate::handles::Hwnd::NULL, 0x0111, 0xBB, 0)
            .expect("push worker");
    }

    // Primary's GetMessage takes the primary message (wParam 0xAA)...
    write_regs(&mut engine, msg_va, 0, 0, 0, STACK_TOP);
    let get_message_result = user32::handle_get_message_a(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("primary GetMessageA");
    assert_eq!(get_message_result.return_value, 1);
    let mut bytes = [0_u8; 4];
    engine
        .mem_read(msg_va + 16, &mut bytes)
        .expect("read MSG.wParam");
    assert_eq!(u32::from_le_bytes(bytes), 0xAA, "primary dequeued its own");
    assert!(
        queued_for(&state, worker).len() == 1,
        "the worker message is untouched by the primary's GetMessage"
    );

    // ...and the worker's GetMessage takes the worker one (wParam 0xBB).
    state.kernel.threads.activate(worker);
    write_regs(&mut engine, msg_va, 0, 0, 0, STACK_TOP);
    let get_message_result = user32::handle_get_message_a(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("worker GetMessageA");
    assert_eq!(get_message_result.return_value, 1);
    engine
        .mem_read(msg_va + 16, &mut bytes)
        .expect("read MSG.wParam");
    assert_eq!(u32::from_le_bytes(bytes), 0xBB, "worker dequeued its own");
    assert!(queued_for(&state, worker).is_empty());
}

/// `PostQuitMessage` posts to the CALLING thread's queue, and `WM_QUIT` still
/// bypasses both the window and the message-range filter there.
#[test]
fn post_quit_message_targets_the_calling_thread_and_bypasses_filters() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let msg_va = map_msg_struct(&mut engine);
    let worker = state.kernel.threads.alloc_worker();

    state.kernel.threads.activate(worker);
    write_regs(&mut engine, 0x2A, 0, 0, 0, STACK_TOP);
    user32::handle_post_quit_message(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("PostQuitMessage");

    assert!(
        queued_for(&state, PRIMARY_THREAD_ID).is_empty(),
        "the quit is not visible to the primary thread"
    );
    assert!(
        queued_for(&state, worker).len() == 1,
        "the quit lands on the calling thread's queue"
    );

    // Primary: a non-matching window filter and a non-matching range still
    // must not surface a foreign thread's WM_QUIT.
    state.kernel.threads.activate(PRIMARY_THREAD_ID);
    write_regs(&mut engine, msg_va, 0xDEAD, 0x0700, 0x0800, STACK_TOP);
    assert_return_value!(
        user32::handle_peek_message_a(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );

    // The owner thread's GetMessage sees it despite both filters.
    state.kernel.threads.activate(worker);
    write_regs(&mut engine, msg_va, 0xDEAD, 0x0700, 0x0800, STACK_TOP);
    let get_message_result = user32::handle_get_message_a(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("worker GetMessageA");
    assert_eq!(
        get_message_result.return_value, 0,
        "GetMessage reports WM_QUIT as FALSE"
    );
    let mut bytes = [0_u8; 4];
    engine
        .mem_read(msg_va + 8, &mut bytes)
        .expect("read MSG.message");
    assert_eq!(
        u32::from_le_bytes(bytes),
        0x12,
        "WM_QUIT bypassed the filters"
    );
    engine
        .mem_read(msg_va + 16, &mut bytes)
        .expect("read MSG.wParam");
    assert_eq!(
        u32::from_le_bytes(bytes),
        0x2A,
        "the quit exit code is intact"
    );
}

/// `OuterReturn::NcCreateThenCreate` owes exactly one follow-up: a `WM_CREATE`
/// carrying the same `CREATESTRUCT`, whose own return value is what
/// `CreateWindowEx` reports. A FALSE `WM_NCCREATE` aborts the creation instead.
#[test]
fn test_nc_create_then_create_follow_up() {
    let hwnd = 0x1234_u64;
    let wndproc = 0x1400_1000_u64;
    let cs_va = 0x9000_u64;
    let outer_return = crate::OuterReturn::NcCreateThenCreate {
        hwnd,
        callback_address: wndproc,
        cs_va,
        unicode: true,
    };

    let follow_up = outer_return
        .nc_create_follow_up(1)
        .expect("a TRUE WM_NCCREATE owes the WM_CREATE follow-up");
    assert_eq!(
        follow_up.message,
        crate::user32::WM_CREATE,
        "the follow-up message is WM_CREATE"
    );
    assert_eq!(follow_up.window_handle, hwnd);
    assert_eq!(
        follow_up.callback_address, wndproc,
        "WM_CREATE goes to the class WndProc"
    );
    assert_eq!(follow_up.word_parameter, 0, "WM_CREATE wParam is unused");
    assert_eq!(
        follow_up.long_parameter, cs_va,
        "WM_CREATE carries the same CREATESTRUCT as WM_NCCREATE"
    );
    assert!(follow_up.unicode);
    assert_eq!(
        follow_up.outer_return,
        crate::OuterReturn::CreateWindow(hwnd),
        "the WM_CREATE return value completes CreateWindowEx"
    );

    assert!(
        outer_return.nc_create_follow_up(0).is_none(),
        "a FALSE WM_NCCREATE aborts, so nothing follows it"
    );
    assert!(
        crate::OuterReturn::CreateWindow(hwnd)
            .nc_create_follow_up(1)
            .is_none(),
        "only the chained variant has a follow-up"
    );
}

/// `SetForegroundWindow` on a guest window makes it active and tells it so;
/// `DefWindowProc` then moves the focus there. Chromium ignores every key
/// until that `WM_ACTIVATE` arrives.
#[test]
fn test_set_foreground_window_activates_and_focuses() {
    const FIRST: u64 = 0x6610_0030;
    const SECOND: u64 = 0x6610_0031;
    const CHILD: u64 = 0x6610_0032;
    const WM_ACTIVATE: u32 = 0x0006;
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    for (handle, parent) in [(FIRST, 0), (SECOND, 0), (CHILD, SECOND)] {
        state.window_state().windows.push(WindowRecord {
            handle: crate::handles::Hwnd::from(handle),
            parent_handle: crate::handles::Hwnd::from(parent),
            ..WindowRecord::default()
        });
    }
    let mut activate = |state: &mut WinApiState, hwnd: u64| {
        write_regs(&mut engine, hwnd, 0, 0, 0, STACK_TOP);
        user32::handle_set_foreground_window(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            state,
        ))
        .expect("SetForegroundWindow")
        .return_value
    };
    assert_eq!(activate(&mut state, FIRST), 1);
    // A child stands for its top-level window.
    assert_eq!(activate(&mut state, CHILD), 1);
    assert_eq!(activate(&mut state, 0xDEAD), 0, "not a window");
    assert_eq!(state.window_state().active_window_handle.as_u64(), SECOND);

    let tid = state.kernel.threads.current_tid();
    let sent: Vec<(u64, u32, u64, u64)> = state
        .lock_message_queue()
        .queues
        .messages(tid)
        .iter()
        .map(|m| {
            (
                m.window_handle.as_u64(),
                m.message,
                m.word_parameter,
                m.long_parameter,
            )
        })
        .collect();
    assert_eq!(
        sent,
        [
            (FIRST, WM_ACTIVATE, 1, 0),
            (FIRST, WM_ACTIVATE, 0, SECOND),
            (SECOND, WM_ACTIVATE, 1, FIRST),
        ]
    );

    let mut default_activate = |state: &mut WinApiState, hwnd: u64, wparam: u64| {
        write_regs(
            &mut engine,
            hwnd,
            u64::from(WM_ACTIVATE),
            wparam,
            0,
            STACK_TOP,
        );
        user32::handle_def_window_proc_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            state,
        ))
        .expect("DefWindowProcW");
    };
    default_activate(&mut state, SECOND, 1);
    assert_eq!(state.window_state().focus_window_handle.as_u64(), SECOND);
    // A child that already holds the focus keeps it.
    state.window_state().focus_window_handle = crate::handles::Hwnd::from(CHILD);
    default_activate(&mut state, SECOND, 1);
    assert_eq!(state.window_state().focus_window_handle.as_u64(), CHILD);
    default_activate(&mut state, SECOND, 0);
    assert_eq!(state.window_state().active_window_handle.as_u64(), 0);
}

/// `GetKeyState` answers as of the last message read: a quick Ctrl+S that is
/// over before the guest reads it still shows Ctrl held at the `S`.
#[test]
fn test_get_key_state_lags_behind_unread_messages() {
    const VK_CONTROL: u64 = 0x11;
    const VK_LCONTROL: usize = 0xA2;
    const WM_KEYDOWN: u32 = 0x0100;
    const WM_KEYUP: u32 = 0x0101;
    const REPEAT: u64 = 1 << 30;
    const BUFFER_VA: u64 = 0x4000;
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // Both readers, which must agree.
    let mut held = |state: &mut WinApiState| {
        write_regs(&mut engine, VK_CONTROL, 0, 0, 0, STACK_TOP);
        let one = user32::handle_get_key_state(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            state,
        ))
        .expect("GetKeyState")
        .return_value;
        write_regs(&mut engine, BUFFER_VA, 0, 0, 0, STACK_TOP);
        user32::handle_get_keyboard_state(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            state,
        ))
        .expect("GetKeyboardState");
        write_regs(&mut engine, BUFFER_VA, 0, 0, 0, STACK_TOP);
        let mut all = [0_u8; 256];
        engine.mem_read(BUFFER_VA, &mut all).expect("read");
        assert_eq!(one == 0xFF80, all[VK_CONTROL as usize] == 0x80);
        assert_eq!(all[VK_LCONTROL], all[VK_CONTROL as usize]);
        // Written back as it was, like Chromium does: no key sticks.
        user32::handle_set_keyboard_state(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            state,
        ))
        .expect("SetKeyboardState");
        one
    };
    let queue = |state: &mut WinApiState, message, lparam| {
        state
            .post_message(crate::handles::Hwnd::NULL, message, VK_CONTROL, lparam)
            .expect("post");
    };
    let unqueue = |state: &mut WinApiState| {
        let tid = state.kernel.threads.current_tid();
        state.lock_message_queue().queues.pop_back(tid);
    };
    // The host has already seen the release; the guest has not read it.
    queue(&mut state, WM_KEYUP, 0);
    assert_eq!(held(&mut state), 0xFF80);
    unqueue(&mut state);
    assert_eq!(held(&mut state), 0);
    // An unread first press: still up. An unread repeat: already down.
    queue(&mut state, WM_KEYDOWN, 0);
    assert_eq!(held(&mut state), 0);
    unqueue(&mut state);
    queue(&mut state, WM_KEYDOWN, REPEAT);
    assert_eq!(held(&mut state), 0xFF80);
}

/// A guest that keeps the caption area for its client (Chromium) draws its own
/// title bar: the host shows none, and a press on the guest's one moves the
/// window. One that leaves `WM_NCCALCSIZE` to `DefWindowProc` keeps the host's.
#[test]
fn test_guest_drawn_caption_replaces_the_host_one() {
    const HWND: u64 = 0x6610_0040;
    const WNDPROC: u64 = 0x1400_1000;
    const WM_NCCALCSIZE: u32 = 0x0083;
    const WM_NCHITTEST: u32 = 0x0084;
    const WM_NCLBUTTONDOWN: u32 = 0x00A1;
    const HTCAPTION: u64 = 2;
    const MSG: u64 = 0x4000;
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.window_state().windows.push(WindowRecord {
        handle: crate::handles::Hwnd::from(HWND),
        window_proc: WNDPROC,
        // WS_OVERLAPPEDWINDOW
        style: 0x00CF_0000,
        x: 100,
        y: 50,
        width: 800,
        height: 600,
        ..WindowRecord::default()
    });
    let nc_create = crate::OuterReturn::NcCreateThenCreate {
        hwnd: HWND,
        callback_address: WNDPROC,
        cs_va: 0x9000,
        unicode: true,
    };
    let create = |engine: &mut IcedCpu, state: &mut WinApiState, default_proc: bool| {
        let query = user32::callback_follow_up(state, engine, nc_create, 1)
            .expect("follow-up")
            .expect("WM_NCCALCSIZE");
        assert_eq!((query.message, query.word_parameter), (WM_NCCALCSIZE, 0));
        if default_proc {
            write_regs(
                engine,
                HWND,
                u64::from(WM_NCCALCSIZE),
                0,
                query.long_parameter,
                STACK_TOP,
            );
            user32::handle_def_window_proc_w(&mut HandlerContext::new(
                engine,
                test_environment(),
                state,
            ))
            .expect("DefWindowProcW");
        }
        let next = user32::callback_follow_up(state, engine, query.outer_return, 0)
            .expect("follow-up")
            .expect("the delayed message");
        assert_eq!(next.message, crate::user32::WM_CREATE);
        assert_eq!(next.outer_return, crate::OuterReturn::CreateWindow(HWND));
        state.window_state().windows.iter().any(|window| {
            window
                .flags
                .contains(crate::state::WindowFlags::GUEST_FRAME)
        })
    };
    assert!(!create(&mut engine, &mut state, true), "system caption");
    assert!(create(&mut engine, &mut state, false), "guest caption");

    // The guest callback a dispatched client message at (20, 10) turns into.
    let dispatch = |engine: &mut IcedCpu, state: &mut WinApiState, id: u32, held: u64| {
        let mut message = [0_u8; 48];
        message[..8].copy_from_slice(&HWND.to_le_bytes());
        message[8..12].copy_from_slice(&id.to_le_bytes());
        message[16..24].copy_from_slice(&held.to_le_bytes());
        message[24..32].copy_from_slice(&0x000A_0014_u64.to_le_bytes());
        engine.mem_write(MSG, &message).expect("MSG");
        write_regs(engine, MSG, 0, 0, 0, STACK_TOP);
        let error = user32::handle_dispatch_message_w(&mut HandlerContext::new(
            engine,
            test_environment(),
            state,
        ))
        .expect_err("DispatchMessage calls the guest");
        match error.downcast_ref() {
            Some(WinApiControlSignal::GuestCallbackRequested { request }) => *request,
            _ => panic!("expected a guest callback"),
        }
    };
    let press = |engine: &mut IcedCpu, state: &mut WinApiState, hit: u64| {
        let test = dispatch(engine, state, 0x0201, 1);
        assert_eq!(test.message, WM_NCHITTEST);
        assert_eq!(test.long_parameter, 0x003C_0078, "screen (120, 60)");
        user32::callback_follow_up(state, engine, test.outer_return, hit)
            .expect("follow-up")
            .map(|press| (press.message, press.word_parameter, press.long_parameter))
    };
    assert_eq!(
        press(&mut engine, &mut state, 1),
        Some((0x0201, 1, 0x000A_0014)),
        "client press"
    );
    assert_eq!(dispatch(&mut engine, &mut state, 0x0200, 1).message, 0x0200);
    assert_eq!(
        press(&mut engine, &mut state, HTCAPTION),
        Some((WM_NCLBUTTONDOWN, HTCAPTION, 0x003C_0078))
    );
    let moving = vec![(
        crate::handles::Hwnd::from(HWND),
        crate::present::HostShow::Moving,
    )];
    assert_eq!(state.present().channel.take_show_requests(), moving);

    // A window without any caption: its top moves it, unless the guest captures
    // the mouse there.
    let window = &mut state.window_state().windows[0];
    window.style = 0x8000_0000; // WS_POPUP
    window.flags.remove(crate::state::WindowFlags::GUEST_FRAME);
    for (capture, requests) in [(HWND, vec![]), (0, moving)] {
        let test = dispatch(&mut engine, &mut state, 0x0201, 1);
        let press = user32::callback_follow_up(&mut state, &mut engine, test.outer_return, 1)
            .expect("follow-up")
            .expect("the press");
        assert_eq!(press.message, 0x0201);
        state.window_state().capture_window_handle = crate::handles::Hwnd::from(capture);
        let next = user32::callback_follow_up(&mut state, &mut engine, press.outer_return, 0);
        assert!(next.expect("follow-up").is_none());
        assert_eq!(state.present().channel.take_show_requests(), requests);
    }
}
