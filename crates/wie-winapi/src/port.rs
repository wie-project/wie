//! The published surface of `wie-winapi` — the **only** path cross-crate
//! consumers may use (ADR-0006).
//!
//! # Why this module exists
//!
//! Before ADR-0006 the crate root re-exported ~60 names flat out of `state`
//! and 6 out of `dispatch_table`. Nothing distinguished "the runtime needs
//! this type" from "the runtime reaches into the emulator's guts": both looked
//! like `wie_winapi::SomeName`. A rename inside `state` was therefore a
//! breaking cross-crate change, which is what turned ADR-0005's
//! capability-traits refactor into a cross-crate edit and blocked staging it.
//!
//! `port` draws the line. Three things enforce it:
//!
//! 1. Everything a cross-crate consumer legitimately needs is re-exported
//!    **here**, once, so the surface is one reviewable list.
//! 2. `./scripts/check.sh --only winapi-port` fails when `wie-runtime` names a
//!    gated WinAPI module path (`user32`, `gdi32`, `present`, `winmm`,
//!    `kernel32`, `dll_loader`, `pthread`, `seh`) or pokes a `WinApiState`
//!    field directly, outside an explicit allow-list. A rule with no test is
//!    documentation, not enforcement.
//! 3. The crate root keeps only what `wie-cli` names (it is the other
//!    out-of-crate consumer) plus this module; the rest of `state` and
//!    `dispatch_table` is `pub(crate)`.
//!
//! # The rule
//!
//! - Need a **type or function**? It is re-exported below, in the section
//!   whose doc comment says why the boundary crosses there.
//! - Need to **read or write a field of [`WinApiState`]**? Call the accessor
//!   named in the table below. Do not reach for the field. If no accessor
//!   expresses the need, the need is a design decision: add one accessor here
//!   rather than re-widening a module.
//!
//! # Accessors — the one-to-one replacement table
//!
//! This table is the deliverable of ADR-0006's step 1. Each row is a *class*
//! of deep reach that existed in `wie-runtime`; the right column is the
//! accessor that replaces it. All of them live on [`WinApiState`].
//!
//! | Deep reach (removed) | Accessor |
//! | --- | --- |
//! | `state.heap_state.heap` | [`WinApiState::heap_arc`] |
//! | `state.heap_state.guest_fls_table_va` | [`WinApiState::set_guest_fls_table_va`] |
//! | `state.file_io.volumes` (write) | [`WinApiState::set_volumes`] |
//! | `state.file_io.volumes` (read) | [`WinApiState::volumes`] |
//! | `state.file_io.bottle_root` | [`WinApiState::set_bottle_root`] |
//! | `state.file_io.guest_io` + `.guest_file_data_next` | [`WinApiState::attach_guest_io`] |
//! | `state.file_io.stdin_{mode,bytes,cursor}` | [`WinApiState::set_stdin`] |
//! | `state.module_state.loaded_modules` | [`WinApiState::module_for_va`] |
//! | `state.module_state.import_resolver` | [`WinApiState::install_import_resolver`] |
//! | `state.display` | [`WinApiState::set_display_metrics`] |
//! | `state.process.main_module_{dialogs,menus,strings,accelerators}` | [`WinApiState::set_main_module_resources`] |
//! | `state.process.main_module_host_dir` | [`WinApiState::set_main_module_host_dir`] |
//! | `state.process.main_module_path` | [`WinApiState::main_module_path`] |
//! | `state.process.environment` | [`WinApiState::environment_mut`] |
//! | `state.process.last_error` | [`WinApiState::set_last_error`] |
//! | `state.kernel.threads.active.tid` | [`WinApiState::active_tid`] |
//! | `state.kernel.threads.active.last_error` | [`WinApiState::active_last_error`] / [`WinApiState::set_active_last_error`] |
//! | `state.kernel.threads.activate(tid)` | [`WinApiState::activate_thread`] |
//! | `state.kernel.threads.save_active()` | [`WinApiState::save_active_thread`] |
//! | `state.kernel.threads.current_tid()` | [`WinApiState::current_tid`] |
//! | `user32::handle_get_dc` (direct handler call) | [`dispatch_winapi_id`] with [`WinApiId::User32Getdc`] |
//! | `gdi32::handle_*` (direct handler calls) | [`dispatch_winapi_id`] with the matching [`WinApiId`] |
//! | `state.kernel.sync.<field>` (14 fields) | [`WinApiState::scheduler`] → [`Scheduler`] |
//! | whether `state.kernel.sync.wake_hub` is ending | [`WinApiState::is_process_dying`] |
//! | `state.kernel.sync.multi_wait` (read only) | [`WinApiState::wait_targets`] |
//! | `state.kernel.sync.thread_cpu` | [`WinApiState::saved_thread_context`] |
//! | `state.kernel.sync.wake_hub` (clone) | [`WinApiState::wake_hub`] |
//! | `state.kernel.sync.objects`→thread object | [`WinApiState::finish_thread_object`] |
//! | `WinApiState { …44 fields… }` | [`WinApiState::for_session`] with [`SessionInit`] |
//! | `WinApiState { …all zero… }` (test fixtures) | [`WinApiState::empty`] |
//!
//! Deliberately **not** in the table, because the ADR rejects the trade:
//! `WindowState`'s 31 public fields and `PresentState`'s fields still reach
//! the runtime through [`WinApiState::window_state`] and
//! [`WinApiState::present`]. Making those structs opaque costs 146 in-crate
//! sites for no DLL-boundary win (both sides are in-crate) — ADR-0006
//! "Alternatives considered". Their *types* are re-exported below, so a rename
//! inside them is still a cross-crate change; that is recorded debt, not an
//! oversight.
//!
//! # Why a scheduler handle and not a builder
//!
//! Two shapes were considered for `SyncState` and for session construction,
//! and the same test applied to both: does it narrow the surface, or rename it?
//!
//! For `SyncState` the answer is narrowing. It is driven, not read: the 34
//! field-poke sites performed 15 distinct operations. [`Scheduler`] exposes
//! those 15 — no `Deref`, no `as_mut`, no field returned by reference — so
//! `SyncState` has no way out of this crate. A handle that handed the struct
//! back would be the old reach with a new name.
//!
//! For construction a **builder would not have narrowed anything**: one setter
//! per field is the 44-field literal in method syntax, which is worth saying
//! plainly rather than shipping. So the constructor takes [`SessionInit`]
//! instead — the 11 *inputs* a session actually varies (heap range, exe bytes,
//! module identity, two guest VAs, environment, two bottle roots). The other
//! 33 fields are constants or derivatives and are filled here, where they
//! belong. [`WinApiState::empty`] is the same idea for the all-zero fixture
//! state a handler-level test needs.

// ── §1 Dispatch identity and fake-VA encoding ──────────────────────────────
//
// The hot path: resolving an import to a dense id, encoding a fake target VA,
// and the trait flags that tell the runtime whether a stop can be avoided.
// This is the ~twelve-name surface ADR-0006 measured first; it is the one part
// of the boundary that was never in doubt.

/// See [`safe_metal::releasing`].
#[cfg(target_os = "macos")]
pub use safe_metal::releasing;
#[cfg(not(target_os = "macos"))]
pub fn releasing<R>(work: impl FnOnce() -> R) -> R {
    work()
}

pub use crate::dispatch_table::{
    DllLoadPolicy, WINAPI_ID_COUNT, WinApiId, WinApiTraits, builtin_export_library,
    dispatch_winapi, dispatch_winapi_id, dll_load_policy, find_free_handler, find_handler,
    import_library, is_hybrid_user_mode_library, is_winapi_implemented, is_winapi_library,
    parse_dll_overrides, prefers_native_dll, resolve_ordinal_export, resolve_winapi_id,
    winapi_id_export,
};
pub use crate::dynamic_apis::PREPLANTED_SOFT_APIS;
pub use crate::soft_dispatch::SoftHandler as ApiHandler;
pub use crate::state::{Answer, FreeHandler};
// Guest-DLL host-export counters, rendered as `WIE_RUNTIME_PROFILE` report
// lines. Published because the report is assembled in `wie-runtime` and these
// numbers are the only way to tell "the interception never fired" from "it
// fired and declined every case" — a distinction frame counts cannot make.
pub use crate::fake_va::{
    COM_EXT_BASE, COM_EXT_SIZE, ComIface, ComMethod, DInput8Iface, DirectInput8Method,
    DirectInputDevice8Method, EXT_COM_CLR_BASE, EXT_COM_D2D1_BASE, EXT_COM_D3D10_BASE,
    EXT_COM_D3D11_BASE, EXT_COM_D3D12_BASE, EXT_COM_WINRT_BASE, FAKE_API_BASE, FAKE_API_SIZE,
    FakeVa, SOFT_UNRESOLVED_COUNT, callback_return_trampoline_va, decode as decode_fake_va,
    decode_ext_com, dll_main_return_trampoline_va, encode_alias, encode_export, encode_ext_com,
    encode_unresolved, ext_com_library_and_prefix, ext_com_method_name, seh_continue_trampoline_va,
};
pub use crate::sdl2::report_lines as sdl2_host_export_report_lines;

/// Per-stage `LoadLibrary*` accounting for the runtime profile.
pub use crate::kernel32::load_stages::report_lines as load_library_report_lines;

/// Every per-stage handler breakdown, as report lines.
///
/// One entry point so the runtime profile needs a single line for all of them:
/// each new attribution adds a stage set, not another edit in `profile.rs`.
#[must_use]
/// The GPU path's counters (`WIE_D3D9=gpu`): frames, draws, encoders, command
/// buffers, pipeline switches, redundant bindings skipped, pipelines compiled and
/// the ring bytes a frame costs.
///
/// Empty when nothing on this run touched the GPU, so a GDI-only guest gains no
/// line. Published from here rather than read from `gpu` by the runtime for the
/// same reason the stage counters are: the profile dump names one module, and a
/// counter nobody can find is a counter nobody reads.
pub fn gpu_stats_report_lines() -> Vec<String> {
    crate::gpu::stats::report_lines()
}

pub fn handler_stage_report_lines() -> Vec<String> {
    let mut lines = crate::kernel32::load_stages::report_lines();
    lines.extend(crate::gdi32::blit_stages::report_lines());
    lines
}

// ── §2 The session boundary ────────────────────────────────────────────────
//
// What a `wie-runtime` session must name to drive one WinAPI dispatch: the
// state, the per-call context, the environment, and the two result shapes a
// handler can hand back (a value, or a control signal that unwinds to the
// runtime for host work).
pub use crate::kernel32::WinApiHandlerResult;
/// The builtin DLL images a session maps at start, and the `ntdll` export behind
/// a syscall number.
pub use crate::kernel32::module::{map_builtin_module_images, ntdll_syscall_export};
/// Fire due threadpool callbacks and reap the callback threads that returned.
///
/// The session calls this from its spawn drain — once per primary quantum and
/// inside every park — because a fired threadpool timer is a guest thread start,
/// exactly like `CreateThread`.
pub use crate::kernel32::os_floor::{close_process_pipes, next_threadpool_poll, poll_threadpool};
/// Give a guest thread's stack back once its host thread has left guest code.
///
/// The session calls this from the worker thread itself (and from the
/// spawn-failure path) with its own engine: the stack has exactly one user, and
/// that user is done with it. Never hand the range out again without this — the
/// allocator owns the VA an unmapped stack came from.
pub use crate::kernel32::stack_alloc::{StackAllocation, release_thread_stack, retire_worker};
pub use crate::state::{
    GuestCallbackRequest, HandlerContext, HostParkReason, HostRect, InitOnceCallbackRequest,
    OuterReturn, WinApiControlSignal, WinApiEnvironment, WinApiState,
};

// ── §3 State types a session constructs or names ───────────────────────────
//
// `wie-runtime` builds one `WinApiState` per session and then talks to it
// through the §5 accessors. These are the types the construction and the
// accessor *signatures* mention, so they must be nameable — but the fields
// stay behind the accessors.
pub use crate::state::{
    DEFAULT_ENVIRONMENT, DisplayMetrics, DllStateMap, FileIoState, FindFileHandle,
    GuestIoRuntimeConfig, GuestStdinMode, HeapState, HostFileMount, ImportResolver, KernelState,
    ModuleHandle, ModuleState, ProcessState, RegistryKeyHandle, ResourceHandle, SessionInit,
};

// ── §4 Kernel objects, threads, waits, and parking ─────────────────────────
//
// The runtime's scheduler and its park loops name kernel objects and the
// wake/park vocabulary. `SyncState` itself is *not* here: it is the one struct
// in this crate with a scheduler-shaped hole, and the whole point of
// [`Scheduler`] below is that nobody reaches it. `ProcessObject` and
// `ThreadObject` are named because [`Scheduler::register_process`] /
// [`Scheduler::register_detached_thread`] hand them to the host thread that
// finishes a child process — the `Arc` outlives the lock, so it is data, not
// state.
pub use crate::state::pthread_return_trampoline_va;
pub use crate::sync_obj::{
    CsWaitQueue, INFINITE, KernelHandle, KernelObject, MsgWaitRequest, MultiWaitRequest,
    PendingSpawn, ProcessFacts, ProcessObject, QuantumGate, QuantumPass, SrwWaitersHandle,
    StartGate, ThreadObject, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT, WaitTarget,
    release_srw_exclusive_fast, release_srw_shared_fast, try_acquire_srw_exclusive_fast,
    try_acquire_srw_shared_fast, wait_multiple_step,
};
pub use crate::thread::{
    GuestThread, PRIMARY_THREAD_ID, ThreadState, bind_current_tid, session_primary_tid,
};
pub use crate::wake::{
    Attend, Interest, Parked, ThreadInbox, WakeHub, earliest, wake_every_session, wake_vcpu_keepers,
};

// ── §5 Heap and idle policy ────────────────────────────────────────────────
pub use crate::guest_heap::{GuestHeap, HEAP_SIZE_CLASS_COUNT, LARGE_THRESHOLD, SIZE_CLASSES};
pub use crate::idle::{IdleContext, IdlePolicy, sleep_park_duration, until_vblank};

// ── §6 Windows, menus, messages, and the presenter channel ─────────────────
//
// The window pump crosses here. `Dimension` is the geometry type winit hands
// the runtime; the `MessageQueue` / `PresentChannel` pair is the lock-free
// host↔guest seam; `MirrorWindow` / `SurfaceFrame` are what the presenter
// reads back, and `IRect` is the type of `SurfaceFrame::region`, so a presenter
// that reads a frame's dirty rect must name it. `WinMsg` is the WM_*
// vocabulary: `user32::wm` is the single source of truth for the message
// values, and both the host (which derives its `u32` ids from it) and the
// guest dispatch read it, so a host post and a guest handler cannot drift.
// The raw-input lane is here because synthesizing one is host work whose
// vocabulary stays inside the emulator: the host says "left button at (x, y)"
// and `RawMouseButton` / `RawMouseReport` / `RawInputPost` carry it through the
// encoding to the `WM_INPUT` posts.
//
// All of these were reached as `wie_winapi::present::` / `::user32::` /
// `::gdi32::` before ADR-0006; they are re-exported here so the module path is
// no longer public API.
pub use crate::desktop::{DesktopRequest, Progress, TrayIcon};
pub use crate::gdi32::IRect;
pub use crate::handles::{Hmenu, Hwnd};
pub use crate::monitors::{MAX_OTHERS, Monitor, display_changes, rect_of};
pub use crate::user32::display::system_metric;
pub use crate::user32::icon_draw::{decode_png, resized};
pub use crate::user32::icons::Icon;
// The frame decisions a guest's `GWL_STYLE` bits imply (`WS_CAPTION` →
// `decorated`, `WS_THICKFRAME` → `resizable`). Published so the presenter can
// mirror the guest's chrome without naming a winuser.h constant itself.
pub use crate::present::{
    CaptureStreamerHandle, FileDialogBridge, HostShow, MessageBoxBridge, MessageQueue,
    MirrorWindow, PopupMenuBridge, PresentChannel, SurfaceFrame, TaskDialogBridge, WakeCallback,
    WindowLook, frame_timing_enabled, peer_windows::forget_process as forget_process_windows,
    peer_windows::owner_across_processes, set_frame_timing_enabled, spawn_capture_streamer,
};
// The GPU device and the offscreen render targets guest renderers draw into
// (`WIE_D3D9=gpu`). Published because the device is process-wide and the host
// presenter must present on the SAME one: a GPU frame is a `RenderTarget` whose
// IOSurface the layer presenter sets as layer contents directly, with no CPU
// readback. The types the host names (`RenderTarget`, `GpuDevice`) are plain
// `safe-metal` wrappers, so naming them adds no dependency to the host.
pub use crate::clipboard::host::{ClipItem, ClipKind, HostClipboard, set_host_clipboard};
pub use crate::comdlg32::item_dialog::show_result as file_dialog_show_result;
pub use crate::dark_mode::{HOST_COLORS_WPARAM, set_host_dark};
pub use crate::desktop::{DELIVER_URL_MESSAGE, queue_open_url};
pub use crate::dpi::{dpi, host_scale};
pub use crate::gpu::{GpuDevice, RenderTarget, gpu_device_created, shared_gpu};
pub use crate::imm32::{Composition, TextCaret};
pub use crate::state::{
    FileDialogFilter, FileDialogPick, FileDialogRequest, MessageBoxRequest, MessageQueueIdlePolicy,
    PrintJobBridge, QueuedWindowMessage, TaskDialogPick, TaskDialogRequest, WindowFlags,
    WindowRecord,
};
pub use crate::user32::FrameStyle;
pub use crate::user32::dragdrop::FAKE_HDROP;
pub use crate::user32::popup_menu::{PendingPopupMenu, PopupMenuRequest};
pub use crate::user32::raw_input::{
    RawInputPost, RawMouseButton, RawMouseReport, is_legacy_keyboard_input_excluded,
    is_legacy_mouse_input_excluded, post_raw_keyboard_event, post_raw_mouse_event,
};
pub use crate::user32::scancodes::{ScanCode, Side, scan_code, scan_code_for_side, virtual_key};
pub use crate::user32::sys_colorref;
pub use crate::user32::wm::WinMsg;
pub use crate::user32::{Dimension, MenuEntry, MenuRecord};
pub use crate::user32::{HOST_GEOMETRY_WPARAM, WS_DISABLED, callback_follow_up};
pub use crate::webview2::host::{enable_web_views, set_native_window};

// ── §7 Platform services the runtime drives ────────────────────────────────
//
// Wall-clock and tick sources, the guest path translation layer, stdin, timers,
// and the enumeration/parse helpers a park loop needs. Each row here replaces a
// `wie_winapi::<module>::` path that the winapi-port gate now forbids.
pub use crate::bottle::{bottle_root_from_env, drive_d_from_env};
pub use crate::console::{
    LiveSession, finish_termination, install_termination_hooks, request_host_stop,
    request_profile_stop, session_stop_pending, take_ctrlc_for_profile_stop, take_host_stop,
    terminating, wait_for_sessions_flushed,
};
pub use crate::exception::{RuntimeFunction, install_image_unwind_table, parse_pdata};
pub use crate::gdi32::enumerate::continue_enumeration;
pub use crate::handle_table::InheritedHandle;
pub use crate::host_facts::prefetch_host_facts;
pub use crate::ipc::SpawnStdio;
pub use crate::kernel32::clock::{QPC_HZ, clock_is_fixed, clock_table_values, tick_count_32};
pub use crate::kernel32::complete_init_once;
pub use crate::kernel32::processor_count;
pub use crate::user32::display::walks_displays;
/// What `GetComputerNameW` answers.
#[must_use]
pub fn computer_name() -> String {
    crate::kernel32::misc::netbios_name()
}
/// The time now, as a `FILETIME`.
#[must_use]
pub fn system_time_filetime() -> u64 {
    crate::kernel32::system_time_filetime()
}
pub use crate::kernel32::{ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER};
pub use crate::kernel32::{
    mount_host_file, note_static_builtin_imports, open_guest_path, resolve_cs_queue,
    resolve_wait_target,
};
pub use crate::pthread::{PtPark, WakeQueue, take_park};
pub use crate::seh::guest_backtrace;
pub use crate::seh::{NoHandlerFound, continue_pending, dispatch_hardware_fault};
pub use crate::sync_obj::CvWaitQueue;
// Cross-process `DuplicateHandle`: the two primitives the runtime needs, and
// only those. `describe` reads a session's table into an owned description,
// `insert` puts that description into another session's table, `close_source`
// is `DUPLICATE_CLOSE_SOURCE`. The runtime sequences the three — it is the only
// place that can drop a session's `WinApiState` lock to reach the peer, so the
// lock discipline (never two session locks at once) lives there, in
// `session/xproc.rs`, and this module stays a data operation.
pub use crate::clr::called_libraries;
pub use crate::vfs::volume::home_library_dir;
pub use crate::vfs::{
    GUEST_DLL_RELEASE, GUEST_DLLS, GuestDll, cached_guest_dll, delayed_deps, guest_dll_cache_dir,
    guest_dll_override, guest_dll_url, managed_guest_dll, store_guest_dll,
};
pub use crate::vfs::{
    VolumeConfig, effective_bottle_root, guest_parent, guest_path_to_host, host_path_to_guest,
    seed_default_skeleton,
};
pub use crate::winmm::{DueTimer, DueTimerKind, WaveOutCallbackKind, finish_wave_buffer};
pub use crate::xproc;
// Cross-process memory: the operation description and the one function the
// runtime runs against a peer session's memory. Everything caller-side (the
// out-parameters, the buffer, the last error) stays in `wie-winapi`, so the
// runtime only has to resolve a pid to a `GuestMemory` and answer the slot.
pub use crate::xproc_mem::{self, RemoteMemoryOp};

// ── §8 PE loading internals ────────────────────────────────────────────────
//
// **Recorded debt, not a boundary.** ADR-0006 flags these four as worse than a
// wide surface: they are PE-loading mechanics, so `wie-runtime` is reaching
// past `wie-pe`'s API rather than past `wie-winapi`'s. Re-exporting them here
// makes the reach *visible and reviewable*; it does not make it right. The fix
// is to move static-import resolution behind a named `wie-winapi` API (or into
// `wie-pe`), which is a separate change. Until then they are the only names in
// this module whose doc comment says "do not add more like this".
pub use crate::d3dcompiler::keep_shaders_in;
pub use crate::image_file::ImageFile;
pub use crate::image_layout;

pub use crate::dll_loader::{
    DLL_PROCESS_ATTACH, REAL_MODULE_HANDLE_BASE, StaticDllMain, apply_pe_section_protects,
    prepare_dll_main_call, resolve_static_guest_import,
};

// ── §9 The scheduler handle ────────────────────────────────────────────────
//
// `SyncState` is 14 public fields and the only thing in the crate that is
// genuinely *driven* rather than read: the session pump, the worker loop and
// the teardown path orchestrate thread activation, parks, spawns, child
// processes and death.
//
// This is the "one explicit opaque handle" ADR-0006 asks for in place of a
// struct that broad mutable access could be reached through. Obtain it with
// `WinApiState::scheduler()`; every method below is one of the 15 operations
// the ~34 former field-poke sites actually performed. There is deliberately no
// `as_mut()`, no `Deref`, and no field returned by reference: a handle that
// hands the struct back would be the old reach with a new name, which is the
// failure mode this exists to avoid.
//
// The four *queries* the scheduler needs live on `WinApiState` instead
// (`is_process_dying`, `wait_targets`, `saved_thread_context`, `wake_hub`),
// because several park loops only hold `&WinApiState` — a `&mut`-only handle
// could not serve them, and duplicating the verbs across two receiver types
// would be worse than splitting them by receiver.
pub struct Scheduler<'a> {
    inner: &'a mut crate::sync_obj::SyncState,
}

impl<'a> Scheduler<'a> {
    /// Wrapped by [`WinApiState::scheduler`]; not constructed directly.
    pub(crate) fn new(inner: &'a mut crate::sync_obj::SyncState) -> Self {
        Self { inner }
    }

    /// The process is over: no thread parks from here on, and those that are
    /// parked wake up to leave.
    pub fn mark_process_dying(&mut self) {
        self.inner.mark_process_dying();
    }

    /// Record the exit code a worker passed to `ExitProcess`.
    pub fn set_exit_code(&mut self, code: u32) {
        self.inner.set_exit_code(code);
    }

    /// The gate every guest quantum passes.
    #[must_use]
    pub fn quantum_gate(&self) -> std::sync::Arc<crate::sync_obj::QuantumGate> {
        self.inner.quantum_gate()
    }

    /// Finish what other processes and joiners wait for, once the process is
    /// over.
    pub fn release_waiters(&mut self) {
        self.inner.release_waiters();
    }

    /// Get or create the CV wait queue for a guest `CONDITION_VARIABLE*` VA.
    pub fn cv_queue(&mut self, cv_va: u64) -> std::sync::Arc<CvWaitQueue> {
        self.inner.cv_queue(cv_va)
    }

    /// Record whether a parked CV wait timed out before handler re-entry.
    pub fn finish_cv_park(&mut self, tid: u32, woken: bool) {
        self.inner.finish_cv_park(tid, woken);
    }

    /// Take the pending `WaitForMultipleObjects` request for `tid`.
    pub fn take_multi_wait(&mut self, tid: u32) -> Option<MultiWaitRequest> {
        self.inner.take_multi_wait(tid)
    }

    /// Take the pending `MsgWaitForMultipleObjects(Ex)` request for `tid`.
    pub fn take_msg_wait(&mut self, tid: u32) -> Option<crate::sync_obj::MsgWaitRequest> {
        self.inner.take_msg_wait(tid)
    }

    /// Take the `WaitOnAddress` registration `tid` parks on.
    pub fn take_address_wait(
        &mut self,
        tid: u32,
    ) -> Option<std::sync::Arc<crate::sync_obj::AddressWait>> {
        self.inner.take_address_wait(tid)
    }

    /// Signal the event object at `handle`, if that handle is an event.
    pub fn signal_event(&self, handle: u64) -> bool {
        self.inner.signal_event(handle)
    }

    /// Drop the kernel object at `handle` without signalling it.
    pub fn remove_object(&mut self, handle: u64) -> bool {
        self.inner.remove_object(handle)
    }

    /// Take the spawns queued by `CreateThread` since the last call.
    pub fn take_pending_spawns(&mut self) -> Vec<PendingSpawn> {
        self.inner.take_pending_spawns()
    }

    /// Queue one `CreateThread` spawn for the session to start.
    pub fn queue_spawn(&mut self, spawn: PendingSpawn) {
        self.inner.queue_spawn(spawn);
    }

    /// Register a guest thread's kernel object and its saved context.
    ///
    /// Discards the handle/object pair the underlying allocator returns: no
    /// caller uses them (they re-resolve by TID or go through
    /// [`Self::finish_thread_object`]), so returning them would put
    /// `Arc<ThreadObject>` in the surface for nothing.
    pub fn register_thread(&mut self, tid: u32, context: wie_cpu::ThreadContext) {
        drop(self.inner.register_thread(tid, context));
    }

    /// Allocate the guest pid for a child process.
    pub fn alloc_child_pid(&mut self) -> u32 {
        self.inner.alloc_child_pid()
    }

    /// Register a child process's kernel object, returning its handle and the
    /// object the child's host thread finishes on exit.
    pub fn register_process(&mut self, pid: u32) -> (u64, std::sync::Arc<ProcessObject>) {
        self.inner.register_process(pid)
    }

    /// Make `process` the object other processes open this session's one by.
    pub fn attach_own_process(
        &mut self,
        process: std::sync::Arc<ProcessObject>,
        facts: ProcessFacts,
    ) {
        self.inner.attach_own_process(process, facts);
    }

    /// The exit code another process gave this one with `TerminateProcess`.
    #[must_use]
    pub fn killed_with(&self) -> Option<u32> {
        self.inner.killed_with()
    }

    /// Register a `CREATE_SUSPENDED` child's kernel object, sharing `gate` with
    /// its primary-thread object: `TerminateProcess` on this handle has to be
    /// able to end the wait `ResumeThread` releases.
    pub fn register_suspended_process(
        &mut self,
        pid: u32,
        gate: std::sync::Arc<StartGate>,
    ) -> (u64, std::sync::Arc<ProcessObject>) {
        self.inner.register_process_with_gate(pid, gate)
    }

    /// Register the kernel thread object for a child process's main thread.
    pub fn register_detached_thread(&mut self, tid: u32) -> (u64, std::sync::Arc<ThreadObject>) {
        self.inner.register_detached_thread(tid)
    }

    /// Register the kernel thread object for a `CREATE_SUSPENDED` child's main
    /// thread, on the gate its process object shares.
    pub fn register_suspended_detached_thread(
        &mut self,
        tid: u32,
        gate: std::sync::Arc<StartGate>,
    ) -> (u64, std::sync::Arc<ThreadObject>) {
        self.inner.register_detached_thread_with_gate(tid, gate)
    }

    /// Forget a child process's pid → handle entry.
    pub fn forget_process(&mut self, pid: u32) -> Option<u64> {
        self.inner.forget_process(pid)
    }

    /// Register the unwind tables of one mapped image.
    pub fn install_function_table(
        &mut self,
        image_base: u64,
        entries: std::sync::Arc<Vec<RuntimeFunction>>,
        table_va: u64,
    ) {
        self.inner
            .install_function_table(image_base, entries, table_va);
    }
}

/// Apply a parent's `bInheritHandles` handover in a freshly built child.
///
/// `handles` are the objects the parent marked `HANDLE_FLAG_INHERIT`: each one
/// re-registers under the *parent's* handle value, because Windows keeps the
/// value valid in the child and guests pass it on (`argv`, environment, a
/// command line). `stdio` is what the parent's `STARTUPINFO` carried.
pub fn apply_inherited_spawn(
    state: &mut WinApiState,
    handles: &[InheritedHandle],
    stdio: &SpawnStdio,
) {
    for entry in handles {
        state
            .kernel
            .sync
            .insert_inherited(entry.handle, entry.object.clone());
    }
    let ipc = state.ipc();
    if let Some(std) = stdio.std_handles {
        ipc.apply_std_handles(std);
    }
    ipc.crt_files.clone_from(&stdio.crt_files);
    if !handles.is_empty() {
        // The values, not just the count: a child's command line names the
        // handles it was given (`--field-trial-handle`, `--mojo-…`), so a
        // disagreement here is invisible from the count alone.
        let values: Vec<u64> = handles.iter().map(|entry| entry.handle).collect();
        tracing::debug!(
            handles = ?values,
            std_redirected = stdio.std_handles.is_some(),
            "inherited handles applied to the child session"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The port is a re-export layer, so the thing worth pinning is that the
    /// names the gate's allow-list assumes exist really do exist. A re-export
    /// deleted by accident breaks `wie-runtime` with a confusing error; this
    /// fails here, naming the port.
    #[test]
    fn port_publishes_the_session_boundary() {
        // §1 dispatch identity.
        let _: fn(&str) -> bool = is_winapi_library;
        let _: fn(&str, &str) -> Option<WinApiId> = resolve_winapi_id;
        let id_count: usize = WINAPI_ID_COUNT;
        assert!(id_count > 0);
        // §2 the session boundary types are nameable from outside the crate.
        // Naming them in a type position is the assertion; a deleted re-export
        // fails to compile here instead of in `wie-runtime`.
        assert!(std::mem::size_of::<&WinApiState>() > 0);
        assert!(std::mem::size_of::<&HandlerContext<'_>>() > 0);
        // §6 the window pump's own types.
        assert_eq!(Hwnd::NULL.as_u64(), 0);
        assert_eq!(Hmenu::NULL.as_u64(), 0);
    }
}
