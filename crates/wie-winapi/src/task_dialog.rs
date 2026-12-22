//! `TaskDialogIndirect` on the host's native alert.
//!
//! `comctl32.dll` is Wine's PE build and implements task dialogs itself, as a
//! guest dialog painted into its owner's surface. An owner that presents
//! through Direct3D or DirectComposition (every Chromium window) never shows
//! those pixels, so the question stayed invisible with the application waiting
//! for the answer. The dialog is a message box with named buttons, and gets the
//! same native alert `MessageBoxW` does.
//!
//! What an alert cannot show (radio buttons, progress bars, timers, resource
//! strings), and every call without a host bridge, stays with the module's own
//! code.

use anyhow::Result;

use crate::guest_memory::{read_bytes, write_u32};
use crate::guest_string::read_utf16_lossy;
use crate::state::{PendingTaskDialog, TaskDialogPick, TaskDialogRequest};
use crate::user32::dialog::{ModalResult, NativePanelCtx, NativePanelKind};
use crate::{HandlerContext, WinApiControlSignal, WinApiHandlerResult};

/// The guest module this handler belongs to.
const LIBRARY: &str = "comctl32.dll";
const EXPORT: &str = "TaskDialogIndirect";

const S_OK: u64 = 0;

/// `sizeof(TASKDIALOGCONFIG)`; the header packs it to one byte, so every offset
/// below is unaligned.
const CONFIG_SIZE: usize = 160;
/// `sizeof(TASKDIALOG_BUTTON)`, packed too: an id and a string pointer.
const BUTTON_SIZE: usize = 12;
/// `TDF_SHOW_PROGRESS_BAR | TDF_SHOW_MARQUEE_PROGRESS_BAR | TDF_CALLBACK_TIMER`.
const TDF_LIVE: u32 = 0x0E00;
/// `TDF_VERIFICATION_FLAG_CHECKED`.
const TDF_CHECKED: u32 = 0x0100;
/// Strings are capped like any other guest text, buttons at what an alert can
/// reasonably stack.
const MAX_TEXT: usize = 4096;
const MAX_BUTTONS: u32 = 16;

const IDOK: i32 = 1;
const IDCANCEL: i32 = 2;
/// `dwCommonButtons` bits with the id and label each one stands for.
const COMMON_BUTTONS: [(u32, i32, &str); 6] = [
    (0x01, IDOK, "OK"),
    (0x02, 6, "Yes"),
    (0x04, 7, "No"),
    (0x10, 4, "Retry"),
    (0x08, IDCANCEL, "Cancel"),
    (0x20, 8, "Close"),
];
/// `TD_WARNING_ICON` and `TD_ERROR_ICON` (`MAKEINTRESOURCE(-1)` and `(-2)`).
const TD_WARNING_ICON: u64 = 0xFFFF;
const TD_ERROR_ICON: u64 = 0xFFFE;

/// Is `library!name` the export served here?
#[must_use]
pub(crate) fn is_host_export(library: &str, name: &str) -> bool {
    library.eq_ignore_ascii_case(LIBRARY) && name.eq_ignore_ascii_case(EXPORT)
}

/// Dispatch [`EXPORT`]; `Ok(None)` for any other name.
pub(crate) fn dispatch(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    if !name.eq_ignore_ascii_case(EXPORT) {
        return Ok(None);
    }
    task_dialog_indirect(ctx).map(Some)
}

/// `HRESULT TaskDialogIndirect(config, *button, *radio, *checked)`, in the two
/// entries of a native panel (see [`crate::comdlg32`]).
fn task_dialog_indirect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if let Some(pending) = ctx.state.window_state().pending_task_dialog.take() {
        return finish(ctx, pending);
    }
    let has_bridge = ctx
        .state
        .try_present()
        .is_some_and(|present| present.task_dialog_bridge.is_some());
    let request = if has_bridge { read_config(ctx)? } else { None };
    let Some(request) = request else {
        return crate::host_exports::fall_through(ctx, LIBRARY, EXPORT);
    };
    tracing::info!(target: "wiegui", ?request, "task dialog");
    let frame = NativePanelCtx::new(ctx.state, ctx.engine, NativePanelKind::MessageBox).open()?;
    ctx.state.window_state().pending_task_dialog = Some(PendingTaskDialog {
        pick: None,
        frame: Some(frame),
    });
    Err(WinApiControlSignal::TaskDialogBridgeRequested { request }.into())
}

fn finish(ctx: &mut HandlerContext<'_>, pending: PendingTaskDialog) -> Result<WinApiHandlerResult> {
    // No answer means the bridge vanished in a teardown: a cancelled dialog.
    let pick = pending.pick.unwrap_or(TaskDialogPick {
        id: IDCANCEL,
        checked: false,
    });
    let outputs = [
        (
            ctx.engine.read_rdx()?,
            u32::from_ne_bytes(pick.id.to_ne_bytes()),
        ),
        (ctx.engine.read_r8()?, 0),
        (ctx.engine.read_r9()?, u32::from(pick.checked)),
    ];
    for (address, value) in outputs {
        if address != 0 {
            write_u32(&mut *ctx.engine, address, value)?;
        }
    }
    let signal = NativePanelCtx::new(ctx.state, ctx.engine, NativePanelKind::MessageBox)
        .finish(pending.frame, ModalResult::Ok(S_OK))?;
    if let Some(signal) = signal {
        return Err(signal.into());
    }
    ctx.finish(S_OK)
}

/// The `u32` / `u64` at `offset` of a packed guest struct.
fn field_u32(bytes: &[u8], offset: usize) -> u32 {
    bytes
        .get(offset..offset.saturating_add(4))
        .and_then(|it| it.try_into().ok())
        .map_or(0, u32::from_le_bytes)
}
fn field_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from(field_u32(bytes, offset))
        | u64::from(field_u32(bytes, offset.saturating_add(4))) << 32
}

/// The dialog as an alert, or `None` for one an alert cannot show.
fn read_config(ctx: &mut HandlerContext<'_>) -> Result<Option<TaskDialogRequest>> {
    let address = ctx.engine.read_rcx()?;
    if address == 0 {
        return Ok(None);
    }
    let mut config = [0_u8; CONFIG_SIZE];
    read_bytes(&mut *ctx.engine, address, &mut config)?;
    let flags = field_u32(&config, 20);
    let button_count = field_u32(&config, 60);
    let radio_count = field_u32(&config, 76);
    if flags & TDF_LIVE != 0 || radio_count != 0 || button_count > MAX_BUTTONS {
        return Ok(None);
    }
    let mut buttons = Vec::new();
    for index in 0..button_count {
        let at = field_u64(&config, 64)
            .saturating_add(u64::from(index).saturating_mul(BUTTON_SIZE as u64));
        let mut button = [0_u8; BUTTON_SIZE];
        read_bytes(&mut *ctx.engine, at, &mut button)?;
        let Some(label) = read_label(ctx, field_u64(&button, 4))? else {
            return Ok(None);
        };
        // A command link carries its explanation after a line break.
        let label = label.lines().next().unwrap_or_default();
        buttons.push((
            i32::from_ne_bytes(field_u32(&button, 0).to_ne_bytes()),
            without_mnemonic(label),
        ));
    }
    let common = field_u32(&config, 24);
    for (bit, id, label) in COMMON_BUTTONS {
        if common & bit != 0 {
            buttons.push((id, label.to_owned()));
        }
    }
    if buttons.is_empty() {
        buttons.push((IDOK, "OK".to_owned()));
    }
    // An alert's first button is the one Enter presses.
    let default = i32::from_ne_bytes(field_u32(&config, 72).to_ne_bytes());
    if let Some(index) = buttons.iter().position(|(id, _)| *id == default) {
        let button = buttons.remove(index);
        buttons.insert(0, button);
    }

    let mut texts = Vec::new();
    // Window title, main instruction, content, verification text, footer.
    for offset in [28, 44, 52, 92, 132] {
        let Some(text) = read_label(ctx, field_u64(&config, offset))? else {
            return Ok(None);
        };
        texts.push(text);
    }
    let [title, instruction, content, check, footer] = <[String; 5]>::try_from(texts)
        .map_err(|_| anyhow::anyhow!("five task dialog texts were read"))?;
    // The bold line of an alert is the instruction; a dialog without one leads
    // with its title.
    let message = if instruction.is_empty() {
        title
    } else {
        instruction
    };
    let detail = [content, footer]
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let icon = field_u64(&config, 36);
    Ok(Some(TaskDialogRequest {
        message,
        detail,
        warning: icon == TD_WARNING_ICON || icon == TD_ERROR_ICON,
        buttons,
        checkbox: (!check.is_empty()).then_some((check, flags & TDF_CHECKED != 0)),
    }))
}

/// The guest string at `address`: empty for NULL, `None` for a resource id
/// (`MAKEINTRESOURCE`), which only the module's own code can load.
fn read_label(ctx: &mut HandlerContext<'_>, address: u64) -> Result<Option<String>> {
    match address {
        0 => Ok(Some(String::new())),
        1..=0xFFFF => Ok(None),
        _ => read_utf16_lossy(&mut *ctx.engine, address, MAX_TEXT).map(Some),
    }
}

/// `label` without its keyboard mnemonic: `Do&n't Save` -> `Don't Save`, and
/// `&&` for a literal ampersand.
fn without_mnemonic(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    let mut chars = label.chars();
    while let Some(c) = chars.next() {
        match c {
            '&' => out.extend(chars.next()),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{field_u32, read_config, without_mnemonic};
    use crate::HandlerContext;
    use crate::state::tests::winapi_state_default_with_bump_heap;
    use crate::test_support::{test_engine, test_environment};
    use wie_cpu::CpuEngine as _;

    const CONFIG_VA: u64 = 0x4000;
    const BUTTONS_VA: u64 = 0x4200;
    /// Above 64 KiB: anything below is a resource id.
    const TEXT_VA: u64 = 0x2_0000;

    /// Electron's "save changes?" question, at the packed SDK offsets.
    #[test]
    fn a_question_with_named_buttons_becomes_an_alert() {
        let mut engine = test_engine();
        let mut state = winapi_state_default_with_bump_heap();
        let mut next_text = TEXT_VA;
        let mut text = |engine: &mut wie_cpu::IcedCpu, text: &str| {
            let at = next_text;
            let bytes: Vec<u8> = text
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect();
            engine.mem_write(at, &bytes).expect("text");
            next_text += bytes.len() as u64;
            at
        };
        let mut config = [0_u8; super::CONFIG_SIZE];
        config[36..44].copy_from_slice(&super::TD_WARNING_ICON.to_le_bytes());
        config[44..52].copy_from_slice(&text(&mut engine, "Save changes?").to_le_bytes());
        config[52..60].copy_from_slice(&text(&mut engine, "They are lost.").to_le_bytes());
        config[60..64].copy_from_slice(&2_u32.to_le_bytes());
        config[64..72].copy_from_slice(&BUTTONS_VA.to_le_bytes());
        config[72..76].copy_from_slice(&101_u32.to_le_bytes());
        for (index, (id, label)) in [(100_u32, "&Save"), (101, "Do&n't Save")]
            .into_iter()
            .enumerate()
        {
            let at = BUTTONS_VA + index as u64 * 12;
            let label = text(&mut engine, label);
            engine.mem_write(at, &id.to_le_bytes()).expect("id");
            engine
                .mem_write(at + 4, &label.to_le_bytes())
                .expect("label");
        }
        engine.mem_write(CONFIG_VA, &config).expect("config");
        engine.write_rcx(CONFIG_VA).ok();
        let request = read_config(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("read")
        .expect("an alert can show it");
        assert_eq!(request.message, "Save changes?");
        assert_eq!(request.detail, "They are lost.");
        assert!(request.warning);
        // The default button leads: it is the one Enter presses.
        let labels = [(101, "Don't Save".to_owned()), (100, "Save".to_owned())];
        assert_eq!(request.buttons, labels);

        // A progress bar is beyond an alert.
        engine
            .mem_write(CONFIG_VA + 20, &0x200_u32.to_le_bytes())
            .expect("flags");
        let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
        assert!(read_config(&mut ctx).expect("read").is_none());
        assert_eq!(field_u32(&[1, 0], 0), 0, "a short struct reads as zero");
    }

    #[test]
    fn button_labels_lose_their_mnemonic() {
        assert_eq!(without_mnemonic("&Save All"), "Save All");
        assert_eq!(without_mnemonic("Do&n't Save"), "Don't Save");
        assert_eq!(without_mnemonic("Cut && &Paste"), "Cut & Paste");
        assert_eq!(without_mnemonic("end&"), "end");
    }
}
