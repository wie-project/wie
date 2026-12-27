//! Persistent `RuntimeSession`: guest setup, yield/resume, and API hook loop.

mod callback;
pub(crate) mod child_spawn;
mod init;
mod menu;
mod profile;
pub(crate) mod pump;
mod types;
mod window;
mod window_msg;
pub(crate) mod xproc;

pub use self::menu::MenuNode;
pub use self::profile::RuntimeProfile;
pub use self::window::GuestHandle;

pub(crate) use self::types::{GuestStackPtr, GuestTid, GuestVa};

use crate::memory::RuntimeMemoryLayout;
use crate::mt_runtime::ProcessResources;
use crate::trace::EntryTraceTermination;
use anyhow::{Context, Result};
use foldhash::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use self::callback::PendingGuestCallback;

/// Bootstrap options for a new guest session (argv / stdin injection).
#[derive(Debug, Clone, Default)]
pub struct SessionOptions {
    /// Extra command-line arguments after argv[0] (module basename).
    pub guest_args: Vec<String>,
    /// The whole command line, argv[0] included, in place of the one built
    /// from `guest_args`: what a parent guest passed to `CreateProcess`.
    pub command_line: Option<String>,
    /// Bytes for console `ReadFile(STD_INPUT_HANDLE)`.
    ///
    /// Non-empty: inject-only (no host block). Empty: live host stdin when the
    /// guest reads STD_INPUT (line-oriented).
    pub stdin_bytes: Vec<u8>,
    /// Bottle root for guest `C:\…` mapping (`None` = `WIE_ROOT`, else the
    /// global app-data bottle). Applied before the process identity is
    /// derived, so an in-bottle exe's guest module path reflects its real
    /// location (e.g. `C:\Program Files\{name}\{name}.exe`).
    pub bottle_root: Option<std::path::PathBuf>,
    /// Optional host root for guest `D:\…` (`None` = `WIE_DRIVE_D`, else no
    /// D: drive).
    pub drive_d_root: Option<std::path::PathBuf>,
    /// Guest current directory the process starts in (e.g.
    /// `C:\Program Files\{name}`). `None` keeps the loader default (`C:\`,
    /// the drive root). Set by the CLI when it stages an external app folder,
    /// so relative resource paths resolve from the staged exe's directory
    /// like a normal Windows launch.
    pub current_directory: Option<String>,
    /// Guest-visible primary-display dimensions, captured from the winit
    /// primary monitor by the GUI entry point (logical points on Retina).
    /// `None` (headless / persistent runs) keeps
    /// [`wie_winapi::DisplayMetrics::DEFAULT`] so micro-suite runs stay
    /// deterministic.
    pub display_metrics: Option<wie_winapi::port::DisplayMetrics>,
    /// Objects a parent handed over through `bInheritHandles = TRUE`.
    ///
    /// Each entry re-registers under the parent's handle value, so the child's
    /// `ReadFile`/`WriteFile`/`GetStdHandle` see exactly what the parent wired
    /// up with `CreatePipe` + `STARTUPINFO`.
    pub inherited_handles: Vec<wie_winapi::port::InheritedHandle>,
    /// Std handles and CRT files from the parent's `STARTUPINFO` (the default
    /// keeps the console).
    pub stdio: wie_winapi::port::SpawnStdio,
    /// This process's guest pid (`None` = the root session's,
    /// `ROOT_GUEST_PROCESS_ID`). A guest child passes the pid its parent
    /// allocated for it, and every guest-visible identity — `GetCurrentProcessId`,
    /// the TEB's `ClientId.UniqueProcess`, `PROCESS_BASIC_INFORMATION`,
    /// `GetProcessId(GetCurrentProcess())` — derives from this one value.
    pub process_id: Option<u32>,
    /// Pid of the process that spawned this one (0 = the root session).
    /// `PROCESS_BASIC_INFORMATION.InheritedFromUniqueProcessId` reports it.
    pub parent_process_id: u32,
}

/// Default per-quantum API-stop budget for [`RuntimeSession::run_until_stop`]
/// callers that do not need a custom cap (the GUI loop uses this).
pub(crate) const MAX_API_QUANTUM: usize = 1_000_000;

/// Long-lived executable runtime session.
///
/// The session owns the CPU engine, guest memory, WinAPI state and
/// dispatcher metadata so execution can yield and later resume.
pub struct RuntimeSession {
    /// CPU engine + WinAPI state (one struct for every backend).
    process: ProcessResources,
    /// The backend this session's engine came up on (`vm` / `iced`), recorded
    /// when the session was built: `active_backend_name` answers for the
    /// process, which is not the same thing once a guest child can fall back to
    /// the interpreter on its own.
    backend: &'static str,
    /// Session-level heap shard — hot `HeapAlloc`/`HeapFree` stops lock only
    /// this `Mutex<GuestHeap>` next to the `Mutex<WinApiState>` in `process`.
    #[allow(dead_code)]
    heap: Arc<Mutex<wie_winapi::port::GuestHeap>>,
    /// Clone of the session's wake hub (`SyncState::wake_hub`): the outer
    /// run loop parks the primary thread's inbox through it without taking
    /// the WinAPI state lock (Painpoint 1).
    wake_hub: wie_winapi::port::WakeHub,
    /// Counts this session until it has flushed its file data for a
    /// termination signal (or ended); the signal waits on the count.
    live: wie_winapi::port::LiveSession,
    entry_point_va: GuestVa,
    initial_rsp: GuestStackPtr,
    next_api_index: usize,
    no_hook_slices: usize,
    pending_callbacks: Vec<PendingGuestCallback>,
    /// Intern table of API `library`/`name` strings (key = value = one
    /// refcounted `Arc<str>`): the first stop of an export allocates one
    /// `Arc`, and every later stop — bridged-callback outer names, charged
    /// event journaling — clones the cached handle (a refcount bump) instead
    /// of allocating a fresh string. Keyed by `Arc<str>` so the lookup
    /// compares borrowed `&str` with no allocation on the hit path.
    outer_api_names: HashMap<Arc<str>, Arc<str>>,
    /// When true, accumulate [`RuntimeProfile`] across `run_until_stop` calls.
    profile_enabled: bool,
    profile: RuntimeProfile,
    /// Whether the guest entry point has been reached (set on the first run).
    entry_reached: bool,
    /// Whether the previous `run_until_stop` returned `WaitingForMessage`;
    /// gates the idle-transition log so it fires on transitions only.
    was_waiting_for_message: bool,
    /// Last observed present generation (frame-boundary sampling).
    frame_last_gen: u64,
    /// `host_stops` baseline at the last frame boundary.
    frame_last_stops: u64,
    /// Instruction baseline at the last frame boundary.
    frame_last_iced: u64,
}

/// Rows of the guest's top-level windows, in guest creation order.
///
/// A top-level window has no parent or owner (`parent_handle == 0`); every
/// other record — dialog boxes, controls, child windows — is excluded. The
/// order is the `windows` record order, so the main window (created first) is
/// the first row.
fn top_level_window_rows(
    windows: &[wie_winapi::port::WindowRecord],
) -> Vec<(u64, String, i32, i32)> {
    windows
        .iter()
        .filter(|window| window.parent_handle == wie_winapi::port::Hwnd::NULL)
        .map(|window| {
            (
                window.handle.as_u64(),
                window.title.clone(),
                window.width,
                window.height,
            )
        })
        .collect()
}

impl RuntimeSession {
    /// Returns the PE entry-point address associated with this session.
    #[must_use]
    pub fn entry_point_va(&self) -> u64 {
        self.entry_point_va.0
    }

    /// The CPU backend this session's engine came up on: `vm` for translated
    /// code in a Hypervisor.framework VM, `iced` for the interpreter.
    ///
    /// Per session, not per process: guest children share the parent's VM, but
    /// one that cannot join it falls back on its own, and the log has to say
    /// which a given child got.
    #[must_use]
    pub fn cpu_backend(&self) -> &'static str {
        self.backend
    }

    /// The primary guest thread's wake inbox, registered on demand.
    ///
    /// The outer run loop parks here while the message queue is empty;
    /// producers (PostMessage / SetTimer / teardown) deliver tokens.
    #[must_use]
    pub fn primary_inbox(&self) -> wie_winapi::port::ThreadInbox {
        self.wake_hub.inbox_for(self.process.primary_tid())
    }

    /// The nearest armed guest timer deadline (`None` when no timer is due
    /// to fire). Bounds the idle park so `WM_TIMER`s fire promptly.
    #[must_use]
    pub fn next_timer_deadline(&self) -> Option<std::time::Instant> {
        self.process.with_winapi_ref(|winapi_state| {
            winapi_state
                .try_window_state()
                .and_then(|ws| ws.next_timer_deadline())
        })
    }

    /// Sets the bottle root for guest `C:\…` → host `{root}/drive_c/…` mapping.
    ///
    /// Overrides any `WIE_ROOT` applied at session construction.
    pub fn set_bottle_root(&mut self, root: Option<std::path::PathBuf>) {
        self.process.with_mut(|_, s| {
            if let Some(ref r) = root {
                drop(wie_winapi::port::seed_default_skeleton(r));
            }
            s.set_bottle_root(root.clone());
            s.set_volumes({
                let mut volumes = s.volumes().clone();
                volumes.bottle_root = root;
                volumes
            });
        });
    }

    /// Sets optional host-bridge root for guest `D:\…` (`None` unmounts D:).
    pub fn set_drive_d(&mut self, root: Option<std::path::PathBuf>) {
        self.process.with_mut(|_, s| s.set_drive_d_root(root));
    }

    /// Replaces guest stdin buffer for console `ReadFile` on STD_INPUT_HANDLE.
    ///
    /// Non-empty bytes are inject-only. Empty enables live host stdin on the
    /// next guest read.
    pub fn set_stdin_bytes(&mut self, bytes: Vec<u8>) {
        self.process.with_mut(|_, s| {
            let mode = if bytes.is_empty() {
                wie_winapi::port::GuestStdinMode::LiveHost
            } else {
                wie_winapi::port::GuestStdinMode::InjectOnly
            };
            s.set_stdin(bytes, mode);
        });
    }

    /// Upserts a guest-visible environment variable for `GetEnvironmentVariable`.
    ///
    /// Names match case-insensitively, exactly as Windows does; inserting a
    /// new name appends in insertion order so guest-visible ordering stays
    /// stable. Rejects empty names and names containing `=`, mirroring
    /// `SetEnvironmentVariableA`'s validation. The `GetEnvironmentStringsW`
    /// snapshot block is intentionally untouched — the Vec is authoritative
    /// for the per-variable APIs.
    pub fn set_guest_env(&self, name: &str, value: &str) -> Result<()> {
        if name.is_empty() || name.contains('=') {
            anyhow::bail!("invalid guest environment variable name: {name:?}");
        }
        let shared_winapi = self.process.winapi_arc();
        let mut state = crate::mt_runtime::lock_wait(&shared_winapi, &self.process.lock_wait_stats);
        let environment = state.environment_mut();
        match environment
            .iter()
            .position(|(key, _)| key.eq_ignore_ascii_case(name))
        {
            Some(index) => {
                if let Some(slot) = environment.get_mut(index) {
                    slot.1 = String::from(value);
                }
            }
            None => environment.push((name.to_owned(), value.to_owned())),
        }
        Ok(())
    }

    /// Returns the original stack pointer used to start the guest.
    #[must_use]
    pub fn initial_rsp(&self) -> u64 {
        self.initial_rsp.0
    }

    /// Returns the guest memory layout used by this session.
    #[must_use]
    pub fn layout(&self) -> RuntimeMemoryLayout {
        *self.process.layout()
    }

    /// Changes the behavior of `GetMessageA` when the queue is empty.
    pub fn set_message_queue_idle_policy(
        &mut self,
        policy: wie_winapi::port::MessageQueueIdlePolicy,
    ) {
        self.process
            .with_mut(|_, s| s.window_state().message_queue_idle_policy = policy);
    }

    /// Adds one message to the guest message queue of the thread that owns
    /// the message's window (the primary thread's queue when the window is
    /// unknown — the caller supplies no "current thread").
    pub fn post_message(&mut self, message: wie_winapi::port::QueuedWindowMessage) {
        let hwnd = message.window_handle;
        let queue_arc = self.process.message_queue_arc();
        // The host posts while holding ONLY the queue mutex (never the big
        // state), which is legal in the documented order — and asserted, so a
        // host thread that reaches here holding the present channel fails here
        // instead of deadlocking the UI thread.
        let scope = wie_winapi::lock_order::enter(wie_winapi::lock_order::Lock::Queue);
        let mut queue = wie_winapi::lock_order::Ordered::wrap(
            scope,
            queue_arc.lock().unwrap_or_else(|e| e.into_inner()),
        );
        let tid = queue.queues.resolve_tid(hwnd, queue.primary_tid);
        // Direct push (the caller owns the full record shape) still owes
        // parked threads their wake token — `queue.push_to` broadcasts on its
        // own; this path must do it explicitly.
        queue.queues.push_message(tid, message);
        self.wake_hub
            .broadcast(wie_winapi::port::Wake::MessagePosted);
    }

    /// Returns the first window backed by a guest WndProc.
    #[must_use]
    pub fn first_guest_window_handle(&self) -> Option<u64> {
        self.process.with_winapi_ref(|winapi_state| {
            winapi_state.try_window_state().and_then(|ws| {
                ws.windows
                    .iter()
                    .find(|window| window.window_proc != 0)
                    .map(|window| window.handle.as_u64())
            })
        })
    }

    /// Arm the pump's stop-at-frame-N, for a headless capture driver
    /// (`--screenshot`): it gets control back once the guest has published
    /// `target` frames (1-based) instead of at the first GetMessage block,
    /// which a PeekMessage guest (any Qt app) never reaches. `target` 0 is
    /// treated as 1.
    pub fn arm_frame_stop(&mut self, target: u64) {
        self.process
            .frame_stop_target
            .store(target.max(1), std::sync::atomic::Ordering::Relaxed);
    }

    /// Return a cloneable handle for cross-thread WinAPI access.
    ///
    /// Eagerly initializes the Present state slot so the handle carries the
    /// frame channel from birth — the presenter's per-frame reads never go
    /// through the big `WinApiState` mutex (ADR-0003).
    #[must_use]
    pub fn guest_handle(&self) -> GuestHandle {
        let winapi = self.process.winapi_arc();
        let mut state = winapi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let present_channel = state.present().channel_arc();
        drop(state);
        GuestHandle {
            state: winapi,
            queue: self.process.message_queue_arc(),
            present_channel,
            menu_tree_cache: Arc::new(RwLock::new(None)),
            lock_wait_stats: Arc::clone(&self.process.lock_wait_stats),
        }
    }

    /// Take the latest published frame for `hwnd`, if any (channel read).
    #[must_use]
    pub fn take_frame(&self, hwnd: u64) -> Option<wie_winapi::port::SurfaceFrame> {
        self.process.with_winapi_ref(|state| {
            state
                .try_present()
                .map(|p| {
                    p.channel_arc()
                        .take_frame(wie_winapi::port::Hwnd::from(hwnd))
                })
                .unwrap_or(None)
        })
    }

    /// Snapshot of runtime-owned windows (handle, class, title, has WndProc).
    #[must_use]
    pub fn guest_windows_snapshot(&self) -> Vec<(u64, String, String, bool)> {
        self.process.with_winapi_ref(|winapi_state| {
            winapi_state
                .try_window_state()
                .map(|ws| {
                    ws.windows
                        .iter()
                        .map(|window| {
                            (
                                window.handle.as_u64(),
                                window.class_name.clone(),
                                window.title.clone(),
                                window.window_proc != 0,
                            )
                        })
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    /// Number of guest callbacks currently nested on the bridge stack.
    #[must_use]
    pub fn pending_callback_depth(&self) -> usize {
        self.pending_callbacks.len()
    }

    /// Mounts a host file so the guest can open it via `CreateFile*` under `guest_path`.
    pub fn mount_host_file(
        &mut self,
        guest_path: &str,
        host_path: impl AsRef<std::path::Path>,
    ) -> Result<()> {
        self.process.with_mut(|_, winapi_state| {
            wie_winapi::port::mount_host_file(winapi_state, guest_path, host_path)
        })
    }

    /// Opens a guest path with the same rules as `CreateFile*` (for smoke tests).
    pub fn open_guest_path(&mut self, guest_path: &str) -> Result<u64> {
        self.process
            .with_mut(|_, winapi_state| wie_winapi::port::open_guest_path(winapi_state, guest_path))
    }

    /// Returns the size of an open guest file handle.
    pub fn guest_file_size(&self, handle: u64) -> Result<u64> {
        self.process.with_winapi_ref(|winapi_state| {
            let file = winapi_state
                .open_guest_file(handle)
                .with_context(|| format!("unknown guest file handle {handle:#018x}"))?;
            u64::try_from(file.bytes.len()).context("guest file size does not fit u64")
        })
    }

    /// Reads a slice from an open guest file without advancing the cursor.
    pub fn peek_guest_file(&self, handle: u64, offset: usize, len: usize) -> Result<Vec<u8>> {
        self.process.with_winapi_ref(|winapi_state| {
            let file = winapi_state
                .open_guest_file(handle)
                .with_context(|| format!("unknown guest file handle {handle:#018x}"))?;
            let end = offset
                .checked_add(len)
                .context("guest file peek range overflow")?;
            file.bytes
                .get(offset..end)
                .map(<[u8]>::to_vec)
                .with_context(|| {
                    format!(
                        "guest file peek out of range handle={handle:#018x} offset={offset} len={len}"
                    )
                })
        })
    }

    /// Snapshot of currently open guest files (path + handle + size).
    #[must_use]
    pub fn open_guest_files_snapshot(&self) -> Vec<(u64, String, u64)> {
        self.process.with_winapi_ref(|winapi_state| {
            winapi_state
                .open_guest_files()
                .iter()
                .filter_map(|(&handle, file)| {
                    let size = u64::try_from(file.bytes.len()).ok()?;
                    Some((handle, file.path.to_string(), size))
                })
                .collect()
        })
    }
}

impl GuestHandle {
    /// Snapshot of the guest's top-level windows: (hwnd, title, width, height).
    ///
    /// The size-carrying variant of the session's `guest_windows_snapshot`
    /// that the host presenter reconciles its winit window registry against
    /// on every published frame — one host window per top-level. The rows
    /// follow guest creation order (the `windows` record order), so the first
    /// row is the main window.
    ///
    /// Kept here (the session module) instead of `session/window.rs` so this
    /// lane owns the host-presentation seam; the implementation shares the
    /// [`top_level_window_rows`] predicate with the session API.
    #[must_use]
    pub fn guest_top_level_windows(&self) -> Vec<(u64, String, i32, i32)> {
        let Some(state) = self.lock_state() else {
            return Vec::new();
        };
        state
            .try_window_state()
            .map(|ws| top_level_window_rows(&ws.windows))
            .unwrap_or_default()
    }
}

impl Drop for RuntimeSession {
    fn drop(&mut self) {
        // Leave the cross-process pid registry before the state goes away, so
        // a peer's `DuplicateHandle` names a session that is really gone
        // instead of a `Weak` that upgrades to a half-torn-down state.
        xproc::unregister_session(self);
        // Wake any thread parked on an inbox (Painpoint 1) before reaping:
        // teardown must never leave a park loop blocked past session death.
        self.wake_hub.broadcast(wie_winapi::port::Wake::Shutdown);
        // Reap guest worker threads when the explicit ExitProcess path
        // (session/pump.rs) never ran: early CLI abort, headless idle exit,
        // budget exhaustion, or test teardown. Without this the JoinHandles
        // go out of scope unjoined and workers leak as detached daemons.
        //
        // Idempotency: `join_worker_threads` drains `worker_joins` to empty, so
        // after ExitProcess (or with zero spawned workers) this is a no-op.
        // Guarding on emptiness also skips re-running the wake/finish pass.
        if !self.process.worker_joins.is_empty() {
            self.process.join_workers();
        }
    }
}

/// [`Cold`] diagnostic for a hardware fault no guest handler took — 32 stack slot reads + object
/// dump + vtable dump.  Kept out of line so the normal `run_until_stop` hot path
/// does not pay the I-cache cost of this heavyweight crash instrumentation.
///
/// Shared by the primary pump (via the quantum executor) and the entry-trace
/// helpers; the module lives here so the dump can reuse the session's layout
/// constants without a crate cycle.
#[cold]
pub(crate) fn invalid_memory_diagnostic(
    engine: &mut dyn wie_cpu::CpuEngine,
    access: &wie_cpu::InvalidMemoryAccess,
) -> Result<EntryTraceTermination> {
    let rip = engine.read_rip()?;
    let rsp = engine.read_rsp()?;
    let rax = engine.read_rax()?;
    let rcx = engine.read_rcx()?;
    let rdx = engine.read_rdx()?;
    let r8 = engine.read_r8()?;
    let r9 = engine.read_r9()?;

    // Stack slots (return addr + shadow) and *this / vtable for null-call diagnosis.
    let mut stack_slots = String::new();
    for i in 0_u64..32 {
        let mut slot_bytes = [0_u8; 8];
        let off = i.wrapping_mul(8);
        let va = rsp.wrapping_add(off);
        match engine.mem_read(va, &mut slot_bytes) {
            Ok(()) => {
                let slot_value = u64::from_le_bytes(slot_bytes);
                stack_slots.push_str(&format!(" [rsp+{off:#x}]={slot_value:#x}"));
            }
            Err(_) => stack_slots.push_str(&format!(" [rsp+{off:#x}]=?")),
        }
    }

    let mut this_info = String::new();
    if rcx != 0 {
        let mut slot_bytes = [0_u8; 8];
        if engine.mem_read(rcx, &mut slot_bytes).is_ok() {
            let vtbl = u64::from_le_bytes(slot_bytes);
            this_info.push_str(&format!(" [rcx]={vtbl:#x}"));
            // Dump object body (stack COM objects often ~0x40–0x80 bytes).
            for i in 0_u64..12 {
                let mut word_bytes = [0_u8; 8];
                let ova = rcx.wrapping_add(i.wrapping_mul(8));
                if engine.mem_read(ova, &mut word_bytes).is_ok() {
                    this_info.push_str(&format!(" obj[{i}]={:#x}", u64::from_le_bytes(word_bytes)));
                }
            }
            if vtbl > 0x10000 {
                for i in 0_u64..8 {
                    let mut word_bytes = [0_u8; 8];
                    let eva = vtbl.wrapping_add(i.wrapping_mul(8));
                    if engine.mem_read(eva, &mut word_bytes).is_ok() {
                        this_info
                            .push_str(&format!(" vtbl[{i}]={:#x}", u64::from_le_bytes(word_bytes)));
                    }
                }
            }
        } else {
            this_info.push_str(" [rcx]=unmapped");
        }
    }

    Ok(EntryTraceTermination::RuntimeStop(format!(
        "{} at rip={rip:#018x}; rsp={rsp:#018x}; rax={rax:#018x}; \
         rcx={rcx:#018x}; rdx={rdx:#018x}; \
         r8={r8:#018x}; r9={r9:#018x};{stack_slots};{this_info}",
        unhandled_fault_headline(access),
    )))
}

/// What the guest did, in the words of the exception no handler took: only
/// an access violation has an access to describe.
fn unhandled_fault_headline(access: &wie_cpu::InvalidMemoryAccess) -> String {
    use wie_cpu::exception_code as code;
    let name = match access.exception_code {
        code::ACCESS_VIOLATION => {
            let kind = match access.access_type {
                0 => "read",
                1 => "write",
                16 => "execute",
                _ => "access",
            };
            return format!(
                "unhandled access violation ({:#010x}): {kind} of {} bytes at {:#018x}",
                code::ACCESS_VIOLATION,
                access.size,
                access.address,
            );
        }
        code::ILLEGAL_INSTRUCTION => "illegal instruction",
        code::PRIV_INSTRUCTION => "privileged instruction",
        code::BREAKPOINT => "breakpoint",
        code::STACK_BUFFER_OVERRUN => "fast-fail / stack buffer overrun",
        code::INT_DIVIDE_BY_ZERO => "integer divide by zero",
        code::INT_OVERFLOW => "integer overflow",
        code::STACK_OVERFLOW => "stack overflow",
        _ => "exception",
    };
    format!("unhandled {name} ({:#010x})", access.exception_code)
}

/// The VA-space calls that named the page a fault landed on, plus the most
/// recent ones whatever page they named.
///
/// The page state says *what* the page is; this says how it got that way, which
/// is the difference between a guest that released its own memory and this
/// runtime refusing an access it handed out. A `decommit` or `release` naming
/// the page is the guest's; a page that was never the subject of any record is
/// nobody's allocation; a `commit` that returned 0 is a request this runtime
/// refused while its caller believed it had succeeded.
#[cold]
fn fault_va_history(addr: u64) -> String {
    const PAGE: u64 = 0x1000;
    let page = addr & !(PAGE - 1);
    let describe = |page: u64| {
        let names: Vec<String> = wie_cpu::va_records_for_page(page, 6)
            .into_iter()
            .map(wie_cpu::VaEvent::describe)
            .collect();
        if names.is_empty() {
            String::from("none")
        } else {
            names.join(" <- ")
        }
    };
    let recent: Vec<String> = wie_cpu::va_history_recent(6)
        .into_iter()
        .map(wie_cpu::VaEvent::describe)
        .collect();
    // The page above the fault is the one a fault at an allocation's *start*
    // lands beside, and comparing the two is what tells a boundary the guest
    // committed from one this runtime left behind.
    format!(
        "va ops on {page:#x}: {}\n  va ops on {:#x}: {}\n  va ops last: {}",
        describe(page),
        page.saturating_add(PAGE),
        describe(page.saturating_add(PAGE)),
        recent.join(" <- ")
    )
}

/// What `GuestMemory` says about the page a fault landed on, and about the
/// pages either side of it.
///
/// The fault address alone does not say which of four things happened: the
/// guest freed the page and kept using it (`Free`), it reserved and never
/// committed it (`Reserved`), it protected the access away (`Committed` with a
/// `PAGE_*` that denies the access kind), or WIE never handed the address out.
/// Only the last is WIE's bug; the others name the handler that returned the
/// pointer, so the report has to carry the state rather than leave the reader
/// guessing from the address alone.
///
/// The neighbours are what make a *boundary* legible: a fault on the first page
/// past a committed run reads as one allocation whose size the guest and WIE
/// disagree about, and the two probes are what say which side of the run it is.
#[cold]
fn fault_page(engine: &mut dyn wie_cpu::CpuEngine, addr: u64) -> String {
    const PAGE: u64 = 0x1000;
    let describe = |at: u64| {
        let page = at & !(PAGE - 1);
        let info = engine.virtual_query(page);
        let state = match info.state {
            wie_cpu::MEM_COMMIT => "commit",
            wie_cpu::MEM_RESERVE => "reserve",
            _ => "free",
        };
        format!(
            "{page:#x}={state} protect={:#x} alloc={:#x} span={:#x} run={:#x}",
            info.protect, info.allocation_base, info.region_size, info.base_address
        )
    };
    format!(
        "page {} | -{PAGE:#x} {} | +{PAGE:#x} {} | gen={}",
        describe(addr),
        describe(addr.saturating_sub(PAGE)),
        describe(addr.saturating_add(PAGE)),
        engine.mem_generation()
    )
}

/// Transient `[FAULT]` capture: one tagged line with faulting guest RIP
/// (resolved to module+offset), faulting address, access kind, and the raw
/// instruction bytes at RIP for offline disassembly.
#[cold]
pub(crate) fn fault_capture(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &wie_winapi::port::WinApiState,
    tid: u32,
    access: &wie_cpu::InvalidMemoryAccess,
    soft_apis: &crate::hooks::SoftApiTable,
) {
    let rip = engine.read_rip().unwrap_or(0);
    let rsp = engine.read_rsp().unwrap_or(0);
    let access_kind = match access.access_type {
        0 => "read",
        1 => "write",
        16 => "exec",
        _ => "?",
    };
    let mut module = match state.module_for_va(rip) {
        Some((name, offset)) => format!("{name} +0x{offset:x}"),
        None => String::from("?"),
    };
    // Main exe fallback: assume the PE32+ preferred base. A fault below it is
    // not in the image — a null-dereference or a stack probe can be anywhere —
    // and subtracting anyway underflowed, which panicked the process in a debug
    // build instead of reporting the fault.
    const PREFERRED_BASE: u64 = 0x1_4000_0000;
    if module == "?" && rip >= PREFERRED_BASE {
        module = format!("<main_exe> +0x{:x}", rip - PREFERRED_BASE);
    }
    //
    let mut bytes = [0_u8; 15];
    let read_len = engine
        .mem_read(rip, &mut bytes)
        .map(|_| bytes.len())
        .unwrap_or(0);
    let hex: Vec<String> = bytes[..read_len]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let resolve = |va: u64| -> Option<String> {
        state
            .module_for_va(va)
            .map(|(name, offset)| format!("{name} +0x{offset:x}"))
    };
    let mut stack = String::new();
    for i in 0_u64..40 {
        let mut slot_bytes = [0_u8; 8];
        let va = rsp.wrapping_add(i.wrapping_mul(8));
        match engine.mem_read(va, &mut slot_bytes) {
            Ok(()) => {
                let slot_value = u64::from_le_bytes(slot_bytes);
                let ann = match resolve(slot_value) {
                    Some(sym) => format!(" <= {sym}"),
                    None => String::new(),
                };
                stack.push_str(&format!(" [{rsp:#x}+{:#x}]={slot_value:#x}{ann}", i * 8))
            }
            Err(_) => stack.push_str(&format!(" [{rsp:#x}+{:#x}]=?", i * 8)),
        }
    }
    // Every GPR, not a hand-picked five: a corruption check usually names its
    // culprit in a callee-saved register (rsi/rdi/rbp/r13-r15).
    const GPR_NAMES: [&str; 16] = [
        "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12",
        "r13", "r14", "r15",
    ];
    let tctx = engine.snapshot_thread_context();
    let gprs: Vec<String> = GPR_NAMES
        .iter()
        .zip(tctx.gpr.iter())
        .map(|(name, value)| format!("{name}={value:#x}"))
        .collect();
    let backtrace: Vec<String> = wie_winapi::port::guest_backtrace(engine, state, 32)
        .into_iter()
        .map(|(frame_rip, frame_rsp)| {
            let sym = resolve(frame_rip)
                .or_else(|| {
                    (frame_rip >= PREFERRED_BASE)
                        .then(|| format!("<main_exe> +0x{:x}", frame_rip - PREFERRED_BASE))
                })
                .unwrap_or_else(|| String::from("?"));
            format!("{frame_rip:#x} ({sym}) rsp={frame_rsp:#x}")
        })
        .collect();
    // The last host stops this thread took, oldest first. A trap or a fault
    // address rarely names its cause; the handler that answered wrongly a few
    // stops earlier does, and nothing else in the report records it.
    let recent = crate::api_ring::snapshot(soft_apis);
    // What the memory model says about the page, not what the access was: see
    // [`fault_page`]. Only a data access has an address worth asking about.
    let page = if access.access_type == 16 {
        String::from("page (fetch)")
    } else {
        format!(
            "{}\n  {}",
            fault_page(engine, access.address),
            fault_va_history(access.address)
        )
    };
    let msg = format!(
        "[FAULT] tid={tid:#x} exc={:#x} rip={rip:#x} ({module}) fault_addr={:#x} access={access_kind} size={} insn=[{}] {}\n  {page}\n  backtrace:\n    {}\n  last APIs ({}): {}\n  stack:{stack}",
        access.exception_code,
        access.address,
        access.size,
        hex.join(" "),
        gprs.join(" "),
        backtrace.join("\n    "),
        recent.len(),
        recent.join(" <- "),
    );
    tracing::error!("{msg}");
}

fn journal_api_return(
    index: usize,
    library: &str,
    name: &str,
    engine: &mut dyn wie_cpu::CpuEngine,
    return_value: u64,
    return_address: u64,
) {
    // Cached once: the runtime does not observe env var changes at runtime, so
    // any subsequent call is a monomorphic branch on an atomic-loaded pointer
    // instead of a full getenv() + 7 wasted register reads (previously the
    // env lookup was per-call, followed by 8 register reads before the
    // OpenOptions::open would bail on IO error). The `OnceLock` itself moved to
    // `crate::knobs::api_journal_path` so the knob's read set stays in one
    // place; the caching decision is unchanged.
    let Some(path) = crate::knobs::api_journal_path() else {
        return;
    };
    let rip = engine.read_rip().unwrap_or(0);
    let rsp = engine.read_rsp().unwrap_or(0);
    let rax = engine.read_rax().unwrap_or(return_value);
    let rcx = engine.read_rcx().unwrap_or(0);
    let rdx = engine.read_rdx().unwrap_or(0);
    let r8 = engine.read_r8().unwrap_or(0);
    let r9 = engine.read_r9().unwrap_or(0);
    // Sample stack slots that the crash site uses as call tables.
    let mut slot160 = [0_u8; 8];
    let s160 = engine
        .mem_read(rsp.wrapping_add(0x160), &mut slot160)
        .ok()
        .map_or(0_u64, |()| u64::from_le_bytes(slot160));
    let line = format!(
        "{index}|{library}|{name}|ret={return_value:#x}|retaddr={return_address:#x}|\
         rip={rip:#x}|rsp={rsp:#x}|rax={rax:#x}|rcx={rcx:#x}|rdx={rdx:#x}|r8={r8:#x}|r9={r9:#x}|\
         [rsp+160]={s160:#x}\n"
    );
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        use std::io::Write;
        drop(f.write_all(line.as_bytes()));
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    #[test]
    fn unhandled_faults_name_their_exception() {
        use super::unhandled_fault_headline;
        use wie_cpu::{InvalidMemoryAccess, exception_code};
        let fault = |exception_code, access_type| InvalidMemoryAccess {
            hit: true,
            exception_code,
            access_type,
            address: 0x10,
            size: 8,
            value: 0,
        };
        assert_eq!(
            unhandled_fault_headline(&fault(exception_code::ILLEGAL_INSTRUCTION, 0)),
            "unhandled illegal instruction (0xc000001d)"
        );
        assert_eq!(
            unhandled_fault_headline(&fault(exception_code::ACCESS_VIOLATION, 1)),
            "unhandled access violation (0xc0000005): write of 8 bytes at 0x0000000000000010"
        );
    }

    use super::GuestHandle;
    use super::top_level_window_rows;
    use crate::memory::DEFAULT_LAYOUT;
    use std::sync::{Arc, Mutex, RwLock};
    use wie_cpu::{CpuEngine, IcedCpu};
    use wie_pe::ProcessIdentity;
    use wie_winapi::port::Hwnd;
    use wie_winapi::port::WindowRecord;
    use wie_winapi::port::{HandlerContext, WinApiEnvironment, WinApiId, dispatch_winapi_id};

    fn record(handle: u64, parent: u64, title: &str, width: i32, height: i32) -> WindowRecord {
        WindowRecord {
            handle: Hwnd::from(handle),
            parent_handle: Hwnd::from(parent),
            title: title.to_owned(),
            width,
            height,
            ..Default::default()
        }
    }

    /// Build a `GuestHandle` whose window table holds the given records,
    /// mirroring the `session/window.rs` test setup.
    fn handle_with_windows(windows: Vec<WindowRecord>) -> GuestHandle {
        let process = ProcessIdentity {
            module_file_name: "top-levels.exe".to_owned(),
            module_path: r"C:\App\top-levels.exe".to_owned(),
            current_directory: r"C:\App".to_owned(),
            command_line: "top-levels.exe".to_owned(),
        };
        let mut winapi_state = crate::memory::default_winapi_state(
            &DEFAULT_LAYOUT,
            Arc::default(),
            &process,
            wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID,
            0,
        )
        .expect("winapi state");
        winapi_state.window_state().windows = windows;
        let present_channel = winapi_state.present().channel_arc();
        GuestHandle {
            state: Arc::new(Mutex::new(winapi_state)),
            present_channel,
            queue: Arc::new(Mutex::new(wie_winapi::port::MessageQueue::default())),
            menu_tree_cache: Arc::new(RwLock::new(None)),
            lock_wait_stats: Arc::new(crate::mt_runtime::LockWaitStats::new()),
        }
    }

    /// The top-level snapshot is size-carrying and per-top-level: N top-level
    /// windows yield N rows, each carrying its own title and dimensions, and
    /// children (parented controls, dialog-owned buttons) are excluded. The
    /// rows are in guest creation order, so the main window is first.
    #[test]
    fn guest_top_level_windows_include_only_parentless_windows() {
        let handle = handle_with_windows(vec![
            record(0x100, 0, "main", 640, 420),
            record(0x101, 0x100, "child edit", 100, 40),
            record(0x102, 0, "dialog", 360, 140),
        ]);
        let rows = handle.guest_top_level_windows();
        assert_eq!(rows.len(), 2, "only the parentless windows are top-level");
        assert_eq!(
            rows.first(),
            Some(&(0x100, "main".to_owned(), 640, 420)),
            "the main window is the first row, with its own size"
        );
        assert_eq!(
            rows.get(1),
            Some(&(0x102, "dialog".to_owned(), 360, 140)),
            "an owned dialog is a top-level window too"
        );
    }

    /// An empty window table yields an empty snapshot (no rows, no panic).
    #[test]
    fn guest_top_level_windows_are_empty_without_windows() {
        let handle = handle_with_windows(Vec::new());
        assert!(handle.guest_top_level_windows().is_empty());
        assert!(top_level_window_rows(&[]).is_empty());
    }

    // ── Host-window-on-first-frame contract ──────────────────────────────

    /// A fixed scratch address for the guest BITMAPINFO / `*ppvBits` slots,
    /// far from the runtime layout's process heap (0x1_6000_0000) and stack.
    const SCRATCH_VA: u64 = 0x0000_0001_7000_0000;
    /// The test stack top: handlers read stack args at `rsp + 0x28…` and the
    /// dummy return address at `rsp`.
    const STACK_TOP: u64 = 0x0000_0001_8000_0000;

    fn write_regs(cpu: &mut IcedCpu, rcx: u64, rdx: u64, r8: u64, r9: u64) {
        cpu.write_rcx(rcx).ok();
        cpu.write_rdx(rdx).ok();
        cpu.write_r8(r8).ok();
        cpu.write_r9(r9).ok();
        cpu.write_rsp(STACK_TOP).ok();
    }

    /// The full "guest rendered its first frame" contract at the seam the
    /// host presenter reads: a software-renderer blit into a PARENTLESS
    /// window's DC must publish a frame that `GuestHandle::take_frame` can
    /// drain, while the window stays visible to the presenter's reconcile
    /// (`guest_top_level_windows`) and the window-set revision advances so
    /// the host `Frame` handler's reconcile latch fires.
    ///
    /// This mirrors exactly how Doom Retro presents under WIE: its SDL2.dll
    /// holds the main window's HDC, renders into a DIB section selected into
    /// a memory DC (`CreateDIBSection` + `CreateCompatibleDC` +
    /// `SelectObject`), and `SDL_UpdateWindowSurface`'s Windows framebuffer
    /// updater runs `BitBlt(window_dc ← mem_dc)` — the signature SDL2.dll
    /// imports from GDI32. Until such a blit publishes a frame there is no
    /// host window, only a dock icon, so this is the "visible window" proof.
    #[test]
    fn top_level_software_blit_publishes_frame_the_host_presenter_drains() {
        let mut engine = IcedCpu::open_x86_64();
        // Map a slice of the runtime process heap (the DIB backing buffer
        // lands there), plus scratch and stack regions for the guest-side
        // arguments.
        let heap_base = crate::memory::PROCESS_HEAP_BASE;
        engine
            .mem_map(heap_base, 0x10_0000, wie_cpu::RwxPerms::ALL)
            .expect("map process heap slice");
        engine
            .mem_map(SCRATCH_VA, 0x1_0000, wie_cpu::RwxPerms::ALL)
            .expect("map scratch");
        engine
            .mem_map(STACK_TOP, 0x1_000, wie_cpu::RwxPerms::ALL)
            .expect("map stack");
        engine
            .mem_write(STACK_TOP, &0_u64.to_le_bytes())
            .expect("dummy return address");
        engine.write_rsp(STACK_TOP).ok();

        let process = ProcessIdentity {
            module_file_name: "doomretro.exe".to_owned(),
            module_path: r"C:\Program Files\DoomRetro\doomretro.exe".to_owned(),
            current_directory: r"C:\Program Files\DoomRetro".to_owned(),
            command_line: "doomretro.exe".to_owned(),
        };
        let mut state = crate::memory::default_winapi_state(
            &DEFAULT_LAYOUT,
            Arc::default(),
            &process,
            wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID,
            0,
        )
        .expect("winapi state");

        // SDL_CreateWindow's main window: parentless and visible, 320×200.
        let hwnd: u64 = 0x6610_0101;
        state.window_state().windows.push(WindowRecord {
            handle: Hwnd::from(hwnd),
            title: "D00M".to_owned(),
            visible: true,
            width: 320,
            height: 200,
            ..Default::default()
        });
        // Exactly what the CreateWindowExA/W handlers do for parentless
        // windows: enter the host-visible window set (bumps `windows_rev`, the
        // Frame handler's reconcile latch).
        state.present().register_top_level(Hwnd::from(hwnd));
        let __state_arc = Arc::new(Mutex::new(state));
        let __present_channel = {
            let mut __guard = __state_arc
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            __guard.present().channel_arc()
        };
        let handle = GuestHandle {
            state: Arc::clone(&__state_arc),
            present_channel: Arc::clone(&__present_channel),
            queue: Arc::new(Mutex::new(wie_winapi::port::MessageQueue::default())),
            menu_tree_cache: Arc::new(RwLock::new(None)),
            lock_wait_stats: Arc::new(crate::mt_runtime::LockWaitStats::new()),
        };
        let env = || WinApiEnvironment {
            image_base: 0,
            command_line_a_ptr: 0,
            command_line_w_ptr: 0,
            environment_strings_w_ptr: 0,
            module_file_name_a_ptr: 0,
            module_file_name_w_ptr: 0,
            process_heap_handle: 0,
        };

        // GetDC(main) — the window DC SDL's framebuffer updater blits into.
        let window_dc = {
            let mut winapi_state = handle.state.lock().expect("lock");
            write_regs(&mut engine, hwnd, 0, 0, 0);
            // Routed through the real dispatch table rather than
            // `user32::handle_get_dc` directly (ADR-0006): a test that calls a
            // handler by name exercises a path production never takes, and it
            // makes a WinAPI handler part of this crate's public surface.
            let handler_result = dispatch_winapi_id(
                &mut HandlerContext::new(&mut engine, env(), &mut winapi_state),
                WinApiId::User32Getdc,
            )
            .expect("GetDC");
            assert_ne!(handler_result.return_value, 0, "GetDC returns a window DC");
            handler_result.return_value
        };

        // SDL's framebuffer: a memory DC holding a top-down 320×200 32-bpp
        // DIB section (CreateCompatibleDC + CreateDIBSection + SelectObject).
        let mem_dc = {
            let mut winapi_state = handle.state.lock().expect("lock");
            write_regs(&mut engine, 0, 0, 0, 0);
            let handler_result = dispatch_winapi_id(
                &mut HandlerContext::new(&mut engine, env(), &mut winapi_state),
                WinApiId::Gdi32Createcompatibledc,
            )
            .expect("CreateCompatibleDC");
            assert_ne!(handler_result.return_value, 0, "memory DC");
            handler_result.return_value
        };
        let bmi_va = SCRATCH_VA + 0x100;
        let bits_out_va = SCRATCH_VA + 0x200;
        // One contiguous BITMAPINFOHEADER staging buffer instead of five
        // scattered slot writes; field offsets follow wingdi.h.
        let mut bmi = [0_u8; 40];
        bmi[0..4].copy_from_slice(&40_u32.to_le_bytes()); // biSize
        bmi[4..8].copy_from_slice(&320_i32.to_le_bytes()); // biWidth
        bmi[8..12].copy_from_slice(&(-200_i32).to_le_bytes()); // biHeight (top-down)
        bmi[12..14].copy_from_slice(&1_u16.to_le_bytes()); // biPlanes
        bmi[14..16].copy_from_slice(&32_u16.to_le_bytes()); // biBitCount
        engine.mem_write(bmi_va, &bmi).expect("BITMAPINFOHEADER");
        let (hbitmap, dib_bits_va) = {
            let mut winapi_state = handle.state.lock().expect("lock");
            write_regs(&mut engine, mem_dc, bmi_va, 0, bits_out_va);
            let handler_result = dispatch_winapi_id(
                &mut HandlerContext::new(&mut engine, env(), &mut winapi_state),
                WinApiId::Gdi32Createdibsection,
            )
            .expect("CreateDIBSection");
            assert_ne!(handler_result.return_value, 0, "DIB handle");
            let mut bits = [0_u8; 8];
            engine
                .mem_read(bits_out_va, &mut bits)
                .expect("read *ppvBits");
            (handler_result.return_value, u64::from_le_bytes(bits))
        };
        assert_ne!(dib_bits_va, 0, "DIB backing buffer");
        {
            let mut winapi_state = handle.state.lock().expect("lock");
            write_regs(&mut engine, mem_dc, hbitmap, 0, 0);
            let _ = dispatch_winapi_id(
                &mut HandlerContext::new(&mut engine, env(), &mut winapi_state),
                WinApiId::Gdi32Selectobject,
            )
            .expect("SelectObject");
        }

        // The renderer painted the whole DIB: BGRA (A=FF, B=0, G=0, R=FF)
        // → 0RGB red (0x00FF0000) in the present surface.
        let red_row = vec![0x00_u8, 0x00, 0xFF, 0xFF]; // B, G, R, A bytes → BGRA red
        let mut dib_bytes = Vec::with_capacity(320 * 200 * 4);
        for _ in 0..(320 * 200) {
            dib_bytes.extend_from_slice(&red_row);
        }
        engine
            .mem_write(dib_bits_va, &dib_bytes)
            .expect("fill DIB pixels");

        // BitBlt(window_dc, 0, 0, 320, 200, mem_dc, 0, 0, SRCCOPY) —
        // SDL_UpdateWindowSurface's Windows framebuffer blit, 1:1.
        {
            let mut winapi_state = handle.state.lock().expect("lock");
            write_regs(&mut engine, window_dc, 0, 0, 320);
            engine
                .mem_write(STACK_TOP + 0x28, &200_i32.to_le_bytes())
                .expect("cy");
            engine
                .mem_write(STACK_TOP + 0x30, &mem_dc.to_le_bytes())
                .expect("hdcSrc");
            engine
                .mem_write(STACK_TOP + 0x38, &0_i32.to_le_bytes())
                .expect("x1");
            engine
                .mem_write(STACK_TOP + 0x40, &0_i32.to_le_bytes())
                .expect("y1");
            engine
                .mem_write(STACK_TOP + 0x48, &0x00CC_0020_u32.to_le_bytes())
                .expect("SRCCOPY rop");
            let handler_result = dispatch_winapi_id(
                &mut HandlerContext::new(&mut engine, env(), &mut winapi_state),
                WinApiId::Gdi32Bitblt,
            )
            .expect("BitBlt");
            assert_eq!(handler_result.return_value, 1, "BitBlt succeeds");
        }

        // The blit deferred a publish (one frame per repaint cycle): nothing
        // is in the published slot until the runtime drains at the idle
        // boundary — `take_frame` reads that same slot, so it sees nothing
        // before the drain.
        assert!(
            handle.take_frame(hwnd).is_none(),
            "the blit defers: nothing published pre-drain"
        );
        {
            let mut winapi_state = handle.state.lock().expect("lock");
            assert!(
                winapi_state.present().drain_pending_publishes() >= 1,
                "the runtime drain publishes the blit frame"
            );
        }

        // The host contract: take_frame drains the frame the presenter's
        // RedrawRequested reads; the window is a parentless top-level the
        // reconcile would build a winit window for; the window-set revision
        // advanced so the host Frame handler's reconcile latch fires.
        let frame = handle
            .take_frame(hwnd)
            .expect("take_frame drains the published frame");
        assert_eq!((frame.width, frame.height), (320, 200));
        assert_eq!(frame.pixels.len(), 320 * 200);
        assert_eq!(
            frame.pixels[0], 0x00FF_0000,
            "the blit's red pixels reached the frame"
        );
        assert_eq!(
            handle.guest_top_level_windows(),
            vec![(hwnd, "D00M".to_owned(), 320, 200)],
            "the parentless window is visible to the host reconcile"
        );
        assert_eq!(
            handle.windows_rev(),
            1,
            "the top-level create bumped the reconcile latch"
        );
    }
}
