//! `IMM32.dll` — the Input Method Manager.
//!
//! macOS runs the input method. The host posts what it does as the
//! `WM_IME_*` messages, and the text of each `WM_IME_COMPOSITION` is kept here
//! for `ImmGetCompositionString`. A guest that leaves the message to
//! `DefWindowProc` gets the finished text as `WM_CHAR`.

use std::collections::VecDeque;
use std::sync::Mutex;

use anyhow::Result;

use crate::gdi32::finish_after_discarding;
use crate::handles::Hwnd;
use crate::user32::WinMsg;
use crate::win64_args::{ArgReg, read_arg};
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

/// The one input context, which every window shares.
const FAKE_HIMC: u64 = 0x0000_0000_6600_00E0;

/// `GCS_*` (imm.h): what an `ImmGetCompositionString` call asks for and what a
/// `WM_IME_COMPOSITION` brings.
const GCS_COMPSTR: u32 = 0x0008;
const GCS_COMPATTR: u32 = 0x0010;
const GCS_COMPCLAUSE: u32 = 0x0020;
const GCS_CURSORPOS: u32 = 0x0080;
const GCS_RESULTSTR: u32 = 0x0800;
const GCS_RESULTCLAUSE: u32 = 0x1000;

/// What the user is composing, or has finished.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Composition {
    /// Text that may still change.
    pub text: String,
    /// The part of `text` being converted, or the caret, in bytes.
    pub cursor: (usize, usize),
    /// Finished text.
    pub result: String,
}

impl Composition {
    fn flags(&self) -> u32 {
        if self.result.is_empty() {
            GCS_COMPSTR | GCS_COMPATTR | GCS_COMPCLAUSE | GCS_CURSORPOS
        } else {
            GCS_RESULTSTR | GCS_RESULTCLAUSE
        }
    }

    /// The UTF-16 offset of byte `at` of the composed text.
    fn units_before(&self, at: usize) -> usize {
        self.text
            .get(..at)
            .map_or(0, |text| text.encode_utf16().count())
    }

    /// The bytes `ImmGetCompositionString` copies for `index`.
    fn bytes(&self, index: u32, wide: bool) -> Vec<u8> {
        /// `ATTR_INPUT` / `ATTR_TARGET_CONVERTED`.
        const INPUT: u8 = 0;
        const TARGET: u8 = 1;
        let text = |text: &str| -> Vec<u8> {
            if wide {
                text.encode_utf16().flat_map(u16::to_le_bytes).collect()
            } else {
                crate::guest_string::encode_cp1252(text)
            }
        };
        let clause = |text: &str| -> Vec<u8> {
            let units = u32::try_from(text.encode_utf16().count()).unwrap_or(0);
            [0, units].into_iter().flat_map(u32::to_le_bytes).collect()
        };
        match index {
            GCS_COMPSTR => text(&self.text),
            GCS_RESULTSTR => text(&self.result),
            GCS_COMPCLAUSE => clause(&self.text),
            GCS_RESULTCLAUSE => clause(&self.result),
            GCS_COMPATTR => {
                let target = self.units_before(self.cursor.0)..self.units_before(self.cursor.1);
                (0..self.text.encode_utf16().count())
                    .map(|at| if target.contains(&at) { TARGET } else { INPUT })
                    .collect()
            }
            _ => Vec::new(),
        }
    }
}

/// Compositions whose message the guest has not read. The host writes them, so
/// they are outside the WinAPI state.
#[derive(Debug, Default)]
pub(crate) struct PendingCompositions {
    queue: VecDeque<(u32, Composition)>,
    count: u32,
}

/// Compositions kept for a guest that does not read its messages.
const KEPT: usize = 64;

/// Keep `composition` for the message to post, and return its `lParam`: the
/// flags, and above them the number [`arrive`] finds it by.
pub(crate) fn announce(pending: &Mutex<PendingCompositions>, composition: Composition) -> u64 {
    let mut pending = pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    pending.count = pending.count.wrapping_add(1).max(1);
    let number = pending.count;
    let flags = composition.flags();
    if pending.queue.len() == KEPT {
        drop(pending.queue.pop_front());
    }
    pending.queue.push_back((number, composition));
    u64::from(flags) | u64::from(number) << 32
}

/// The guest reads a `WM_IME_COMPOSITION`: its text becomes the current one.
/// Returns the `lParam` for the guest.
pub(crate) fn arrive(state: &mut WinApiState, long_parameter: u64) -> u64 {
    let number = u32::try_from(long_parameter >> 32).unwrap_or(0);
    let found = state.try_present().and_then(|present| {
        let pending = present.channel.compositions.lock();
        let pending = pending.unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut queue = pending.queue.iter();
        queue
            .find(|(it, _)| *it == number)
            .map(|(_, it)| it.clone())
    });
    if let Some(composition) = found {
        state.window_state().ime.current = composition;
    }
    long_parameter & 0xFFFF_FFFF
}

/// Where a guest's text caret is, in the client area of its window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextCaret {
    pub window: Hwnd,
    pub x: i32,
    pub y: i32,
    pub height: i32,
}

/// The guest's side of the input method.
#[derive(Debug, Default)]
pub struct ImeState {
    /// The composition of the last message read.
    current: Composition,
    /// Windows the guest gave an input context or took it from.
    contexts: foldhash::HashMap<Hwnd, bool>,
    /// `ImmDisableIME`.
    disabled: bool,
    /// The caret of the focused text field.
    pub(crate) caret: Option<TextCaret>,
    /// The first half of a character outside the basic plane, sent to an edit
    /// control as two `WM_CHAR`.
    pub(crate) high_surrogate: Option<u16>,
}

impl ImeState {
    /// Whether keys typed in `window` go through the input method; `None` when the
    /// guest never said.
    #[must_use]
    pub fn wanted(&self, window: Hwnd) -> Option<bool> {
        if self.disabled {
            return Some(false);
        }
        self.contexts.get(&window).copied()
    }

    /// The caret, when it is in `window`.
    #[must_use]
    pub fn caret_in(&self, window: Hwnd) -> Option<TextCaret> {
        self.caret.filter(|caret| caret.window == window)
    }
}

/// `DefWindowProc` for `WM_IME_COMPOSITION`: finished text arrives as characters.
pub(crate) fn default_composition(
    state: &mut WinApiState,
    window: u64,
    long_parameter: u64,
) -> Result<()> {
    if long_parameter & u64::from(GCS_RESULTSTR) != 0 {
        let result = state.window_state().ime.current.result.clone();
        for unit in result.encode_utf16() {
            state.post_message(
                Hwnd::from(window),
                WinMsg::WM_CHAR.as_u32(),
                u64::from(unit),
                1,
            )?;
        }
    }
    Ok(())
}

crate::soft_dispatch::soft_exports! {
    ("immassociatecontext", handle_imm_associate_context),
    ("immassociatecontextex", handle_imm_associate_context_ex),
    ("immcreatecontext", handle_imm_create_context),
    ("immdisableime", handle_imm_disable_ime),
    ("immgetcandidatelistw", handle_imm_get_candidate_list_w),
    ("immgetcompositionstringw", handle_imm_get_composition_string_w),
    ("immgetcompositionstringa", handle_imm_get_composition_string_a),
    ("immgetcontext", handle_imm_get_context),
    ("immgetdefaultimewnd", handle_imm_get_default_ime_wnd),
    ("immgetimefilenamea", handle_imm_get_ime_file_name_a),
    ("immgetopenstatus", handle_imm_get_open_status),
    ("immgetvirtualkey", handle_imm_get_virtual_key),
    ("immisime", handle_imm_set_false),
    ("immnotifyime", handle_imm_notify_ime),
    ("immreleasecontext", handle_imm_release_context),
    ("immsetactivecontext", handle_imm_set_false),
    ("immsetcandidatewindow", handle_imm_set_candidate_window),
    ("immsetcompositionfonta", handle_imm_set_false),
    ("immsetcompositionfontw", handle_imm_set_false),
    ("immsetcompositionstringw", handle_imm_set_false),
    ("immsetcompositionwindow", handle_imm_set_composition_window),
    ("immsetopenstatus", handle_imm_set_false),
    ("immsetstatuswindowpos", handle_imm_set_false),
    ("immgetcompositionfontw", handle_imm_set_false),
    ("immgetdescriptionw", handle_imm_set_false),
    ("immgetimefilenamew", handle_imm_get_ime_file_name_a),
    ("immgetproperty", handle_imm_set_false),
    ("immescapew", handle_imm_set_false),
    ("immgetconversionstatus", handle_imm_get_conversion_status),
    ("immsetconversionstatus", handle_imm_set_conversion_status),
}

/// Dispatch an `IMM32.dll` export by name (case-insensitive).
#[cfg(test)]
pub fn dispatch_imm32(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

/// `HIMC ImmGetContext(HWND)`: `NULL` for a window without one.
fn handle_imm_get_context(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let window = Hwnd::from(read_arg(ctx.engine, ArgReg::Rcx, "ImmGetContext")?);
    let context = context_of(ctx.state, window);
    ctx.finish(context)
}

fn context_of(state: &mut WinApiState, window: Hwnd) -> u64 {
    if window == Hwnd::from(0) {
        return 0;
    }
    match state.window_state().ime.wanted(window) {
        Some(false) => 0,
        _ => FAKE_HIMC,
    }
}

/// `HIMC ImmCreateContext()`.
fn handle_imm_create_context(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(FAKE_HIMC)
}

/// `BOOL ImmGetConversionStatus(HIMC, LPDWORD lpfdwConversion, LPDWORD lpfdwSentence)`.
fn handle_imm_get_conversion_status(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let himc = read_arg(ctx.engine, ArgReg::Rcx, "ImmGetConversionStatus")?;
    let conv_out = read_arg(ctx.engine, ArgReg::Rdx, "ImmGetConversionStatus")?;
    let sent_out = read_arg(ctx.engine, ArgReg::R8, "ImmGetConversionStatus")?;
    if himc == 0 {
        return ctx.finish(0);
    }
    if conv_out != 0 {
        crate::guest_memory::write_u32(ctx.engine, conv_out, 0)?;
    }
    if sent_out != 0 {
        crate::guest_memory::write_u32(ctx.engine, sent_out, 0)?;
    }
    ctx.finish(1)
}

/// `BOOL ImmSetConversionStatus(HIMC, DWORD, DWORD)`.
fn handle_imm_set_conversion_status(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let himc = read_arg(ctx.engine, ArgReg::Rcx, "ImmSetConversionStatus")?;
    ctx.finish(u64::from(himc != 0))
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

/// `LONG ImmGetCompositionStringW(HIMC, DWORD, LPVOID, DWORD)`: the size of what
/// was asked for in bytes, copied when there is a buffer.
fn handle_imm_get_composition_string_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    composition_string(ctx, "ImmGetCompositionStringW", true)
}

fn handle_imm_get_composition_string_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    composition_string(ctx, "ImmGetCompositionStringA", false)
}

fn composition_string(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let index = read_arg(ctx.engine, ArgReg::Rdx, api_name)?;
    let buffer = read_arg(ctx.engine, ArgReg::R8, api_name)?;
    let room = read_arg(ctx.engine, ArgReg::R9, api_name)? & 0xFFFF_FFFF;
    let index = u32::try_from(index & 0xFFFF_FFFF).unwrap_or(0);
    let current = &ctx.state.window_state().ime.current;
    if index == GCS_CURSORPOS {
        let at = current.units_before(current.cursor.1);
        return ctx.finish(u64::try_from(at).unwrap_or(0));
    }
    let mut bytes = current.bytes(index, wide);
    if buffer != 0 && room != 0 {
        bytes.truncate(usize::try_from(room).unwrap_or(usize::MAX));
        ctx.engine.mem_write(buffer, &bytes)?;
    }
    ctx.finish(u64::try_from(bytes.len()).unwrap_or(0))
}

/// `HIMC ImmAssociateContext(HWND, HIMC)`: returns the context the window had.
/// Programs take it away while no text field has the focus.
fn handle_imm_associate_context(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let window = Hwnd::from(read_arg(ctx.engine, ArgReg::Rcx, "ImmAssociateContext")?);
    let context = read_arg(ctx.engine, ArgReg::Rdx, "ImmAssociateContext")?;
    let before = context_of(ctx.state, window);
    let contexts = &mut ctx.state.window_state().ime.contexts;
    let _ = contexts.insert(window, context != 0);
    ctx.finish(before)
}

/// `BOOL ImmAssociateContextEx(HWND, HIMC, DWORD)`.
fn handle_imm_associate_context_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const IACE_DEFAULT: u64 = 0x0010;
    let window = Hwnd::from(read_arg(ctx.engine, ArgReg::Rcx, "ImmAssociateContextEx")?);
    let context = read_arg(ctx.engine, ArgReg::Rdx, "ImmAssociateContextEx")?;
    let flags = read_arg(ctx.engine, ArgReg::R8, "ImmAssociateContextEx")?;
    let wanted = context != 0 || flags & IACE_DEFAULT != 0;
    let contexts = &mut ctx.state.window_state().ime.contexts;
    let _ = contexts.insert(window, wanted);
    ctx.finish(1)
}

/// `BOOL ImmSetCandidateWindow(HIMC, LPCANDIDATEFORM)`: where the text is.
fn handle_imm_set_candidate_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    place_text(ctx, "ImmSetCandidateWindow", 4)
}

/// `BOOL ImmSetCompositionWindow(HIMC, LPCOMPOSITIONFORM)`.
fn handle_imm_set_composition_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    place_text(ctx, "ImmSetCompositionWindow", 0)
}

/// Both forms have a style, 0 for "the default place", and then the point.
fn place_text(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    style_offset: u64,
) -> Result<WinApiHandlerResult> {
    let form = read_arg(ctx.engine, ArgReg::Rdx, api_name)?;
    let mut fields = [0_u8; 12];
    if form == 0 {
        return ctx.finish(0);
    }
    ctx.engine
        .mem_read(form.wrapping_add(style_offset), &mut fields)?;
    let [style, x, y] = [0, 4, 8].map(|at| {
        let bytes = fields.get(at..).and_then(|bytes| bytes.first_chunk());
        i32::from_le_bytes(bytes.copied().unwrap_or_default())
    });
    let windows = ctx.state.window_state();
    if style != 0 {
        let window = windows.focus_window_handle;
        let height = windows.ime.caret_in(window).map_or(0, |it| it.height);
        windows.ime.caret = Some(TextCaret {
            window,
            x,
            y,
            height,
        });
    }
    ctx.finish(1)
}

/// `BOOL ImmDisableIME(DWORD)`: for good, in every window.
fn handle_imm_disable_ime(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.window_state().ime.disabled = true;
    ctx.finish(1)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_composition_counts_in_utf16_units() {
        let composition = Composition {
            text: "日本𝄞".to_owned(),
            cursor: (3, 6),
            result: String::new(),
        };
        assert_eq!(composition.bytes(GCS_COMPSTR, true).len(), 8);
        assert_eq!(composition.bytes(GCS_COMPATTR, true), [0, 1, 0, 0]);
        let clause = composition.bytes(GCS_COMPCLAUSE, true);
        assert_eq!(clause, [0, 0, 0, 0, 4, 0, 0, 0]);
        assert_eq!(composition.units_before(6), 2);
        assert_eq!(composition.flags() & GCS_RESULTSTR, 0);
    }

    /// Two messages in the queue keep their own text.
    #[test]
    fn each_message_has_its_own_text() {
        let pending = Mutex::default();
        let text = |text: &str| Composition {
            result: text.to_owned(),
            ..Composition::default()
        };
        let first = announce(&pending, text("a"));
        let second = announce(&pending, text("b"));
        assert_ne!(first >> 32, second >> 32);
        assert_eq!(
            first & 0xFFFF_FFFF,
            u64::from(GCS_RESULTSTR | GCS_RESULTCLAUSE)
        );
        assert_eq!(pending.lock().expect("lock").queue.len(), 2);
    }
}
