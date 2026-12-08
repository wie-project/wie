//! RNotepad's Edit → Find flow through Wine's `comdlg32.dll` (real_exes/notepad.exe).
//!
//! RNotepad calls `FindTextW`, which is no longer a WIE module: Wine 11.0's PE
//! `comdlg32.dll` runs in the guest (`WIE_GUEST_DLLS=guest-dlls/wine`), so the
//! whole common-dialog boundary is guest code. Wine builds its Find dialog from
//! its OWN `.rsrc` bytes: `FindResourceW`/`FindResourceA` + `LoadResource` +
//! `LockResource` on `RT_DIALOG` template 0x604, then
//! `CreateDialogIndirectParamA` — a *modeless* dialog, so `FindTextW` returns
//! immediately and the dialog lives on RNotepad's message pump.
//!
//! This pins the indirect-template boundary: the dialog must carry the
//! template's controls (not the synthesized 300×200 fallback, which has none),
//! `WM_INITDIALOG` must reach Wine's dialog proc, and IDCANCEL must remove it.
//!
//! The Find command is resolved by its id (0x120), never by its localized
//! caption — see `goto_command_id` in `goto.rs` for why.

use crate::helpers::{
    IDCANCEL, dialog_child, gui_suite_serialize, pump_until_windows_ready, real_exe,
};

/// RNotepad's `CMD_SEARCH` (real_exes/.rnotepad-src/notepad_res.h), the
/// Edit → Find menu command.
const CMD_SEARCH: u32 = 0x120;

#[test]
fn find_dialog_comes_from_comdlg32s_indirect_template() {
    let path = real_exe("notepad.exe");
    // Serialized suite: see GUI_SUITE_LOCK.
    let _suite = gui_suite_serialize();
    use wie_runtime::EntryTraceTermination;

    const WM_COMMAND: u32 = 0x0111;

    let mut session =
        wie_runtime::RuntimeSession::new(&path, wie_winapi::MessageQueueIdlePolicy::YieldOnIdle)
            .expect("notepad session starts");
    let handle = session.guest_handle();
    pump_until_windows_ready(&mut session);

    let main = session.first_guest_window_handle().unwrap_or(0);
    assert_ne!(main, 0, "notepad main window exists");

    // The Edit menu must carry the Find command (id 0x120), whatever its
    // localized title is.
    assert!(
        handle
            .window_menu_items()
            .iter()
            .flat_map(|top| top.children.iter())
            .any(|child| child.id == CMD_SEARCH),
        "the Edit menu must contain the Find command (id {CMD_SEARCH:#x}); the \
         mirrored tree is {:?}",
        handle.window_menu_items()
    );

    handle.post_message(main, WM_COMMAND, u64::from(CMD_SEARCH), 0);

    let mut dialog_hwnd = 0_u64;
    for _ in 0..200 {
        let summary = session
            .run_until_stop(1_000_000)
            .expect("run after CMD_SEARCH");
        if matches!(
            summary.termination,
            EntryTraceTermination::ExitProcess { .. }
        ) {
            panic!("notepad exited while opening the Find dialog");
        }
        if let Some((dhwnd, ..)) = session
            .guest_windows_snapshot()
            .iter()
            .find(|(_, cls, ..)| cls == "Dialog")
        {
            dialog_hwnd = *dhwnd;
        }
        if dialog_hwnd != 0 && find_edit(&session, dialog_hwnd) != 0 {
            break;
        }
        if let EntryTraceTermination::WaitingForMessage = summary.termination {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    assert_ne!(
        dialog_hwnd, 0,
        "CMD_SEARCH must open Wine's Find dialog — FindTextW is a guest \
         (comdlg32) call, so nothing opens if the guest DLL is missing"
    );
    let edit_hwnd = find_edit(&session, dialog_hwnd);
    assert_ne!(
        edit_hwnd, 0,
        "the Find dialog must carry its EDIT from template 0x604 — no child \
         means CreateDialogIndirectParamA built the synthesized empty default"
    );

    // FindTextW returns as soon as the dialog exists (it is modeless), so the
    // guest must be back in its own GetMessage loop with the dialog open. A
    // guest still parked in a callback means somebody blocked on the dialog.
    let mut back_in_loop = false;
    for _ in 0..50 {
        let summary = session
            .run_until_stop(1_000_000)
            .expect("run after the Find dialog opened");
        if matches!(
            summary.termination,
            EntryTraceTermination::ExitProcess { .. }
        ) {
            panic!("notepad exited while the Find dialog was open");
        }
        if session.pending_callback_depth() == 0
            && matches!(
                summary.termination,
                EntryTraceTermination::WaitingForMessage
            )
        {
            back_in_loop = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        back_in_loop,
        "FindTextW is modeless: the guest must return to its message loop with \
         the dialog open (CreateDialogIndirectParamA, not a modal box)"
    );

    // Cancel must remove the dialog: Wine's find dlgproc DestroyWindow's it and
    // notifies the owner instead of blocking on EndDialog.
    let cancel_hwnd = dialog_child(&handle, dialog_hwnd, IDCANCEL);
    assert_ne!(cancel_hwnd, 0, "the Find dialog must have a Cancel button");
    handle.post_message(dialog_hwnd, WM_COMMAND, u64::from(IDCANCEL), 0);

    let mut closed = false;
    for _ in 0..150 {
        let summary = session
            .run_until_stop(1_000_000)
            .expect("run after IDCANCEL");
        if matches!(
            summary.termination,
            EntryTraceTermination::ExitProcess { .. }
        ) {
            panic!("notepad exited instead of closing the Find dialog");
        }
        if !session
            .guest_windows_snapshot()
            .iter()
            .any(|(h, ..)| *h == dialog_hwnd)
        {
            closed = true;
            break;
        }
        if let EntryTraceTermination::WaitingForMessage = summary.termination {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    assert!(
        closed,
        "IDCANCEL must remove the Find dialog (Wine's dlgproc DestroyWindow's \
         the modeless dialog)"
    );
}

/// The Find dialog's first EDIT child (the "Find what" field).
fn find_edit(session: &wie_runtime::RuntimeSession, dialog_hwnd: u64) -> u64 {
    session
        .guest_windows_snapshot()
        .iter()
        .find(|(h, cls, ..)| *h != dialog_hwnd && cls == "#129")
        .map(|(h, ..)| *h)
        .unwrap_or(0)
}
