//! Handles `IMM32.dll` — Input Method Manager (string dispatch).
//!
//! IME is a non-goal: every export is a benign no-op that lets apps fall back
//! to classic input. Stateless, so no `DllId` slot is needed.

use anyhow::Result;

use crate::gdi32::finish_after_discarding;
use crate::win64_args::{ArgReg, read_arg};
use crate::{HandlerContext, WinApiHandlerResult};

crate::soft_dispatch::soft_exports! {
    // Phase-3 stub wave: the remaining IME surface reports "no IME".
    ("immassociatecontext", handle_imm_associate_context),
    ("immassociatecontextex", handle_imm_associate_context_ex),
    ("immcreatecontext", handle_imm_get_context),
    ("immdisableime", handle_imm_disable_ime),
    ("immgetcandidatelistw", handle_imm_get_candidate_list_w),
    ("immgetcompositionstringw", handle_imm_get_composition_string_w),
    ("immgetcontext", handle_imm_get_context),
    ("immgetdefaultimewnd", handle_imm_get_default_ime_wnd),
    ("immgetimefilenamea", handle_imm_get_ime_file_name_a),
    ("immgetopenstatus", handle_imm_get_open_status),
    ("immgetvirtualkey", handle_imm_get_virtual_key),
    ("immisime", handle_imm_set_false),
    ("immnotifyime", handle_imm_notify_ime),
    ("immreleasecontext", handle_imm_release_context),
    ("immsetactivecontext", handle_imm_set_false),
    ("immsetcandidatewindow", handle_imm_set_false),
    ("immsetcompositionfonta", handle_imm_set_false),
    ("immsetcompositionfontw", handle_imm_set_false),
    ("immsetcompositionstringw", handle_imm_set_false),
    ("immsetcompositionwindow", handle_imm_set_false),
    ("immsetopenstatus", handle_imm_set_false),
    ("immsetstatuswindowpos", handle_imm_set_false),
}

/// Dispatch an `IMM32.dll` export by name (case-insensitive).
#[cfg(test)]
pub fn dispatch_imm32(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

/// `HIMC ImmGetContext(HWND hwnd)` — no IME, so always `NULL`.
fn handle_imm_get_context(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _hwnd = read_arg(engine, ArgReg::Rcx, "ImmGetContext")?;
    ctx.finish(0)
}

/// `BOOL ImmGetOpenStatus(HIMC himc)` — the (absent) IME is never open.
fn handle_imm_get_open_status(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _himc = read_arg(engine, ArgReg::Rcx, "ImmGetOpenStatus")?;
    ctx.finish(0)
}

/// `BOOL ImmReleaseContext(HWND hwnd, HIMC himc)` — releasing a NULL context
/// still succeeds.
fn handle_imm_release_context(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _hwnd = read_arg(engine, ArgReg::Rcx, "ImmReleaseContext")?;
    let _himc = read_arg(engine, ArgReg::Rdx, "ImmReleaseContext")?;
    ctx.finish(1)
}

/// `LONG ImmGetCompositionStringW(HIMC himc, DWORD dwIndex, LPWSTR lpBuf,
/// DWORD dwBufLen)` — no composition, so returns 0 (and touches nothing).
fn handle_imm_get_composition_string_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _himc = read_arg(engine, ArgReg::Rcx, "ImmGetCompositionStringW")?;
    let _dw_index = read_arg(engine, ArgReg::Rdx, "ImmGetCompositionStringW")?;
    let _lp_buf = read_arg(engine, ArgReg::R8, "ImmGetCompositionStringW")?;
    let _dw_buf_len = read_arg(engine, ArgReg::R9, "ImmGetCompositionStringW")?;
    ctx.finish(0)
}

/// `HIMC ImmAssociateContext(HWND hwnd, HIMC himc)` — no IME, so the call
/// succeeds conceptually but returns NULL (no default IME context exists).
fn handle_imm_associate_context(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 2, 0)
}

/// `BOOL ImmAssociateContextEx(HWND, HIMC, DWORD)`: every window already has
/// what each flag asks for, no context.
fn handle_imm_associate_context_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 3, 1)
}

/// `BOOL ImmDisableIME(DWORD)`: there is none, so it is disabled.
fn handle_imm_disable_ime(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 1, 1)
}

/// `HWND ImmGetDefaultIMEWnd(HWND)`: `NULL`, as on a system without an IME.
fn handle_imm_get_default_ime_wnd(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 1, 0)
}

/// `UINT ImmGetVirtualKey(HWND)`: `VK_PROCESSKEY`, the answer for a key no IME
/// took.
fn handle_imm_get_virtual_key(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const VK_PROCESSKEY: u64 = 0xE5;
    finish_after_discarding(ctx, 1, VK_PROCESSKEY)
}

/// `DWORD ImmGetCandidateListW(HIMC, DWORD, LPCANDIDATELIST, DWORD)` — no
/// candidate list; returns 0.
fn handle_imm_get_candidate_list_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 4, 0)
}

/// `DWORD ImmGetIMEFileNameA(HIMC, LPSTR, DWORD)` — no IME file; returns 0.
fn handle_imm_get_ime_file_name_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 3, 0)
}

/// `BOOL ImmNotifyIME(HIMC, DWORD, DWORD, DWORD)` — no IME; FALSE.
fn handle_imm_notify_ime(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 4, 0)
}

/// Shared `BOOL` FALSE for the `ImmSet*` family — the (absent) IME rejects
/// candidate/composition window changes.
fn handle_imm_set_false(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_after_discarding(ctx, 4, 0)
}
