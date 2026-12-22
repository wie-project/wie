use super::{
    FAKE_DESKTOP_WINDOW_HANDLE, FAKE_DEVICE_CONTEXT_HANDLE, HandlerContext, Result,
    WinApiHandlerResult, checked_address, write_guest_i32, write_guest_u32, write_guest_u64,
};
use crate::gdi32::DcKind;
use crate::state::WindowFlags;
use crate::win64_args::{ArgReg, read_arg};

/// Handles `USER32.dll!GetDC`.
///
/// `GetDC(NULL)` asks for the screen DC, and the screen DC is a DC record like
/// any other: `WindowFromDC` reports the desktop window for it, which is what
/// ANGLE validates a display against before it will create the D3D11 device
/// (`eglGetPlatformDisplay` answers `EGL_NO_DISPLAY` for a native display
/// `WindowFromDC` does not know, and Chromium passes `GetDC(NULL)`).
pub fn handle_get_dc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "GetDC")?;

    let dc_handle = if super::is_known_window(state, window_handle) {
        state
            .gdi_state()
            .alloc_dc(DcKind::Window(crate::handles::Hwnd::from(window_handle)))
    } else if window_handle == 0 {
        state.gdi_state().screen_dc()
    } else {
        crate::handles::Hdc::from(FAKE_DEVICE_CONTEXT_HANDLE)
    };

    ctx.finish(dc_handle.as_u64())
}
/// Handles `USER32.dll!GetDCEx`.
///
/// Mirrors `GetDC` — allocate a window DC for a known window — but returns
/// NULL (fail) for an unknown window, matching `GetDCEx`'s documented failure
/// mode. The clip region and the `DCX_EXCLUDERGN` / `DCX_INTERSECTRGN` flags
/// only affect the returned DC's clipping, which this surface does not model,
/// so they are read and otherwise ignored.
pub fn handle_get_dc_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "GetDCEx")?;
    let _clip_region = read_arg(engine, ArgReg::Rdx, "GetDCEx")?;
    let _flags = read_arg(engine, ArgReg::R8, "GetDCEx")?;

    let dc_handle = if super::is_known_window(state, window_handle) {
        state
            .gdi_state()
            .alloc_dc(DcKind::Window(crate::handles::Hwnd::from(window_handle)))
    } else {
        crate::handles::Hdc::NULL
    };

    ctx.finish(dc_handle.as_u64())
}
/// Handles `USER32.dll!ReleaseDC`.
pub fn handle_release_dc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _window_handle = read_arg(engine, ArgReg::Rcx, "ReleaseDC")?;

    let dc_handle = read_arg(engine, ArgReg::Rdx, "ReleaseDC")?;

    state
        .gdi_state()
        .remove_dc(crate::handles::Hdc::from(dc_handle));

    ctx.finish(1)
}
/// Handles `USER32.dll!BeginPaint`.
pub fn handle_begin_paint(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "BeginPaint")?;

    let paint_va = read_arg(engine, ArgReg::Rdx, "BeginPaint")?;

    let known = super::is_known_window(state, window_handle);
    let return_value = if known && paint_va != 0 {
        let (width, height) = super::window_client_size(state, window_handle);

        // PAINTSTRUCT (Win64):
        // HDC  hdc;           0
        // BOOL fErase;        8
        // RECT rcPaint;       12  (left, top, right, bottom)
        // BOOL fRestore;      28
        // BOOL fIncUpdate;    32
        // BYTE rgbReserved[32]; 36
        let begin_dc = state
            .gdi_state()
            .alloc_dc(DcKind::Window(crate::handles::Hwnd::from(window_handle)));
        write_guest_u64(engine, paint_va, begin_dc.as_u64())?;
        // fErase: nonzero when the background still needs erasing — i.e. the
        // invalidation asked for an erase and no WM_ERASEBKGND consumed it
        // (a class brush that erased it clears the flag on dispatch).
        let f_erase = super::find_window(state, window_handle)
            .is_some_and(|window| window.flags.contains(WindowFlags::ERASE_BACKGROUND));
        write_guest_u32(
            engine,
            checked_address(paint_va, 8, "fErase"),
            u32::from(f_erase),
        )?;
        write_guest_i32(engine, checked_address(paint_va, 12, "rcPaint.left"), 0)?;
        write_guest_i32(engine, checked_address(paint_va, 16, "rcPaint.top"), 0)?;
        write_guest_i32(
            engine,
            checked_address(paint_va, 20, "rcPaint.right"),
            width,
        )?;
        write_guest_i32(
            engine,
            checked_address(paint_va, 24, "rcPaint.bottom"),
            height,
        )?;
        write_guest_u32(engine, checked_address(paint_va, 28, "fRestore"), 0)?;
        write_guest_u32(engine, checked_address(paint_va, 32, "fIncUpdate"), 0)?;
        // rgbReserved left zeroed by guest or ignored.

        if let Some(window) = super::find_window_mut(state, window_handle) {
            window.invalidated = false;
            window.flags.remove(WindowFlags::UPDATE_PENDING);
        }

        tracing::debug!(window_handle, width, height, "BeginPaint");
        begin_dc.as_u64()
    } else {
        tracing::debug!(window_handle, paint_va, known, "BeginPaint rejected");
        0
    };

    ctx.finish(return_value)
}
/// Handles `USER32.dll!EndPaint`.
pub fn handle_end_paint(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "EndPaint")?;

    let _paint_va = read_arg(engine, ArgReg::Rdx, "EndPaint")?;

    let success = super::is_known_window(state, window_handle);
    if let Some(window) = super::find_window_mut(state, window_handle) {
        window.invalidated = false;
        // The paint cycle is over: a pending erase either ran (WM_ERASEBKGND)
        // or was seen by the WndProc via fErase and handled by the app.
        window.flags.remove(WindowFlags::ERASE_BACKGROUND);
        window.flags.remove(WindowFlags::UPDATE_PENDING);
    }

    let return_value = u64::from(success);
    ctx.finish(return_value)
}
/// Handles `USER32.dll!ScrollDC` (no-op success stub; no real pixel scroll).
pub fn handle_scroll_dc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _hdc = read_arg(engine, ArgReg::Rcx, "ScrollDC")?;

    ctx.finish(1)
}
/// Handles `USER32.dll!WindowFromDC` — the window whose DC this is, or NULL.
///
/// `DcKind::Window` answers its own window; the screen DC answers the desktop
/// window, which is the surface it draws on. Memory and print DCs are
/// windowless and answer NULL. The record's own window is the answer, not the
/// top-level ancestor `blit::resolve_dest_info` composites into: Windows
/// reports the window the DC was obtained for, child or not.
pub fn handle_window_from_dc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let dc_handle = read_arg(engine, ArgReg::Rcx, "WindowFromDC")?;

    let window_handle = state
        .gdi_state()
        .find_dc(crate::handles::Hdc::from(dc_handle))
        .and_then(|dc| match dc.kind {
            DcKind::Window(window) => Some(window.as_u64()),
            DcKind::Screen => Some(FAKE_DESKTOP_WINDOW_HANDLE),
            DcKind::Memory | DcKind::Print(_) => None,
        })
        .unwrap_or(0);

    ctx.finish(window_handle)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::{FAKE_DESKTOP_WINDOW_HANDLE, handle_window_from_dc};
    use crate::gdi32::DcKind;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use crate::{HandlerContext, WinApiHandlerResult, WinApiState, WindowRecord};
    use wie_cpu::{CpuEngine, IcedCpu};

    /// 0x100_0000 + 0x1_0000 - 0x100 (leave room for a dummy return address).
    const STACK_TOP: u64 = 0x100_FF00;
    const HWND: u64 = 0x6610_0001;
    /// `OBJ_DC`: what `GetObjectType` names a display DC.
    const OBJ_DC: u64 = 3;

    fn test_state() -> WinApiState {
        let mut state = test_state_with_bump_heap();
        state.window_state().windows.push(WindowRecord {
            handle: crate::handles::Hwnd::from(HWND),
            title: "Parent".to_owned(),
            ..Default::default()
        });
        state
    }

    fn window_from_dc(engine: &mut IcedCpu, state: &mut WinApiState, dc: u64) -> u64 {
        engine.write_rcx(dc).expect("rcx");
        engine.write_rsp(STACK_TOP).expect("rsp");
        let result: WinApiHandlerResult =
            handle_window_from_dc(&mut HandlerContext::new(engine, test_environment(), state))
                .expect("WindowFromDC handler should succeed");
        result.return_value
    }

    #[test]
    fn window_from_dc_resolves_a_window_dc() {
        let mut engine = test_engine();
        let mut state = test_state();
        let dc = state
            .gdi_state()
            .alloc_dc(DcKind::Window(crate::handles::Hwnd::from(HWND)));
        assert_eq!(window_from_dc(&mut engine, &mut state, dc.as_u64()), HWND);
    }

    #[test]
    fn window_from_dc_answers_null_for_windowless_dcs() {
        let mut engine = test_engine();
        let mut state = test_state();
        let memory_dc = state.gdi_state().alloc_dc(DcKind::Memory);
        assert_eq!(
            window_from_dc(&mut engine, &mut state, memory_dc.as_u64()),
            0,
            "a memory DC has no window"
        );
        assert_eq!(
            window_from_dc(&mut engine, &mut state, 0xDEAD_BEEF),
            0,
            "an unknown DC handle has no window"
        );
    }

    /// `GetDC(NULL)` is the screen DC, and the screen DC is the desktop
    /// window's: `WindowFromDC` names the desktop window and `GetObjectType`
    /// names a display DC. ANGLE validates a native display both ways before it
    /// will pick a D3D11 display, and Chromium passes `GetDC(NULL)`.
    #[test]
    fn the_screen_dc_is_the_desktop_windows_dc() {
        let mut engine = test_engine();
        let mut state = test_state();

        let get_dc = |engine: &mut IcedCpu, state: &mut WinApiState| -> u64 {
            engine.write_rcx(0).expect("rcx");
            engine.write_rsp(STACK_TOP).expect("rsp");
            super::handle_get_dc(&mut HandlerContext::new(engine, test_environment(), state))
                .expect("GetDC handler should succeed")
                .return_value
        };
        let screen = get_dc(&mut engine, &mut state);
        assert_ne!(screen, 0, "GetDC(NULL) answers a screen DC");
        assert_eq!(
            get_dc(&mut engine, &mut state),
            screen,
            "a repeated GetDC(NULL) hands out the same display DC"
        );
        assert_eq!(
            window_from_dc(&mut engine, &mut state, screen),
            FAKE_DESKTOP_WINDOW_HANDLE,
            "the screen DC belongs to the desktop window"
        );

        engine.write_rcx(screen).expect("rcx");
        engine.write_rsp(STACK_TOP).expect("rsp");
        assert_eq!(
            crate::gdi32::handle_get_object_type(&mut HandlerContext::new(
                &mut engine,
                test_environment(),
                &mut state
            ))
            .expect("GetObjectType handler should succeed")
            .return_value,
            OBJ_DC,
            "the screen DC is a display DC, not an untracked handle"
        );
    }
}
