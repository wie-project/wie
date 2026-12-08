//! The modal dialog lifecycle.
//!
//! `CreateDialogParamA/W` resolves the `hInstance`+id template,
//! `CreateDialogIndirectParamA/W` parses the `lpTemplate` bytes out of guest
//! memory, and both feed the same builder: the dialog window (parented to the
//! owner so it composites into the owner's present surface) plus one child
//! `WindowRecord` per template item, `WM_INITDIALOG` to the guest dialog proc
//! through the callback bridge, and the queue's dialog depth bump (via the
//! shared [`ModalFrame::activate`]).
//!
//! `EndDialog` writes the result into the fixed guest dialog-result slot,
//! posts `WM_QUIT` (the stub's loop exits on it), removes the dialog subtree
//! — the per-site tail — and hands the shared bookkeeping (depth down,
//! activation/focus restore, owner invalidation) to [`ModalFrame::finish`].

use crate::win64_args::arg;
use anyhow::{Context, Result};

use crate::OuterReturn;
use crate::user32::{
    BS_DEFPUSHBUTTON, CreateWindowRequest, GuestCallbackRequest, HandlerContext, WM_INITDIALOG,
    WM_QUIT, WS_CHILD, WS_CLIPCHILDREN, WS_TABSTOP, WS_VISIBLE, WinApiControlSignal,
    WinApiHandlerResult, WinApiState, WindowClassIdentifier, controls::ControlClassKind,
    create_window_record, find_window, find_window_mut, window_client_size,
};
use crate::win64_args::{ArgReg, read_arg};
use wie_pe::resources::{DialogItemTemplate, DialogTemplate, ItemClass};

use super::template::{parse_guest_template, resolve_template};
use super::{ModalFrame, ModalResult, finish_modal_without_frame};

/// Handles `USER32.dll!CreateDialogParamA`.
pub fn handle_create_dialog_param_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_create_dialog_param_impl(ctx, false, "CreateDialogParamA")
}
/// Handles `USER32.dll!CreateDialogParamW`.
pub fn handle_create_dialog_param_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_create_dialog_param_impl(ctx, true, "CreateDialogParamW")
}

/// Shared `CreateDialogParamA/W` implementation.
fn handle_create_dialog_param_impl(
    ctx: &mut HandlerContext<'_>,
    unicode: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let (instance_handle, template_value, parent_handle, dialog_proc, init_param) =
        read_create_dialog_args(ctx, api_name)?;
    let template = resolve_template(
        ctx.state,
        ctx.environment.image_base,
        instance_handle,
        template_value,
    );
    create_dialog_from_template(
        ctx,
        &template,
        instance_handle,
        parent_handle,
        dialog_proc,
        init_param,
        unicode,
    )
}

/// Handles `USER32.dll!CreateDialogIndirectParamA`.
pub fn handle_create_dialog_indirect_param_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_create_dialog_indirect_param_impl(ctx, false, "CreateDialogIndirectParamA")
}
/// Handles `USER32.dll!CreateDialogIndirectParamW`.
pub fn handle_create_dialog_indirect_param_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_create_dialog_indirect_param_impl(ctx, true, "CreateDialogIndirectParamW")
}

/// Shared `CreateDialogIndirectParamA/W` implementation: the same creation path
/// as the `Param` pair, with the template parsed out of `lpTemplate` instead of
/// resolved from `hInstance`+id.
///
/// Both A and W templates are Unicode on the wire; `unicode` only picks the
/// message contract the guest dialog proc is bridged with (Wine's find dialog is
/// created through the A entry point even from `FindTextW`).
fn handle_create_dialog_indirect_param_impl(
    ctx: &mut HandlerContext<'_>,
    unicode: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let (instance_handle, template_value, parent_handle, dialog_proc, init_param) =
        read_create_dialog_args(ctx, api_name)?;
    let Some(template) = parse_guest_template(ctx.engine, template_value)? else {
        // A template that does not parse is a failed creation: no dialog, no
        // WM_INITDIALOG (real Windows returns NULL).
        return ctx.finish(0);
    };
    create_dialog_from_template(
        ctx,
        &template,
        instance_handle,
        parent_handle,
        dialog_proc,
        init_param,
        unicode,
    )
}

/// Read `CreateDialog*Param`'s five Win64 arguments:
/// `rcx = hInstance, rdx = template, r8 = hWndParent, r9 = lpDialogFunc,
/// [rsp+0x28] = dwInitParam`.
///
/// The `Param` and `IndirectParam` families have identical argument shapes
/// (only the meaning of `rdx` differs), so both read them here.
fn read_create_dialog_args(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
) -> Result<(u64, u64, u64, u64, u64)> {
    let engine = &mut *ctx.engine;
    let instance_handle = read_arg(engine, ArgReg::Rcx, api_name)?;
    let template_value = read_arg(engine, ArgReg::Rdx, api_name)?;
    let parent_handle = read_arg(engine, ArgReg::R8, api_name)?;
    let dialog_proc = read_arg(engine, ArgReg::R9, api_name)?;
    let init_param =
        arg(engine, 4).with_context(|| format!("failed to read 5th arg for {api_name}"))?;
    Ok((
        instance_handle,
        template_value,
        parent_handle,
        dialog_proc,
        init_param,
    ))
}

/// Build a dialog from an already-resolved template and hand it to the guest:
/// the dialog window plus one control per item, the modal frame, the
/// stale-result reset, and `WM_INITDIALOG` through the callback bridge.
///
/// Shared by `CreateDialogParamA/W` (template from `hInstance`+id) and
/// `CreateDialogIndirectParamA/W` (template from guest memory) — the two
/// differ only in where the template comes from.
fn create_dialog_from_template(
    ctx: &mut HandlerContext<'_>,
    template: &DialogTemplate,
    instance_handle: u64,
    parent_handle: u64,
    dialog_proc: u64,
    init_param: u64,
    unicode: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;

    let (dialog_hwnd, subtree) = build_dialog_window(
        state,
        template,
        parent_handle,
        instance_handle,
        dialog_proc,
        unicode,
    )?;

    if dialog_hwnd == 0 {
        return ctx.finish(0);
    }

    tracing::info!(
        target: "wiegui",
        template_id = template.name,
        hwnd = dialog_hwnd,
        parent = parent_handle,
        "dialog opened"
    );

    // A fresh dialog must not observe a stale result from a previous one.
    let result_va = state.window_state().dialog_result_va;
    if result_va != 0 {
        drop(engine.mem_write(result_va, &0_u32.to_le_bytes()));
    }

    // The dialog is modal (an empty GetMessage must yield, not synthesize the
    // regression-mode WM_QUIT), takes activation, and its first WS_TABSTOP
    // child in creation order gets the initial keyboard focus — Windows gives
    // it focus and passes it as WM_INITDIALOG's wParam, so the first
    // keystrokes land on the dialog instead of the owner and GetFocus() reads
    // a control.
    let first_tabstop = first_tabstop_child(state, dialog_hwnd);
    let (frame, _signal) = ModalFrame::activate(
        state,
        engine,
        dialog_hwnd,
        (first_tabstop != 0).then_some(first_tabstop),
        &subtree,
    )?;
    // Store the frame so EndDialog's shared teardown (`ModalFrame::finish`)
    // can restore the owner and the focus when this dialog closes.
    state
        .window_state()
        .modal_frames
        .insert(crate::handles::Hwnd::from(dialog_hwnd), frame);

    if dialog_proc == 0 {
        // No dialog proc: nothing to bridge, the dialog just exists.
        return ctx.finish(dialog_hwnd);
    }

    // WM_INITDIALOG through the established callback bridge. `Fixed(hwnd)`
    // (not `CreateWindow(hwnd)`) so a dialog proc returning -1 cannot abort
    // creation — only WM_CREATE's -1 is an abort signal on Windows.
    tracing::debug!(
        target: "wiegui",
        hwnd = dialog_hwnd,
        "WM_INITDIALOG delivered"
    );
    Err(WinApiControlSignal::GuestCallbackRequested {
        request: GuestCallbackRequest {
            callback_address: dialog_proc,
            window_handle: dialog_hwnd,
            message: WM_INITDIALOG,
            word_parameter: first_tabstop,
            long_parameter: init_param,
            unicode,
            outer_return: OuterReturn::Fixed(dialog_hwnd),
        },
    }
    .into())
}

/// Handles `USER32.dll!DialogBoxIndirectParamW`'s host fallback.
///
/// The IAT is normally rewritten to the in-guest modal-loop stub
/// (`wie-runtime/guest_stubs`), whose callee is `CreateDialogIndirectParamW`;
/// this arm only runs for a guest that reaches the host stop anyway (the stub
/// helper region was full). `DialogBoxIndirectParamW` and
/// `CreateDialogIndirectParamW` share the same five Win64 arguments, so routing
/// to the create machinery mirrors the real flow — minus the modal loop, which
/// only the guest stub can run.
pub fn handle_dialog_box_indirect_param_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_create_dialog_indirect_param_impl(ctx, true, "DialogBoxIndirectParamW")
}

/// Handles `USER32.dll!DialogBoxIndirectParamA`'s host fallback — the ANSI
/// sibling of [`handle_dialog_box_indirect_param_w`], with the same five Win64
/// arguments and the guest proc bridged with the ANSI message contract.
pub fn handle_dialog_box_indirect_param_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_create_dialog_indirect_param_impl(ctx, false, "DialogBoxIndirectParamA")
}

/// Create the dialog window record plus one child per template item.
///
/// The dialog is parented to the owner so it composites into the owner's
/// present surface via the existing `resolve_window_ancestor` offset walk.
/// Returns the dialog handle and the whole subtree (dialog + children).
fn build_dialog_window(
    state: &mut WinApiState,
    template: &DialogTemplate,
    parent_handle: u64,
    instance_handle: u64,
    dialog_proc: u64,
    unicode: bool,
) -> Result<(u64, Vec<u64>)> {
    let (cx, cy) = (template.pixel_rect.cx, template.pixel_rect.cy);
    let (x, y) = center_in_owner(state, parent_handle, template, cx, cy);

    let style = template.style | WS_VISIBLE | WS_CLIPCHILDREN;
    let (hwnd, _window_proc, _class_unicode) = create_window_record(
        state,
        CreateWindowRequest {
            class_identifier: WindowClassIdentifier::Name("Dialog".to_owned()),
            title: template.title.clone(),
            style,
            extended_style: template.ex_style,
            parent_handle,
            menu_handle: 0,
            instance_handle,
            x,
            y,
            width: cx,
            height: cy,
        },
        unicode,
    )?;
    if hwnd == 0 {
        return Ok((0, Vec::new()));
    }

    let mut subtree = vec![hwnd];
    if let Some(window) = find_window_mut(state, hwnd) {
        window.dialog_proc = dialog_proc;
        window.dialog_unicode = unicode;
        window.client_rect = (0, 0, cx, cy);
    }

    for item in &template.items {
        if let Some(child) = build_dialog_item(state, hwnd, instance_handle, item, unicode)? {
            subtree.push(child);
        }
    }
    Ok((hwnd, subtree))
}

/// Create one dialog control (a built-in-class child of the dialog window).
fn build_dialog_item(
    state: &mut WinApiState,
    dialog_hwnd: u64,
    instance_handle: u64,
    item: &DialogItemTemplate,
    unicode: bool,
) -> Result<Option<u64>> {
    let Some(class_identifier) = item_class_identifier(&item.class) else {
        // Unknown control classes have no host-side WndProc; skip them.
        return Ok(None);
    };
    let mut style = item.style | WS_CHILD | WS_VISIBLE;
    if matches!(item.class, ItemClass::Button) {
        style |= WS_TABSTOP;
    }
    let (hwnd, _window_proc, _class_unicode) = create_window_record(
        state,
        CreateWindowRequest {
            class_identifier,
            title: item.title.clone(),
            style,
            extended_style: item.ex_style,
            parent_handle: dialog_hwnd,
            menu_handle: u64::from(item.id),
            instance_handle,
            x: item.pixel_rect.x,
            y: item.pixel_rect.y,
            width: item.pixel_rect.cx,
            height: item.pixel_rect.cy,
        },
        unicode,
    )?;
    if hwnd != 0
        && let Some(window) = find_window_mut(state, hwnd)
    {
        window.client_rect = (0, 0, item.pixel_rect.cx, item.pixel_rect.cy);
        // BS_DEFPUSHBUTTON marks the dialog's Enter default button (the
        // control state is created lazily; record it here for IsDialogMessage).
        if matches!(item.class, ItemClass::Button) && style & BS_DEFPUSHBUTTON != 0 {
            state
                .window_state()
                .control_states
                .entry(crate::handles::Hwnd::from(hwnd))
                .or_insert_with(|| ControlClassKind::Button.new_state())
                .set_default_push(true);
        }
    }
    Ok((hwnd != 0).then_some(hwnd))
}

/// Map a parsed template item class to a built-in control class identifier.
fn item_class_identifier(class: &ItemClass) -> Option<WindowClassIdentifier> {
    let ordinal = match class {
        ItemClass::Button => ControlClassKind::ORDINAL_BUTTON,
        ItemClass::Edit => ControlClassKind::ORDINAL_EDIT,
        ItemClass::Static => ControlClassKind::ORDINAL_STATIC,
        ItemClass::ListBox => ControlClassKind::ORDINAL_LISTBOX,
        ItemClass::ComboBox => ControlClassKind::ORDINAL_COMBOBOX,
        ItemClass::Other(_) => return None,
    };
    Some(WindowClassIdentifier::Atom(ordinal))
}

/// The first visible `WS_TABSTOP` child of a dialog, in creation order.
///
/// Windows gives this control default keyboard focus when the dialog opens and
/// passes its handle as `WM_INITDIALOG`'s `wParam`.
#[must_use]
fn first_tabstop_child(state: &WinApiState, dialog_hwnd: u64) -> u64 {
    state.try_window_state().map_or(0, |window_state| {
        window_state
            .windows
            .iter()
            .find(|w| {
                w.parent_handle == crate::handles::Hwnd::from(dialog_hwnd)
                    && w.visible
                    && w.style & WS_TABSTOP != 0
            })
            .map_or(0, |w| w.handle.as_u64())
    })
}

/// Center the dialog over its owner; fall back to the template origin.
fn center_in_owner(
    state: &mut WinApiState,
    parent_handle: u64,
    template: &DialogTemplate,
    cx: i32,
    cy: i32,
) -> (i32, i32) {
    let (owner_w, owner_h) = if parent_handle != 0 {
        window_client_size(state, parent_handle)
    } else {
        (0, 0)
    };
    if owner_w >= cx && owner_h >= cy {
        (
            owner_w.saturating_sub(cx).saturating_div(2),
            owner_h.saturating_sub(cy).saturating_div(2),
        )
    } else {
        (template.pixel_rect.x, template.pixel_rect.y)
    }
}

/// Handles `USER32.dll!EndDialog`.
pub fn handle_end_dialog(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let dialog_hwnd = read_arg(engine, ArgReg::Rcx, "EndDialog")?;
    let result = read_arg(engine, ArgReg::Rdx, "EndDialog")?;

    let is_dialog = find_window(state, dialog_hwnd).is_some_and(|w| w.dialog_proc != 0);
    let return_value = if is_dialog {
        let result = u64::from(u32::try_from(result & u64::from(u32::MAX)).unwrap_or(0));
        tracing::info!(
            target: "wiegui",
            hwnd = dialog_hwnd,
            result,
            "EndDialog"
        );
        // Write the result where the in-guest stub reads it after WM_QUIT.
        let result_va = state.window_state().dialog_result_va;
        if result_va != 0 {
            let low = u32::try_from(result & u64::from(u32::MAX)).unwrap_or(0);
            drop(engine.mem_write(result_va, &low.to_le_bytes()));
        }

        // Post WM_QUIT — the modal stub's GetMessage loop exits on it. It
        // goes to THIS thread's queue (the dialog's modal loop runs here).
        {
            let tid = state.kernel.threads.current_tid();
            let mut queue = state.lock_message_queue();
            queue.push_to(tid, crate::handles::Hwnd::NULL, WM_QUIT, result, 0)?;
        }

        // Remove the dialog subtree (the per-site tail). The owner rerender
        // that used to live here (erase + full-subtree invalidation) moved
        // into `ModalFrame::finish` below — the shared down half.
        let _owner = remove_dialog_subtree(state, dialog_hwnd);

        // Shared "down" half: dialog depth down, activation restored to the
        // owner, focus handed back when the dialog took it, and the owner
        // invalidated with the erase pattern so its next repaint erases the
        // dialog region. The frame was stored by the builder's activate. The
        // result-slot write + WM_QUIT ordering above is pinned by the dialog
        // micro-suite — the quit is already queued when a bridged focus
        // message (below) runs, so the modal loop still exits afterwards.
        let modal_result = if result == 0 {
            ModalResult::Cancel
        } else {
            ModalResult::Ok(result)
        };
        if let Some(frame) = state
            .window_state()
            .modal_frames
            .remove(&crate::handles::Hwnd::from(dialog_hwnd))
        {
            if let Some(signal) = frame.finish(state, engine, modal_result)? {
                return Err(signal.into());
            }
        } else {
            // No frame (a hand-built dialog or a double close): still balance
            // the depth so a stale depth cannot swallow the next command.
            finish_modal_without_frame(state);
        }

        1
    } else {
        0
    };

    ctx.finish(return_value)
}

/// Remove `dialog_hwnd` and every descendant window from the runtime state.
///
/// Returns the dialog's owner handle (0 when unknown) so the caller can
/// invalidate it.
fn remove_dialog_subtree(state: &mut WinApiState, dialog_hwnd: u64) -> u64 {
    let owner = find_window(state, dialog_hwnd).map_or(0, |w| w.parent_handle.as_u64());
    let mut doomed: Vec<crate::handles::Hwnd> = vec![crate::handles::Hwnd::from(dialog_hwnd)];
    loop {
        let before = doomed.len();
        for window in &state.window_state().windows {
            if doomed.contains(&window.parent_handle) && !doomed.contains(&window.handle) {
                doomed.push(window.handle);
            }
        }
        if doomed.len() == before {
            break;
        }
    }
    state
        .window_state()
        .windows
        .retain(|w| !doomed.contains(&w.handle));
    for hwnd in doomed {
        state.window_state().control_states.remove(&hwnd);
    }
    owner
}
