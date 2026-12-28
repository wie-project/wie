//! Window, UI, hook, timer, resource, and control-signal state types.

use crate::gdi32::PageCanvas;
use crate::user32::dialog::ModalFrame;
use crate::vfs;
use foldhash::HashMapExt;

use super::input::KeyboardState;

/// One host MessageBox invocation: everything the native alert starts from.
///
/// Built by the `MessageBoxA/W` handlers from the guest arguments; consumed by
/// the host bridge registered via `GuestHandle::set_message_box_bridge`.
#[derive(Debug, Clone)]
pub struct MessageBoxRequest {
    /// The dialog caption (the `lpCaption` argument).
    pub caption: String,
    /// The message text (the `lpText` argument).
    pub text: String,
    /// The `MB_*` flag bits verbatim (button set, icon, …) — the host bridge
    /// maps them to its own button/level sets, keeping rfd types out of this
    /// crate.
    pub message_box_type: u32,
}

/// One in-flight NATIVE MessageBox (host alert).
///
/// The `MessageBoxA/W` handlers record this on their first entry (state lock
/// held) and return [`WinApiControlSignal::MessageBoxBridgeRequested`]; the
/// runtime then runs the bridge WITHOUT the shared lock (the winit event loop
/// needs that lock while the alert is up — holding it across the modal
/// session deadlocks into the beachball) and stores the chosen Win32 id back
/// here. The engine re-executes the fake API, the handler re-enters, takes
/// this record, and returns the id to the guest.
#[derive(Debug, Clone)]
pub struct PendingNativeMessageBox {
    /// The Win32 id the user chose (IDOK/IDCANCEL/IDYES/IDNO). `None` = the
    /// bridge never answered (it vanished mid-call — a racing teardown must
    /// not hang the guest); the handler falls back to IDCANCEL.
    pub pick: Option<i32>,
    /// The modal frame opened at the first entry
    /// (`crate::user32::dialog::open_native_panel`), finished by
    /// `finish_native_panel` on the re-entry — the native alert is a
    /// modal session too, and while the guest is parked the queue must stay
    /// modal (a nested dialog's depth must not be corrupted).
    pub(crate) frame: Option<ModalFrame>,
}

/// One `TaskDialogIndirect` call as a native alert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskDialogRequest {
    /// The bold first line.
    pub message: String,
    /// The text below it.
    pub detail: String,
    /// Show the warning style (the warning and error icons).
    pub warning: bool,
    /// `(id, label)` per button, the default one first.
    pub buttons: Vec<(i32, String)>,
    /// The "don't ask again" checkbox: its label and initial state.
    pub checkbox: Option<(String, bool)>,
}

/// What the user answered to a [`TaskDialogRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskDialogPick {
    /// The id of the pressed button.
    pub id: i32,
    /// The final state of the checkbox.
    pub checked: bool,
}

/// One in-flight task dialog; the same contract as [`PendingNativeMessageBox`].
#[derive(Debug, Clone)]
pub struct PendingTaskDialog {
    /// The answer; `None` when the bridge vanished before it gave one.
    pub pick: Option<TaskDialogPick>,
    /// The modal frame of the first entry, finished on the second.
    pub(crate) frame: Option<ModalFrame>,
}

/// One filter group of an `OPENFILENAME.lpstrFilter` list, ready for a native
/// panel: the guest's own display name plus its patterns.
///
/// `patterns` holds the guest's `*.ext` globs, not bare extensions — the host
/// bridge is the one that knows what its panel wants (rfd takes bare
/// extensions), and keeping the guest's spelling here means the parse is
/// testable on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDialogFilter {
    /// The guest-visible filter name (`Text files`).
    pub name: String,
    /// The guest's patterns for this group (`*.txt`, `*.log`).
    pub patterns: Vec<String>,
}

/// One host file-panel invocation: everything the native open/save panel needs.
///
/// Built by the `comdlg32` handlers from `OPENFILENAME`; consumed by the host
/// bridge registered via `GuestHandle::set_file_dialog_bridge`.
#[derive(Debug, Clone)]
pub struct FileDialogRequest {
    /// Host directory the panel opens in (the guest's initial directory mapped
    /// through the bottle, so the panel starts where the guest would).
    pub initial_host_dir: Option<std::path::PathBuf>,
    /// File name to pre-fill (the basename of the guest's `lpstrFile`).
    pub default_file_name: Option<String>,
    /// `lpstrTitle`, or `""` for the panel's own default caption.
    pub title: String,
    /// `GetSaveFileName` (a save panel) rather than `GetOpenFileName`.
    pub is_save: bool,
    /// Pick an existing directory instead of a file (`FOS_PICKFOLDERS`).
    pub pick_folders: bool,
    /// `OFN_ALLOWMULTISELECT`: the panel may return more than one path.
    pub allow_multiple: bool,
    /// `lpstrFilter` groups, in guest order; empty means "all files".
    pub filters: Vec<FileDialogFilter>,
}

/// What the host panel returned: the picked host paths (empty = cancelled).
///
/// Many paths is not an anomaly — it is what `OFN_ALLOWMULTISELECT` asks for,
/// and the handler turns that into the Explorer multi-NUL result form.
#[derive(Debug, Clone, Default)]
pub struct FileDialogPick {
    /// Host paths the user picked, in panel order.
    pub host_paths: Vec<std::path::PathBuf>,
}

/// One in-flight NATIVE file panel: the guest is parked in
/// `GetOpenFileNameA/W` / `GetSaveFileNameA/W` while the host panel is up.
///
/// The handlers record this on their first entry (state lock held) and return
/// [`WinApiControlSignal::FileDialogBridgeRequested`]; the runtime then runs
/// the bridge WITHOUT the shared lock (the winit event loop needs that lock
/// while the panel is up — holding it across the modal session deadlocks into
/// the beachball) and stores the pick back here. The engine re-executes the
/// fake API, the handler re-enters, writes the pick into the `OPENFILENAME`
/// and returns TRUE/FALSE to the guest.
#[derive(Debug, Clone)]
pub struct PendingNativeFileDialog {
    /// Guest VA of the caller's `OPENFILENAME` (the write-back target).
    pub(crate) ofn_ptr: u64,
    /// The A/W variant of the call (string encoding of the write-back).
    pub(crate) unicode: bool,
    /// `GetSaveFileName` rather than `GetOpenFileName` (save semantics at
    /// accept: the pick may name a file that does not exist yet).
    pub(crate) save: bool,
    /// What the host panel answered. `None` = the bridge never answered (it
    /// vanished mid-call — a racing teardown must not hang the guest), which
    /// reads as a cancel.
    pub pick: Option<FileDialogPick>,
    /// The modal frame opened at the first entry
    /// (`crate::user32::dialog::NativePanelCtx::open`), finished on the
    /// re-entry — the panel is a modal session too, and while the guest is
    /// parked the queue must stay modal.
    pub(crate) frame: Option<ModalFrame>,
}

/// A completed print document handed to the host for NATIVE printing.
///
/// Built by the gdi32 `EndDoc` handler from the finished [`PrintJob`]: the
/// page canvases are MOVED in (a 300-DPI letter page is ~34 MB — never
/// clone), so the request owns the only copy of the pixels. Consumed by the
/// host bridge registered via `GuestHandle::set_print_job_bridge`, which
/// drives the macOS NSPrintOperation.
#[derive(Debug, Clone)]
pub struct PrintJobRequest {
    /// Completed pages, in print order (top-down 0RGB canvases at the job's
    /// paper size — see [`PageCanvas`]).
    pub pages: Vec<PageCanvas>,
    /// The host `NSPrintInfo` table key (see [`PrintDialogRequest`]): 0 when
    /// the DC came from `CreateDCW` rather than `PrintDlgW`, so the bridge
    /// must fall back to a fresh `NSPrintInfo`.
    pub print_info_id: u64,
    /// `DOCINFO.lpszDocName` — the spooler/job title.
    pub doc_name: String,
    /// Copies requested (the DEVMODE / `PrintDlgW` pick).
    pub copies: u32,
}

/// Host native print-operation callback: `(request) → success`.
///
/// Registered by the GUI presenter via `GuestHandle::set_print_job_bridge`;
/// invoked by the gdi32 `EndDoc` handler on the guest thread, which blocks
/// until the native NSPrintOperation finishes (dialog semantics — the same
/// seam as the print-dialog bridge). The request is taken BY VALUE so the
/// ~34 MB page canvases move straight into the native pipeline; the returned
/// bool is the NSPrintOperation result (true → `EndDoc` returns 1).
pub type PrintJobBridge = Box<dyn Fn(PrintJobRequest) -> bool + Send>;

/// One in-flight NATIVE (host) print job.
///
/// The gdi32 `EndDoc` handler records this on its first entry (state lock
/// held) and returns [`WinApiControlSignal::PrintJobBridgeRequested`]; the
/// runtime then runs the bridge WITHOUT the shared lock (the NSPrintOperation
/// needs the main thread, and the winit event loop needs that lock while the
/// operation runs — holding it across the blocking call deadlocks into the
/// beachball) and stores the success flag back here. The engine re-executes
/// the fake API, the handler re-enters, takes this record, and returns 1/0 to
/// the guest.
#[derive(Debug, Clone)]
pub struct PendingNativePrintJob {
    /// The bridge's success flag (the runtime records it; `None` = the bridge
    /// never answered — a racing teardown must not hang the guest, `EndDoc`
    /// then returns 0).
    pub success: Option<bool>,
}

/// Window, UI, and input state.
///
/// Fields are `pub(crate)` except the ones the runtime reads directly through
/// `WinApiState::window_state()` (windows, capture/focus handles, menus,
/// dialog/file-dialog plumbing, keyboard state).
///
/// Deliberately NOT `Debug`/`Clone`: the host file-dialog bridge
/// ([`FileDialogBridge`]) is a `Box<dyn Fn …>`, which is neither — and no
/// caller snapshots the whole window state.
pub struct WindowState {
    pub(crate) window_long_ptr_values: Vec<(u64, i64, u64)>,
    pub(crate) icons: crate::user32::icons::IconStore,
    pub(crate) desktop: crate::desktop::DesktopState,
    pub(crate) monitor_walks: Vec<crate::user32::display::MonitorWalk>,
    pub(crate) monitor_walks_started: u64,
    /// Per-window property list (`SetPropW`/`GetPropW`/`RemovePropW`):
    /// `(hwnd, name, value)`.
    pub(crate) window_props: Vec<(u64, String, u64)>,
    pub(crate) window_visible: bool,
    pub(crate) window_enabled: bool,
    pub(crate) active_window_handle: crate::handles::Hwnd,
    pub(crate) foreground_window_handle: crate::handles::Hwnd,
    pub focus_window_handle: crate::handles::Hwnd,
    pub capture_window_handle: crate::handles::Hwnd,
    /// The desktop clip rectangle `ClipCursor` last set, in screen
    /// coordinates `(left, top, right, bottom)`; `None` = unclipped.
    ///
    /// Recorded rather than applied: the host presents a guest window, not a
    /// desktop, so there is no host cursor to confine — but `GetClipCursor`
    /// must answer what the guest asked for instead of always claiming the
    /// whole screen. Process-wide (not per-thread) because that is what
    /// `ClipCursor` documents: one shared clip, released with `NULL`.
    pub(crate) clip_cursor_rect: Option<(i32, i32, i32, i32)>,
    pub(crate) window_title: String,
    pub(crate) window_x: i32,
    pub(crate) window_y: i32,
    pub(crate) window_width: i32,
    pub(crate) window_height: i32,
    /// Pending guest-requested host-window geometry, at most one per HWND
    /// (see [`Self::request_host_geometry`]).
    ///
    /// `(x, y, width, height)` in screen coordinates (rcNormalPosition
    /// semantics). Consumed by `GuestHandle::take_host_geometry_requests` (the
    /// wie-runtime session window layer) so the host presenter can move the
    /// real windows.
    pub host_geometry_requests: Vec<(u64, HostRect)>,
    /// `GetMessageTime` per thread: the stamp of the last message it read.
    pub(crate) last_message_time: foldhash::HashMap<u32, u32>,
    /// What the EDIT and LISTBOX wheel scrolling has not turned into a whole
    /// row yet, in `WHEEL_DELTA`ths of a row.
    pub(crate) wheel_rest: i32,
    /// Guest `WINDOWPOS` buffers: `(base address, next slot)`, base 0 until the
    /// first use (see `user32::window::pos`).
    pub(crate) window_pos_ring: (u64, u64),
    /// `DestroyWindow` calls in progress (see `user32::window::destroy`).
    pub(crate) destructions: Vec<crate::user32::Destruction>,
    /// `WM_NCCALCSIZE` callbacks in progress (see `user32::window::frame`).
    pub(crate) frame_queries: Vec<crate::user32::FrameQuery>,
    pub(crate) tick_count: u64,
    pub keyboard_state: KeyboardState,
    pub(crate) next_timer_id: u64,
    pub(crate) timers: Vec<TimerRecord>,
    pub(crate) next_global_atom: u16,
    pub(crate) global_atoms: Vec<GlobalAtomRecord>,
    /// Next id to hand out for `RegisterWindowMessageA/W` (starts at 0xC000,
    /// the first id of the Windows-reserved range).
    pub(crate) next_registered_message: u32,
    /// Per-session registered-message cache: lowercased name → message id.
    ///
    /// Ids are stable for the lifetime of the session and shared across the A
    /// and W variants of the same name (mirrors real Windows).
    pub(crate) registered_messages: foldhash::HashMap<String, u32>,
    pub(crate) next_windows_hook_handle: crate::handles::HookHandle,
    pub(crate) windows_hooks: Vec<WindowsHookRecord>,
    /// All fake USER32 menus; each owns its items as a tree via `Popup`
    /// submenu links (`menu.rs`). Read by the runtime for the host menu bar.
    pub menus: Vec<crate::user32::menu::MenuRecord>,
    /// The `GetSystemMenu` menu of each window that asked for one.
    pub(crate) system_menus: foldhash::HashMap<u64, crate::handles::Hmenu>,
    /// Set by any menu mutation so the host menu-bar sync rebuilds its cached
    /// tree instead of reconstructing it every frame. Read by the runtime.
    pub menu_dirty: bool,
    /// Wave 2 Step 2: bumped by every mutation the presenter-side window
    /// mirror reflects (create/destroy, geometry, visibility, title, focus,
    /// capture, tracking, menu-dirty). The `HandlerContext::finish` seam
    /// compares it against `window_mirror_synced_rev` and rebuilds the
    /// mirror only when they differ — the per-dispatch cost is two integer
    /// compares.
    pub window_mirror_rev: u64,
    /// The `window_mirror_rev` value the mirror last synced at.
    pub window_mirror_synced_rev: u64,
    /// Class-level `SetClassLongPtr` values keyed by (class atom, signed index).
    pub(crate) class_long_ptr_values: Vec<(u16, i64, u64)>,
    pub message_queue_idle_policy: MessageQueueIdlePolicy,
    pub(crate) next_window_class_atom: u16,
    pub(crate) window_classes: Vec<WindowClassRecord>,
    pub(crate) next_window_handle: crate::handles::Hwnd,
    pub windows: Vec<WindowRecord>,
    /// The places `SetWindowPos` gave children among their siblings, see
    /// [`Self::child_rank`].
    pub(crate) child_ranks: std::collections::HashMap<u64, i64>,
    /// Per-window UI state for built-in controls (pressed/focus/items).
    pub(crate) control_states:
        foldhash::HashMap<crate::handles::Hwnd, crate::user32::controls::ControlState>,
    /// In-flight native MessageBox: the guest is parked in `MessageBoxA/W`
    /// while the host alert is up. See [`PendingNativeMessageBox`].
    pub pending_native_message_box: Option<PendingNativeMessageBox>,
    /// In-flight `TaskDialogIndirect`; see [`PendingTaskDialog`].
    pub pending_task_dialog: Option<PendingTaskDialog>,
    /// Who waits for the host's light or dark setting to change.
    pub colors: crate::dark_mode::ColorWatch,
    /// What the guest told the input method.
    pub ime: crate::imm32::ImeState,
    /// Context menus in progress, by thread.
    pub pending_popup_menus: foldhash::HashMap<u32, crate::user32::popup_menu::PendingPopupMenu>,
    /// In-flight native file panel: the guest is parked in
    /// `GetOpenFileNameA/W` / `GetSaveFileNameA/W` while the host panel is up.
    /// See [`PendingNativeFileDialog`].
    pub pending_native_file_dialog: Option<PendingNativeFileDialog>,
    /// The `CommDlgExtendedError()` value the host file-panel handlers report.
    ///
    /// Served host-side (the guest's `comdlg32.dll` is Wine's PE code, so its
    /// own error slot would answer a different call's error), which is why the
    /// slot lives here rather than in the guest module. `CDERR_NONE` — the
    /// value the crate starts at — is also the documented "the user
    /// cancelled".
    pub(crate) comm_dlg_extended_error: u32,
    /// Optional host native print-operation bridge, registered by the GUI
    /// presenter via `GuestHandle::set_print_job_bridge`.
    ///
    /// When set, the gdi32 `EndDoc` handler hands the completed pages to it
    /// (a real macOS NSPrintOperation) instead of writing the `WIE_PRINT_TO`
    /// BMP oracle; the returned success flag becomes the `EndDoc` return
    /// value. When unset (headless runs, `trace`) the BMP path stays — the
    /// oracle. Mirrors the print-dialog bridge seam.
    pub print_job_bridge: Option<PrintJobBridge>,
    /// In-flight native print job: the guest is parked in `EndDoc` while the
    /// host NSPrintOperation runs. See [`PendingNativePrintJob`].
    pub pending_native_print_job: Option<PendingNativePrintJob>,
    pub(crate) next_menu_handle: crate::handles::Hmenu,
    /// All fake USER32 accelerator tables loaded by `LoadAcceleratorsA/W`;
    /// keyed by handle. The parsed entries live on
    /// `ProcessState::main_module_accelerators`, so each record only carries
    /// the (module, resource id) pair needed to resolve them.
    pub(crate) accel_tables: Vec<crate::user32::accel::AccelRecord>,
    /// All fake USER32 resource menus loaded by `LoadMenuA/W` (and by a
    /// class's `lpszMenuName` at window creation); keyed by handle. The
    /// parsed items live on `ProcessState::main_module_menus`, so each record
    /// only carries the (module, resource id) pair needed to resolve them —
    /// and that pair is the cache key, so repeated loads return the same
    /// `HMENU`.
    pub(crate) resource_menus: Vec<crate::user32::menu::ResourceMenuRecord>,
    pub(crate) next_accel_handle: crate::handles::Haccel,
    /// Guest VA of the modal-dialog result slot (`u32`), set by session init.
    ///
    /// `EndDialog` writes the result here; the in-guest `DialogBoxParam` stub
    /// reads it after its `WM_QUIT`. Zero when no dialog machinery is wired.
    pub dialog_result_va: u64,
    /// Where the in-guest `DialogBoxParam` loops live. A `CreateDialog*` called
    /// from there builds a modal dialog.
    pub dialog_loop_code: std::ops::Range<u64>,
    /// In-flight modal frames keyed by the modal window (dialog) handle.
    ///
    /// Set by the modal builders' [`ModalFrame::activate`] and consumed by
    /// `EndDialog`'s [`ModalFrame::finish`] when the modal closes. The
    /// native-bridge families carry their frame in the pending-bridge record
    /// instead (they have no guest window to key by).
    pub(crate) modal_frames: foldhash::HashMap<crate::handles::Hwnd, ModalFrame>,
    /// In-flight child-process spawns (`CreateProcessW/A`), keyed by the guest
    /// TID of the calling thread. The guest thread is parked in the handler
    /// while the runtime builds + starts the child session. See
    /// [`PendingChildProcessSpawn`].
    ///
    /// Per-thread, not per-process: Chromium issues `CreateProcessW` from
    /// worker threads, and two concurrent callers must not see each other's
    /// write-back slot (the first-arriving spawn would otherwise make the
    /// second fail closed).
    pub(crate) pending_child_process_spawn: foldhash::HashMap<u32, PendingChildProcessSpawn>,
    /// In-flight cross-process `DuplicateHandle` calls, keyed by the guest TID
    /// of the calling thread. See [`PendingCrossDuplicate`].
    ///
    /// Per-thread for the same reason the spawn slot is: two guest threads may
    /// duplicate at once, and the first-arriving result would otherwise be
    /// handed to the second call.
    pub(crate) pending_cross_duplicate: foldhash::HashMap<u32, PendingCrossDuplicate>,
    /// In-flight cross-process memory operations (`VirtualAllocEx`,
    /// `WriteProcessMemory`, …), keyed by the guest TID of the calling thread.
    /// See [`PendingCrossMemory`].
    ///
    /// Per-thread for the same reason the two slots above are: Chromium's
    /// sandbox broker writes into a child from whichever worker thread owns the
    /// sandbox IPC, and two threads writing at once must not read each other's
    /// write-back.
    pub(crate) pending_cross_memory: foldhash::HashMap<u32, PendingCrossMemory>,
}

impl WindowState {
    /// Where a child lies among its siblings, the topmost first. Windows puts a
    /// new one below the others, so its handle tells until it is moved.
    pub(crate) fn child_rank(&self, hwnd: u64) -> i64 {
        let made = i64::try_from(hwnd).unwrap_or(i64::MAX);
        self.child_ranks.get(&hwnd).copied().unwrap_or(made)
    }

    /// Move a child above or below its siblings.
    ///
    /// shortcut: only `HWND_TOP` and `HWND_BOTTOM` move one; place it after the
    /// named sibling when a program stacks its panes that way.
    pub(crate) fn restack_child(&mut self, hwnd: u64, insert_after: u64) {
        const HWND_TOP: u64 = 0;
        const HWND_BOTTOM: u64 = 1;
        let ranks = self
            .windows
            .iter()
            .map(|w| self.child_rank(w.handle.as_u64()));
        let rank = match insert_after {
            HWND_TOP => ranks.min().unwrap_or(0).saturating_sub(1),
            HWND_BOTTOM => ranks.max().unwrap_or(0).saturating_add(1),
            _ => return,
        };
        let _previous = self.child_ranks.insert(hwnd, rank);
    }

    /// Bump the window-mirror revision — the one-liner every mirror-relevant
    /// mutation site calls so the `HandlerContext::finish` seam knows to
    /// rebuild the presenter-side projection (see `present::window_mirror`).
    pub fn touch_window_mirror(&mut self) {
        self.window_mirror_rev = self.window_mirror_rev.wrapping_add(1);
    }

    /// Record the write-back slot for an in-flight `CreateProcessW/A` spawn on
    /// `tid`.
    ///
    /// The handler calls this on its first entry (state lock held) before
    /// returning [`WinApiControlSignal::ChildProcessSpawnRequested`]; the
    /// runtime later fills the result via [`Self::set_child_spawn_result`].
    /// Returns false when a spawn is already pending for this thread — the
    /// handler then fails closed (nested CreateProcess with no intervening
    /// re-entry).
    #[must_use]
    pub fn begin_child_spawn(&mut self, tid: u32, process_information_va: u64) -> bool {
        if self.pending_child_process_spawn.contains_key(&tid) {
            return false;
        }
        self.pending_child_process_spawn.insert(
            tid,
            PendingChildProcessSpawn {
                process_information_va,
                result: None,
            },
        );
        true
    }

    /// Take the pending spawn of `tid`, if any.
    ///
    /// The re-entering `CreateProcessW/A` handler calls this with its own TID;
    /// a peer's in-flight spawn is invisible to it.
    #[must_use]
    pub(crate) fn take_child_spawn(&mut self, tid: u32) -> Option<PendingChildProcessSpawn> {
        self.pending_child_process_spawn.remove(&tid)
    }

    /// Record the outcome of a child-process spawn for the re-entering
    /// `CreateProcessW/A` handler on `tid`. Returns false when no spawn is
    /// pending for that thread (the caller then leaves the record untouched).
    ///
    /// Kept as a primitive-signature method (no crate-private types in the
    /// signature) so the runtime crate can call it without naming the
    /// pending-record types.
    #[must_use]
    pub fn set_child_spawn_result(
        &mut self,
        tid: u32,
        h_process: u64,
        h_thread: u64,
        dw_process_id: u32,
        dw_thread_id: u32,
    ) -> bool {
        let Some(pending) = self.pending_child_process_spawn.get_mut(&tid) else {
            return false;
        };
        pending.result = Some(ChildProcessSpawnResult {
            h_process,
            h_thread,
            dw_process_id,
            dw_thread_id,
        });
        true
    }

    /// Record the write-back slot for an in-flight cross-process
    /// `DuplicateHandle` on `tid`.
    ///
    /// Called by the handler on its first entry (state lock held) before it
    /// returns [`WinApiControlSignal::CrossProcessDuplicateRequested`]; returns
    /// false when a cross-process duplicate is already pending on this thread,
    /// in which case the handler fails closed instead of overwriting a slot the
    /// re-entry is about to read.
    #[must_use]
    pub fn begin_cross_duplicate(&mut self, tid: u32, target_handle_va: u64) -> bool {
        if self.pending_cross_duplicate.contains_key(&tid) {
            return false;
        }
        self.pending_cross_duplicate.insert(
            tid,
            PendingCrossDuplicate {
                target_handle_va,
                result: None,
            },
        );
        true
    }

    /// Take the pending cross-process duplicate of `tid`, if any (the
    /// handler's re-entry).
    #[must_use]
    pub(crate) fn take_cross_duplicate(&mut self, tid: u32) -> Option<PendingCrossDuplicate> {
        self.pending_cross_duplicate.remove(&tid)
    }

    /// Record the runtime's outcome for the re-entering `DuplicateHandle`
    /// handler on `tid`. Returns false when no duplication is pending for that
    /// thread.
    ///
    /// Primitive signature (`u64` handle / `u32` error) for the same reason
    /// [`Self::set_child_spawn_result`] has one: the runtime names it without
    /// naming the pending-record types.
    #[must_use]
    pub fn set_cross_duplicate_result(&mut self, tid: u32, result: Result<u64, u32>) -> bool {
        let Some(pending) = self.pending_cross_duplicate.get_mut(&tid) else {
            return false;
        };
        pending.result = Some(result);
        true
    }

    /// Record the write-back slot for an in-flight cross-process memory
    /// operation on `tid`.
    ///
    /// Returns false when one is already pending on this thread, in which case
    /// the handler fails closed instead of overwriting a slot the re-entry is
    /// about to read.
    #[must_use]
    pub fn begin_cross_memory(&mut self, tid: u32) -> bool {
        if self.pending_cross_memory.contains_key(&tid) {
            return false;
        }
        self.pending_cross_memory
            .insert(tid, PendingCrossMemory { result: None });
        true
    }

    /// Take the pending cross-process memory operation of `tid`, if any (the
    /// handler's re-entry).
    #[must_use]
    pub(crate) fn take_cross_memory(&mut self, tid: u32) -> Option<PendingCrossMemory> {
        self.pending_cross_memory.remove(&tid)
    }

    /// Record the runtime's outcome for the re-entering memory handler on
    /// `tid`. Returns false when nothing is pending for that thread.
    #[must_use]
    pub fn set_cross_memory_result(&mut self, tid: u32, result: Result<u64, u32>) -> bool {
        let Some(pending) = self.pending_cross_memory.get_mut(&tid) else {
            return false;
        };
        pending.result = Some(result);
        true
    }

    /// The EDIT control's caret/selection for `hwnd`, when its control state
    /// has been seeded: `(caret, sel_start, sel_end)` in character indices.
    ///
    /// `None` for a non-EDIT window or an EDIT whose state was never touched
    /// (the state seeds lazily on first message). Read by the GUI micro-tests
    /// to observe the caret after a guest `EM_SETSEL`/`EM_SCROLLCARET`.
    #[must_use]
    pub fn edit_selection(&self, hwnd: u64) -> Option<(usize, usize, usize)> {
        match self.control_states.get(&crate::handles::Hwnd::from(hwnd)) {
            Some(crate::user32::controls::ControlState::Edit {
                caret,
                sel_start,
                sel_end,
                ..
            }) => Some((*caret, *sel_start, *sel_end)),
            _ => None,
        }
    }

    /// The `control_text` of `hwnd` (the buffer `SetWindowText`/`WM_SETTEXT`
    /// maintain for built-in controls), when it is a known window.
    ///
    /// Read by the GUI micro-tests to observe a dialog field's contents.
    #[must_use]
    pub fn control_text(&self, hwnd: u64) -> Option<&str> {
        self.windows
            .iter()
            .find(|window| window.handle == crate::handles::Hwnd::from(hwnd))
            .map(|window| window.control_text.as_str())
    }

    /// The child control of `dialog_hwnd` whose id is `id` — `GetDlgItem`'s
    /// lookup.
    ///
    /// A dialog child carries its control id in `menu_handle` (see
    /// `create_window_record`), so this is the one place that relation is
    /// written down; the handler and the micro-tests' id-based lookups share it.
    #[must_use]
    pub fn dialog_child(&self, dialog_hwnd: u64, id: u16) -> Option<u64> {
        self.windows
            .iter()
            .find(|window| {
                window.parent_handle == crate::handles::Hwnd::from(dialog_hwnd)
                    && window.menu_handle == u64::from(id)
            })
            .map(|window| window.handle.as_u64())
    }
}

/// `(x, y, width, height)` of a host window, in guest screen coordinates.
pub type HostRect = (i32, i32, i32, i32);

impl WindowState {
    /// Ask the host to give a top-level window this geometry. A newer request
    /// for the same window replaces the pending one.
    pub(crate) fn request_host_geometry(&mut self, window_handle: u64, rect: HostRect) {
        tracing::debug!(target: "wiegui", hwnd = window_handle, ?rect, "guest set the window geometry");
        self.host_geometry_requests
            .retain(|(pending, _)| *pending != window_handle);
        self.host_geometry_requests.push((window_handle, rect));
    }
}

impl Default for WindowState {
    fn default() -> Self {
        Self {
            icons: crate::user32::icons::IconStore::default(),
            desktop: crate::desktop::DesktopState::default(),
            monitor_walks: Vec::new(),
            monitor_walks_started: 0,
            dialog_result_va: 0,
            dialog_loop_code: 0..0,
            modal_frames: foldhash::HashMap::new(),
            next_window_class_atom: 0xC000,
            child_ranks: std::collections::HashMap::new(),
            next_window_handle: crate::handles::Hwnd::from(0x0000_0000_6610_0000),
            next_menu_handle: crate::handles::Hmenu::from(0x0000_0000_6620_0000),
            next_accel_handle: crate::handles::Haccel::from(0x0000_0000_6640_0000),
            next_windows_hook_handle: crate::handles::HookHandle::from(0x0000_0000_6630_0000),
            next_global_atom: 0xC000,
            next_registered_message: 0xC000,
            registered_messages: foldhash::HashMap::new(),
            next_timer_id: 1,
            window_long_ptr_values: Vec::new(),
            window_props: Vec::new(),
            window_visible: false,
            window_enabled: false,
            active_window_handle: crate::handles::Hwnd::NULL,
            foreground_window_handle: crate::handles::Hwnd::NULL,
            focus_window_handle: crate::handles::Hwnd::NULL,
            capture_window_handle: crate::handles::Hwnd::NULL,
            clip_cursor_rect: None,
            window_title: String::new(),
            window_x: 0,
            window_y: 0,
            window_width: 0,
            window_height: 0,
            host_geometry_requests: Vec::new(),
            last_message_time: foldhash::HashMap::new(),
            wheel_rest: 0,
            window_pos_ring: (0, 0),
            destructions: Vec::new(),
            frame_queries: Vec::new(),
            tick_count: 0,
            keyboard_state: KeyboardState::default(),
            timers: Vec::new(),
            global_atoms: Vec::new(),
            windows_hooks: Vec::new(),
            class_long_ptr_values: Vec::new(),
            message_queue_idle_policy: MessageQueueIdlePolicy::default(),
            window_classes: Vec::new(),
            windows: Vec::new(),
            control_states: foldhash::HashMap::new(),
            pending_native_message_box: None,
            pending_task_dialog: None,
            colors: crate::dark_mode::ColorWatch::default(),
            ime: crate::imm32::ImeState::default(),
            pending_popup_menus: foldhash::HashMap::default(),
            pending_native_file_dialog: None,
            comm_dlg_extended_error: 0,
            print_job_bridge: None,
            pending_native_print_job: None,
            menus: Vec::new(),
            system_menus: foldhash::HashMap::new(),
            menu_dirty: false,
            window_mirror_rev: 0,
            window_mirror_synced_rev: 0,
            accel_tables: Vec::new(),
            resource_menus: Vec::new(),
            pending_child_process_spawn: foldhash::HashMap::new(),
            pending_cross_duplicate: foldhash::HashMap::new(),
            pending_cross_memory: foldhash::HashMap::new(),
        }
    }
}

/// Registered fake USER32 window class.
#[derive(Debug, Clone)]
pub struct WindowClassRecord {
    /// Atom returned by `RegisterClassExA/W`.
    pub atom: u16,

    /// Registered class name.
    pub class_name: String,

    /// Guest address of the class window procedure.
    pub window_proc: u64,

    /// Class style flags.
    pub style: u32,

    /// Module instance associated with the class.
    pub instance_handle: u64,

    /// Default icon handle.
    pub icon_handle: u64,

    /// Default cursor handle.
    pub cursor_handle: u64,

    /// Background brush handle.
    pub background_brush: u64,

    /// Small icon handle.
    pub small_icon_handle: u64,

    /// `lpszMenuName` from the `WNDCLASS(EX)` struct: a `MAKEINTRESOURCE`
    /// menu resource id (value < 0x10000) or a string-name pointer.
    ///
    /// Resolved to a fake `HMENU` at `CreateWindowEx` time when the window is
    /// created without an explicit `hMenu` argument (the class-menu path
    /// Windows applies to top-level windows).
    pub menu_name: u64,

    /// Whether the class was registered through the Unicode API.
    pub unicode: bool,
}

/// Packed window-state flags for [`WindowRecord`].
///
/// The bits that the runtime crate does not read through `WinApiState`
/// (`visible`, `invalidated`, `mouse_tracking` stay plain bools there) live in
/// one `u16` so `WindowRecord` keeps a handful of independently documented
/// fields rather than a bool per flag.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct WindowFlags(u16);

impl WindowFlags {
    /// The window is shown.
    pub const VISIBLE: Self = Self(1 << 0);
    /// The window has been invalidated and needs a repaint.
    pub const INVALIDATED: Self = Self(1 << 2);
    /// The pending repaint cycle must erase the background first.
    pub const ERASE_BACKGROUND: Self = Self(1 << 3);
    /// `TrackMouseEvent` armed hover/leave tracking for this window.
    pub const MOUSE_TRACKING: Self = Self(1 << 4);
    /// Mouse press tracking shared by every control kind.
    pub const PRESSED: Self = Self(1 << 5);
    /// Keyboard focus tracking shared by every control kind.
    pub const FOCUSED: Self = Self(1 << 6);
    /// A WM_PAINT was dispatched and its update region is not yet validated
    /// (`BeginPaint` / `ValidateRect` / `DefWindowProc`). `invalidated` is
    /// consumed when the paint is queued, so `GetUpdateRect` reads this.
    pub const UPDATE_PENDING: Self = Self(1 << 7);
    /// The guest draws the caption itself (see `user32::window::frame`).
    pub const GUEST_FRAME: Self = Self(1 << 8);
    /// `ShowOwnedPopups` hid the window, and may show it again.
    pub const HIDDEN_BY_OWNER: Self = Self(1 << 9);
    /// Whether `flag` is set.
    pub const fn contains(self, flag: Self) -> bool {
        self.0 & flag.0 != 0
    }

    /// Set `flag`.
    pub const fn insert(&mut self, flag: Self) {
        self.0 |= flag.0;
    }

    /// Clear `flag`.
    pub const fn remove(&mut self, flag: Self) {
        self.0 &= !flag.0;
    }

    /// The raw `u16` bit pattern.
    pub const fn bits(self) -> u16 {
        self.0
    }
}

/// USER32 window created inside the compatibility runtime.
#[derive(Debug, Clone, Default)]
pub struct WindowRecord {
    /// `SB_HORZ`, `SB_VERT` and, of a scroll-bar control, `SB_CTL`.
    pub scroll_bars: [crate::user32::ScrollBar; 3],

    /// Runtime-owned fake HWND.
    pub handle: crate::handles::Hwnd,

    /// Registered class atom.
    pub class_atom: u16,

    /// Registered class name.
    pub class_name: String,

    /// Guest address of the window procedure.
    pub window_proc: u64,

    /// Whether the class uses the Unicode window procedure contract.
    pub unicode: bool,

    /// Window title.
    pub title: String,

    /// Standard window style flags.
    pub style: u32,

    /// Extended window style flags.
    pub extended_style: u32,

    /// Parent or owner window.
    pub parent_handle: crate::handles::Hwnd,

    /// Guest thread that created this window, i.e. the thread whose message
    /// queue owns its posted messages (Windows: the queue of the thread that
    /// created the window).
    ///
    /// Set from `ThreadState::current_tid` in `create_window_record` and
    /// mirrored into `present::MessageQueues` so host-side posts can route
    /// without the big state lock. `0` means "owner not recorded" — never a
    /// real guest tid (`PRIMARY_THREAD_ID` is `0x5678`) — and routing then
    /// falls back to the posting thread.
    pub owner_tid: u32,

    /// Menu handle or child-window identifier.
    pub menu_handle: u64,

    /// Module instance passed to `CreateWindowExA/W`.
    pub instance_handle: u64,

    /// Initial horizontal position.
    pub x: i32,

    /// Initial vertical position.
    pub y: i32,

    /// Initial width.
    pub width: i32,

    /// Initial height.
    pub height: i32,

    /// Current visibility state.
    ///
    /// Kept as a plain bool because the runtime crate reads it directly.
    pub visible: bool,

    /// Packed window-state flags (enabled / erase-background / press / focus).
    pub flags: WindowFlags,

    /// Whether the window needs a repaint; [`Self::invalidate`] sets it.
    pub invalidated: bool,

    /// Wakes the owner: a repaint is a message nobody posts.
    pub owner_inbox: crate::wake::ThreadInbox,

    /// Whether `TrackMouseEvent` armed hover/leave tracking for this window.
    ///
    /// Kept as a plain bool because the runtime crate reads it directly.
    pub mouse_tracking: bool,

    /// Client rectangle (left, top, right, bottom).
    pub client_rect: (i32, i32, i32, i32),

    /// Built-in control class this window belongs to (None for normal
    /// application windows). Controls have no guest WndProc; the runtime
    /// dispatches their messages through `dispatch_control_proc`.
    pub control_kind: Option<crate::user32::controls::ControlClassKind>,

    /// Text buffer for built-in controls (WM_GETTEXT / WM_SETTEXT / painting).
    pub control_text: String,

    /// The HFONT a `WM_SETFONT` stored for this window, used by the control
    /// paint paths (and any future window-paint path) to draw the window's
    /// text with the guest-selected font. `Hfont::NULL` (0) means never set —
    /// Windows returns 0 from `WM_GETFONT` until a font is stored, and the
    /// paint paths fall back to the system default in that case.
    pub font_handle: crate::handles::Hfont,

    /// Guest dialog procedure (`DialogBoxParam` `lpDialogFunc`); 0 for normal
    /// windows. Dialog windows have no guest WndProc — the runtime bridges
    /// `WM_INITDIALOG` / `WM_COMMAND` to this address instead.
    pub dialog_proc: u64,

    /// Whether the dialog procedure uses the Unicode contract.
    pub dialog_unicode: bool,

    /// The `GWLP_WNDPROC` value that existed when the guest FIRST subclassed
    /// this window (`SetWindowLongPtrW(GWLP_WNDPROC, …)`).
    ///
    /// For built-in controls that original is WIE's default-control-proc
    /// marker (0 — WIE stores nothing for an un-subclassed control's
    /// `GWLP_WNDPROC`): `CallWindowProcW(hwnd, <this value>, …)` runs the
    /// host default control dispatch instead of invoking a guest proc, which
    /// is exactly how notepad's `EDIT_WndProc` forwards what it does not
    /// handle. Re-subclassing never changes it (the class default stays the
    /// host marker), and it is not cleared when a subclass is removed.
    pub subclass_original_wndproc: u64,

    /// The geometry `SW_RESTORE` returns to, while the window is maximized.
    pub restore_rect: Option<(i32, i32, i32, i32)>,
}

impl WindowRecord {
    /// Ask for a repaint, and tell the thread that has to make it.
    pub fn invalidate(&mut self) {
        self.invalidated = true;
        self.owner_inbox.send();
    }
}

/// Controls what value the outer API returns after a guest WndProc completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OuterReturn {
    /// Return whatever the WndProc returned (default for DispatchMessage etc.).
    Passthrough,
    /// Return the given HWND (used by CreateWindowExA/W — unless WM_CREATE returned -1).
    CreateWindow(u64),
    /// Always return a fixed value.
    Fixed(u64),
    /// `DestroyWindow` of this window: more messages may follow (see
    /// `user32::callback_follow_up`), then it returns TRUE.
    Destroying(u64),
    /// `IFileDialog::Show` of this dialog, whose listener's `OnFileOk` is running
    /// (see `comdlg32::item_dialog`).
    FileOk(u64),
    /// A `WM_NCCALCSIZE` on this guest buffer is running; the message it delayed
    /// follows (see `user32::window::frame`).
    FrameQuery(u64),
    /// A `WM_NCHITTEST` is running for a left press that `DispatchMessage` holds
    /// back; the press follows, on the caption or in the client area.
    HitTest {
        /// The press was a double click.
        double: bool,
        /// The WndProc both messages go to.
        callback_address: u64,
        /// The window that was pressed.
        window_handle: u64,
        /// `wParam` of the client press.
        word_parameter: u64,
        /// `lParam` of the client press.
        long_parameter: u64,
        /// The same point in screen coordinates.
        screen: u64,
        /// Whether the window class uses the Unicode contract.
        unicode: bool,
    },
    /// A left press at the top of this window, which has no title bar, is running
    /// (see `user32::window::frame::title_pressed`).
    TitlePress(u64),
    /// A dialog procedure is handling this message; when it returns FALSE,
    /// `DefDlgProc`'s part follows (see `user32::dialog::default_message`).
    DialogMessage {
        /// The dialog.
        window_handle: u64,
        /// The message.
        message: u32,
        /// Its `wParam`.
        word_parameter: u64,
    },
    /// The API at `api` runs again, with the arguments it was called with: it has
    /// more to do once the guest has seen this message.
    CallAgain {
        /// The guest address the call stopped at.
        api: u64,
        /// RCX, RDX, R8 and R9.
        arguments: [u64; 4],
    },
    /// `ShowWindow`: `WM_SHOWWINDOW` is running; the activation of another window
    /// or the new geometry follows (see `user32::window::mgr`).
    Showing {
        /// The window being shown or hidden.
        window_handle: u64,
        /// What the outer API returns.
        result: u64,
        /// The window went to, or came back from, maximized or minimized.
        state_changed: bool,
    },
    /// `SetWindowPlacement`: the window learns its new geometry, then this
    /// `ShowWindow` command applies.
    MovedThenShow {
        /// The window that was placed.
        window_handle: u64,
        /// The `showCmd` of its placement.
        command: u64,
    },
    /// `CreateWindowExA/W`: `WM_NCCREATE` is running and `WM_CREATE` follows
    /// when it returns TRUE (see [`OuterReturn::nc_create_follow_up`]). A FALSE
    /// `WM_NCCREATE` aborts the creation: `CreateWindowEx` returns NULL.
    NcCreateThenCreate {
        /// Handle of the window being created (the eventual return value).
        hwnd: u64,
        /// The class WndProc the follow-up `WM_CREATE` goes to.
        callback_address: u64,
        /// In-guest `CREATESTRUCT` — the `lParam` of both messages.
        cs_va: u64,
        /// Whether the window class uses the Unicode contract.
        unicode: bool,
    },
}

impl OuterReturn {
    /// The `WM_CREATE` callback a [`Self::NcCreateThenCreate`] owes once its
    /// `WM_NCCREATE` returned `nc_create_result`.
    ///
    /// `None` for a FALSE `WM_NCCREATE` — Windows then aborts the creation and
    /// `CreateWindowEx` returns NULL, which is what Chromium's
    /// `gfx::WindowImpl::Init` relies on — and for the non-chained variants.
    #[must_use]
    pub fn nc_create_follow_up(self, nc_create_result: u64) -> Option<GuestCallbackRequest> {
        match self {
            Self::NcCreateThenCreate {
                hwnd,
                callback_address,
                cs_va,
                unicode,
            } if nc_create_result != 0 => Some(GuestCallbackRequest {
                callback_address,
                window_handle: hwnd,
                message: crate::user32::WM_CREATE,
                word_parameter: 0,
                long_parameter: cs_va,
                unicode,
                outer_return: Self::CreateWindow(hwnd),
            }),
            _ => None,
        }
    }
}

/// Request to invoke a function located inside guest executable code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestCallbackRequest {
    /// Guest address of the callback function.
    pub callback_address: u64,

    /// Target runtime-owned window handle.
    pub window_handle: u64,

    /// Numeric Windows message identifier.
    pub message: u32,

    /// Message word parameter.
    pub word_parameter: u64,

    /// Message long parameter.
    pub long_parameter: u64,

    /// Whether the target window class uses the Unicode contract.
    pub unicode: bool,

    /// Controls what the outer API returns after the WndProc completes.
    pub outer_return: OuterReturn,
}

impl GuestCallbackRequest {
    /// Construct a WINMM `timeSetEvent` timer callback request.
    ///
    /// Win64 ABI: `rcx = handle (uTimerID)`, `rdx = uMsg (0)`, `r8 = user_data
    /// (dwUser)`, `r9 = 0 (dw1)`, `[rsp+0x28] = 0 (dw2)`. The last stack slot is
    /// zeroed by the frame writer (`install_guest_callback_frame`).
    #[must_use]
    pub fn timer(handle: u64, callback_va: u64, user_data: u64) -> Self {
        Self {
            callback_address: callback_va,
            window_handle: handle,
            message: 0,
            word_parameter: user_data,
            long_parameter: 0,
            unicode: false,
            outer_return: OuterReturn::Passthrough,
        }
    }

    /// Construct a WINMM `waveOutProc` or `waveInProc` completion request.
    ///
    /// Win64 ABI: `rcx = hwo`, `rdx = uMsg` (`WOM_DONE`, `WIM_DATA`), `r8 =
    /// dwInstance`, `r9 = dwParam1` (the `WAVEHDR`), `[rsp+0x28] = 0 (dwParam2)`.
    #[must_use]
    pub fn wave_done(due: &crate::winmm::DueTimer) -> Self {
        Self {
            callback_address: due.callback_va,
            window_handle: due.handle,
            message: due.wave_message(),
            word_parameter: due.user_data,
            long_parameter: due.header_va,
            unicode: false,
            outer_return: OuterReturn::Passthrough,
        }
    }
}

/// One `kernel32!InitOnceExecuteOnce` slow-path callback.
///
/// The `INIT_ONCE` word is the only place the state lives (low 2 bits: `0`
/// uninitialized, `1` in progress, `2` complete; the rest is the 4-byte-aligned
/// `Context`). WIE therefore carries nothing host-side across the callback: the
/// runtime installs the frame from this request and hands the callback's BOOL
/// back to [`crate::kernel32::complete_init_once`], which folds the result into
/// the guest word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InitOnceCallbackRequest {
    /// Guest address of the `INIT_ONCE_FN` (RCX receives `init_once_va`).
    pub callback_address: u64,

    /// The `PINIT_ONCE` the guest passed (RCX on entry).
    pub init_once_va: u64,

    /// The `Parameter` the guest passed (RDX on entry).
    pub parameter: u64,

    /// The caller's `Context` out-parameter, also handed to the callback as its
    /// `Context` slot (R8 on entry) — Windows passes the caller's pointer
    /// through, so `0` means the callback sees a null `Context` and there is
    /// nothing to write back.
    pub context_out_va: u64,
}

/// A queued fake USER32 message.
#[derive(Debug, Clone)]
pub struct QueuedWindowMessage {
    /// Target window handle.
    pub window_handle: crate::handles::Hwnd,

    /// Numeric Windows message identifier.
    pub message: u32,

    /// Message word parameter.
    pub word_parameter: u64,

    /// Message long parameter.
    pub long_parameter: u64,

    /// Deterministic fake message timestamp.
    pub time: u32,

    /// Fake cursor X coordinate.
    pub point_x: i32,

    /// Fake cursor Y coordinate.
    pub point_y: i32,
}

/// Registered fake USER32 hook.
///
/// shortcut: only `WH_GETMESSAGE` hooks are called, add the others when a
/// program needs one.
#[derive(Debug, Clone)]
pub struct WindowsHookRecord {
    /// Fake hook handle returned to the guest.
    pub handle: u64,
    /// `idHook`, a `WH_*` value.
    pub kind: i32,
    /// `lpfn`, the hook procedure.
    pub procedure: u64,
    /// `dwThreadId`; 0 is every thread.
    pub thread_id: u32,
}

/// Fake global atom table entry.
#[derive(Debug, Clone)]
pub struct GlobalAtomRecord {
    /// Atom identifier.
    pub atom: u16,

    /// Stored ANSI atom name.
    pub name: String,
}

/// Fake USER32 timer record.
#[derive(Debug, Clone)]
pub struct TimerRecord {
    /// Window associated with the timer, or zero for a thread timer.
    pub window_handle: crate::handles::Hwnd,

    /// Timer identifier.
    pub timer_id: u64,

    /// Requested timer interval in milliseconds.
    pub interval_ms: u32,

    /// Optional guest timer callback address.
    pub callback_address: u64,

    /// Host-clock deadline for the next `WM_TIMER` synthesis.
    ///
    /// Timers are the one message source driven by the host clock rather than
    /// the deterministic fake `next_message_time` scheme — real Windows timers
    /// are clock-driven too.
    pub next_fire: std::time::Instant,
}

/// One `FindResource*` hit: the handle the guest holds and where the bytes of
/// that resource live in the module's mapped image.
#[derive(Debug, Clone)]
pub struct ResourceRecord {
    /// Resource handle returned by `FindResourceA/W`.
    pub handle: u64,

    /// Loaded-resource handle returned by `LoadResource` — the same value as
    /// [`Self::data_ptr`], because on Win64 the `HGLOBAL` *is* the resource's
    /// address (Microsoft Learn).
    pub loaded_handle: u64,

    /// Guest address of the resource's bytes (`image_base + data RVA`), a
    /// pointer into the mapped image rather than a copy.
    pub data_ptr: u64,

    /// Resource size from its `IMAGE_RESOURCE_DATA_ENTRY` (`SizeofResource`).
    pub size: u32,
}

/// Fake find-file handle (materialized directory enumeration).
///
/// `remaining` is a `VecDeque` so `FindNextFile` pops in O(1) via `pop_front`.
/// Was `Vec<DirEntry>` + `remove(0)`, i.e. O(n) shift per FindNext — scanning a
/// directory with N files became O(N²).
#[derive(Debug, Clone)]
pub struct FindHandle {
    /// Fake find handle.
    pub handle: u64,

    /// Search pattern/path as provided by the guest.
    pub pattern: String,

    /// Remaining entries after the one returned by FindFirst (FindNext consumes).
    pub remaining: std::collections::VecDeque<vfs::DirEntry>,
}

/// Behavior of `GetMessageA` when no matching message is available.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MessageQueueIdlePolicy {
    #[default]
    /// Produce a synthetic `WM_QUIT`.
    ///
    /// This preserves the deterministic bootstrap regression path.
    ExitOnIdle,

    /// Yield execution back to the runtime without modifying the guest `MSG`.
    ///
    /// This will be used by the persistent interactive runtime.
    YieldOnIdle,
}

/// One in-flight `CreateProcessW/A` spawn (child guest session).
///
/// The handler records this on its first entry (state lock held) and returns
/// [`WinApiControlSignal::ChildProcessSpawnRequested`]; the runtime then
/// builds the child `RuntimeSession`, spawns its host thread, registers the
/// `KernelObject::Process` in THIS parent's handle table, and stores the
/// resulting handles back here. The engine re-executes the fake API, the
/// handler re-enters, takes this record, and writes `PROCESS_INFORMATION`
/// into the guest buffer. Mirrors the `PendingNativeMessageBox` seam.
#[derive(Debug, Clone)]
pub(crate) struct PendingChildProcessSpawn {
    /// Guest VA of the caller's `PROCESS_INFORMATION` buffer.
    pub(crate) process_information_va: u64,
    /// The runtime's spawn outcome. `None` = the spawn never answered (a
    /// racing teardown must not hang the guest — the handler fails closed).
    pub(crate) result: Option<ChildProcessSpawnResult>,
}

/// Handles of a successfully spawned child process.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ChildProcessSpawnResult {
    /// Kernel handle of the child's Process object (this parent's table).
    pub(crate) h_process: u64,
    /// Kernel handle of the child's primary-thread object (this parent's
    /// table — a detached thread object, see `SyncState::register_detached_thread`).
    pub(crate) h_thread: u64,
    /// Guest-visible process id of the child.
    pub(crate) dw_process_id: u32,
    /// Guest-visible thread id of the child's primary thread.
    pub(crate) dw_thread_id: u32,
}

/// One in-flight cross-process `DuplicateHandle`.
///
/// The handler cannot do the copy itself: it runs with this session's
/// `WinApiState` lock held, and the source or target handle table lives behind
/// ANOTHER session's lock, so taking it here would be two session locks held at
/// once — the shape that deadlocks when a parent and a child duplicate into each
/// other. So the handler records this slot and returns
/// [`WinApiControlSignal::CrossProcessDuplicateRequested`]; the runtime drops
/// the caller's lock, takes each session's lock on its own, and stores the
/// outcome here. The engine then re-executes the fake API, the handler
/// re-enters, takes the slot, and writes `*lpTargetHandle` / the last error.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PendingCrossDuplicate {
    /// Guest VA of the caller's `LPHANDLE` out-parameter.
    pub(crate) target_handle_va: u64,
    /// `Ok(handle)` in the TARGET session's table, or the Win32 error the
    /// duplication failed with. `None` = the runtime never answered (a racing
    /// teardown must not hang the guest — the handler fails closed).
    pub(crate) result: Option<Result<u64, u32>>,
}

/// One in-flight cross-process memory operation.
///
/// The shape is `PendingCrossDuplicate`'s with the out-parameters removed: a
/// memory operation's out-parameters are part of the operation itself
/// ([`crate::xproc_mem::RemoteMemoryOp`] carries the caller-side VAs), so the
/// slot only has to carry the outcome — the Win32 return value, or the
/// `GetLastError` the call fails with. The handler's first entry records it and
/// returns
/// [`WinApiControlSignal::CrossProcessMemoryRequested`]; the runtime drops the
/// caller's lock, runs the operation against the target session's memory with
/// the caller's engine for the caller's half, and stores the result here.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PendingCrossMemory {
    /// The runtime's outcome. `None` = never answered (fail closed).
    pub(crate) result: Option<Result<u64, u32>>,
}

/// Non-error control signal emitted by a WinAPI handler.
#[derive(Debug, Clone, thiserror::Error)]
pub enum WinApiControlSignal {
    /// `GetMessageA` cannot continue until a message becomes available.
    #[error("waiting for a window message")]
    WaitingForMessage,

    /// `DispatchMessageA/W` requires execution of a guest window procedure.
    #[error("guest window callback requested: {request:?}")]
    GuestCallbackRequested {
        /// Description of the pending guest callback.
        request: GuestCallbackRequest,
    },

    /// A font-enumeration API (`EnumFontFamiliesExW/A`, …) requires execution
    /// of a guest `FONTENUMPROC` callback.
    ///
    /// Distinct from [`WinApiControlSignal::GuestCallbackRequested`] because
    /// the enumeration callback uses a different ABI (RCX = `lpelfe`, RDX =
    /// `lpntme`, R8 = `FontType`, R9 = `lParam` — the WndProc bridge truncates
    /// RDX to 32 bits, which would corrupt the 64-bit `lpntme` pointer) and
    /// because the runtime must re-enter the callback for every item while the
    /// callback returns non-zero. `enumeration_id` keys the host-side item
    /// list so the runtime can advance to the next item on continuation.
    #[error("guest font-enumeration callback requested: {request:?}")]
    EnumerationCallbackRequested {
        /// Description of the pending guest callback (args packed for the
        /// `FONTENUMPROC` ABI).
        request: GuestCallbackRequest,
        /// Host-side enumeration state key (see `gdi32::enumerate`).
        enumeration_id: u64,
    },

    /// `InitOnceExecuteOnce` took the slow path and must run the guest
    /// `INIT_ONCE_FN` before it can return.
    ///
    /// Distinct from [`WinApiControlSignal::GuestCallbackRequested`] because the
    /// callback ABI is `(PINIT_ONCE, PVOID Parameter, PVOID *Context)` in
    /// RCX/RDX/R8 — the WndProc bridge truncates RDX to 32 bits, which would
    /// corrupt the 64-bit `Parameter`. The handler has already stored the
    /// in-progress state and zeroed the context slot; the runtime runs the
    /// callback once and folds its BOOL into the word through
    /// [`crate::kernel32::complete_init_once`].
    #[error("guest InitOnce callback requested: {request:?}")]
    InitOnceCallbackRequested {
        /// The pending `INIT_ONCE_FN` call.
        request: InitOnceCallbackRequest,
    },

    /// `MessageBoxA/W` wants the host alert shown.
    ///
    /// The runtime drops the shared state lock for the whole alert session
    /// (the winit event loop needs that lock to service frame events while
    /// the alert is up) and runs the registered
    /// [`crate::present::MessageBoxBridge`] on the guest thread, then the
    /// handler's re-entry returns the chosen id.
    #[error("host message box bridge requested")]
    MessageBoxBridgeRequested {
        /// Everything the host alert starts from.
        request: MessageBoxRequest,
    },

    /// `TaskDialogIndirect` wants the host alert shown; the counterpart of
    /// [`Self::MessageBoxBridgeRequested`] for
    /// [`crate::present::TaskDialogBridge`].
    #[error("host task dialog bridge requested")]
    TaskDialogBridgeRequested {
        /// Everything the host alert starts from.
        request: TaskDialogRequest,
    },

    /// A context menu wants to be shown; the counterpart of
    /// [`Self::MessageBoxBridgeRequested`] for
    /// [`crate::present::PopupMenuBridge`].
    #[error("host popup menu bridge requested")]
    PopupMenuBridgeRequested {
        /// The menu and where to show it.
        request: crate::user32::popup_menu::PopupMenuRequest,
    },

    /// `GetOpenFileNameA/W` / `GetSaveFileNameA/W` want the host file panel
    /// shown.
    ///
    /// The runtime drops the shared state lock for the whole panel session
    /// (the winit event loop needs that lock to service frame events while the
    /// panel is up) and runs the registered
    /// [`crate::present::FileDialogBridge`] on the guest thread, then the
    /// handler's re-entry writes the pick into the `OPENFILENAME` and returns
    /// TRUE/FALSE.
    #[error("host file dialog bridge requested")]
    FileDialogBridgeRequested {
        /// Everything the host panel starts from.
        request: FileDialogRequest,
    },

    /// `EndDoc` wants the host native print operation run.
    ///
    /// The runtime drops the shared state lock for the whole operation (the
    /// NSPrintOperation needs the main thread, and the winit event loop needs
    /// that lock while it runs) and invokes the registered [`PrintJobBridge`]
    /// on the guest thread — the request is moved in by value, pages and all
    /// — then the handler's re-entry returns its success flag as the `EndDoc`
    /// return value.
    #[error("host print job bridge requested")]
    PrintJobBridgeRequested {
        /// The completed document (pages moved in, never cloned).
        request: PrintJobRequest,
    },

    /// Host thread must park (drop CPU lock) then retry / continue (MT.2/3).
    #[error("host park: {reason:?}")]
    HostPark {
        /// Why the host thread is parking.
        reason: HostParkReason,
    },

    /// Guest `ExitThread` — worker run loop should terminate this host thread.
    #[error("exit thread code={code}")]
    ExitThread {
        /// Thread exit code.
        code: u32,
    },

    /// A guest exception no frame handled: the process ends with `code`.
    ///
    /// Distinct from [`Self::ExitThread`] because Windows treats it as a
    /// process-wide decision, not a thread's: a worker that raises one ends
    /// the whole session (the primary reports `code`), and the primary that
    /// raises one stops the run instead of returning into the frame after the
    /// `RaiseException` — a noncontinuable raise has no state to resume, and
    /// resuming it is what turned Chromium's out-of-memory raise into a storm
    /// of ~2k "unhandled exception" lines per second while the session stayed
    /// alive.
    #[error("unhandled exception code={code:#x}")]
    UnhandledException {
        /// The exception code, which becomes the process exit code.
        code: u32,
    },

    /// `TerminateProcess` named this session's own process: the session ends
    /// with `code` and the guest never runs another instruction.
    ///
    /// `TerminateProcess(GetCurrentProcess(), code)` is how Chromium and
    /// Chromium-derived guests commit suicide ("terminate the current process
    /// immediately"), and on Windows it does not return. WIE used to set
    /// `process_dying` and *return* into the guest, which then executed the
    /// `int3` the caller left behind as a backstop: a deliberate exit surfaced
    /// as `[FAULT] exc=0x80000003` and an "unhandled exception" log instead of
    /// the process's own exit code. Distinct from
    /// [`Self::UnhandledException`] because nothing failed — a parent watching
    /// this child must see the code it asked for, not a fault.
    ///
    /// Unlike `ExitProcess` this runs NO `DllMain` detach notifications: that
    /// is Windows' documented difference between the two, and it is why the
    /// dispatch policies handle the two signals separately.
    #[error("process terminated with code={code:#x}")]
    TerminateProcess {
        /// The exit code, which becomes the process exit code.
        code: u32,
    },

    /// `CreateProcessW/A` wants a child guest session spawned.
    ///
    /// The runtime builds the child `RuntimeSession` (its own engine +
    /// WinApiState — never shared with the parent), spawns a host thread
    /// running `run_until_stop`, registers the `KernelObject::Process` in the
    /// parent's handle table, and writes the `PROCESS_INFORMATION` back via
    /// [`PendingChildProcessSpawn`]; the handler's re-entry then returns TRUE.
    /// `host_path` is the child PE already resolved guest→host through the
    /// parent's bottle volumes.
    #[error("child process spawn requested")]
    ChildProcessSpawnRequested {
        /// Resolved host path of the child PE (bottle-mapped by the handler).
        host_path: std::path::PathBuf,
        /// The child's `GetCommandLine`: the caller's string untouched, since
        /// how it splits into arguments is the child's own business.
        command_line: String,
        /// The child's whole environment: `lpEnvironment`'s block, or the
        /// parent's current variables when it was NULL.
        environment: Vec<(String, String)>,
        /// Guest path the child starts in: `lpCurrentDirectory`, or the
        /// parent's own when it was NULL.
        current_directory: String,
        /// Objects the child re-registers under the parent's handle values.
        ///
        /// `bInheritHandles = TRUE` copies every `HANDLE_FLAG_INHERIT` handle
        /// into the child's tables; the list is empty otherwise.
        inherited: Vec<crate::handle_table::InheritedHandle>,
        /// The child's std handles and CRT files, from `STARTUPINFO`.
        stdio: crate::ipc::SpawnStdio,
        /// `CREATE_SUSPENDED`: build the child session, then hold its primary
        /// thread at suspend count 1 instead of running it.
        ///
        /// The child's image, PEB/TEB, handles and address space exist and
        /// `PROCESS_INFORMATION` is returned, so the parent can set the child up
        /// (`VirtualAllocEx`/`WriteProcessMemory`, a job object) and then
        /// `ResumeThread` it — or `TerminateProcess` it, in which case it must
        /// never run at all. Chromium's sandbox creates every child this way, and
        /// a child that started on its own was the orphan a failed launch left
        /// behind.
        create_suspended: bool,
    },

    /// `DuplicateHandle` names a source or target process that is not the
    /// caller.
    ///
    /// The copy itself is two steps on two different session locks
    /// ([`crate::xproc::describe`] under the source's, [`crate::xproc::insert`]
    /// under the target's), and the handler runs with this session's lock
    /// already held — so it cannot take either one. The runtime drops the lock,
    /// does the two steps (never holding two session locks at once), stores the
    /// result through [`WindowState::set_cross_duplicate_result`], and the
    /// handler's re-entry writes `*lpTargetHandle` or the error.
    ///
    /// `source_pid` / `target_pid` are `None` for the calling process itself,
    /// which is what lets the runtime resolve a session without knowing its
    /// own pid.
    #[error("cross-process handle duplicate requested")]
    CrossProcessDuplicateRequested {
        /// Source process pid, `None` when the source is the calling process.
        source_pid: Option<u32>,
        /// The handle to copy, valid in the SOURCE process's table.
        source_handle: u64,
        /// Target process pid, `None` when the target is the calling process.
        target_pid: Option<u32>,
        /// `dwDesiredAccess`; `0` means "same access as the source".
        desired_access: u32,
        /// `bInheritHandle` — marks the copy `HANDLE_FLAG_INHERIT`.
        inherit: bool,
        /// `DUPLICATE_CLOSE_SOURCE` — close the source handle afterwards (even
        /// when the copy failed, as Windows does).
        close_source: bool,
    },

    /// A `…ProcessMemory` / `…VirtualMemory…Ex` call names a process that is
    /// not the caller.
    ///
    /// Same reason as [`Self::CrossProcessDuplicateRequested`]: the operation
    /// needs the TARGET session's memory, and this handler holds the caller's
    /// `WinApiState` lock. The runtime resolves the target session's memory
    /// (never holding two session locks), runs
    /// [`crate::xproc_mem::execute`] with the caller's own engine for the
    /// caller's half, and stores the outcome through
    /// [`WindowState::set_cross_memory_result`]; the handler's re-entry then
    /// returns it and sets the last error.
    ///
    /// `target_pid` is never the calling process: that path is local, and the
    /// handler takes it with the one engine it has.
    #[error("cross-process memory access requested")]
    CrossProcessMemoryRequested {
        /// The target process's guest pid, from the `hProcess` argument.
        target_pid: u32,
        /// The operation, with every caller-side VA already resolved.
        op: crate::xproc_mem::RemoteMemoryOp,
    },
}

impl From<GuestCallbackRequest> for WinApiControlSignal {
    fn from(request: GuestCallbackRequest) -> Self {
        Self::GuestCallbackRequested { request }
    }
}

/// Reason for [`WinApiControlSignal::HostPark`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostParkReason {
    /// Waiting to enter critical section at guest VA.
    CriticalSection {
        /// Guest `RTL_CRITICAL_SECTION*`.
        cs: u64,
    },
    /// Waiting for the [`crate::pthread::PtPark`] the handler left; it runs again
    /// afterwards.
    PthreadWait,
    /// A worker's `GetMessage` on an empty queue: until something is sent to the
    /// thread, or a timer is due. The handler runs again afterwards.
    Message {
        /// When the next `WM_TIMER` is due.
        until: Option<std::time::Instant>,
    },
    /// `WaitForSingleObject` (or similar) on a kernel handle.
    WaitObject {
        /// Kernel handle.
        handle: u64,
        /// Timeout in ms (`INFINITE` = forever).
        timeout_ms: u32,
    },
    /// `WaitForMultipleObjects` — handles live in [`SyncState::multi_wait`].
    ///
    /// Kept small/`Copy` so [`WinApiControlSignal`] stays compact; the handle
    /// list is stored on process sync state for the duration of the park.
    WaitMultiple,
    /// `MsgWaitForMultipleObjects(Ex)` — args live in [`SyncState::msg_wait`].
    ///
    /// Same stash rule as [`Self::WaitMultiple`] (kept unit/`Copy`; the handle
    /// list may be empty — a pure message wait). The runtime parks outside the
    /// WinAPI lock and re-checks handles AND the calling thread's message
    /// availability on every wake slice before writing the wait result.
    MsgWaitMultiple,
    /// A park-worthy `Sleep(milliseconds)` (`> 0` under [`crate::IdlePolicy::Park`]).
    ///
    /// The handler cannot sleep: it runs with the shared WinAPI state lock held,
    /// so the whole wait would block the presenter and every input handler. The
    /// runtime sleeps instead — with no process lock held — and completes the
    /// call with `Sleep`'s zero rather than re-entering (there is no post-wait
    /// state to re-read, unlike the wait/retry reasons above).
    Sleep {
        /// Requested sleep, already masked to the low 32 bits of RCX.
        milliseconds: u64,
    },
    /// `IDXGIOutput::WaitForVBlank`: a sleep to the display's next refresh.
    /// Same lock rule and same completion (`S_OK` is zero) as [`Self::Sleep`].
    VBlank,
    /// `WaitOnAddress` parked with the value still matching the compare.
    ///
    /// Same lock rule as [`HostParkReason::Sleep`]: the handler runs with the
    /// shared WinAPI state lock held, so the wait happens in the runtime with
    /// no lock held, on the registration the handler left in
    /// `SyncState::address_wait`.
    WaitOnAddress {
        /// Requested timeout in ms (`INFINITE` = forever).
        timeout_ms: u32,
        /// `RtlWaitOnAddress`, which returns an `NTSTATUS` instead of a `BOOL`.
        nt_status: bool,
    },
    /// Waiting on a Windows `CONDITION_VARIABLE` (`SleepConditionVariableCS` /
    /// `SleepConditionVariableSRW`).
    ///
    /// The handler atomically released the associated lock, registered this
    /// thread on the CV's wait queue (as `ticket`), and recorded
    /// the lock to re-acquire in [`crate::SyncState::cv_pending`]. The runtime
    /// parks outside the WinAPI lock, records whether the wait timed out, and
    /// re-enters the handler to re-acquire the lock and return `BOOL`.
    ConditionVariable {
        /// Guest `CONDITION_VARIABLE*` VA.
        cv: u64,
        /// This wait on the queue, registered before the lock was released.
        ticket: u64,
        /// Timeout in ms (`INFINITE` = forever).
        timeout_ms: u32,
    },
}
