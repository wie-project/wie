//! The message pump core: Peek/Get/Send/Dispatch, Translate, Def*Proc, and
//! Post* (split from the former `message.rs`).
//!
//! Filter/synthesis helpers live in [`synth`]; the class-registry handlers
//! (RegisterClass/UnregisterClass/...) live in [`class`].

use super::{
    Context, GuestCallbackRequest, HandlerContext, MessageQueueIdlePolicy, Msg, Result, WM_CHAR,
    WM_CLOSE, WM_DEADCHAR, WM_DESTROY, WM_ERASEBKGND, WM_GETFONT, WM_KEYDOWN, WM_KEYUP,
    WM_MDICREATE, WM_PAINT, WM_QUIT, WM_SETFONT, WM_SYSCHAR, WM_SYSDEADCHAR, WM_SYSKEYDOWN,
    WM_SYSKEYUP, WinApiControlSignal, WinApiHandlerResult, WinApiState, WinMsg,
    create_mdi_child_from_struct, dispatch_control_proc, find_window, find_window_mut,
    is_known_window, with_typed_read, write_message_structure,
};
use super::{SC_CLOSE, SC_MOVE};
use crate::OuterReturn;
use crate::capability::PresentAccess;
use crate::guest_call;
use crate::kernel32::low_u32;
use crate::state::WindowFlags;
use crate::win64_args::arg;
use crate::win64_args::{ArgReg, read_arg};

mod class;
mod synth;

pub use class::{
    handle_get_window_dc, handle_register_class_a, handle_register_class_w,
    handle_set_window_long_a, handle_set_window_long_w, handle_unregister_class_a,
    handle_unregister_class_w, handle_validate_rect,
};
pub(crate) use synth::{descends_from_window, erase_window_background};
use synth::{first_matching_message, retarget_keyboard_messages, synthesize_idle_messages};

/// Handles `USER32.dll!PeekMessageA`.
pub fn handle_peek_message_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if let Some(frame) = guest_call::in_flight(ctx)? {
        return run_get_message_hook(ctx, frame);
    }
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let message_address = read_arg(engine, ArgReg::Rcx, "PeekMessageA")?;

    let window_filter = read_arg(engine, ArgReg::Rdx, "PeekMessageA")?;

    let minimum_message_raw = read_arg(engine, ArgReg::R8, "PeekMessageA")?;

    let maximum_message_raw = read_arg(engine, ArgReg::R9, "PeekMessageA")?;

    // wRemoveMsg is the 5th argument; an unreadable slot degrades to 0
    // (`PM_NOREMOVE`). Its other bits (`PM_NOYIELD`, `PM_QS_*`) remove nothing.
    const PM_REMOVE: u64 = 1;
    let removes = arg(engine, 4).is_ok_and(|flags| flags & PM_REMOVE != 0);

    let minimum_message = low_u32(minimum_message_raw, "PeekMessageA minimum message")?;

    let maximum_message = low_u32(maximum_message_raw, "PeekMessageA maximum message")?;

    // Keyboard messages go to the focus window; rewrite before the filter scan
    // so the filter and the returned MSG both carry the effective target.
    retarget_keyboard_messages(state);

    // Every dequeue reads ONLY the calling thread's sub-queue (Windows: one
    // message queue per thread).
    let tid = state.kernel.threads.current_tid();

    let matching_index = {
        let queue = state.lock_message_queue();
        first_matching_message(
            state,
            window_filter,
            minimum_message,
            maximum_message,
            queue.queues.messages(tid),
        )
    };

    let return_value = if let Some(index) = matching_index {
        let queued = if removes {
            // PM_REMOVE: remove from queue.
            state
                .lock_message_queue()
                .queues
                .queue_for(tid)
                .remove(index)
        } else {
            // PM_NOREMOVE: leave in queue. Index is from `position` on this sub-queue.
            let queue = state.lock_message_queue();
            queue
                .queues
                .messages(tid)
                .get(index)
                .cloned()
                .context("PeekMessageA matching index vanished")?
        };
        tracing::debug!(
            target: "wiegui",
            message = queued.message,
            hwnd = queued.window_handle.as_u64(),
            "PeekMessage: returning message"
        );
        read_message(engine, state, message_address, &queued)?;
        1
    } else if synthesize_idle_messages(state, window_filter, minimum_message, maximum_message)? {
        // A WM_TIMER / WM_PAINT was queued; return it on this same call.
        let mut queue = state.lock_message_queue();
        let messages = queue.queues.queue_for(tid);
        let synthesized_index = first_matching_message(
            state,
            window_filter,
            minimum_message,
            maximum_message,
            messages,
        );
        let Some(synthesized_index) = synthesized_index else {
            drop(queue);
            return ctx.finish(0);
        };
        let queued = if removes {
            // PM_REMOVE: remove from queue.
            messages.remove(synthesized_index)
        } else {
            // PM_NOREMOVE: leave in queue.
            messages
                .get(synthesized_index)
                .cloned()
                .context("PeekMessageA synthesized index vanished")?
        };
        drop(queue);
        tracing::debug!(
            target: "wiegui",
            message = queued.message,
            hwnd = queued.window_handle.as_u64(),
            "PeekMessage: returning synthesized message"
        );
        read_message(engine, state, message_address, &queued)?;
        1
    } else {
        // Queue-empty quiescence for PeekMessage-driven loops. SDL-style games
        // pump PeekMessageW and never park on GetMessage, so the pump's
        // WaitingForMessage drain never fires for them — without this, every
        // coalesced frame stays unpublished and the host window shows its
        // initial fill forever. Same semantics as that drain: one frame per
        // full repaint cycle, then the pull-half reconcile.
        state.drain_pending_publishes();
        state.reconcile_and_publish();
        return ctx.finish(0);
    };

    finish_read(ctx, return_value, message_address, removes)
}
/// Handles `USER32.dll!CallMsgFilterA/W`.
///
/// Returns FALSE so the message continues through the normal dispatch path
/// (no installed WH_MSGFILTER/WH_SYSMSGFILTER hooks).
pub fn handle_call_msg_filter(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _msg_va = read_arg(engine, ArgReg::Rcx, api_name)?;
    let _code = read_arg(engine, ArgReg::Rdx, api_name)?;

    ctx.finish(0)
}
/// Handles `USER32.dll!PostMessageA`.
pub fn handle_post_message_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "PostMessageA")?;

    let message_raw = read_arg(engine, ArgReg::Rdx, "PostMessageA")?;

    let word_parameter = read_arg(engine, ArgReg::R8, "PostMessageA")?;

    let long_parameter = read_arg(engine, ArgReg::R9, "PostMessageA")?;

    let message = low_u32(message_raw, "PostMessageA message")?;

    // HWND_BROADCAST (0xFFFF) and thread messages (NULL=0) are still not
    // supported, so the gate remains narrower than real Windows. (Thread
    // messages now DO route per-thread, but only via `PostThreadMessageW`.)
    let valid_window = is_known_window(state, window_handle);

    if valid_window {
        // Routes to the queue of the thread that owns the window, NOT the
        // caller's: with per-thread queues a message posted to a foreign
        // window must land in that window's thread's queue.
        state.post_message(
            crate::handles::Hwnd::from(window_handle),
            message,
            word_parameter,
            long_parameter,
        )?;
        return ctx.finish(1);
    }

    let caller = state.process.process_id;
    let posted = crate::present::peer_windows::post(
        window_handle,
        caller,
        message,
        word_parameter,
        long_parameter,
    );
    ctx.finish(u64::from(posted))
}
/// Handles `USER32.dll!SendMessageA`.
pub fn handle_send_message_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_send_message(ctx, false, "SendMessageA")
}
/// Handles `USER32.dll!SendMessageW`.
pub fn handle_send_message_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_send_message(ctx, true, "SendMessageW")
}
pub(crate) fn handle_send_message(
    ctx: &mut HandlerContext<'_>,
    prefer_unicode: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, api_name)?;

    let message_raw = read_arg(engine, ArgReg::Rdx, api_name)?;

    let word_parameter = read_arg(engine, ArgReg::R8, api_name)?;

    let long_parameter = read_arg(engine, ArgReg::R9, api_name)?;

    let message = u32::try_from(message_raw & u64::from(u32::MAX))
        .with_context(|| format!("{api_name} message does not fit u32"))?;

    tracing::debug!(
        target: "wiegui",
        api = %api_name,
        message,
        hwnd = window_handle,
        "SendMessage"
    );

    // WM_ERASEBKGND is handled host-side (DefWindowProc semantics): fill the
    // class-brush background without invoking a guest WndProc.
    if message == WM_ERASEBKGND {
        let erased = erase_window_background(state, window_handle);
        return ctx.finish(u64::from(erased));
    }

    // MDI client windows have no guest WndProc; WM_MDICREATE is handled here.
    if message == WM_MDICREATE {
        let child = create_mdi_child_from_struct(engine, state, long_parameter, prefer_unicode)
            .with_context(|| format!("failed to handle WM_MDICREATE in {api_name}"))?;

        return ctx.finish(child);
    }

    if let Some(target_window) = super::find_window(state, window_handle)
        && target_window.window_proc != 0
    {
        // Synchronous send: do not return yet; runtime bridges into WndProc.
        let unicode = if prefer_unicode {
            true
        } else {
            target_window.unicode
        };

        return Err(WinApiControlSignal::GuestCallbackRequested {
            request: GuestCallbackRequest {
                callback_address: target_window.window_proc,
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

    // Built-in controls have no guest WndProc; route to the host-side control
    // WndProc instead of returning the neutral zero.
    let is_control = super::find_window(state, window_handle)
        .is_some_and(|window| window.control_kind.is_some());
    if is_control
        && let Some(result) = dispatch_control_proc(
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

    // Modal dialogs have a dialog proc instead of a guest WndProc; bridge
    // synchronous sends (e.g. WM_COMMAND from a timer) straight to it.
    //
    // shortcut: a dialog proc is not asked about WM_NOTIFYFORMAT; ask it first
    // when one answers other than its own A or W.
    if let Some(dialog_window) = super::find_window(state, window_handle)
        && dialog_window.dialog_proc != 0
        && WinMsg::from(message) != WinMsg::WM_NOTIFYFORMAT
    {
        return Err(WinApiControlSignal::from(super::dialog::proc_request(
            dialog_window,
            message,
            word_parameter,
            long_parameter,
        ))
        .into());
    }

    // A window with no WndProc at all (no guest proc, not a control, not a
    // dialog): DefWindowProc semantics for the font messages so WM_SETFONT
    // still stores the font and WM_GETFONT still returns it.
    if message == WM_SETFONT {
        super::window::set_window_font(state, window_handle, word_parameter, long_parameter);
        return ctx.finish(0);
    }
    if message == WM_GETFONT {
        let font = super::window::window_font(state, window_handle);
        return ctx.finish(font);
    }
    if WinMsg::from(message) == WinMsg::WM_NOTIFYFORMAT {
        let format = notify_format(state, window_handle);
        return ctx.finish(format);
    }

    ctx.finish(0)
}
/// The `WH_GETMESSAGE` hook of thread `tid` that comes after `handle` in the
/// chain, or the first one. The newest hook comes first.
fn get_message_hook(state: &WinApiState, tid: u32, after: Option<u64>) -> Option<u64> {
    const WH_GETMESSAGE: i32 = 3;
    state
        .try_window_state()?
        .windows_hooks
        .iter()
        .rev()
        .skip_while(|hook| after.is_some_and(|handle| hook.handle != handle))
        .skip(usize::from(after.is_some()))
        .find(|hook| hook.kind == WH_GETMESSAGE && (hook.thread_id == 0 || hook.thread_id == tid))
        .map(|hook| hook.procedure)
}

/// Finish a `GetMessage`/`PeekMessage` that filled the `MSG` at `message`,
/// after the thread's `WH_GETMESSAGE` hook has seen it.
fn finish_read(
    ctx: &mut HandlerContext<'_>,
    return_value: u64,
    message: u64,
    removes: bool,
) -> Result<WinApiHandlerResult> {
    let tid = ctx.state.current_tid();
    let Some(procedure) = get_message_hook(ctx.state, tid, None) else {
        return ctx.finish(return_value);
    };
    let frame = guest_call::open(ctx, [return_value, message, u64::from(removes), procedure])?;
    run_get_message_hook(ctx, frame)
}

/// Enter the hook procedure `finish_read` found, or finish once it returned.
fn run_get_message_hook(
    ctx: &mut HandlerContext<'_>,
    frame: guest_call::CallFrame,
) -> Result<WinApiHandlerResult> {
    const HC_ACTION: u64 = 0;
    let [return_value, message, removes, procedure] = frame.seeds;
    let script = [guest_call::Step::Function {
        address: procedure,
        args: [HC_ACTION, removes, message, 0].map(guest_call::Arg::Value),
        result: None,
    }];
    match guest_call::drive(ctx, &script)? {
        guest_call::Outcome::Pending(pending) => Ok(pending),
        guest_call::Outcome::Done { .. } => ctx.finish(return_value),
    }
}

/// Handles `USER32.dll!CallNextHookEx`.
pub fn handle_call_next_hook_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if guest_call::in_flight(ctx)?.is_none() {
        let hook = read_arg(ctx.engine, ArgReg::Rcx, "CallNextHookEx")?;
        let code = read_arg(ctx.engine, ArgReg::Rdx, "CallNextHookEx")?;
        let word_parameter = read_arg(ctx.engine, ArgReg::R8, "CallNextHookEx")?;
        let long_parameter = read_arg(ctx.engine, ArgReg::R9, "CallNextHookEx")?;
        let tid = ctx.state.current_tid();
        let Some(procedure) = get_message_hook(ctx.state, tid, Some(hook)) else {
            return ctx.finish(0);
        };
        let _frame = guest_call::open(ctx, [code, word_parameter, long_parameter, procedure])?;
    }
    let frame = guest_call::open(ctx, [0; guest_call::SEED_SLOTS])?;
    let [code, word_parameter, long_parameter, procedure] = frame.seeds;
    let script = [guest_call::Step::Function {
        address: procedure,
        args: [code, word_parameter, long_parameter, 0].map(guest_call::Arg::Value),
        result: None,
    }];
    match guest_call::drive(ctx, &script)? {
        guest_call::Outcome::Pending(pending) => Ok(pending),
        guest_call::Outcome::Done { .. } => {
            let result = ctx.engine.read_rax().context("read a hook's result")?;
            ctx.finish(result)
        }
    }
}
/// Have the calling thread hear of posts from here on, before it looks at its
/// queue: the host posts without the WinAPI lock, so a message can land between
/// the look and the park.
fn listen_for_posts(state: &WinApiState) {
    let tid = state.kernel.threads.current_tid();
    let _inbox = state.kernel.sync.wake_hub.inbox_for(tid);
}

/// The signal for an empty `GetMessage` queue on the calling thread.
///
/// The primary thread yields to the runtime pump (`WaitingForMessage`). A worker
/// parks until something is sent to it, or its next `WM_TIMER` is due, and then
/// runs `GetMessage` again.
fn wait_for_message(state: &WinApiState) -> anyhow::Error {
    let tid = state.kernel.threads.current_tid();
    if tid == state.lock_message_queue().primary_tid {
        return WinApiControlSignal::WaitingForMessage.into();
    }
    WinApiControlSignal::HostPark {
        reason: crate::HostParkReason::Message {
            until: state.idle_message_deadline(tid),
        },
    }
    .into()
}

/// Handle an empty message queue in `GetMessageA/W`.
///
/// `ExitOnIdle` synthesizes a `WM_QUIT` so the guest performs its normal
/// teardown; `YieldOnIdle` yields back to the runtime (`WaitingForMessage`).
fn empty_queue_result(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    message_address: u64,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    // A modal dialog is open: never synthesize the regression-mode WM_QUIT —
    // it would close the dialog the instant it opens. Yield so the runtime can
    // keep the guest alive (the dialog's own EndDialog posts the real quit).
    if state.lock_message_queue().dialog_depth > 0 {
        return Err(wait_for_message(state));
    }

    let return_value = match state.window_state().message_queue_idle_policy {
        MessageQueueIdlePolicy::ExitOnIdle => {
            /*
             * Regression mode: represent an empty queue as a synthetic
             * WM_QUIT so the guest performs its normal teardown.
             */
            let tid = state.kernel.threads.current_tid();
            let mut queue = state.lock_message_queue();
            queue.push_to(tid, crate::handles::Hwnd::NULL, WM_QUIT, 0, 0)?;
            // `push_to` appends, but this synthetic WM_QUIT is returned
            // directly to the guest (never left in the queue) — take it back
            // out of THIS thread's sub-queue.
            let quit_message = queue
                .queues
                .pop_back(tid)
                .context("synthesized WM_QUIT vanished")?;
            drop(queue);
            read_message(engine, state, message_address, &quit_message)?;

            0
        }

        MessageQueueIdlePolicy::YieldOnIdle => {
            return Err(wait_for_message(state));
        }
    };

    let return_address = engine
        .return_from_win64_api(return_value)
        .with_context(|| format!("failed to return from {api_name}"))?;

    Ok(WinApiHandlerResult {
        return_address,
        return_value,
    })
}

/// Handles `USER32.dll!GetMessageA`.
pub fn handle_get_message_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if let Some(frame) = guest_call::in_flight(ctx)? {
        return run_get_message_hook(ctx, frame);
    }
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let message_address = read_arg(engine, ArgReg::Rcx, "GetMessageA")?;

    let window_filter = read_arg(engine, ArgReg::Rdx, "GetMessageA")?;

    let minimum_message_raw = read_arg(engine, ArgReg::R8, "GetMessageA")?;

    let maximum_message_raw = read_arg(engine, ArgReg::R9, "GetMessageA")?;

    let minimum_message = low_u32(minimum_message_raw, "GetMessageA minimum message")?;

    let maximum_message = low_u32(maximum_message_raw, "GetMessageA maximum message")?;

    listen_for_posts(state);

    // Keyboard messages go to the focus window; rewrite before the filter scan
    // so the filter and the returned MSG both carry the effective target.
    retarget_keyboard_messages(state);

    // Every dequeue reads ONLY the calling thread's sub-queue (Windows: one
    // message queue per thread).
    let tid = state.kernel.threads.current_tid();

    let matching_index = {
        let queue = state.lock_message_queue();
        first_matching_message(
            state,
            window_filter,
            minimum_message,
            maximum_message,
            queue.queues.messages(tid),
        )
    };

    let return_value = if message_address == 0 {
        // GetMessage returns -1 on failure.
        u64::from(u32::MAX)
    } else if let Some(index) = matching_index {
        let queued = state
            .lock_message_queue()
            .queues
            .queue_for(tid)
            .remove(index);

        tracing::debug!(
            target: "wiegui",
            message = queued.message,
            hwnd = queued.window_handle.as_u64(),
            "GetMessage: returning message"
        );
        read_message(engine, state, message_address, &queued)?;

        u64::from(queued.message != WM_QUIT)
    } else if synthesize_idle_messages(state, window_filter, minimum_message, maximum_message)? {
        // A WM_TIMER / WM_PAINT was queued; re-scan once and return it.
        let mut queue = state.lock_message_queue();
        let messages = queue.queues.queue_for(tid);
        let Some(synthesized_index) = first_matching_message(
            state,
            window_filter,
            minimum_message,
            maximum_message,
            messages,
        ) else {
            drop(queue);
            // The synthesized message matched by construction; if it vanished
            // anyway, fall through to the empty-queue policy.
            return empty_queue_result(engine, state, message_address, "GetMessageA");
        };
        let queued = messages.remove(synthesized_index);
        drop(queue);
        tracing::debug!(
            target: "wiegui",
            message = queued.message,
            hwnd = queued.window_handle.as_u64(),
            "GetMessage: returning synthesized message"
        );
        read_message(engine, state, message_address, &queued)?;

        u64::from(queued.message != WM_QUIT)
    } else {
        return empty_queue_result(engine, state, message_address, "GetMessageA");
    };

    if message_address == 0 {
        return ctx.finish(return_value);
    }
    finish_read(ctx, return_value, message_address, true)
}
/// Handles `USER32.dll!TranslateMessage`.
pub fn handle_translate_message(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let message_address = read_arg(engine, ArgReg::Rcx, "TranslateMessage")?;

    let translated = if message_address == 0 {
        false
    } else {
        // One shared-lock borrow instead of a per-field read; the MSG layout
        // lives in `crate::guest_layout::Msg` (message @8).
        let message = with_typed_read::<Msg, _, _>(engine, message_address, |msg| Ok(msg.message))
            .context("failed to read MSG for TranslateMessage")?;

        matches!(
            message,
            WM_KEYDOWN
                | WM_KEYUP
                | WM_CHAR
                | WM_DEADCHAR
                | WM_SYSKEYDOWN
                | WM_SYSKEYUP
                | WM_SYSCHAR
                | WM_SYSDEADCHAR
        )
    };

    let return_value = u64::from(translated);

    ctx.finish(return_value)
}
pub(crate) fn handle_default_window_procedure(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;

    let hwnd = read_arg(engine, ArgReg::Rcx, "DefWindowProc")?;
    let message_raw = read_arg(engine, ArgReg::Rdx, "DefWindowProc")?;
    let msg = low_u32(message_raw, "DefWindowProc message")?;
    let wparam = read_arg(engine, ArgReg::R8, "DefWindowProc")?;
    let lparam = read_arg(engine, ArgReg::R9, "DefWindowProc")?;

    tracing::trace!(
        target: "wiegui",
        hwnd,
        message = msg,
        "DefWindowProc fallthrough"
    );

    let return_value: u64 = match WinMsg::from(msg) {
        WinMsg::WM_NCCREATE => {
            // Windows answers TRUE: a WndProc that leaves WM_NCCREATE to
            // DefWindowProc keeps the window, so answering 0 would abort every
            // normal creation (Chromium's `gfx::WindowImpl::Init` does exactly
            // this and stores its handle here).
            1
        }
        WinMsg::WM_CLOSE => {
            // Post WM_DESTROY to self
            tracing::debug!(
                target: "wiegui",
                hwnd,
                "DefWindowProc: WM_CLOSE -> WM_DESTROY"
            );
            // Same thread as the window: `post_message` routes to the owner.
            state.post_message(crate::handles::Hwnd::from(hwnd), WM_DESTROY, 0, 0)?;
            0
        }
        WinMsg::WM_ERASEBKGND => {
            // DefWindowProc fills the class-brush background and returns
            // nonzero when a brush erased it (host-side, no guest callback).
            let erased = if crate::gdi32::is_memory_dc(state, wparam) {
                erase_bitmap(engine, state, hwnd, wparam)?
            } else {
                erase_window_background(state, hwnd)
            };
            u64::from(erased)
        }
        // shortcut: neither the frame nor the children are printed; do them when a
        // program shows such a picture instead of the window.
        WinMsg::WM_PRINT => {
            const PRF_CLIENT: u64 = 4;
            const PRF_ERASEBKGND: u64 = 8;
            // One part per call: the next one starts over without it.
            let part = if lparam & PRF_ERASEBKGND != 0 {
                Some((PRF_ERASEBKGND, WM_ERASEBKGND, 0))
            } else if lparam & PRF_CLIENT != 0 {
                Some((PRF_CLIENT, WinMsg::WM_PRINTCLIENT.as_u32(), lparam))
            } else {
                None
            };
            if let Some((flag, message, parameter)) = part {
                engine.write_r9(lparam & !flag)?;
                let parameters = (wparam, parameter);
                if let Some(request) = crate::user32::popup_menu::call_window_then_again(
                    engine, state, hwnd, message, parameters,
                )? {
                    return Err(WinApiControlSignal::from(request).into());
                }
            }
            0
        }
        WinMsg::WM_ACTIVATE => {
            if let Some(signal) =
                super::window::default_activate(state, engine, hwnd, wparam, hwnd)?
            {
                return Err(signal.into());
            }
            0
        }
        WinMsg::WM_SETCURSOR => {
            // Cursor handled: unconditional success.
            1
        }
        WinMsg::WM_RBUTTONUP => {
            crate::user32::popup_menu::default_right_click(state, hwnd, lparam)?;
            0
        }
        WinMsg::WM_CONTEXTMENU | WinMsg::WM_MOUSEWHEEL | WinMsg::WM_MOUSEHWHEEL => {
            crate::user32::popup_menu::pass_to_parent(state, hwnd, msg, wparam, lparam)?
        }
        WinMsg::WM_IME_COMPOSITION => {
            crate::imm32::default_composition(state, hwnd, lparam)?;
            0
        }
        WinMsg::WM_SETFONT => {
            // Store the HFONT on the window; a non-zero redraw flag (lparam)
            // invalidates it so the next repaint uses the new font.
            super::window::set_window_font(state, hwnd, wparam, lparam);
            0
        }
        WinMsg::WM_GETFONT => super::window::window_font(state, hwnd),
        WinMsg::WM_NOTIFYFORMAT => notify_format(state, hwnd),
        WinMsg::WM_PAINT => {
            // F2 no-black: DefWindowProc validates the window, but it must
            // also honor the pending erase — real Windows runs WM_ERASEBKGND
            // before WM_PAINT, and when the guest swallowed the erase
            // (RNotepad returns 1 from WM_ERASEBKGND without erasing) the
            // class brush never fired. Without this, a zero-initialized DIB
            // publishes unpainted black. The erase fills the client with the
            // class-brush color (or the system background color when the
            // class has no brush); a later guest repaint overwrites it.
            let erase_pending = find_window(state, hwnd)
                .is_some_and(|window| window.flags.contains(WindowFlags::ERASE_BACKGROUND));
            if erase_pending && !erase_window_background(state, hwnd) {
                erase_with_system_background(state, hwnd);
            }
            if let Some(window) = find_window_mut(state, hwnd) {
                window.invalidated = false;
                // `erase_window_background` consumes the flag when it filled;
                // clear it here for the no-brush fallback (nothing to erase).
                window.flags.remove(WindowFlags::ERASE_BACKGROUND);
                window.flags.remove(WindowFlags::UPDATE_PENDING);
            }
            0
        }
        WinMsg::WM_SYSCOMMAND if wparam == SC_CLOSE => {
            // Same as WM_CLOSE
            state.post_message(crate::handles::Hwnd::from(hwnd), WM_CLOSE, 0, 0)?;
            0
        }
        WinMsg::WM_NCCALCSIZE => {
            super::window::default_calc_size(state, hwnd);
            0
        }
        WinMsg::WM_NCHITTEST => super::window::HTCLIENT,
        WinMsg::WM_NCLBUTTONDOWN if wparam == super::window::HTCAPTION => {
            super::window::begin_move(state, hwnd);
            0
        }
        // SC_MOVE by mouse: what a borderless guest sends to be dragged.
        WinMsg::WM_SYSCOMMAND if wparam == SC_MOVE | super::window::HTCAPTION => {
            super::window::begin_move(state, hwnd);
            0
        }
        WinMsg::WM_NCLBUTTONDBLCLK if wparam == super::window::HTCAPTION => {
            if let Some((root, command)) = super::window::caption_double_click(state, hwnd)
                && let Some(request) = super::window::show_window(state, engine, root, command, 0)?
            {
                return Err(WinApiControlSignal::from(request).into());
            }
            0
        }
        WinMsg::WM_SYSCOMMAND => {
            if let Some(command) = super::window::sys_command_show(wparam)
                && let Some(request) = super::window::show_window(state, engine, hwnd, command, 0)?
            {
                return Err(WinApiControlSignal::from(request).into());
            }
            0
        }
        WinMsg::WM_WINDOWPOSCHANGED => {
            if let Some(signal) = super::window::default_pos_changed(state, engine, hwnd, lparam)? {
                return Err(signal.into());
            }
            0
        }
        _ => 0,
    };

    ctx.finish(return_value)
}

/// The default answer to `WM_NOTIFYFORMAT`: whether the common controls below
/// `hwnd` send it the A or the W form of their notifications.
fn notify_format(state: &mut WinApiState, hwnd: u64) -> u64 {
    const NFR_ANSI: u64 = 1;
    const NFR_UNICODE: u64 = 2;
    let unicode = find_window(state, hwnd).is_none_or(|window| {
        if window.dialog_proc != 0 {
            window.dialog_unicode
        } else {
            window.unicode
        }
    });
    if unicode { NFR_UNICODE } else { NFR_ANSI }
}

/// Fill the memory DC `hdc` with the class brush of `hwnd`; whether it has one.
fn erase_bitmap(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    hwnd: u64,
    hdc: u64,
) -> Result<bool> {
    let size = find_window(state, hwnd).map(|window| (window.width, window.height));
    let (Some(color), Some((width, height))) = (synth::class_brush_color(state, hwnd), size) else {
        return Ok(false);
    };
    let whole = crate::gdi32::IRect::from_xywh(0, 0, width, height);
    crate::gdi32::fill_area(engine, state, hdc, whole, color)
}

/// F2 no-black fallback: fill `hwnd`'s background with the system default
/// (`COLOR_WINDOW`) when its class has no brush.
///
/// `erase_window_background` no-ops for brush-less classes (it returns
/// `false`, matching DefWindowProc's WM_ERASEBKGND result of 0), but the
/// WM_PAINT path must still prevent a zero-initialized DIB from publishing
/// unpainted black. The fill covers the window's rect inside the owning
/// surface; like the class-brush erase, the color is recorded as the
/// surface's background so the presenter clears with it.
fn erase_with_system_background(state: &mut WinApiState, hwnd: u64) {
    let Some(info) = crate::gdi32::resolve_drawn_window(state, hwnd) else {
        return;
    };
    let (width, height) =
        find_window(state, hwnd).map_or((0, 0), |window| (window.width, window.height));
    if width <= 0 || height <= 0 {
        return;
    }
    let color = crate::user32::sys_color(crate::user32::COLOR_WINDOW); // white
    crate::gdi32::fill_rect_surface(
        state,
        info.hwnd,
        info.width,
        info.height,
        info.offset_x,
        info.offset_y,
        width,
        height,
        color,
    );
    state.set_background_color(info.hwnd, color);
}

/// Only `WM_SETTEXT` depends on the A or W of `DefWindowProc`.
fn is_set_text(ctx: &mut HandlerContext<'_>) -> Result<bool> {
    let message = read_arg(ctx.engine, ArgReg::Rdx, "DefWindowProc")?;
    Ok(low_u32(message, "DefWindowProc message")? == WinMsg::WM_SETTEXT.as_u32())
}

/// Handles `USER32.dll!DefWindowProcA`.
pub fn handle_def_window_proc_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if is_set_text(ctx)? {
        return super::window::default_set_text(ctx, false);
    }
    handle_default_window_procedure(ctx)
}
/// Handles `USER32.dll!DefWindowProcW`.
pub fn handle_def_window_proc_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if is_set_text(ctx)? {
        return super::window::default_set_text(ctx, true);
    }
    handle_default_window_procedure(ctx)
}
/// Handles `USER32.dll!DefFrameProcA`.
pub fn handle_def_frame_proc_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_default_window_procedure(ctx)
}
/// Handles `USER32.dll!DefFrameProcW`.
pub fn handle_def_frame_proc_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_default_window_procedure(ctx)
}
/// Handles `USER32.dll!DefMDIChildProcA`.
pub fn handle_def_mdi_child_proc_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_default_window_procedure(ctx)
}
/// Handles `USER32.dll!DefMDIChildProcW`.
pub fn handle_def_mdi_child_proc_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_default_window_procedure(ctx)
}
/// Handles `USER32.dll!DispatchMessageA`.
pub fn handle_dispatch_message_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if let Some(result) = crate::webview2::events::resume(ctx)? {
        return Ok(result);
    }
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let message_address = read_arg(engine, ArgReg::Rcx, "DispatchMessageA")?;

    if message_address == 0 {
        return ctx.finish(0);
    }

    // One shared-lock borrow instead of four per-field reads; the MSG layout
    // + pinned offsets live in `crate::guest_layout::Msg` (hwnd @0, message
    // @8, wParam @16, lParam @24).
    let (window_handle, message, word_parameter, long_parameter) =
        with_typed_read::<Msg, _, _>(engine, message_address, |msg| {
            Ok((msg.hwnd, msg.message, msg.wparam, msg.lparam))
        })
        .context("failed to read MSG for DispatchMessageA")?;

    if message == crate::webview2::events::MESSAGE {
        return crate::webview2::events::deliver(ctx, word_parameter);
    }
    if message == crate::desktop::DELIVER_URL_MESSAGE {
        return deliver_open_url(ctx);
    }

    // WM_ERASEBKGND is handled host-side (DefWindowProc semantics) — the
    // class-brush fill happens here and DispatchMessage returns TRUE, exactly
    // what a guest WndProc passing the message to DefWindowProc would report.
    if message == WM_ERASEBKGND {
        let erased = erase_window_background(state, window_handle);
        let return_value = u64::from(erased);
        return ctx.finish(return_value);
    }

    let target_window = state
        .window_state()
        .windows
        .iter()
        .find(|window| window.handle == crate::handles::Hwnd::from(window_handle));

    /*
     * Thread messages have hwnd == NULL and therefore no target WndProc.
     * Runtime-owned system controls currently also have window_proc == 0.
     * Both cases retain the old neutral DispatchMessageA behavior.
     */
    let Some(target_window) = target_window else {
        return ctx.finish(0);
    };

    // Extract the Copy fields so the record borrow ends before the control
    // dispatch (which needs the state mutably).
    let window_proc = target_window.window_proc;
    let control_kind = target_window.control_kind;
    let unicode = target_window.unicode;
    let dialog_proc = target_window.dialog_proc;

    // The class name is what tells the SDL2 helper window from the real one.
    tracing::debug!(
        target: "wiegui",
        message,
        hwnd = window_handle,
        route = if window_proc != 0 {
            "wndproc"
        } else if control_kind.is_some() {
            "control"
        } else if dialog_proc != 0 {
            "dialog"
        } else {
            "none"
        },
        "DispatchMessage"
    );

    if let Some(signal) = super::window::peer_request(
        state,
        engine,
        window_handle,
        message,
        word_parameter,
        long_parameter,
    )? {
        return signal.map_or_else(|| ctx.finish(0), |signal| Err(signal.into()));
    }

    let mut word_parameter = word_parameter;
    if word_parameter == super::window::HOST_GEOMETRY_WPARAM {
        let signal = if message == WinMsg::WM_SIZE.as_u32() {
            super::window::host_resize(state, engine, window_handle, long_parameter)?
        } else if message == WinMsg::WM_MOVE.as_u32() {
            super::window::host_move(state, engine, window_handle, long_parameter)?
        } else {
            None
        };
        if let Some(signal) = signal {
            return Err(signal.into());
        }
        word_parameter = 0;
    }

    if window_proc == 0 {
        // Built-in controls have no guest WndProc; route to the host-side
        // control WndProc instead of returning the neutral zero.
        if control_kind.is_some()
            && let Some(result) = dispatch_control_proc(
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

        // Modal dialogs have no guest WndProc but a dialog proc. WM_PAINT
        // paints the dialog face into the owner surface first; everything
        // (WM_COMMAND, WM_CLOSE, ...) bridges to the dialog proc, which may
        // draw more on the face (the sample of the font dialog).
        if dialog_proc != 0 {
            if message == WM_PAINT {
                super::dialog::paint_dialog(state, window_handle);
            }
            let Some(dialog) = super::find_window(state, window_handle) else {
                return ctx.finish(0);
            };
            let request =
                super::dialog::proc_request(dialog, message, word_parameter, long_parameter);
            return Err(WinApiControlSignal::from(request).into());
        }

        return ctx.finish(0);
    }

    /*
     * Do not return from DispatchMessageA yet.
     *
     * RIP and RSP remain at the fake DispatchMessageA entry, while the
     * runtime prepares to execute the guest WndProc. A later callback bridge
     * will invoke the callback and finally complete DispatchMessageA with the
     * callback's LRESULT.
     */
    let request = GuestCallbackRequest {
        callback_address: window_proc,
        window_handle,
        message,
        word_parameter,
        long_parameter,
        unicode,
        outer_return: OuterReturn::Passthrough,
    };
    let request = super::window::hit_test_press(state, request).unwrap_or(request);
    Err(WinApiControlSignal::GuestCallbackRequested { request }.into())
}

/// Deliver a macOS `kAEGetURL` callback to a running Chromium/Electron guest's
/// `ProcessSingleton` window (`Chrome_WidgetWin_0` whose title is the user data
/// directory) via `WM_COPYDATA`, matching `process_singleton_win.cc`'s
/// `START\0<cwd>\0"<exe>" "<url>"\0` wire format.
fn deliver_open_url(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const WM_COPYDATA: u32 = 0x004A;
    let Some(url) = crate::desktop::take_open_url() else {
        return ctx.finish(0);
    };
    let target = {
        let windows = &ctx.state.window_state().windows;
        windows
            .iter()
            .find(|window| {
                window.window_proc != 0
                    && (window.class_name.starts_with("Chrome_")
                        || window.class_name.starts_with("Electron"))
                    && window.title.contains(":\\")
            })
            .or_else(|| {
                windows
                    .iter()
                    .find(|window| window.window_proc != 0 && window.title.contains(":\\"))
            })
            .map(|window| {
                (
                    window.handle.as_u64(),
                    window.window_proc,
                    window.unicode,
                    window.class_name.clone(),
                    window.title.clone(),
                )
            })
    };
    let Some((window_handle, window_proc, unicode, class_name, title)) = target else {
        let summary: Vec<String> = ctx
            .state
            .window_state()
            .windows
            .iter()
            .map(|w| {
                format!(
                    "({:#x}, {:?}, {:?})",
                    w.handle.as_u64(),
                    w.class_name,
                    w.title
                )
            })
            .collect();
        tracing::warn!(
            target: "wiegui",
            %url,
            windows = ?summary,
            "no ProcessSingleton window found to receive custom URL"
        );
        return ctx.finish(0);
    };
    let exe = ctx.state.process.main_module_path.clone();
    let cwd = exe
        .rsplit_once('\\')
        .map(|(dir, _)| dir.to_owned())
        .unwrap_or_else(|| r"C:\".to_owned());
    let cmd_line = resolve_url_command_line(ctx.state, &exe, &url);
    let mut payload_units: Vec<u16> = Vec::new();
    for part in ["START", cwd.as_str(), cmd_line.as_str()] {
        payload_units.extend(part.encode_utf16());
        payload_units.push(0);
    }
    let payload_bytes = crate::guest_string::utf16_units_to_le(&payload_units);
    let cb_data = u32::try_from(payload_bytes.len()).unwrap_or(u32::MAX);

    let (payload_va, copydata_va) = {
        let mut heap = ctx
            .heap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let p = heap.alloc_coherent(ctx.engine, payload_bytes.len().max(2) as u64);
        let c = heap.alloc_coherent(ctx.engine, 24);
        (p, c)
    };
    if payload_va == 0 || copydata_va == 0 {
        return ctx.finish(0);
    }
    ctx.engine.mem_write(payload_va, &payload_bytes)?;
    let mut cds = [0_u8; 24];
    // COPYDATASTRUCT (x64): dwData (u64 @0 = 0), cbData (u32 @8), pad @12, lpData (u64 @16).
    cds[8..12].copy_from_slice(&cb_data.to_le_bytes());
    cds[16..24].copy_from_slice(&payload_va.to_le_bytes());
    ctx.engine.mem_write(copydata_va, &cds)?;

    tracing::info!(
        target: "wiegui",
        %url,
        %cmd_line,
        hwnd = window_handle,
        %class_name,
        %title,
        "delivering custom URL via WM_COPYDATA"
    );
    let request = GuestCallbackRequest {
        callback_address: window_proc,
        window_handle,
        message: WM_COPYDATA,
        word_parameter: 0,
        long_parameter: copydata_va,
        unicode,
        outer_return: OuterReturn::Passthrough,
    };
    Err(WinApiControlSignal::GuestCallbackRequested { request }.into())
}

/// Build the Windows command line for a custom-scheme URL by expanding the
/// registered `shell\open\command` template (e.g. `"App.exe" --protocol-launcher "%1"`).
fn resolve_url_command_line(state: &mut crate::WinApiState, exe: &str, url: &str) -> String {
    let scheme = url
        .split_once("://")
        .or_else(|| url.split_once(':'))
        .map(|(s, _)| s.to_ascii_lowercase());
    if let Some(scheme) = scheme {
        let bottle_root = state.file_io.bottle_root.clone();
        let reg = state.registry();
        reg.ensure_loaded(bottle_root.as_deref());
        let hkcu = format!(r"HKCU\Software\Classes\{scheme}\shell\open\command");
        let hklm = format!(r"HKLM\Software\Classes\{scheme}\shell\open\command");
        if let Some(val) = reg
            .get_value(&hkcu, "")
            .or_else(|| reg.get_value(&hklm, ""))
            && let Some(template) = decode_registry_command(&val.data)
        {
            if template.contains("%1") {
                return template.replace("%1", url);
            }
            if template.contains("%L") {
                return template.replace("%L", url);
            }
            if template.contains("%l") {
                return template.replace("%l", url);
            }
            return format!("{template} \"{url}\"");
        }
    }
    format!("\"{exe}\" \"{url}\"")
}

/// Decode a `REG_SZ` / `REG_EXPAND_SZ` registry command string (UTF-16LE or ANSI).
fn decode_registry_command(data: &[u8]) -> Option<String> {
    if data.is_empty() {
        return None;
    }
    let text = if data.len() >= 2 && data.len().is_multiple_of(2) && data.get(1) == Some(&0) {
        let units: Vec<u16> = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .take_while(|&u| u != 0)
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
        String::from_utf8_lossy(data.get(..end).unwrap_or(data)).into_owned()
    };
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Handles `USER32.dll!PostQuitMessage`.
pub fn handle_post_quit_message(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let exit_code = read_arg(engine, ArgReg::Rcx, "PostQuitMessage")?;

    tracing::info!(
        target: "wiegui",
        code = exit_code,
        "PostQuitMessage"
    );

    // `PostQuitMessage` posts WM_QUIT to the CALLING thread's queue
    // (Windows: the exit code is a thread-local flag, and only the thread
    // that asked to quit leaves its loop). NULL hwnd → no window owner →
    // `push` falls back to the caller's own tid.
    state.post_message(crate::handles::Hwnd::NULL, WM_QUIT, exit_code, 0)?;

    let return_address = engine
        .return_from_win64_api(0)
        .context("failed to return from PostQuitMessage")?;
    Ok(WinApiHandlerResult {
        return_address,
        return_value: 0,
    })
}

/// Handles `USER32.dll!GetMessageW`.
pub fn handle_get_message_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_get_message_a(ctx)
}

/// Handles `USER32.dll!PeekMessageW`.
pub fn handle_peek_message_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_peek_message_a(ctx)
}

/// Handles `USER32.dll!DispatchMessageW`.
pub fn handle_dispatch_message_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_dispatch_message_a(ctx)
}

/// Handles `USER32.dll!PostMessageW`.
pub fn handle_post_message_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_post_message_a(ctx)
}
/// Hand `message` to the guest, and keep its stamp for `GetMessageTime`.
fn read_message(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    message_address: u64,
    message: &crate::QueuedWindowMessage,
) -> Result<()> {
    let tid = state.kernel.threads.current_tid();
    state
        .window_state()
        .last_message_time
        .insert(tid, message.time);
    if message.message == WinMsg::WM_DROPFILES.as_u32()
        && message.word_parameter & 0xFFFF_FFFF == crate::user32::dragdrop::FAKE_HDROP
    {
        let mut message = message.clone();
        message.word_parameter =
            crate::user32::dragdrop::guest_hdrop(engine, state, message.word_parameter)?;
        return write_message_structure(engine, message_address, &message);
    }
    if message.message == WinMsg::WM_SETTINGCHANGE.as_u32()
        && message.word_parameter == crate::dark_mode::HOST_COLORS_WPARAM
    {
        let mut message = message.clone();
        message.word_parameter = 0;
        let window = message.window_handle.as_u64();
        message.long_parameter = crate::dark_mode::arrive(engine, state, window)?;
        return write_message_structure(engine, message_address, &message);
    }
    if message.message == WinMsg::WM_IME_COMPOSITION.as_u32() {
        let mut message = message.clone();
        message.long_parameter = crate::imm32::arrive(state, message.long_parameter);
        return write_message_structure(engine, message_address, &message);
    }
    write_message_structure(engine, message_address, message)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::handle_default_window_procedure;

    use crate::handles::Hwnd;

    use crate::state::{WinApiEnvironment, WindowClassRecord, WindowFlags};

    use crate::user32::{CreateWindowRequest, WindowClassIdentifier, find_window_mut};

    use crate::{HandlerContext, WinApiState, present};

    use crate::test_support::{test_engine, test_state};
    use std::sync::Arc;
    use wie_cpu::{CpuEngine, IcedCpu};

    const STACK_TOP: u64 = 0x100_FF00;

    fn write_regs(cpu: &mut IcedCpu, rcx: u64, rdx: u64, r8: u64, r9: u64) {
        cpu.write_rcx(rcx).ok();
        cpu.write_rdx(rdx).ok();
        cpu.write_r8(r8).ok();
        cpu.write_r9(r9).ok();
        cpu.write_rsp(STACK_TOP).ok();
    }

    fn test_env() -> WinApiEnvironment {
        WinApiEnvironment {
            image_base: 0,
            command_line_a_ptr: 0,
            command_line_w_ptr: 0,
            environment_strings_w_ptr: 0,
            module_file_name_a_ptr: 0,
            module_file_name_w_ptr: 0,
            process_heap_handle: 0,
        }
    }

    /// Register a class with the classic `(HBRUSH)(COLOR_x + 1)` stock brush
    /// (`brush`; 6 = COLOR_WINDOW white, 7 = COLOR_WINDOWTEXT black) and
    /// create a shown top-level window from it — notepad's main-window
    /// pattern. Returns the HWND.
    fn push_brush_window(
        state: &mut WinApiState,
        class_name: &str,
        brush: u64,
        width: i32,
        height: i32,
    ) -> u64 {
        let atom = crate::user32::register_window_class(
            state,
            WindowClassRecord {
                atom: 0,
                class_name: class_name.to_owned(),
                window_proc: 0x7000_0000,
                style: 0,
                instance_handle: 0,
                icon_handle: 0,
                cursor_handle: 0,
                background_brush: brush,
                small_icon_handle: 0,
                menu_name: 0,
                unicode: true,
            },
        )
        .expect("register class");
        let (hwnd, _, _) = crate::user32::create_window_record(
            state,
            CreateWindowRequest {
                class_identifier: WindowClassIdentifier::Name(class_name.to_owned()),
                title: "Test".to_owned(),
                style: 0,
                extended_style: 0,
                parent_handle: 0,
                menu_handle: 0,
                instance_handle: 0,
                x: 0,
                y: 0,
                width,
                height,
            },
            true,
        )
        .expect("create window");
        assert_ne!(atom, 0, "class registration must succeed");
        if let Some(window) = find_window_mut(state, hwnd) {
            window.visible = true;
        }
        hwnd
    }

    /// Mark `hwnd` invalidated with a pending erase — what a resize
    /// (`InvalidateRect` bErase, `SetWindowPlacement`, ...) leaves behind.
    fn mark_erase_pending(state: &mut WinApiState, hwnd: u64) {
        if let Some(window) = find_window_mut(state, hwnd) {
            window.invalidate();
            window.flags.insert(WindowFlags::ERASE_BACKGROUND);
        }
    }

    /// Drive DefWindowProc with `WM_PAINT` exactly like the guest's dispatch
    /// would after a WndProc fall-through.
    fn dispatch_wm_paint(engine: &mut IcedCpu, state: &mut WinApiState, hwnd: u64) {
        let message = u64::from(crate::user32::WinMsg::WM_PAINT.as_u32());
        write_regs(engine, hwnd, message, 0, 0);
        handle_default_window_procedure(&mut HandlerContext::new(engine, test_env(), state))
            .expect("DefWindowProc WM_PAINT");
    }

    /// An empty frame for the headless record slot.
    fn empty_surface_frame() -> present::SurfaceFrame {
        present::SurfaceFrame {
            width: 0,
            stride: 0,
            height: 0,
            pixels: Arc::new(Vec::new()),
            background_color: 0x00FF_FFFF,
            region: None,
            generation: 0,
            gpu: None,
            clipped: false,
        }
    }

    fn published_frame(state: &mut WinApiState, hwnd: u64) -> present::SurfaceFrame {
        state
            .present()
            .published
            .get(&Hwnd::from(hwnd))
            .cloned()
            .expect("published frame")
    }

    #[test]
    fn def_window_proc_nc_create_returns_true() {
        let mut engine = test_engine();
        let mut state = test_state();
        let hwnd = push_brush_window(&mut state, "NcCreate", 6, 32, 16);

        // A WndProc that forwards WM_NCCREATE to DefWindowProc keeps the
        // window: TRUE is what CreateWindowEx needs to go on to WM_CREATE.
        let message = u64::from(crate::user32::WinMsg::WM_NCCREATE.as_u32());
        write_regs(&mut engine, hwnd, message, 0, 0);
        let result = handle_default_window_procedure(&mut HandlerContext::new(
            &mut engine,
            test_env(),
            &mut state,
        ))
        .expect("DefWindowProc WM_NCCREATE must dispatch");
        assert_eq!(
            result.return_value, 1,
            "DefWindowProc(WM_NCCREATE) must answer TRUE"
        );
    }

    #[test]
    fn def_window_proc_paint_erases_pending_class_brush_background() {
        let mut engine = test_engine();
        let mut state = test_state();
        let hwnd = push_brush_window(&mut state, "WhiteBrush", 6, 64, 32);
        mark_erase_pending(&mut state, hwnd);
        state.present().record = Some(Box::new(empty_surface_frame()));

        dispatch_wm_paint(&mut engine, &mut state, hwnd);
        state.present().drain_pending_publishes();

        // F2: the erase filled the whole client with COLOR_WINDOW-white —
        // zero unpainted-black pixels in the published frame.
        let frame = published_frame(&mut state, hwnd);
        assert_eq!((frame.width, frame.height), (64, 32));
        assert_eq!(frame.background_color, 0x00FF_FFFF);
        assert!(
            !frame.pixels.contains(&0x0000_0000),
            "idle frame must contain no black pixels"
        );
        assert!(
            frame.pixels.iter().all(|&px| px == 0x00FF_FFFF),
            "the class-brush erase fills every pixel white"
        );
        let recorded = state.present().record.as_ref().expect("recorded frame");
        assert!(
            !recorded.pixels.contains(&0x0000_0000),
            "the headless record slot carries the same no-black frame"
        );
        // The erase consumed the pending-erase flag; a second WM_PAINT must
        // not re-erase (no double fill).
        let window = state
            .window_state()
            .windows
            .iter()
            .find(|w| w.handle == Hwnd::from(hwnd))
            .expect("window record");
        assert!(!window.flags.contains(WindowFlags::ERASE_BACKGROUND));
    }

    #[test]
    fn def_window_proc_paint_without_pending_erase_skips_fill() {
        let mut engine = test_engine();
        let mut state = test_state();
        let hwnd = push_brush_window(&mut state, "NoEraseClass", 6, 64, 32);
        // No ERASE_BACKGROUND: the window was already erased or never
        // invalidated — DefWindowProc must only validate, not fill.
        dispatch_wm_paint(&mut engine, &mut state, hwnd);
        assert_eq!(state.present().drain_pending_publishes(), 0);
        assert!(state.present().surfaces.is_empty(), "no erase, no surface");
    }

    #[test]
    fn def_window_proc_paint_erases_brushless_window_with_system_background() {
        let mut engine = test_engine();
        let mut state = test_state();
        // An unregistered class name → no class brush (class_atom 0).
        let (hwnd, _, _) = crate::user32::create_window_record(
            &mut state,
            CreateWindowRequest {
                class_identifier: WindowClassIdentifier::Name("Brushless".to_owned()),
                title: "Brushless".to_owned(),
                style: 0,
                extended_style: 0,
                parent_handle: 0,
                menu_handle: 0,
                instance_handle: 0,
                x: 0,
                y: 0,
                width: 48,
                height: 24,
            },
            true,
        )
        .expect("create window");
        mark_erase_pending(&mut state, hwnd);

        dispatch_wm_paint(&mut engine, &mut state, hwnd);
        state.present().drain_pending_publishes();

        // F2 fallback: no class brush → fill with the system background
        // (COLOR_WINDOW white) so the DIB still never publishes black.
        let frame = published_frame(&mut state, hwnd);
        assert_eq!(frame.background_color, 0x00FF_FFFF);
        // Scan only the LOGICAL pixels: the 64-padded row pitch (ADR-0001)
        // keeps the padding tail zeroed, and those padding slots are not
        // frame content.
        let no_black = (0..frame.height)
            .all(|y| (0..frame.width).all(|x| frame.pixel(x, y) != Some(0x0000_0000)));
        assert!(
            no_black,
            "brush-less windows still erase to the system background"
        );
    }

    #[test]
    fn resize_then_idle_frame_is_fully_painted() {
        let mut engine = test_engine();
        let mut state = test_state();
        let hwnd = push_brush_window(&mut state, "ResizeClass", 6, 64, 32);
        mark_erase_pending(&mut state, hwnd);
        dispatch_wm_paint(&mut engine, &mut state, hwnd);
        state.present().drain_pending_publishes();
        let first = published_frame(&mut state, hwnd);
        assert_eq!((first.width, first.height), (64, 32));
        assert!(!first.pixels.contains(&0x0000_0000));

        // Resize: the window grows, the DIB reallocates zeroed (black until
        // repainted), and the geometry path leaves an erase pending.
        if let Some(window) = find_window_mut(&mut state, hwnd) {
            window.width = 128;
            window.height = 64;
            window.invalidate();
            window.flags.insert(WindowFlags::ERASE_BACKGROUND);
        }

        dispatch_wm_paint(&mut engine, &mut state, hwnd);
        state.present().drain_pending_publishes();

        // The resize-then-idle frame is fully painted at the new size — no
        // black seams from the zeroed realloc.
        let resized = published_frame(&mut state, hwnd);
        assert_eq!((resized.width, resized.height), (128, 64));
        assert!(
            !resized.pixels.contains(&0x0000_0000),
            "resize-then-idle frame must be fully painted"
        );
        assert!(
            resized.pixels.iter().all(|&px| px == 0x00FF_FFFF),
            "every pixel is the erased background after the resize"
        );
    }

    #[test]
    fn black_class_brush_erases_black_and_records_it() {
        let mut engine = test_engine();
        let mut state = test_state();
        // brush 7 = (HBRUSH)(COLOR_WINDOWTEXT + 1) → genuinely black.
        let hwnd = push_brush_window(&mut state, "BlackClass", 7, 16, 16);
        mark_erase_pending(&mut state, hwnd);

        dispatch_wm_paint(&mut engine, &mut state, hwnd);
        state.present().drain_pending_publishes();

        // This is the invariant's "legitimately black content" case: the
        // erase honors the window's own brush, and the frame records the
        // black background so the presenter clears with it (not white).
        let frame = published_frame(&mut state, hwnd);
        assert_eq!(frame.background_color, 0x0000_0000);
        assert!(
            frame.pixels.iter().all(|&px| px == 0x0000_0000),
            "a black-brush window is legitimately black"
        );
    }

    /// Every window is visited until the guest stops, and its parameter arrives
    /// whole: programs pass a pointer.
    #[test]
    fn enum_windows_visits_each_window_until_told_to_stop() {
        const PARAMETER: u64 = 0x1_2345_6789;
        const CALLBACK: u64 = 0x7100_0000;
        let mut engine = test_engine();
        let mut state = test_state();
        let first = push_brush_window(&mut state, "EnumFirst", 6, 8, 8);
        let second = push_brush_window(&mut state, "EnumSecond", 6, 8, 8);
        for sees_all in [true, false] {
            write_regs(&mut engine, CALLBACK, PARAMETER, 0, 0);
            let mut ctx = HandlerContext::new(&mut engine, test_env(), &mut state);
            let signal = crate::user32::enum_caret::handle_enum_windows(&mut ctx)
                .expect_err("calls the guest")
                .downcast()
                .expect("a control signal");
            let crate::WinApiControlSignal::EnumerationCallbackRequested {
                request,
                enumeration_id,
            } = signal
            else {
                panic!("not an enumeration: {signal:?}");
            };
            assert_eq!(
                (request.window_handle, request.word_parameter),
                (first, PARAMETER)
            );
            let mut answer = |state: &mut WinApiState, wanted: u64| {
                crate::gdi32::enumerate::continue_enumeration(
                    &mut engine,
                    state,
                    enumeration_id,
                    wanted,
                )
                .expect("continues")
            };
            if sees_all {
                let next = answer(&mut state, 1).expect("the second window");
                assert_eq!(
                    (next.window_handle, next.word_parameter),
                    (second, PARAMETER)
                );
                assert_eq!(answer(&mut state, 1), None, "no third one");
            } else {
                assert_eq!(answer(&mut state, 0), None, "the guest stopped");
            }
            assert_eq!(answer(&mut state, 1), None, "and it is forgotten");
        }
    }

    /// An editor finds the window of the game it started, reads its owner and
    /// places it; the game's own thread does the work.
    #[test]
    fn a_window_of_another_process_can_be_found_and_placed() {
        use crate::present::peer_windows;
        let mut engine = test_engine();
        let mut editor = test_state();
        let mut game = test_state();
        game.process.process_id = editor.process.process_id + 1;
        let editor_window = push_brush_window(&mut editor, "Editor", 6, 64, 64);
        game.window_state().next_window_handle = Hwnd::from(editor_window + 0x1000);
        let window = push_brush_window(&mut game, "Game", 6, 8, 8);
        crate::user32::set_window_long_ptr_value(
            window,
            crate::user32::GWLP_HWNDPARENT,
            editor_window,
            &mut game,
            "test",
        )
        .expect("owner");
        game.sync_window_mirror();

        let caller = editor.process.process_id;
        assert_eq!(peer_windows::foreign_top_levels(caller), [window]);
        assert_eq!(
            peer_windows::owner_across_processes(window),
            Some(editor_window)
        );
        assert_eq!(peer_windows::owner_across_processes(editor_window), None);

        // SetWindowPos(window, 0, -5, 20, 300, 200, SWP_NOACTIVATE).
        write_regs(&mut engine, window, 0, (-5_i32) as u32 as u64, 20);
        for (index, value) in [300_u64, 200, 0x10].into_iter().enumerate() {
            let slot = STACK_TOP + 0x28 + 8 * index as u64;
            engine.mem_write(slot, &value.to_le_bytes()).expect("args");
        }
        let mut ctx = HandlerContext::new(&mut engine, test_env(), &mut editor);
        let placed = crate::user32::window::handle_set_window_pos(&mut ctx).expect("placed");
        assert_eq!(placed.return_value, 1);

        let tid = game.window_owner_tid(Hwnd::from(window)).expect("owner");
        let asked = game.lock_message_queue().queues.messages(tid)[0].clone();
        let signal = crate::user32::window::peer_request(
            &mut game,
            &mut engine,
            asked.window_handle.as_u64(),
            asked.message,
            asked.word_parameter,
            asked.long_parameter,
        )
        .expect("dispatches");
        assert!(signal.is_some(), "it is a request between processes");
        let record = find_window_mut(&mut game, window).expect("window");
        assert_eq!(
            (record.x, record.y, record.width, record.height),
            (-5, 20, 300, 200)
        );
        peer_windows::forget_process(caller + 1);
        assert!(peer_windows::foreign_top_levels(caller).is_empty());
    }

    #[test]
    fn resolve_url_command_line_expands_registered_protocol_template() {
        let mut state = WinApiState::empty(0, 0);
        let template =
            r#""C:\Program Files\GitHubDesktop\GitHubDesktop.exe" --protocol-launcher "%1""#;
        let data: Vec<u8> = template
            .encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(u16::to_le_bytes)
            .collect();
        state.registry().set_value(
            r"HKCU\Software\Classes\x-github-desktop-auth\shell\open\command",
            crate::registry::RegistryValue::new(String::new(), 1, data),
        );

        let url = "x-github-desktop-auth://oauth?code=abc&state=xyz";
        let resolved = super::resolve_url_command_line(
            &mut state,
            r"C:\Program Files\GitHubDesktop\GitHubDesktop.exe",
            url,
        );
        assert_eq!(
            resolved,
            r#""C:\Program Files\GitHubDesktop\GitHubDesktop.exe" --protocol-launcher "x-github-desktop-auth://oauth?code=abc&state=xyz""#
        );

        let fallback =
            super::resolve_url_command_line(&mut state, r"C:\App\App.exe", "unknown://open");
        assert_eq!(fallback, r#""C:\App\App.exe" "unknown://open""#);
    }
}
