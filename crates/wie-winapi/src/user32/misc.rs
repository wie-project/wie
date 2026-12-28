use super::{
    Context, DIALOG_BASE_UNIT_X, DIALOG_BASE_UNIT_Y, FAKE_CURSOR_HANDLE, FAKE_ICON_HANDLE,
    FAKE_IMAGE_HANDLE, HandlerContext, IDCANCEL, IDOK, ModalResult, NativePanelCtx,
    NativePanelKind, Result, TimerRecord, WinApiHandlerResult, WinApiState, WindowClassRecord,
    WindowsHookRecord, dispatch_control_proc_host_default, low_i32, read_guest_ansi_lossy,
    read_guest_utf16_lossy, register_window_class, with_typed_read, write_out_string,
};
use crate::guest_layout::WndClassEx;
use crate::kernel32::low_u32;
use crate::state::{MessageBoxRequest, PendingNativeMessageBox};
use crate::win64_args::{ArgReg, arg, read_arg};
use crate::{GuestCallbackRequest, OuterReturn, WinApiControlSignal};

/// Handles `USER32.dll!LoadIconA`.
pub fn handle_load_icon_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_load_image_like_impl(ctx, "LoadIconA", false, FAKE_ICON_HANDLE)
}
/// Handles `USER32.dll!LoadIconW`.
pub fn handle_load_icon_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_load_image_like_impl(ctx, "LoadIconW", true, FAKE_ICON_HANDLE)
}
/// Handles `USER32.dll!LoadCursorA`.
pub fn handle_load_cursor_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_load_image_like_impl(ctx, "LoadCursorA", false, FAKE_CURSOR_HANDLE)
}
/// Handles `USER32.dll!LoadCursorW`.
pub fn handle_load_cursor_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_load_image_like_impl(ctx, "LoadCursorW", true, FAKE_CURSOR_HANDLE)
}

/// Shared `LoadIconA/W` + `LoadCursorA/W` implementation.
///
/// Win64 ABI: `rcx` = hinst, `rdx` = icon/cursor name. The name is either a
/// MAKEINTRESOURCE (high 16 bits zero → the low word is the resource id) or a
/// string pointer (UTF-8/CP1252 for A, UTF-16LE for W). A picture the module
/// does not have resolves to the shared `fake_handle`.
fn handle_load_image_like_impl(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    wide: bool,
    fake_handle: u64,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let instance_handle = read_arg(engine, ArgReg::Rcx, api_name)?;
    let name_raw = read_arg(engine, ArgReg::Rdx, api_name)?;

    let (resource_id, name) = decode_name_or_resource(engine, name_raw, wide)?;

    tracing::debug!(
        target: "wiegui",
        instance_handle,
        resource_id,
        name = %name,
        "{api_name}"
    );

    let is_cursor = fake_handle == FAKE_CURSOR_HANDLE;
    let handle = if instance_handle != 0 {
        super::icons::load(ctx, (instance_handle, name_raw, wide), is_cursor, 0)?
            .unwrap_or(fake_handle)
    } else if is_cursor {
        // `LoadCursor(NULL, IDC_*)`: the handle has to say which shape it is.
        super::stock_cursor_handle(u64::from(resource_id))
    } else {
        fake_handle
    };
    ctx.finish(handle)
}

/// Decode a `LoadIcon`/`LoadCursor` name argument into `(resource_id, name)`.
///
/// A MAKEINTRESOURCE (high 16 bits zero) yields the low word as the resource
/// id and no name; a real pointer yields a name string (UTF-16LE when `wide`,
/// UTF-8/CP1252 otherwise) and resource id 0. Exactly one field is meaningful.
fn decode_name_or_resource(
    engine: &mut dyn wie_cpu::CpuEngine,
    raw: u64,
    wide: bool,
) -> Result<(u16, String)> {
    if raw >> 16 == 0 {
        // MAKEINTRESOURCE: only the low word carries the resource id.
        let resource_id = u16::try_from(raw & 0xFFFF).unwrap_or(0);
        Ok((resource_id, String::new()))
    } else if wide {
        let name = read_guest_utf16_lossy(engine, raw, 64)?;
        Ok((0, name))
    } else {
        let name = read_guest_ansi_lossy(engine, raw, 64)?;
        Ok((0, name))
    }
}
/// Handles `USER32.dll!RegisterClassExW`.
pub fn handle_register_class_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    register_class_ex(ctx, true)
}
/// Handles `USER32.dll!RegisterClassExA`.
pub fn handle_register_class_ex_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    register_class_ex(ctx, false)
}

/// Shared `RegisterClassExA/W` implementation.
///
/// Win64 ABI: `rcx` = `lpwcx` (guest `WNDCLASSEX`). Both variants share the
/// struct layout; only the pointed-to strings differ in encoding.
fn register_class_ex(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let api_name = if wide {
        "RegisterClassExW"
    } else {
        "RegisterClassExA"
    };
    let struct_tag = if wide { "WNDCLASSEXW" } else { "WNDCLASSEXA" };

    let window_class_va = read_arg(engine, ArgReg::Rcx, api_name)?;

    let return_value = if window_class_va == 0 {
        0
    } else {
        // One shared-lock borrow instead of eleven per-field reads. The
        // layout + pinned offsets live in `crate::guest_layout::WndClassEx`
        // (the +0x38 `lpszMenuName` this repo's class-menu history hinges on).
        let (
            style,
            window_proc,
            instance_handle,
            icon_handle,
            cursor_handle,
            background_brush,
            menu_name,
            class_name_va,
            small_icon_handle,
        ) = with_typed_read::<WndClassEx, _, _>(engine, window_class_va, |wc| {
            Ok((
                wc.style,
                wc.window_proc,
                wc.instance_handle,
                wc.icon_handle,
                wc.cursor_handle,
                wc.background_brush,
                wc.menu_name,
                wc.class_name_ptr,
                wc.small_icon_handle,
            ))
        })
        .with_context(|| format!("failed to read {struct_tag} for {api_name}"))?;

        let class_name = if wide {
            read_guest_utf16_lossy(engine, class_name_va, 256)
                .with_context(|| format!("failed to read {api_name} class name"))?
        } else {
            read_guest_ansi_lossy(engine, class_name_va, 256)
                .with_context(|| format!("failed to read {api_name} class name"))?
        };

        register_window_class(
            state,
            WindowClassRecord {
                atom: 0,
                class_name,
                window_proc,
                style,
                instance_handle,
                icon_handle,
                cursor_handle,
                background_brush,
                small_icon_handle,
                menu_name,
                unicode: wide,
            },
        )?
    };

    ctx.finish(return_value)
}
/// Handles `USER32.dll!MessageBoxW`.
///
/// A host-registered bridge (`GuestHandle::set_message_box_bridge`, the GUI
/// presenter's rfd native alert) shows the message and returns the Win32 id
/// the user chose; the guest thread blocks until then, which is correct
/// MessageBox semantics. The handler runs in TWO entries, split around the
/// bridge (see [`message_box_result`]): the first records the pending state
/// and returns [`WinApiControlSignal::MessageBoxBridgeRequested`], the
/// runtime drops the shared state lock and runs the bridge, and the engine's
/// re-execution of the fake API re-enters the handler to return the chosen
/// id. Without a bridge (headless runs, `trace`) the message echoes to the
/// host console and the handler returns IDOK so no guest ever hangs on a
/// missing host.
pub fn handle_message_box_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_message_box_impl(ctx, true)
}
/// Handles `USER32.dll!MessageBoxA`.
pub fn handle_message_box_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_message_box_impl(ctx, false)
}

/// Shared `MessageBoxA/W` implementation: read the four register arguments,
/// decode text/caption (`lpText` @rdx, `lpCaption` @r8 — note the swap: the
/// guest's second argument is the TEXT), and route to the bridge.
fn handle_message_box_impl(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let api_name = if wide { "MessageBoxW" } else { "MessageBoxA" };
    let (caption, text, message_box_type) = {
        let engine = &mut *ctx.engine;
        let _window_handle = read_arg(engine, ArgReg::Rcx, api_name)?;

        let text_va = read_arg(engine, ArgReg::Rdx, api_name)?;

        let caption_va = read_arg(engine, ArgReg::R8, api_name)?;

        let message_box_type_raw = read_arg(engine, ArgReg::R9, api_name)?;

        let (text, caption) = if wide {
            (
                read_guest_utf16_lossy(engine, text_va, 1024)
                    .with_context(|| format!("failed to read {api_name} text"))?,
                read_guest_utf16_lossy(engine, caption_va, 256)
                    .with_context(|| format!("failed to read {api_name} caption"))?,
            )
        } else {
            (
                read_guest_ansi_lossy(engine, text_va, 1024)
                    .with_context(|| format!("failed to read {api_name} text"))?,
                read_guest_ansi_lossy(engine, caption_va, 256)
                    .with_context(|| format!("failed to read {api_name} caption"))?,
            )
        };

        (
            caption,
            text,
            u32::try_from(message_box_type_raw).unwrap_or(0),
        )
    };

    tracing::info!(caption = %caption, text = %text, message_box_type, "{api_name}");
    message_box_result(ctx, &caption, &text, message_box_type, api_name)
}

/// Route a decoded MessageBox to the host bridge, or the console-echo fallback.
///
/// The handler runs in TWO entries around the bridge:
///
/// - **Re-entry** (the engine re-executes the fake API after the runtime ran
///   the bridge): take the pending record and return its chosen Win32 id
///   (`None` pick = the bridge vanished mid-call — a racing teardown must not
///   hang the guest, so it reads as IDCANCEL).
/// - **First entry** (state lock held): when a bridge is registered, record
///   the pending state and return
///   [`WinApiControlSignal::MessageBoxBridgeRequested`]. The runtime then
///   DROPS the shared state lock and runs the bridge on this guest thread —
///   the winit event loop needs the SAME lock to service frame events while
///   the alert is up, so holding it across the modal session would deadlock
///   into the macOS beachball.
///
/// Without a bridge (headless runs, `trace`) the message echoes to the host
/// console (7z bring-up behavior) and the handler auto-answers IDOK so no
/// guest ever hangs on a missing host.
///
/// The `mb_type` argument passes through verbatim — the host bridge (wie-cli,
/// where rfd lives) maps MB_* flag bits to its button/level sets, keeping rfd
/// types out of this crate.
fn message_box_result(
    ctx: &mut HandlerContext<'_>,
    caption: &str,
    text: &str,
    message_box_type: u32,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    // Re-entry: the runtime ran the bridge WITHOUT the shared state lock and
    // recorded the user's choice; hand it to the guest. The native alert was a
    // modal session (the first entry opened the frame): close it — depth down,
    // owner restored + invalidated — before returning the id.
    if let Some(pending) = ctx.state.window_state().pending_native_message_box.take() {
        let win32_id = pending
            .pick
            .and_then(|id| u64::try_from(id).ok())
            .unwrap_or(IDCANCEL);
        let result = if win32_id == IDCANCEL {
            ModalResult::Cancel
        } else {
            ModalResult::Ok(win32_id)
        };
        let signal = {
            let mut native =
                NativePanelCtx::new(ctx.state, ctx.engine, NativePanelKind::MessageBox);
            native.finish(pending.frame, result)?
        };
        if let Some(signal) = signal {
            return Err(signal.into());
        }
        return finish_message_box(ctx, win32_id);
    }

    if ctx
        .state
        .try_present()
        .is_some_and(|present| present.message_box_bridge.is_some())
    {
        // First entry: record the write-back slot and hand the request to the
        // runtime — it drops the shared state lock, runs the bridge on this
        // guest thread, and the engine's re-execution of the fake API
        // re-enters this handler (see `PendingNativeMessageBox`). The alert is
        // modal (an empty GetMessage must keep yielding while it is up) and
        // the owner is captured for the re-entry's restore — a MessageBox
        // opened from a dialog proc must not corrupt that dialog's depth.
        let frame = {
            let mut native =
                NativePanelCtx::new(ctx.state, ctx.engine, NativePanelKind::MessageBox);
            native.open()?
        };
        ctx.state.window_state().pending_native_message_box = Some(PendingNativeMessageBox {
            pick: None,
            frame: Some(frame),
        });
        return Err(WinApiControlSignal::MessageBoxBridgeRequested {
            request: MessageBoxRequest {
                caption: caption.to_owned(),
                text: text.to_owned(),
                message_box_type,
            },
        }
        .into());
    }

    // Always surface guest error UI on host console (7z bring-up); no bridge
    // means headless/trace — auto-OK so the guest never hangs.
    tracing::error!(
        api = %api_name,
        caption = %caption,
        text = %text,
        "MessageBox without a host bridge (auto-OK)"
    );
    finish_message_box(ctx, IDOK)
}

/// Return `win32_id` to the guest as the handler's `WinApiHandlerResult`.
fn finish_message_box(ctx: &mut HandlerContext<'_>, win32_id: u64) -> Result<WinApiHandlerResult> {
    ctx.finish(win32_id)
}
/// Handles dynamic `USER32.dll!SetProcessDPIAware`.
pub fn handle_set_process_dpi_aware(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}
/// Handles `USER32.dll!LoadImageA`.
pub fn handle_load_image_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_load_image(ctx, "LoadImageA")
}
/// Handles `USER32.dll!LoadImageW`.
pub fn handle_load_image_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_load_image(ctx, "LoadImageW")
}
/// Handles `USER32.dll!LoadImageA` and `LoadImageW`.
pub(crate) fn handle_load_image(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    const IMAGE_BITMAP: u64 = 0;
    const IMAGE_ICON: u64 = 1;
    const IMAGE_CURSOR: u64 = 2;
    let engine = &mut *ctx.engine;
    let instance = read_arg(engine, ArgReg::Rcx, api_name)?;
    let name = read_arg(engine, ArgReg::Rdx, api_name)?;
    let kind = read_arg(engine, ArgReg::R8, api_name)? & 0xffff_ffff;
    let width = read_arg(engine, ArgReg::R9, api_name)?;
    let wide = api_name.ends_with('W');
    let handle = match kind {
        IMAGE_CURSOR if instance == 0 && name >> 16 == 0 => super::stock_cursor_handle(name),
        IMAGE_ICON | IMAGE_CURSOR if instance != 0 => {
            const LR_LOADMAP3DCOLORS: u64 = 0x1000;
            let maps_grays = arg(engine, 5)? & LR_LOADMAP3DCOLORS != 0;
            let source = (instance, name, wide);
            let icon = super::icons::load(ctx, source, kind == IMAGE_CURSOR, width)?;
            let mapped = icon.filter(|_| maps_grays);
            let mapped = mapped.and_then(|icon| super::icons::with_system_grays(ctx, icon));
            mapped.or(icon).unwrap_or(FAKE_IMAGE_HANDLE)
        }
        IMAGE_BITMAP if instance != 0 => {
            load_bitmap(ctx, (instance, name, wide))?.unwrap_or(FAKE_IMAGE_HANDLE)
        }
        _ => FAKE_IMAGE_HANDLE,
    };
    ctx.finish(handle)
}
/// The bitmap resource a program names with `(module, name, wide)`, in the
/// screen's format.
fn load_bitmap(ctx: &mut HandlerContext<'_>, source: (u64, u64, bool)) -> Result<Option<u64>> {
    const RT_BITMAP: u16 = 2;
    let environment = ctx.environment;
    let resource = crate::kernel32::module::module_resource(
        ctx.engine,
        ctx.state,
        environment,
        source,
        RT_BITMAP,
    )?;
    let Some((bytes, _)) = resource else {
        return Ok(None);
    };
    // A picture is read from guest memory.
    let heap = std::sync::Arc::clone(&ctx.state.heap_state.heap);
    let lock = || heap.lock().unwrap_or_else(|e| e.into_inner());
    let at = lock().alloc_coherent(ctx.engine, bytes.len() as u64);
    if at == 0 {
        return Ok(None);
    }
    ctx.engine.mem_write(at, &bytes)?;
    let image = crate::gdi32::canvas::Image::of_info(ctx.engine, at, None)?;
    let bitmap = match image {
        Some(image) => {
            let size = (image.width, image.height);
            Some(crate::gdi32::bitmap_of(ctx, size, Some(image))?)
        }
        None => None,
    };
    let _freed = lock().free_coherent(ctx.engine, at);
    Ok(bitmap)
}

/// Handles `USER32.dll!GetDialogBaseUnits`.
pub fn handle_get_dialog_base_units(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let return_value = u64::from(DIALOG_BASE_UNIT_X | (DIALOG_BASE_UNIT_Y << 16));

    ctx.finish(return_value)
}
/// Handles `USER32.dll!SetTimer`.
pub fn handle_set_timer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "SetTimer")?;

    let requested_timer_id = read_arg(engine, ArgReg::Rdx, "SetTimer")?;

    let interval_raw = read_arg(engine, ArgReg::R8, "SetTimer")?;

    let callback_address = read_arg(engine, ArgReg::R9, "SetTimer")?;

    // Thread timers (hwnd == 0) and any known window are accepted.
    let valid_window = window_handle == 0 || super::is_known_window(state, window_handle);

    let interval_low = interval_raw & u64::from(u32::MAX);

    let interval_ms = u32::try_from(interval_low).context("SetTimer interval does not fit u32")?;

    let return_value = if valid_window {
        let timer_id = if requested_timer_id == 0 {
            let generated_id = state.window_state().next_timer_id;

            state.window_state().next_timer_id = state
                .window_state()
                .next_timer_id
                .checked_add(1)
                .context("SetTimer identifier overflow")?;

            generated_id
        } else {
            requested_timer_id
        };

        if let Some(timer) = state.window_state().timers.iter_mut().find(|timer| {
            timer.window_handle == crate::handles::Hwnd::from(window_handle)
                && timer.timer_id == timer_id
        }) {
            timer.interval_ms = interval_ms;
            timer.callback_address = callback_address;
            timer.next_fire = timer_deadline(interval_ms);
        } else {
            state.window_state().timers.push(TimerRecord {
                window_handle: crate::handles::Hwnd::from(window_handle),
                timer_id,
                interval_ms,
                callback_address,
                next_fire: timer_deadline(interval_ms),
            });
        }

        tracing::debug!(
            target: "wiegui",
            hwnd = window_handle,
            timer_id,
            interval_ms,
            "SetTimer"
        );

        // The thread that gets the `WM_TIMER` may be asleep until a later timer.
        if let Some(owner) = state.window_owner_tid(crate::handles::Hwnd::from(window_handle)) {
            state.kernel.sync.wake_hub.send_to(owner);
        }

        timer_id
    } else {
        0
    };

    ctx.finish(return_value)
}
/// Handles `USER32.dll!KillTimer`.
pub fn handle_kill_timer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "KillTimer")?;

    let timer_id = read_arg(engine, ArgReg::Rdx, "KillTimer")?;

    let existed = state.window_state().timers.iter().any(|timer| {
        timer.window_handle == crate::handles::Hwnd::from(window_handle)
            && timer.timer_id == timer_id
    });

    tracing::debug!(
        target: "wiegui",
        hwnd = window_handle,
        timer_id,
        existed,
        "KillTimer"
    );

    if existed {
        state.window_state().timers.retain(|timer| {
            timer.window_handle != crate::handles::Hwnd::from(window_handle)
                || timer.timer_id != timer_id
        });
    }

    let return_value = u64::from(existed);

    ctx.finish(return_value)
}
/// Handles `USER32.dll!SetWindowsHookExW`.
pub fn handle_set_windows_hook_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    // Every argument is still read and validated — a malformed frame must fail
    // here exactly as it did before — but only `lpfn` is *stored*. Nothing in
    // the emulator dispatches through a hook yet: `SetWindowsHookExW`
    // registers, `UnhookWindowsHookEx` removes, and no message ever reaches a
    // hook procedure. Keeping the four parameters in `WindowsHookRecord` was
    // state with no reader, so the record holds the handle alone. When hook
    // dispatch is implemented, the fields come back *with* their consumer.
    let hook_type_raw = read_arg(engine, ArgReg::Rcx, "SetWindowsHookExW")?;

    let callback_address = read_arg(engine, ArgReg::Rdx, "SetWindowsHookExW")?;

    let module_handle_raw = read_arg(engine, ArgReg::R8, "SetWindowsHookExW")?;

    let thread_id_raw = read_arg(engine, ArgReg::R9, "SetWindowsHookExW")?;

    let _hook_type = low_i32(hook_type_raw, "SetWindowsHookExW hook type")?;
    let _module_handle = module_handle_raw;

    let thread_id_low = thread_id_raw & u64::from(u32::MAX);
    let _thread_id = u32::try_from(thread_id_low)
        .context("SetWindowsHookExW thread identifier does not fit u32")?;

    let return_value = if callback_address == 0 {
        0
    } else {
        let handle = state.window_state().next_windows_hook_handle.as_u64();

        state.window_state().next_windows_hook_handle = crate::handles::HookHandle::from(
            state
                .window_state()
                .next_windows_hook_handle
                .as_u64()
                .checked_add(1)
                .context("SetWindowsHookExW handle overflow")?,
        );

        state
            .window_state()
            .windows_hooks
            .push(WindowsHookRecord { handle });

        handle
    };

    ctx.finish(return_value)
}
/// Handles `USER32.dll!UnhookWindowsHookEx`.
pub fn handle_unhook_windows_hook_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hook_handle = read_arg(engine, ArgReg::Rcx, "UnhookWindowsHookEx")?;

    let existed = state
        .window_state()
        .windows_hooks
        .iter()
        .any(|hook| hook.handle == hook_handle);

    if existed {
        state
            .window_state()
            .windows_hooks
            .retain(|hook| hook.handle != hook_handle);
    }

    let return_value = u64::from(existed);

    ctx.finish(return_value)
}
/// One past the last id `RegisterWindowMessageA/W` may return (0xFFFF).
///
/// The first id handed out is 0xC000 (the start of the Windows-reserved
/// range); that seed lives in `WindowState::default` as
/// `next_registered_message`.
const REGISTERED_MESSAGE_LIMIT: u32 = 0x1_0000;

/// Handles `USER32.dll!RegisterWindowMessageW`.
pub fn handle_register_window_message_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_register_window_message_impl(ctx, "RegisterWindowMessageW")
}
/// Handles `USER32.dll!RegisterWindowMessageA`.
pub fn handle_register_window_message_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_register_window_message_impl(ctx, "RegisterWindowMessageA")
}

fn handle_register_window_message_impl(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let name_va = read_arg(engine, ArgReg::Rcx, api_name)?;

    let name = if api_name.ends_with('W') {
        read_guest_utf16_lossy(engine, name_va, 256)
            .with_context(|| format!("failed to read {api_name} message name"))?
    } else {
        read_guest_ansi_lossy(engine, name_va, 256)
            .with_context(|| format!("failed to read {api_name} message name"))?
    };

    // Windows matches registered-message names case-insensitively, so the
    // cache key is the lowercased name — the A and W variants share one entry.
    let key = name.to_ascii_lowercase();

    let return_value = if let Some(id) = state.window_state().registered_messages.get(&key) {
        u64::from(*id)
    } else if state.window_state().next_registered_message >= REGISTERED_MESSAGE_LIMIT {
        // The reserved range is exhausted; Windows returns zero on failure.
        0
    } else {
        let id = state.window_state().next_registered_message;

        state.window_state().next_registered_message = state
            .window_state()
            .next_registered_message
            .checked_add(1)
            .context("registered-message id overflow")?;

        state.window_state().registered_messages.insert(key, id);

        u64::from(id)
    };

    tracing::debug!(
        target: "wiegui",
        name = %name,
        message_id = return_value,
        "{api_name}"
    );

    ctx.finish(return_value)
}

/// Handles `USER32.dll!LoadStringW`.
pub fn handle_load_string_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_load_string_impl(ctx, true, "LoadStringW")
}
/// Handles `USER32.dll!LoadStringA`.
pub fn handle_load_string_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_load_string_impl(ctx, false, "LoadStringA")
}

/// Shared `LoadStringA/W` implementation.
///
/// Win64 ABI: `rcx` = hinst, `rdx` = string id, `r8` = output buffer,
/// `r9` = `cchMax`. Copies the module string into the guest buffer (UTF-16 as
/// stored in the resource for W; the ANSI/UTF-8 convention for A), truncates
/// to `cchMax - 1` chars, NUL-terminates, and returns the number of characters
/// copied excluding the NUL — 0 when the id is not found.
fn handle_load_string_impl(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let instance_handle = read_arg(engine, ArgReg::Rcx, api_name)?;
    let string_id_raw = read_arg(engine, ArgReg::Rdx, api_name)?;
    let buffer_va = read_arg(engine, ArgReg::R8, api_name)?;
    let max_characters_raw = read_arg(engine, ArgReg::R9, api_name)?;

    // API contract: LoadString string ids are u16 (anything wider cannot
    // address a parsed block).
    let string_id = u16::try_from(string_id_raw & u64::from(u16::MAX)).unwrap_or(0);
    let image_base = match instance_handle {
        0 => ctx.environment.image_base,
        module => module,
    };

    // No room at all asks for a pointer to the text in the module itself.
    if wide && max_characters_raw & u64::from(u32::MAX) == 0 {
        let found = crate::kernel32::module::string_resource(
            engine,
            image_base,
            string_id,
            state.ui_language(),
        );
        let (text_va, length) = found.unwrap_or((0, 0));
        engine.mem_write(buffer_va, &text_va.to_le_bytes())?;
        return ctx.finish(u64::from(length));
    }

    let text = if image_base == ctx.environment.image_base {
        resolve_string_text(state, string_id)
    } else {
        // A DLL's strings are read from its image.
        let language = state.ui_language();
        crate::kernel32::module::string_resource(engine, image_base, string_id, language)
            .map(|(text_va, length)| {
                let mut bytes = vec![0; usize::from(length).saturating_mul(2)];
                engine.mem_read(text_va, &mut bytes).map(|()| bytes)
            })
            .transpose()
            .context("failed to read a module's string")?
            .map(|bytes| {
                let (units, _) = bytes.as_chunks::<2>();
                let units: Vec<u16> = units.iter().map(|&unit| u16::from_le_bytes(unit)).collect();
                String::from_utf16_lossy(&units)
            })
            .unwrap_or_default()
    };

    let return_value = if text.is_empty() {
        // Not found (or empty string): Windows returns 0 either way.
        0
    } else {
        write_out_string(engine, buffer_va, max_characters_raw, &text, wide)?
    };

    tracing::debug!(
        target: "wiegui",
        instance_handle,
        string_id,
        text = %text,
        copied = return_value,
        "{api_name}"
    );

    ctx.finish(return_value)
}

/// Look up a string-table entry of the main EXE by id.
///
/// Block names are
/// 1-based in real rc.exe output, so the block id is `(id >> 4) + 1`. When a
/// block exists in several locales the UI language picks the block (exact
/// LANGID → neutral → en-US → first in directory order).
fn resolve_string_text(state: &WinApiState, string_id: u16) -> String {
    let block_id = (string_id >> 4).saturating_add(1);
    let slot = usize::from(string_id & 0xF);
    let ui_language = state.ui_language();
    let block = super::lang::resolve_block(
        state
            .process
            .main_module_strings
            .iter()
            .filter(|block| block.block == block_id)
            .map(|block| (u32::from(block.lang), block)),
        ui_language,
    );
    block
        .and_then(|block| block.strings.get(slot))
        .cloned()
        .unwrap_or_default()
}

/// The client size of a window as a drawing surface: at least one pixel a side.
pub(crate) fn window_client_size(state: &mut WinApiState, handle: u64) -> (i32, i32) {
    let (width, height) = window_client_extent(state, handle);
    (width.max(1), height.max(1))
}

/// The client size `GetClientRect` reports. A window with no height keeps its
/// width: Notepad++ makes its toolbar strip 1024x0 and lays it out from there.
pub(crate) fn window_client_extent(state: &mut WinApiState, handle: u64) -> (i32, i32) {
    let (width, height) = match super::find_window(state, handle) {
        Some(window) => (window.width, window.height),
        None => {
            let window = state.window_state();
            (window.window_width, window.window_height)
        }
    };
    (width.max(0), height.max(0))
}

/// Host-clock deadline for the next timer fire, `interval_ms` from now.
///
/// A zero interval is floored to 1 ms so a pathological `SetTimer(…, 0, …)`
/// cannot busy-loop the message pump.
#[must_use]
pub(crate) fn timer_deadline(interval_ms: u32) -> std::time::Instant {
    let delay = std::time::Duration::from_millis(u64::from(interval_ms.max(1)));
    let now = std::time::Instant::now();
    now.checked_add(delay).unwrap_or_else(|| {
        now.checked_add(std::time::Duration::from_secs(1))
            .unwrap_or(now)
    })
}

/// Handles `USER32.dll!CallWindowProcW`.
pub fn handle_call_window_proc_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_call_window_proc_impl(ctx, "CallWindowProcW")
}
/// Handles `USER32.dll!CallWindowProcA`.
pub fn handle_call_window_proc_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_call_window_proc_impl(ctx, "CallWindowProcA")
}

/// Shared `CallWindowProcA/W` implementation.
///
/// Win64 ABI: `rcx` = prevWndFunc, `rdx` = hWnd, `r8` = Msg, `r9` = wParam,
/// `[rsp+0x28]` = lParam.
///
/// The notepad subclass pattern is `SetWindowLongPtrW(hEdit, GWLP_WNDPROC,
/// EDIT_WndProc)`, which hands the guest WIE's default-control-proc marker
/// (0) as the "original" proc; `EDIT_WndProc` then forwards everything it
/// does not handle through `CallWindowProcW(hEdit, <that marker>, …)`.
/// So:
/// - `prevWndFunc == the window's subclass_original_wndproc` (0 for a fresh
///   control): run the host default control dispatch and return its LRESULT
///   to the guest subclass (the notepad flow, made exact).
/// - `prevWndFunc != 0`: call that proc, exactly like real Windows — bridged
///   through the same [`WinApiControlSignal::GuestCallbackRequested`]
///   machinery the host uses for guest WndProcs (this also covers chained
///   subclassing, where the displaced proc is another guest callback).
/// - `prevWndFunc == 0` on a window whose original is a non-zero value:
///   conservative 0 — real Windows would fault calling a NULL proc.
fn handle_call_window_proc_impl(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let prev_wndfunc = read_arg(engine, ArgReg::Rcx, api_name)?;
    let window_handle = read_arg(engine, ArgReg::Rdx, api_name)?;
    let message_raw = read_arg(engine, ArgReg::R8, api_name)?;
    let word_parameter = read_arg(engine, ArgReg::R9, api_name)?;
    let long_parameter =
        arg(engine, 4).with_context(|| format!("failed to read {api_name} lParam"))?;

    // Only the low 32 bits carry the message id.
    let message = low_u32(message_raw, "CallWindowProc message")?;

    let (original, unicode, is_control) =
        super::find_window(state, window_handle).map_or((0, false, false), |window| {
            (
                window.subclass_original_wndproc,
                window.unicode,
                window.control_kind.is_some(),
            )
        });

    // The original-marker path: run the host default control dispatch and
    // return its LRESULT to the guest subclass. The host-default variant is
    // used deliberately — the forwarded message must NOT re-enter the
    // subclass (that would loop subclass → CallWindowProc → subclass). A
    // nested signal (e.g. the default dispatch delivering EN_CHANGE to the
    // parent) propagates as a bridged guest callback whose completion
    // restores this very frame.
    if prev_wndfunc == original {
        if is_control
            && let Some(result) = dispatch_control_proc_host_default(
                engine,
                state,
                window_handle,
                message,
                word_parameter,
                long_parameter,
            )?
        {
            return ctx.finish(result);
        }
        // Non-control window (or an unhandled message): DefWindowProc-ish 0.
        return ctx.finish(0);
    }

    // A foreign (non-marker) proc: call it, as real Windows does.
    if prev_wndfunc != 0 {
        return Err(WinApiControlSignal::GuestCallbackRequested {
            request: GuestCallbackRequest {
                callback_address: prev_wndfunc,
                window_handle,
                message,
                word_parameter,
                long_parameter,
                unicode,
                outer_return: OuterReturn::Passthrough,
            },
        }
        .into());
    }

    // prev_wndfunc == 0 but the window recorded a non-zero original:
    // conservative zero rather than calling a NULL proc (documented).
    ctx.finish(0)
}
