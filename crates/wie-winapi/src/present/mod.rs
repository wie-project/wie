//! Present surface infrastructure for GDI blit pipeline.
//!
//! Manages per-window compositing surfaces and frame publishing so
//! CreateDIBSection → SelectObject → BitBlt actually renders pixels.

use foldhash::{HashMapExt, HashSetExt};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

pub(crate) mod peer_windows;
mod publish_tail;
mod queue;
mod stream;
mod window_mirror;
pub use queue::MessageQueue;
pub use stream::{CaptureStreamerHandle, spawn_capture_streamer};
pub use window_mirror::MirrorWindow;

use crate::WinApiState;
use crate::gdi32::{IRect, union_rect};

/// Global gate for B9 frame-timing instrumentation (publish / blit-copy /
/// host-present wall times). Set by `RuntimeSession` when `WIE_RUNTIME_PROFILE`
/// is on (or via `enable_frame_timing`). A relaxed atomic load per frame is the
/// only cost when disabled.
static FRAME_TIMING: AtomicBool = AtomicBool::new(false);

/// Enable/disable per-frame timing instrumentation.
pub fn set_frame_timing_enabled(enabled: bool) {
    FRAME_TIMING.store(enabled, Ordering::Relaxed);
}

/// Whether per-frame timing instrumentation is currently active.
#[must_use]
pub fn frame_timing_enabled() -> bool {
    FRAME_TIMING.load(Ordering::Relaxed)
}

/// Render threads this module has spawned in this process (monotonic).
///
/// Every thread `present/` creates starts inside [`spawn_render_thread`] — the
/// only `thread::Builder` in the module — so this counter is a complete
/// inventory of them, and a *second* render thread appearing (the commit
/// thread removed 2026-09-25, or an always-on capture stream) shows up as a
/// second increment. That is what makes the T4.3 assertion in
/// `tests::default_present_path_spawns_no_render_thread` possible: a thread
/// cannot exist without a spawn.
static RENDER_THREADS_SPAWNED: AtomicU64 = AtomicU64::new(0);

/// Render threads this module currently has running (spawned minus exited).
static RENDER_THREADS_LIVE: AtomicU64 = AtomicU64::new(0);

/// How many render threads `present/` has spawned (monotonic).
#[must_use]
pub fn render_threads_spawned() -> u64 {
    RENDER_THREADS_SPAWNED.load(Ordering::Relaxed)
}

/// How many render threads `present/` currently has running.
#[must_use]
pub fn render_threads_live() -> u64 {
    RENDER_THREADS_LIVE.load(Ordering::Relaxed)
}

/// Spawn a render thread — the single thread-creation site in `present/`.
///
/// The capture stream (`spawn_capture_streamer`) is the only render
/// thread this module has today; routing any future one through here keeps
/// [`render_threads_spawned`] / [`render_threads_live`] honest, which is what
/// lets a test assert that the gated-off default path spawns none. `None` when
/// the OS refuses the spawn (the caller keeps its in-handler path).
pub(crate) fn spawn_render_thread(
    name: &str,
    body: impl FnOnce() + Send + 'static,
) -> Option<std::thread::JoinHandle<()>> {
    // Counted BEFORE the spawn so a caller holding the handle can never observe
    // a running thread the counters missed (the thread may already be in
    // `body` by the time `spawn` returns).
    RENDER_THREADS_LIVE.fetch_add(1, Ordering::Relaxed);
    let spawned = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _exited = LiveRenderThread;
            body();
        });
    match spawned {
        Ok(join_handle) => {
            RENDER_THREADS_SPAWNED.fetch_add(1, Ordering::Relaxed);
            Some(join_handle)
        }
        Err(_refused) => {
            RENDER_THREADS_LIVE.fetch_sub(1, Ordering::Relaxed);
            None
        }
    }
}

/// Decrements [`RENDER_THREADS_LIVE`] when the thread it was created on exits.
struct LiveRenderThread;

impl Drop for LiveRenderThread {
    fn drop(&mut self) {
        RENDER_THREADS_LIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The default frame background: `COLOR_WINDOW`-white (0RGB). Used when the
/// erase machinery has not yet recorded the owning window's class-brush
/// color — notepad's client and the common case.
pub(crate) const DEFAULT_BACKGROUND_COLOR: u32 = 0x00FF_FFFF;

/// The row pitch (in pixels) of a surface of logical `width`.
///
/// It is exactly `width`. ADR-0001 padded it to a 64-pixel multiple so a
/// texture upload would be aligned; no consumer needs that alignment (a Metal
/// texture upload takes the frame's own pitch), so padding bought nothing and
/// cost: every tight-stride row copy in the blit, stream and GL present paths
/// only runs when `stride != width`. The `WIE_SURFACE_PAD` knob is gone with the
/// premise.
#[must_use]
pub fn surface_stride(width: u32) -> u32 {
    width
}

/// A frame of 0RGB pixels ready for display.
#[derive(Clone)]
pub struct SurfaceFrame {
    /// Logical pixel width (the guest-visible width; column count).
    pub width: u32,
    /// Row pitch of `pixels` in pixels. `stride >= width`; the tail of every
    /// row (`stride - width` pixels) is padding that carries no content.
    /// Always equal to `width` now that the pitch padding is retired.
    /// The host presenter uses it as the source `bytes_per_row` for
    /// `write_texture`, which keeps the full-frame upload zero-copy.
    pub stride: u32,
    /// Pixel height.
    pub height: u32,
    /// 0RGB pixel data, top-down, `stride * height` words (padding included).
    ///
    /// EMPTY when [`Self::gpu`] carries the frame: a GPU frame has no CPU copy
    /// until a consumer asks for one ([`Self::cpu_pixels`]).
    pub pixels: Arc<Vec<u32>>,
    /// 0RGB background color of the owning window, recorded by the erase
    /// machinery (the class-brush color; `COLOR_WINDOW`-white by default).
    ///
    /// The host presenter clears its surface with this color before blitting
    /// the frame, so any region the frame's pixels do not cover (resize
    /// seams, the window smaller than the swapchain, pre-first-paint) reads
    /// as the window background instead of the presenter's default black.
    pub background_color: u32,
    /// The region of `pixels` that changed since the previous publish, in
    /// LOGICAL surface coordinates. `None` = the whole surface changed (the
    /// presenter must upload the full frame); `Some(rect)` = only that rect
    /// changed.
    ///
    /// This is a GPU-side HINT: the pixel bytes always carry the FULL frame,
    /// so headless readers (tests, the record slot) are unaffected. A
    /// degenerate (empty) rect is never emitted — `publish` treats
    /// "nothing recorded" as full, because a direct full-surface writer (the
    /// D3D9 Present handler) cannot be distinguished from a no-op cycle.
    pub region: Option<IRect>,
    /// Publish generation this frame belongs to (`PresentState::generation`).
    ///
    /// Consumers that must answer "is this the same frame I already handled?"
    /// compare this id instead of the `pixels` Arc pointer: an identity check
    /// forces them to keep the previous Arc alive as a reference, which pins a
    /// full frame buffer and defeats the zero-copy hand-back.
    pub generation: u64,
    /// The GPU texture holding this frame, when a GPU-class renderer drew it.
    ///
    /// `None` on every CPU path, where [`Self::pixels`] carries the frame. When
    /// set, the pixels live in an offscreen render target (`wie_winapi::gpu`)
    /// at the renderer's own resolution and the host presenter blits the
    /// texture straight to the drawable — no CPU readback, no upload. A
    /// consumer that needs bytes calls [`Self::cpu_pixels`], which reads the
    /// texture back once per render.
    pub gpu: Option<Arc<crate::gpu::RenderTarget>>,
    /// The frame belongs to a child window that another process shows in this
    /// one, whose edge cuts it off: only its opaque part is to be seen.
    pub clipped: bool,
}

impl SurfaceFrame {
    /// The logical pixel at `(x, y)` — the stride-aware read every frame
    /// consumer (BMP encoder, test helpers, probes) must use instead of
    /// indexing `pixels` with `y * width + x`.
    #[must_use]
    pub fn pixel(&self, x: u32, y: u32) -> Option<u32> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let stride = usize::try_from(self.stride).unwrap_or(0);
        let pixel_index = usize::try_from(y)
            .unwrap_or(0)
            .saturating_mul(stride)
            .saturating_add(usize::try_from(x).unwrap_or(0));
        self.pixels.get(pixel_index).copied()
    }

    /// This frame's pixels as a CPU buffer, reading a GPU frame back.
    ///
    /// The consumers that genuinely need bytes — the Core Animation presenter,
    /// `--screenshot`, the frame-capture hash — call this; the layer presenter
    /// takes [`Self::gpu`]'s surface and never does. A CPU frame is one
    /// refcount bump. A GPU frame reads its texture back once per render (the
    /// result is cached on the target), so two consumers in one redraw share
    /// one readback instead of two.
    ///
    /// An empty buffer when the readback itself failed (it is logged) — the
    /// caller then writes/skips rather than treating a black frame as content.
    #[must_use]
    pub fn cpu_pixels(&self) -> Arc<Vec<u32>> {
        match &self.gpu {
            Some(target) => target.readback().unwrap_or_default(),
            None => Arc::clone(&self.pixels),
        }
    }
}

/// Per-window surface: pixel buffer + dimensions.
#[derive(Debug, Clone)]
pub struct WindowSurface {
    /// Logical pixel width (column count).
    pub width: u32,
    /// Row pitch of `pixels` in pixels (`>= width`, 64-aligned by default).
    /// Every row-major write must index `row * stride + x` — the padding tail
    /// of each row carries no content and the next row starts after it.
    pub stride: u32,
    /// Pixel height.
    pub height: u32,
    /// 0RGB pixel buffer (top-down, length = stride * height). The blit paints
    /// into this buffer; `publish` moves it into the published Arc and the next
    /// paint hands the published buffer back (see [`PresentState::ensure_surface`]),
    /// so the composite always accumulates across publishes.
    pub pixels: Vec<u32>,
    /// Union of every write rect since the last publish, in surface
    /// coordinates. `None` = the whole surface changed (full upload); this is
    /// the initial state of a new surface and the state after any resize.
    /// `Some(IRect::empty())` = nothing written yet this cycle; `Some(rect)` =
    /// the union of the partial writes. `publish` snapshots it into
    /// [`SurfaceFrame::region`] and resets it to `Some(IRect::empty())`.
    ///
    /// The write primitives (`fill_rect_surface`, the BitBlt row copy, the
    /// window-DC text band) union their exact bounds into this accumulator via
    /// [`PresentState::mark_dirty`]; the control-text writes are covered by
    /// the control's full-face fill, and the D3D9 Present handler writes the
    /// whole surface without marking, which `publish` conservatively treats
    /// as full.
    pub dirty: Option<IRect>,
}

/// Host MessageBox callback: `(caption, text, mb_type)` → Win32 id.
///
/// Registered by the GUI presenter via `GuestHandle::set_message_box_bridge`;
/// invoked by the `MessageBoxA/W` handlers on the guest thread.
pub type MessageBoxBridge = Box<dyn Fn(&str, &str, u32) -> i32 + Send>;

/// Host context menu; blocks until the user picks a command or dismisses it.
pub type PopupMenuBridge =
    Box<dyn Fn(&crate::user32::popup_menu::PopupMenuRequest) -> Option<u32> + Send>;

/// Host alert for `TaskDialogIndirect`, registered by the GUI presenter; blocks
/// until the user answers, like [`MessageBoxBridge`].
pub type TaskDialogBridge =
    Box<dyn Fn(&crate::state::TaskDialogRequest) -> crate::state::TaskDialogPick + Send>;

/// Host file-panel callback: `(request)` -> the pick (`None` = cancel).
///
/// Registered by the GUI presenter via
/// `GuestHandle::set_file_dialog_bridge`; invoked by the `comdlg32`
/// `GetOpenFileNameA/W` / `GetSaveFileNameA/W` handlers on the guest thread,
/// which park until the panel is dismissed — dialog semantics, the same seam
/// as [`MessageBoxBridge`]. The request is a plain-data payload so the host
/// callback shape, not the emulator, decides what a panel needs.
pub type FileDialogBridge =
    Box<dyn Fn(&crate::state::FileDialogRequest) -> Option<crate::state::FileDialogPick> + Send>;

/// Monotonic per-top-level content fingerprint for the pull-based repaint
/// latch: bumped by [`PresentState::request_paint`] on every visible-state
/// mutation of a window (or any of its descendant controls).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentRev(pub u64);

/// The revision bookkeeping [`PresentState::reconcile_and_publish`] diffs at
/// the idle boundary: what each top-level's content revision currently IS vs
/// what was last published. A window whose `content_rev` differs from its
/// `last_published_rev` is stale and gets republished.
///
/// `content_rev` entries exist only for windows a mutation touched since the
/// state was created (a never-mutated window is absent, hence never stale),
/// so the idle diff iterates the mutation set, not the whole window registry.
#[derive(Debug)]
pub struct WindowRevisions {
    /// Current content revision per top-level window (absent = untouched).
    pub content_rev: foldhash::HashMap<crate::handles::Hwnd, ContentRev>,
    /// The content revision the last publish of each top-level carried
    /// (absent = never published).
    pub last_published_rev: foldhash::HashMap<crate::handles::Hwnd, ContentRev>,
}

/// The host-presenter side of the publish pipeline, behind its OWN lock.
///
/// This is the Wave-1 extraction (ADR-0003): everything the host presenter
/// touches per frame — the latest published frame slot, the spare-buffer
/// pool, the z-order/window-set revision mirrors, and the presenter-side
/// timing counters — lives here behind a dedicated tiny mutex, so
/// `take_frame` / `store_spare_buffer` / `windows_rev` / `z_snapshot` /
/// `record_present_time` never acquire the big `WinApiState` mutex. Before
/// this channel, one window's paint or a D3D9 `DrawPrimitive` holding the big
/// lock stalled the presenter (and the whole macOS UI thread) for its whole
/// duration; now the presenter waits at most for one map insert/clone.
///
/// Lock ordering: guest threads take big-`WinApiState` → channel (inside
/// paint handlers and `publish`); the presenter takes channel ONLY. Nobody
/// takes channel → big, so no deadlock is possible.
///
/// Wake gating is per window: a publish wakes the host unless that window's
/// previous frame is still untaken, because the wake sent for it already has a
/// redraw in flight and the redraw takes the latest slot. This caps the
/// Frame-event rate at the host's drain rate instead of the guest's publish
/// rate. The gate must not count frames across windows: a frame nobody takes (a
/// window with no host window) would then suppress every other window's wake.
///
/// The `taken` flag and the slot share one lock, so a publish landing after the
/// host's take always sees `taken` and wakes.
pub struct PresentChannel {
    inner: Mutex<ChannelInner>,
    published_seq: AtomicU64,
    /// Incremented once per HWND when its first frame is published, so the
    /// host presenter knows to re-run window reconciliation without polling.
    first_frame_rev: AtomicU64,
    present_enqueued: AtomicU64,
    /// Wave 2 slice 2: the D3D9 command-capture pipeline — latest-wins flush
    /// slot, handback slot, replay counters. Own mutex inside, so a flush
    /// never contends the frame-slot lock.
    pub(crate) capture: stream::CapturePipeline,
    /// Wave 2 Step 2: the presenter-side window mirror (geometry, focus,
    /// capture, menu-dirty, host→guest key writes) behind its own mutex —
    /// synced at guest mutation sites via `WinApiState::sync_window_mirror`,
    /// read by the host accessors that must never block on the big lock.
    pub(crate) window_mirror: Mutex<window_mirror::WindowMirror>,
    /// Minimize / maximize / restore requests the host has not applied yet.
    show_requests: Mutex<Vec<(crate::handles::Hwnd, HostShow)>>,
    /// Text of the input method on its way to the guest.
    pub(crate) compositions: Mutex<crate::imm32::PendingCompositions>,
    /// The `IDC_*` id of the cursor the guest last selected.
    cursor_id: std::sync::atomic::AtomicU32,
    /// What the guest asked of the menu bar and the Dock, oldest first.
    desktop_requests: Mutex<Vec<crate::desktop::DesktopRequest>>,
    /// The picture of the selected cursor, when it is not one of the system's.
    cursor_image: Mutex<Option<Arc<crate::user32::icons::Icon>>>,
}

/// A show state the guest gave one of its top-level windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostShow {
    Minimized,
    Maximized,
    Restored,
    /// Not a show state: the user is dragging the window by a caption the guest
    /// draws, until the button is released.
    Moving,
}

/// One latest-wins slot: the frame and whether the host has been handed it.
///
/// The flag is the wake gate: see [`PresentChannel`].
struct LatestFrame {
    frame: SurfaceFrame,
    taken: bool,
}

struct ChannelInner {
    /// The latest published frame per HWND (latest-wins slot; the host takes
    /// a cheap `Arc` clone of the pixels).
    latest: foldhash::HashMap<crate::handles::Hwnd, LatestFrame>,
    /// Spare buffers recycled by the presenter after a frame is superseded,
    /// handed back to the guest paint side so `ensure_surface` reuses the
    /// allocation instead of cloning/memset (ADR-0001's zero-alloc loop).
    /// Up to TWO are kept per hwnd, oldest consumed first: in steady state
    /// two pixel buffers circulate per window — one is the paint base's
    /// previous life, the other is still pinned by the host's
    /// last-presented keep-alive — so a single slot dropped one of the two
    /// returns and pushed the next hand-back to a fresh `vec![0; needed]`.
    spare_buffers: foldhash::HashMap<crate::handles::Hwnd, Vec<Vec<u32>>>,
    /// Mirror of `PresentState::z_order` (read side for the host reorder).
    z_order: Vec<crate::handles::Hwnd>,
    /// Mirror of `PresentState::z_rev`.
    z_rev: u64,
    /// Mirror of `PresentState::windows_rev`.
    windows_rev: u64,
    /// HWNDs the guest made GPU-class — a D3D9 device or a current WGL context
    /// is bound to them (see [`PresentChannel::mark_gpu_class`]). Written by
    /// the guest thread, read by the host presenter to pick that window's
    /// present backend; dropped with the window.
    gpu_class: foldhash::HashSet<crate::handles::Hwnd>,
    /// Windows whose frames have a real, premultiplied alpha channel.
    translucent: foldhash::HashSet<crate::handles::Hwnd>,
    /// Title bars the guest styled itself.
    looks: foldhash::HashMap<crate::handles::Hwnd, WindowLook>,
    /// Windows another process's adopted window covers: their own frames are
    /// behind it and stay unpublished (see [`peer_windows`]).
    covered: foldhash::HashSet<crate::handles::Hwnd>,
    /// Presenter-side present wall-time accumulators (written by the host
    /// presenter, read by the profile dump).
    present_ns: u128,
    present_ns_last: u128,
}

/// The title bar a guest asked for with `DwmSetWindowAttribute`. Windows draws
/// a light one of the theme's colour when it says nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WindowLook {
    /// `DWMWA_USE_IMMERSIVE_DARK_MODE`.
    pub dark: bool,
    /// `DWMWA_CAPTION_COLOR`, as red, green and blue.
    pub caption: Option<(u8, u8, u8)>,
}

impl PresentChannel {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(ChannelInner {
                latest: foldhash::HashMap::new(),
                spare_buffers: foldhash::HashMap::new(),
                z_order: Vec::new(),
                z_rev: 0,
                windows_rev: 0,
                gpu_class: foldhash::HashSet::new(),
                translucent: foldhash::HashSet::new(),
                looks: foldhash::HashMap::new(),
                covered: foldhash::HashSet::new(),
                present_ns: 0,
                present_ns_last: 0,
            }),
            published_seq: AtomicU64::new(0),
            first_frame_rev: AtomicU64::new(0),
            present_enqueued: AtomicU64::new(0),
            capture: stream::CapturePipeline::new(),
            window_mirror: Mutex::new(window_mirror::WindowMirror::default()),
            show_requests: Mutex::default(),
            compositions: Mutex::default(),
            cursor_id: std::sync::atomic::AtomicU32::new(32512),
            desktop_requests: Mutex::new(Vec::new()),
            cursor_image: Mutex::new(None),
        }
    }

    /// Lock the frame-slot mutex, recording the acquisition for the
    /// debug-only lock-order assertion ([`crate::lock_order`]).
    ///
    /// Every acquisition of [`Self::inner`] goes through here so the record
    /// cannot drift from the lock: the channel is innermost in the documented
    /// order, and [`Lock::Channel`](crate::lock_order::Lock::Channel) is
    /// attached exactly as long as the guard lives.
    fn lock_inner(&self) -> crate::lock_order::Ordered<'_, ChannelInner> {
        let scope = crate::lock_order::enter(crate::lock_order::Lock::Channel);
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::lock_order::Ordered::wrap(scope, guard, &self.inner)
    }

    /// Replace the window-mirror projection wholesale (the sync point —
    /// called from `WinApiState::sync_window_mirror` under the big lock).
    /// Returns whether another set of top-level windows is visible now.
    pub(crate) fn sync_window_mirror(
        &self,
        windows: Vec<window_mirror::MirrorWindow>,
        focus: crate::handles::Hwnd,
        capture: crate::handles::Hwnd,
        menu_dirty: bool,
        cursor_hidden: bool,
    ) -> bool {
        // The host places these: every visible top-level, and the children that
        // present frames of their own.
        let presents: Vec<_> = self.lock_inner().latest.keys().copied().collect();
        let shown = |windows: &[window_mirror::MirrorWindow]| -> Vec<_> {
            windows
                .iter()
                .filter(|w| w.visible)
                .filter_map(|w| {
                    if w.parent == crate::handles::Hwnd::NULL {
                        Some((w.handle, None))
                    } else {
                        let rect = (w.x, w.y, w.width, w.height);
                        presents
                            .contains(&w.handle)
                            .then_some((w.handle, Some(rect)))
                    }
                })
                .collect()
        };
        let mut mirror = self
            .window_mirror
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = mirror.with_windows(|old| shown(old) != shown(&windows));
        mirror.replace(windows, focus, capture, menu_dirty, cursor_hidden);
        changed
    }

    /// Queue a show-state change for the host window of `window`.
    pub(crate) fn push_show_request(&self, window: crate::handles::Hwnd, show: HostShow) {
        self.show_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((window, show));
    }

    /// Take the pending show-state changes, oldest first (host side).
    #[must_use]
    pub fn take_show_requests(&self) -> Vec<(crate::handles::Hwnd, HostShow)> {
        std::mem::take(
            &mut *self
                .show_requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    pub(crate) fn push_desktop_request(&self, request: crate::desktop::DesktopRequest) {
        self.desktop_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(request);
    }

    /// Take what the guest asked of the desktop, oldest first (host side).
    #[must_use]
    pub fn take_desktop_requests(&self) -> Vec<crate::desktop::DesktopRequest> {
        std::mem::take(
            &mut *self
                .desktop_requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    pub(crate) fn set_cursor(&self, id: u32, image: Option<Arc<crate::user32::icons::Icon>>) {
        self.cursor_id.store(id, Ordering::Relaxed);
        *self
            .cursor_image
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = image;
    }

    /// The `IDC_*` id of the cursor the guest last selected (host read).
    #[must_use]
    pub fn cursor_id(&self) -> u32 {
        self.cursor_id.load(Ordering::Relaxed)
    }

    /// The picture of the cursor the guest last selected, unless it is one of
    /// the system's (host read).
    #[must_use]
    pub fn cursor_image(&self) -> Option<Arc<crate::user32::icons::Icon>> {
        self.cursor_image
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The guest's composed "hide the pointer" flag — host read only, a copy
    /// (never a drain): the presenter applies it per frame and on focus
    /// changes. A poisoned mirror reads as `false` (visible), so a broken lock
    /// cannot leave the user without a pointer.
    pub fn cursor_hidden(&self) -> bool {
        self.window_mirror
            .lock()
            .is_ok_and(|mirror| mirror.cursor_hidden())
    }

    /// Run `f` over the mirrored window slice — the host accessors' read
    /// path (never the big lock).
    pub fn mirror_windows<T>(
        &self,
        f: impl FnOnce(&[window_mirror::MirrorWindow]) -> T,
    ) -> Option<T> {
        self.window_mirror
            .lock()
            .ok()
            .map(|mirror| mirror.with_windows(f))
    }

    /// The mirrored `(focus, capture, menu_dirty)` triple — host read.
    pub fn mirror_meta(&self) -> Option<(crate::handles::Hwnd, crate::handles::Hwnd, bool)> {
        self.window_mirror.lock().ok().map(|mirror| mirror.meta())
    }

    /// Reset the mirrored menu-dirty flag (the `window_menu_items` rebuild
    /// path, which consumed the mutations that set it).
    pub fn clear_mirror_menu_dirty(&self) {
        if let Ok(mut mirror) = self.window_mirror.lock() {
            mirror.set_menu_dirty(false);
        }
    }

    /// Append one host keyboard write (channel-only — the host's
    /// `set_key_state` never touches the big lock).
    pub fn push_key_write(&self, vk: u16, pressed: bool) {
        self.window_mirror
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_key_write(vk, pressed);
    }

    /// Drain the pending host keyboard writes (the guest keyboard readers,
    /// under the big lock they already hold, apply them into the guest
    /// keyboard-state array before reading).
    pub(crate) fn drain_key_writes(&self) -> Vec<(u16, bool)> {
        self.window_mirror
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain_key_writes()
    }

    /// Record the latest host cursor position in guest-logical screen pixels
    /// (channel-only — the host's `set_cursor_pos` never touches the big
    /// lock, mirroring `push_key_write`).
    pub fn push_cursor_pos(&self, x: i32, y: i32) {
        self.window_mirror
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_cursor_pos(x, y);
    }

    /// Read the latest host cursor position — a copy, NOT a drain
    /// (`GetCursorPos` is level-triggered). A poisoned mirror reads as
    /// `None` (the `(0, 0)` fallback), like `mirror_windows`.
    pub(crate) fn cursor_pos(&self) -> Option<(i32, i32)> {
        self.window_mirror.lock().ok()?.cursor_pos()
    }

    /// Publish the host's pressed-mouse-button mask (Win32 `MK_*` bits) —
    /// channel-only, mirroring `push_key_write`; the host's
    /// `set_mouse_buttons` never touches the big lock.
    pub fn push_mouse_buttons(&self, mk: u16) {
        self.window_mirror
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_mouse_buttons(mk);
    }

    /// Read the published mouse-button mask — a copy, NOT a drain (a held
    /// button is level state). A poisoned mirror reads as `0` (nothing
    /// pressed), like `mirror_windows`' fallback.
    pub(crate) fn mouse_buttons(&self) -> u16 {
        self.window_mirror
            .lock()
            .map_or(0, |mirror| mirror.mouse_buttons())
    }

    /// Accumulate wheel movement as whole notches (channel-only — the host's
    /// `push_wheel_notches` never touches the big lock).
    pub fn push_wheel_notches(&self, horizontal: bool, notches: i32) {
        self.window_mirror
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .add_wheel_notches(horizontal, notches);
    }

    /// Drain the pending wheel notches `(horizontal, vertical)` — the
    /// DirectInput mouse report's relative `lZ` source, consumed on read.
    pub(crate) fn drain_wheel_notches(&self) -> (i32, i32) {
        self.window_mirror
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain_wheel_notches()
    }

    /// Enable/disable the D3D9 command-capture pipeline (Wave 2 slice 2).
    /// Only call after the capture render thread spawned
    /// (`spawn_capture_streamer`), so every enqueued flush has a live
    /// consumer.
    pub fn set_capture_enabled(&self, enabled: bool) {
        self.capture.set_enabled(enabled);
    }

    /// Whether the D3D9 handlers record draw/clear ops and flush at `Present`
    /// (the capture render thread replays + publishes) instead of
    /// rasterizing inline under the big lock.
    #[must_use]
    pub fn capture_enabled(&self) -> bool {
        self.capture.enabled()
    }

    /// Enqueue a capture flush (the Present handler's stream hand-off).
    /// Returns the flush's sequence number — the rendezvous wait barrier.
    pub(crate) fn enqueue_capture_flush(&self, flush: crate::d3d9::capture::CaptureFlush) -> u64 {
        self.capture.enqueue(flush)
    }

    /// Block until the capture render thread posts the handback for flush
    /// `seq` (or newer), or `timeout` elapses (the render-target LockRect
    /// rendezvous).
    pub(crate) fn capture_wait_for_handback(&self, seq: u64, timeout: std::time::Duration) {
        let _reached = self.capture.wait_for_handback(seq, timeout);
    }

    /// Take the capture render thread's latest handback (post-frame target
    /// buffers), if any.
    pub(crate) fn take_capture_handback(&self) -> Option<crate::d3d9::capture::CaptureHandback> {
        self.capture.take_handback()
    }

    /// Replayed (capture-thread published) frame count.
    #[must_use]
    pub fn capture_frames(&self) -> u64 {
        self.capture.frames()
    }

    /// Accumulated capture replay+publish wall time (ns).
    #[must_use]
    pub fn capture_ns(&self) -> u64 {
        self.capture.ns()
    }

    /// Most recent capture replay+publish wall time (ns).
    #[must_use]
    pub fn capture_ns_last(&self) -> u64 {
        self.capture.ns_last()
    }

    /// Record one accepted D3D9 `Present` entry.
    pub fn record_d3d9_present(&self) {
        self.present_enqueued.fetch_add(1, Ordering::Relaxed);
    }

    /// Number of accepted D3D9 `Present` entries recorded.
    #[must_use]
    pub fn present_enqueued(&self) -> u64 {
        self.present_enqueued.load(Ordering::Relaxed)
    }

    /// Publish `frame` into the latest-wins slot. Returns the displaced
    /// previous slot frame (the guest side may reclaim its buffer as a spare)
    /// and whether the host must be woken (the gate: this window's previous
    /// frame is not still waiting for a take).
    pub(crate) fn publish_frame(
        &self,
        hwnd: crate::handles::Hwnd,
        frame: SurfaceFrame,
    ) -> (Option<SurfaceFrame>, bool) {
        let previous = self.lock_inner().latest.insert(
            hwnd,
            LatestFrame {
                frame,
                taken: false,
            },
        );
        if previous.is_none() {
            self.first_frame_rev.fetch_add(1, Ordering::Release);
        }
        self.published_seq.fetch_add(1, Ordering::Relaxed);
        let wake = previous.as_ref().is_none_or(|slot| slot.taken);
        (previous.map(|slot| slot.frame), wake)
    }

    /// Whether at least one frame has been published for `hwnd`.
    #[must_use]
    pub fn has_frame(&self, hwnd: crate::handles::Hwnd) -> bool {
        self.lock_inner().latest.contains_key(&hwnd)
    }

    /// Monotonic revision bumped whenever an HWND publishes its first frame.
    #[must_use]
    pub fn first_frame_rev(&self) -> u64 {
        self.first_frame_rev.load(Ordering::Acquire)
    }

    /// Total frames published so far, across every window.
    #[must_use]
    pub fn published_frames(&self) -> u64 {
        self.published_seq.load(Ordering::Relaxed)
    }

    /// Take the latest frame for `hwnd`, if any — the presenter's per-frame
    /// read path. Re-reading the same frame (most redraws) is normal.
    #[must_use]
    pub fn take_frame(&self, hwnd: crate::handles::Hwnd) -> Option<SurfaceFrame> {
        let mut inner = self.lock_inner();
        let slot = inner.latest.get_mut(&hwnd)?;
        slot.taken = true;
        Some(slot.frame.clone())
    }

    /// Take the freshest published frame across every window — the host
    /// capture path (`--screenshot`). The publishing window is not necessarily
    /// the first window a guest creates (a Qt app creates helper windows
    /// first), so the capture cannot name an HWND; the newest generation is
    /// the frame the guest published last.
    #[must_use]
    pub fn take_latest_frame(&self) -> Option<SurfaceFrame> {
        let mut inner = self.lock_inner();
        let slot = inner
            .latest
            .values_mut()
            .max_by_key(|slot| slot.frame.generation)?;
        slot.taken = true;
        Some(slot.frame.clone())
    }

    /// Recycle a superseded presented buffer into the spare pool (host side).
    ///
    /// Keeps at most two per hwnd, oldest dropped first: a third return
    /// arriving before the guest consumed either means the pipeline is
    /// producing faster than it paints, and a bounded pool must not grow
    /// with the publish rate.
    pub fn store_spare(&self, hwnd: crate::handles::Hwnd, buffer: Vec<u32>) {
        let mut inner = self.lock_inner();
        if !inner.latest.contains_key(&hwnd) {
            return; // The window closed while its frame was shown.
        }
        let spares = inner.spare_buffers.entry(hwnd).or_default();
        if spares.len() >= 2 {
            spares.remove(0);
        }
        spares.push(buffer);
    }

    /// Take a recycled spare buffer for `hwnd` (guest paint side) — the
    /// oldest first, so a pool of two drains in store order.
    pub(crate) fn take_spare(&self, hwnd: crate::handles::Hwnd) -> Option<Vec<u32>> {
        let mut inner = self.lock_inner();
        let spares = inner.spare_buffers.get_mut(&hwnd)?;
        if spares.is_empty() {
            return None;
        }
        Some(spares.remove(0))
    }

    /// Mirror the guest-side z-order + revisions into the host read slot.
    /// Called under the big `WinApiState` lock after every z/window-set
    /// mutation; the channel lock section is a Vec clone.
    pub(crate) fn sync_z(&self, z_rev: u64, z_order: &[crate::handles::Hwnd], windows_rev: u64) {
        let mut inner = self.lock_inner();
        inner.z_rev = z_rev;
        inner.z_order.clear();
        inner.z_order.extend_from_slice(z_order);
        inner.windows_rev = windows_rev;
    }

    /// The mirrored `(z_rev, z_order)` pair — one lock, consistent snapshot.
    #[must_use]
    pub fn z_snapshot(&self) -> (u64, Vec<u64>) {
        let inner = self.lock_inner();
        (
            inner.z_rev,
            inner.z_order.iter().map(|h| h.as_u64()).collect(),
        )
    }

    /// The mirrored window-set revision.
    #[must_use]
    pub fn windows_rev(&self) -> u64 {
        self.lock_inner().windows_rev
    }

    /// Mark `window` GPU-class: the guest bound a D3D9 device or a current WGL
    /// context to it, so a host that can render on the GPU may move this
    /// window's presenter there.
    ///
    /// Guest side, on the documented `WinApiState` → channel order. The set
    /// lives on the channel rather than in [`PresentState`] for the reason
    /// `spare_buffers` does: the host presenter is the only reader and must
    /// never wait on the big lock a guest handler holds. Idempotent — a guest
    /// that recreates its device re-marks the same window.
    pub fn mark_gpu_class(&self, window: crate::handles::Hwnd) {
        let mut inner = self.lock_inner();
        inner.gpu_class.insert(window);
    }

    /// Drop `window`'s GPU-class mark — the window was destroyed, so the mark
    /// must not outlive it (a later window could reuse the handle value).
    pub(crate) fn clear_gpu_class(&self, window: crate::handles::Hwnd) {
        let mut inner = self.lock_inner();
        inner.gpu_class.remove(&window);
        inner.translucent.remove(&window);
        inner.looks.remove(&window);
    }

    /// Keep the text of a `WM_IME_COMPOSITION`; returns the `lParam` to post.
    #[must_use]
    pub fn announce_composition(&self, composition: crate::imm32::Composition) -> u64 {
        crate::imm32::announce(&self.compositions, composition)
    }

    /// Change what the title bar of `window` should look like.
    pub(crate) fn set_look(
        &self,
        window: crate::handles::Hwnd,
        change: impl FnOnce(&mut WindowLook),
    ) {
        change(self.lock_inner().looks.entry(window).or_default());
    }

    /// What the title bar of `window` should look like.
    #[must_use]
    pub fn window_look(&self, window: crate::handles::Hwnd) -> WindowLook {
        let inner = self.lock_inner();
        inner.looks.get(&window).copied().unwrap_or_default()
    }

    /// Set whether the alpha channel of `window`'s frames counts.
    pub(crate) fn set_translucent(&self, window: crate::handles::Hwnd, translucent: bool) {
        let mut inner = self.lock_inner();
        if translucent {
            inner.translucent.insert(window);
        } else {
            inner.translucent.remove(&window);
        }
    }

    /// Whether the alpha channel of `window`'s frames counts.
    #[must_use]
    pub fn is_translucent(&self, window: crate::handles::Hwnd) -> bool {
        self.lock_inner().translucent.contains(&window)
    }

    /// Set whether another process's window covers `window`.
    pub(crate) fn set_covered(&self, window: crate::handles::Hwnd, covered: bool) {
        let mut inner = self.lock_inner();
        if covered {
            inner.covered.insert(window);
        } else {
            inner.covered.remove(&window);
        }
    }

    /// Whether another process's window covers `window`.
    fn is_covered(&self, window: crate::handles::Hwnd) -> bool {
        self.lock_inner().covered.contains(&window)
    }

    /// Whether [`Self::mark_gpu_class`] was called for `window`.
    #[must_use]
    pub fn is_gpu_class(&self, window: crate::handles::Hwnd) -> bool {
        self.lock_inner().gpu_class.contains(&window)
    }

    /// The mirrored z-order revision.
    #[must_use]
    pub fn z_rev(&self) -> u64 {
        self.lock_inner().z_rev
    }

    /// Record one host-present duration (ns) — presenter side, channel lock.
    pub fn record_present(&self, ns: u128) {
        let mut inner = self.lock_inner();
        inner.present_ns = inner.present_ns.saturating_add(ns);
        inner.present_ns_last = ns;
    }

    /// The most recent host-present duration (ns), for the profile dump.
    #[must_use]
    pub fn present_ns_last(&self) -> u128 {
        self.lock_inner().present_ns_last
    }

    /// Accumulated host-present wall time (ns), for the profile dump.
    #[must_use]
    pub fn present_ns(&self) -> u128 {
        self.lock_inner().present_ns
    }
}

impl Default for PresentChannel {
    fn default() -> Self {
        Self::new()
    }
}

/// Manages per-window compositing surfaces and frame publishing.
/// A publish generation for a frame that does not come from
/// [`PresentState::publish`] (the D3D9 capture stream). Unique per frame, so
/// the host's "same generation = same pixels" skip can never fire on it.
pub(crate) fn next_stream_generation() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The host callback a publish fires, shared with the processes whose windows
/// this one shows.
pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

pub struct PresentState {
    /// Persistent composite surface per HWND (scratch buffer for accumulating blits).
    ///
    /// `pub(crate)`: the host reads published frames (`published`) and wake
    /// hooks; the scratch surfaces are internal to the blit pipeline.
    pub(crate) surfaces: foldhash::HashMap<crate::handles::Hwnd, WindowSurface>,
    /// Last published snapshot per HWND — the guest-side hand-back source.
    ///
    /// The HOST presenter never reads this map: its per-frame view is the
    /// [`PresentChannel`] (`channel`), which `publish` mirrors into. This map
    /// exists for the zero-copy hand-back protocol (`ensure_surface` reclaims
    /// the buffer when the surface is empty) and tests.
    pub published: foldhash::HashMap<crate::handles::Hwnd, SurfaceFrame>,
    /// Monotonically increasing generation counter.
    pub generation: u64,
    /// The host-presenter channel: latest-wins frame slot, spare pool, z/window
    /// revision mirrors, presenter timing — behind its own tiny mutex so the
    /// presenter never locks `WinApiState` per frame (ADR-0003).
    pub(crate) channel: Arc<PresentChannel>,
    /// Optional wake callback for the host presenter.
    pub wake: Option<WakeCallback>,
    /// 0RGB background color per published HWND — the owning window's
    /// class-brush color, recorded by the erase machinery so the presenter
    /// can clear its surface with it (see [`SurfaceFrame::background_color`]).
    /// Absent HWNDs default to [`DEFAULT_BACKGROUND_COLOR`].
    pub(crate) background_colors: foldhash::HashMap<crate::handles::Hwnd, u32>,
    /// Optional host MessageBox bridge, registered by the GUI presenter.
    ///
    /// When set, the `MessageBoxA/W` handlers call it with
    /// `(caption, text, mb_type)` and return its Win32 id (IDOK/IDCANCEL/
    /// IDYES/IDNO) to the guest. The bridge runs on the guest thread and
    /// blocks until the host alert is dismissed — correct MessageBox
    /// semantics. When unset (headless runs, `trace`) the handlers keep the
    /// console-echo + IDOK fallback so no guest ever hangs. Mirrors `wake`:
    /// the host stores the callback here and the winapi layer invokes it.
    pub message_box_bridge: Option<MessageBoxBridge>,
    /// Optional host alert for `TaskDialogIndirect`; without one the guest's
    /// own `comctl32` builds the dialog.
    pub task_dialog_bridge: Option<TaskDialogBridge>,
    /// Optional host context menu; without one no menu opens.
    pub popup_menu_bridge: Option<PopupMenuBridge>,
    /// Optional host open/save file-panel bridge, registered by the GUI
    /// presenter via `GuestHandle::set_file_dialog_bridge`.
    ///
    /// When set, the `comdlg32` file-dialog handlers hand it the parsed
    /// `OPENFILENAME` (initial directory, default name, filters, multi-select)
    /// and write its pick back into the guest struct. The bridge runs on the
    /// guest thread and blocks until the native panel is dismissed. When unset
    /// (headless runs, `trace`, a plain `run`) the handlers answer "cancelled"
    /// — FALSE with `CommDlgExtendedError() == 0` — so no guest ever hangs on a
    /// missing host panel.
    pub file_dialog_bridge: Option<FileDialogBridge>,
    /// Signal for headless mode.
    pub(crate) record: Option<Box<SurfaceFrame>>,
    /// B9: number of published frames (frame timing enabled only).
    pub frames_published: u64,
    /// Number of zero-copy hand-backs of the published buffer in
    /// `ensure_surface` (`Arc::try_unwrap` succeeded — the host was not
    /// holding the previous frame's Arc).
    pub hand_back_unwrap: u64,
    /// Number of clone-fallback hand-backs in `ensure_surface` (the host
    /// still held the previous frame's Arc, so the buffer had to be copied).
    pub hand_back_clone: u64,
    /// Hand-backs by a full-surface painter that took a fresh allocation
    /// instead of copying the previous frame into the paint base. Counts the
    /// copies `ensure_surface_for_full_repaint` avoided when no spare was free.
    pub hand_back_full_repaint: u64,
    /// B9: accumulated publish wall time (ns).
    pub publish_ns: u128,
    /// B9: duration of the most recent publish (ns).
    pub publish_ns_last: u128,
    /// B9: accumulated BitBlt mask-copy wall time (ns).
    pub blit_copy_ns: u128,
    /// B9: duration of the most recent mask copy (ns).
    pub blit_copy_ns_last: u128,
    /// Spare buffers moved here from the docs: the pool lives in the
    /// [`PresentChannel`] now (the presenter recycles into it without the big
    /// lock); the guest side consumes it in [`Self::ensure_surface`].
    /// B3.6: HWNDs with deferred (coalesced) publishes pending since the last
    /// drain. Handlers call [`Self::publish_deferred`] instead of
    /// [`Self::publish`]; the runtime drains the set once per repaint cycle at
    /// the empty-queue idle boundary (WaitingForMessage), so one WM_PAINT
    /// cycle (BitBlt + control paints + captions) emits a single frame with
    /// the union dirty region instead of one vsync-blocked present per paint
    /// call. The set is deduplicated — the surface's `dirty` accumulator
    /// already unions every write, and the pixel buffer stays in the surface
    /// until the drain, so the published frame is byte-identical to the
    /// per-call publishes it replaces.
    pub(crate) pending_publishes: foldhash::HashSet<crate::handles::Hwnd>,
    /// Monotonic fingerprint of the guest's top-level window SET: bumped on
    /// every create/destroy of a parentless window (see
    /// [`Self::register_top_level`] / [`Self::unregister_top_level`]).
    ///
    /// The host presenter's Frame handler reconciles its winit window
    /// registry ONLY when this revision changes (the reconcile-on-change
    /// latch) — an idle repaint of an unchanged window set skips the
    /// enumerate+diff entirely. The guest-side window records stay the
    /// source of truth; this counter is a cheap change detector, monotonic
    /// and never reused. Read via `GuestHandle::windows_rev`.
    pub windows_rev: u64,
    /// Top-level guest window handles in back-to-front z-order: index 0 is
    /// the backmost window, the last element the topmost. Starts as the
    /// guest creation order ([`Self::register_top_level`] stacks each new
    /// top-level on top); `SetWindowPos` HWND_TOP / HWND_BOTTOM reorder it
    /// via [`Self::z_order_to_top`] / [`Self::z_order_to_bottom`].
    ///
    /// The host presenter mirrors this ordering into its NSWindows when
    /// [`Self::z_rev`] changes. Read via `GuestHandle::top_level_z_order`.
    pub z_order: Vec<crate::handles::Hwnd>,
    /// Monotonic fingerprint of the guest's top-level z-order: bumped on
    /// every create/destroy of a parentless window AND every `SetWindowPos`
    /// HWND_TOP/HWND_BOTTOM z-change. Read via `GuestHandle::z_rev`.
    pub z_rev: u64,
    /// Revision latch for the pull-based repaint: content revisions per
    /// top-level vs what was last published, diffed by
    /// [`Self::reconcile_and_publish`] at the idle boundary.
    pub(crate) revisions: WindowRevisions,
}

impl std::fmt::Debug for PresentState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PresentState")
            .field("surface_count", &self.surfaces.len())
            .field("published_count", &self.published.len())
            .field("background_color_count", &self.background_colors.len())
            .field("generation", &self.generation)
            .field("wake_is_set", &self.wake.is_some())
            .field(
                "message_box_bridge_is_set",
                &self.message_box_bridge.is_some(),
            )
            .field(
                "task_dialog_bridge_is_set",
                &self.task_dialog_bridge.is_some(),
            )
            .field(
                "file_dialog_bridge_is_set",
                &self.file_dialog_bridge.is_some(),
            )
            .field("record_is_set", &self.record.is_some())
            .field("frames_published", &self.frames_published)
            .field("hand_back_unwrap", &self.hand_back_unwrap)
            .field("hand_back_clone", &self.hand_back_clone)
            .field("publish_ns", &self.publish_ns)
            .field("publish_ns_last", &self.publish_ns_last)
            .field("blit_copy_ns", &self.blit_copy_ns)
            .field("blit_copy_ns_last", &self.blit_copy_ns_last)
            .field("pending_publishes", &self.pending_publishes.len())
            .field("windows_rev", &self.windows_rev)
            .field("z_order_count", &self.z_order.len())
            .field("z_rev", &self.z_rev)
            .field("content_rev_count", &self.revisions.content_rev.len())
            .field(
                "last_published_rev_count",
                &self.revisions.last_published_rev.len(),
            )
            .finish()
    }
}

impl PresentState {
    /// Create a new, empty `PresentState` with its own [`PresentChannel`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            surfaces: foldhash::HashMap::new(),
            published: foldhash::HashMap::new(),
            generation: 0,
            channel: Arc::new(PresentChannel::new()),
            wake: None,
            background_colors: foldhash::HashMap::new(),
            message_box_bridge: None,
            task_dialog_bridge: None,
            popup_menu_bridge: None,
            file_dialog_bridge: None,
            record: None,
            frames_published: 0,
            hand_back_unwrap: 0,
            hand_back_clone: 0,
            hand_back_full_repaint: 0,
            publish_ns: 0,
            publish_ns_last: 0,
            blit_copy_ns: 0,
            blit_copy_ns_last: 0,
            pending_publishes: foldhash::HashSet::new(),
            windows_rev: 0,
            z_order: Vec::new(),
            z_rev: 0,
            revisions: WindowRevisions {
                content_rev: foldhash::HashMap::new(),
                last_published_rev: foldhash::HashMap::new(),
            },
        }
    }

    /// The host-presenter channel Arc — `RuntimeSession::guest_handle` clones
    /// this once so presenter-side frame reads bypass the big lock entirely.
    #[must_use]
    pub fn channel_arc(&self) -> Arc<PresentChannel> {
        Arc::clone(&self.channel)
    }

    /// Accumulated host-present wall time (ns) — lives in the channel (the
    /// winit thread writes it without the big lock).
    #[must_use]
    pub fn channel_present_ns(&self) -> u128 {
        self.channel.present_ns()
    }

    /// The most recent host-present duration (ns), from the channel.
    #[must_use]
    pub fn channel_present_ns_last(&self) -> u128 {
        self.channel.present_ns_last()
    }

    /// Ensure a surface exists for `hwnd` with the given dimensions.
    /// Resizes or reallocates if dimensions changed; never shrinks.
    ///
    /// The buffer is row-major at `stride = surface_stride(width)` — the
    /// logical width, since ADR-0001's 64-px pitch padding was retired (it
    /// existed for a `write_texture` pitch alignment that turns out not to be
    /// required). Every row-major writer must index `row * stride + x`.
    pub fn ensure_surface(&mut self, hwnd: crate::handles::Hwnd, width: u32, height: u32) {
        self.ensure_surface_inner(hwnd, width, height, false);
    }

    /// [`Self::ensure_surface`] for a painter that is about to overwrite **every**
    /// logical pixel (a D3D9 or GL present that blits or stretches the whole
    /// frame into the surface).
    ///
    /// The hand-back below normally copies the just-published frame into the
    /// next paint base so a composite keeps accumulating across publishes. A
    /// full-surface painter replaces that base wholesale, so the copy is pure
    /// waste: at 1080p it is a 8.3 MB memcpy per frame, and it is on every
    /// frame rather than occasionally — the channel pins a clone of every
    /// published frame, so `Arc::try_unwrap` in the hand-back can never
    /// succeed. This variant takes the destination allocation (spare, or a
    /// fresh one) and skips the copy.
    ///
    /// A partial painter must keep using [`Self::ensure_surface`]: it reads the
    /// base it does not write.
    pub fn ensure_surface_for_full_repaint(
        &mut self,
        hwnd: crate::handles::Hwnd,
        width: u32,
        height: u32,
    ) {
        self.ensure_surface_inner(hwnd, width, height, true);
    }

    fn ensure_surface_inner(
        &mut self,
        hwnd: crate::handles::Hwnd,
        width: u32,
        height: u32,
        full_repaint: bool,
    ) {
        let stride = surface_stride(width);
        let pixel_count = usize::try_from(stride.checked_mul(height).unwrap_or(0)).unwrap_or(0);
        // B1 double-buffer hand-back: a prior publish moved the painted buffer
        // into the published Arc, leaving the surface empty. Hand the buffer
        // back as the next paint base so the composite keeps accumulating
        // across publishes — zero-copy (`Arc::try_unwrap`) when the host is
        // not holding the previous frame, a clone otherwise. This is what
        // keeps gui_blit's multi-publish paint cycle (parent BitBlt → child
        // control paints, each publishing) byte-identical.
        //
        // Lock serialization: this runs on the guest thread while it holds the
        // `WinApiState` lock (paint handlers call `ensure_surface`), and the
        // presenter's `take_frame` takes the SAME lock — the remove below and a
        // presenter take can never interleave. The remove does open a window
        // where a take sees no entry for `hwnd` (between here and the next
        // `publish`): it returns `None` and the presenter skips — correct,
        // because the old content is being replaced — and `publish` re-adds
        // its entry BEFORE firing the wake, so a take after a publish always
        // sees the fresh frame and no frame is lost.
        //
        // Refcount math for the zero-copy path: the published Arc sits at
        // refcount 1 when no `record` slot shares it and neither the
        // presenter's take nor the app's `last_presented_pixels` keep-alive
        // pins THIS frame's Arc (the keep-alive pins the last frame the
        // presenter actually presented, which may be one or more publishes
        // behind). `try_unwrap` then moves the Vec out with no copy.
        if let Some(surface) = self.surfaces.get_mut(&hwnd)
            && surface.pixels.is_empty()
            && let Some(frame) = self.published.remove(&hwnd)
        {
            // Zero-copy when the host is not holding the previous frame; clone
            // otherwise (the host only briefly holds it). The clone is
            // deliberate, not a missed zero-copy opportunity: the surface
            // buffer must carry the previous frame's pixels so the composite
            // keeps accumulating across publishes (see the struct doc on
            // `WindowSurface::pixels`), and allocating a fresh zeroed buffer
            // here would blank that base on the next paint. `dirty` is left
            // untouched: writes between this publish and the hand-back must
            // keep accumulating for the next region computation.
            surface.pixels = match Arc::try_unwrap(frame.pixels) {
                Ok(pixels) => {
                    self.hand_back_unwrap = self.hand_back_unwrap.saturating_add(1);
                    pixels
                }
                Err(shared) => {
                    // The paint base must carry the JUST-published frame's
                    // pixels. A recycled spare's CONTENT is one publish stale
                    // (it is the channel slot displaced by this publish), so
                    // the spare is only the DESTINATION allocation — the
                    // current frame is copied into it (zero-alloc, one copy).
                    // No spare → count a real clone.
                    //
                    // `full_repaint` drops the copy: the caller is about to
                    // replace every pixel, so which pixels the base holds is
                    // irrelevant. The allocation still comes from the spare
                    // pool, so this stays zero-alloc.
                    if let Some(mut spare) = self.channel.take_spare(hwnd) {
                        spare.resize(pixel_count, 0);
                        if !full_repaint {
                            let src = &shared[..];
                            if let Some(dst) = spare.get_mut(0..src.len().min(pixel_count)) {
                                dst.copy_from_slice(&src[..dst.len()]);
                            }
                        }
                        spare
                    } else if full_repaint {
                        self.hand_back_full_repaint = self.hand_back_full_repaint.saturating_add(1);
                        vec![0u32; pixel_count]
                    } else {
                        self.hand_back_clone = self.hand_back_clone.saturating_add(1);
                        if pixel_count < 1024 * 1024 {
                            shared.to_vec()
                        } else {
                            vec![0u32; pixel_count]
                        }
                    }
                }
            };
        }
        let entry = self.surfaces.entry(hwnd).or_insert_with(|| WindowSurface {
            width,
            stride,
            height,
            // Zero-initialized: the only safe way to size a fresh Vec, and a
            // new surface has no previous frame to hand back. The F2
            // erase-before-clear machinery repaints it before the first
            // publish, so the zeros never reach the host.
            pixels: vec![0u32; pixel_count],
            // A new surface's content is unknown — the whole frame uploads.
            dirty: None,
        });
        // If dimensions changed, reallocate; grow when the buffer is too small
        // (matches the pre-B1 semantics — the recycled buffer may carry the
        // previous frame's size after a resize).
        if entry.width != width || entry.height != height || entry.stride != stride {
            // The surface size changed — the old row-major buffer no longer
            // maps onto the new dimensions, but REUSING it (resize in place,
            // zeroing only the new tail) is safe: the F2 erase-before-clear
            // machinery repaints the whole window before the next publish
            // (resize paths set ERASE_BACKGROUND), so the stale head can never
            // reach the host. A fresh zeroed realloc (`vec![0u32; needed]`)
            // would memset the whole buffer for content that is erased anyway —
            // wasted work, and the no-black invariant was never protected by it
            // (both zeroed and stale heads are garbage that the erase covers).
            entry.width = width;
            entry.stride = stride;
            entry.height = height;
            entry.pixels.resize(pixel_count, 0);
            // Content is unknown at the new mapping — full upload.
            entry.dirty = None;
        } else if entry.pixels.len() < pixel_count {
            // Same dimensions but the buffer is too small (length normally
            // tracks width*height); grow zeroed — the new tail is unknown.
            entry.pixels.resize(pixel_count, 0);
            entry.dirty = None;
        }
    }

    /// Record the 0RGB background color of `hwnd`'s surface — the owning
    /// window's class-brush color, resolved by the erase machinery.
    ///
    /// The next published frame for `hwnd` carries it (see
    /// [`SurfaceFrame::background_color`]); the host presenter clears its
    /// surface with it so regions the frame does not cover never read black.
    pub(crate) fn set_background_color(&mut self, hwnd: crate::handles::Hwnd, color: u32) {
        self.background_colors.insert(hwnd, color);
    }

    /// Union `rect` (in surface coordinates, already clipped to the surface)
    /// into the surface's dirty accumulator — the region the next publish
    /// reports as changed. A rect outside the surface or a degenerate one is a
    /// no-op. `None` (full surface) stays `None`: a full repaint can never be
    /// narrowed by a later partial write.
    ///
    /// Called by every write primitive that reaches [`PresentState`]: the
    /// fill paths (`fill_rect_surface`), the BitBlt SRCCOPY row copy, and the
    /// window-DC text band (all in `gdi32`). The control-text glyphs are
    /// covered by the control's full-face fill, and the D3D9 Present handler
    /// writes the whole surface without marking — `publish` conservatively
    /// treats that as full.
    pub(crate) fn mark_dirty(&mut self, hwnd: crate::handles::Hwnd, rect: IRect) {
        let Some(surface) = self.surfaces.get_mut(&hwnd) else {
            return;
        };
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return;
        }
        match &mut surface.dirty {
            None => {}
            Some(acc) => {
                if acc.right <= acc.left || acc.bottom <= acc.top {
                    // The accumulator is the post-publish "nothing" state
                    // (`IRect::empty()` is (0,0,0,0), NOT a union identity —
                    // blending its zero origin into the write would widen the
                    // region to the surface's top-left). Start from the write.
                    *acc = rect;
                } else {
                    *acc = union_rect(*acc, rect);
                }
            }
        }
    }

    /// Publish the current surface for `hwnd` as a snapshot.
    ///
    /// This is the immediate-publish escape hatch (`publish_now`): it moves
    /// the surface buffer into the published Arc right away and fires the wake
    /// callback synchronously. Paint handlers should prefer
    /// [`Self::publish_deferred`] so the runtime emits at most one frame per
    /// repaint cycle via [`Self::drain_pending_publishes`]; keep this
    /// immediate path only where a frame must reach the host before the
    /// dispatch ends (the D3D9 Present handler uses it directly).
    pub fn publish(&mut self, hwnd: crate::handles::Hwnd) {
        let timing = frame_timing_enabled();
        let t0 = timing.then(Instant::now);
        let Some(surface) = self.surfaces.get_mut(&hwnd) else {
            return;
        };
        if surface.pixels.is_empty() || surface.width == 0 || surface.height == 0 {
            return;
        }
        // The presenter clears its surface with the owning window's
        // background color; the erase machinery records it per HWND, and the
        // default is COLOR_WINDOW-white.
        let background_color = self
            .background_colors
            .get(&hwnd)
            .copied()
            .unwrap_or(DEFAULT_BACKGROUND_COLOR);
        let (width, stride, height, pixels) = {
            // B1: publish WITHOUT a pixel clone — a pointer move of the painted
            // buffer into the Arc (no 4 MB copy under the WinAPI mutex). The
            // buffer returns to the surface on the next paint via
            // `ensure_surface`'s hand-back, preserving accumulation.
            let pixels: Arc<Vec<u32>> = Arc::from(std::mem::take(&mut surface.pixels));
            (surface.width, surface.stride, surface.height, pixels)
        };
        // Snapshot the dirty accumulator as the frame's region hint, then
        // reset it for the next cycle. A degenerate (empty) rect means
        // "nothing recorded this cycle" — emitted as full: a direct
        // full-surface writer (the D3D9 Present handler) writes the whole
        // surface without marking partial rects, so "nothing recorded" cannot
        // be distinguished from "everything changed". The hint never under-
        // reports, which is the only direction that corrupts the GPU staging.
        // A rect covering the whole surface is normalized to `None` (full) so
        // the presenter keeps its zero-copy full-frame upload instead of
        // packing a full-size region.
        let surface_w = i32::try_from(surface.width).unwrap_or(0);
        let surface_h = i32::try_from(surface.height).unwrap_or(0);
        let region = match surface.dirty {
            None => None,
            Some(rect)
                if rect.right > rect.left
                    && rect.bottom > rect.top
                    && (rect.left > 0
                        || rect.top > 0
                        || rect.right < surface_w
                        || rect.bottom < surface_h) =>
            {
                Some(rect)
            }
            Some(_) => None,
        };
        surface.dirty = Some(IRect::empty());
        if let Some(t0) = t0 {
            let ns = t0.elapsed().as_nanos();
            self.publish_ns = self.publish_ns.saturating_add(ns);
            self.publish_ns_last = ns;
            self.frames_published = self.frames_published.saturating_add(1);
        }
        self.generation = self.generation.wrapping_add(1);
        // Sampled content probe: what is actually leaving the guest side?
        // Every 32nd publish logs three pixels (top-left, centre,
        // bottom-right) of the published frame.
        if self.generation.is_multiple_of(32) {
            let w = usize::try_from(width).unwrap_or(1).max(1);
            let stride_pixels = usize::try_from(stride).unwrap_or(w).max(w);
            let h = usize::try_from(height).unwrap_or(1).max(1);
            let px = |x: usize, y: usize| -> u32 {
                pixels
                    .get(y.wrapping_mul(stride_pixels).wrapping_add(x))
                    .copied()
                    .unwrap_or(0xDEAD_BEEF)
            };
            tracing::debug!(
                target: "wie_gdi",
                tl = format_args!("0x{:08x}", px(0, 0)),
                mid = format_args!("0x{:08x}", px(w / 2, h / 2)),
                br = format_args!("0x{:08x}", px(w - 1, h - 1)),
                "publish pixels"
            );
        }
        tracing::debug!(
            target: "wiegui",
            hwnd = hwnd.as_u64(),
            width,
            height,
            generation = self.generation,
            elapsed_us = match t0 {
                Some(t) => u64::try_from(t.elapsed().as_micros()).unwrap_or(u64::MAX),
                None => 0,
            },
            "frame published"
        );
        let frame = SurfaceFrame {
            width,
            stride,
            height,
            pixels,
            background_color,
            generation: self.generation,
            region,
            gpu: None,
            clipped: false,
        };
        self.emit_frame(hwnd, frame);
    }

    /// Publish a frame whose pixels live in a GPU render target.
    ///
    /// The GPU counterpart of [`Self::publish`]: the frame carries the texture
    /// and an EMPTY pixel buffer, and everything else — the generation, the
    /// record slot, the channel mirror, the wake gate, the window's background
    /// colour — is the same path, which is what keeps the presenter's
    /// per-window skip, the capture hash and the readback consumers working
    /// unchanged. The renderer's resolution is the frame's, so the presenter
    /// nearest-scales it into the window exactly as it does a CPU frame that
    /// was stretched into the surface.
    ///
    /// Called from the D3D9 `Present` handler under `WIE_D3D9=gpu`; a GPU-class
    /// renderer that never presents publishes nothing, the same as a CPU one.
    pub(crate) fn publish_gpu_frame(
        &mut self,
        hwnd: crate::handles::Hwnd,
        target: Arc<crate::gpu::RenderTarget>,
    ) {
        let background_color = self
            .background_colors
            .get(&hwnd)
            .copied()
            .unwrap_or(DEFAULT_BACKGROUND_COLOR);
        self.generation = self.generation.wrapping_add(1);
        tracing::debug!(
            target: "wiegui",
            hwnd = hwnd.as_u64(),
            width = target.width(),
            height = target.height(),
            generation = self.generation,
            "gpu frame published"
        );
        let frame = SurfaceFrame {
            width: target.width(),
            stride: target.width(),
            height: target.height(),
            pixels: Arc::new(Vec::new()),
            background_color,
            generation: self.generation,
            region: None,
            gpu: Some(target),
            clipped: false,
        };
        self.emit_frame(hwnd, frame);
    }

    /// Hand `frame` to every consumer of a published frame: the record slot,
    /// the published map (the zero-copy hand-back source) and the host channel,
    /// then fire the wake when the gate allows it. Shared by the CPU and GPU
    /// publish paths so the two can never diverge on wake semantics.
    fn emit_frame(&mut self, hwnd: crate::handles::Hwnd, frame: SurfaceFrame) {
        if let Some(record) = self.record.as_mut() {
            // The record slot holds the most recent frame only and is
            // overwritten on every publish; it is never mutated or read by the
            // host in a way that needs a private copy, so share the published
            // Arc instead of cloning up to 4 MB per recorded frame. The
            // `ensure_surface` hand-back below will see the shared Arc and
            // clone once for the next paint base — one copy per cycle either
            // way, but no extra allocation + memcpy here.
            **record = frame.clone();
        }
        // The channel mirror shares the pixels Arc (a refcount bump, never a
        // pixel copy): the host takes from the channel without the big lock.
        let channel_frame = frame.clone();
        let old = self.published.insert(hwnd, frame);
        // Reclaim the previous published buffer if the host has released it —
        // a spare for the next `ensure_surface` so the hand-back never clones.
        // A GPU frame's buffer is empty, so `try_unwrap` takes the (empty) Vec
        // and the spare pool sees a zero-length buffer, which `ensure_surface`
        // resizes on first use.
        if let Some(old_frame) = old
            && let Ok(reclaimed_pixels) = Arc::try_unwrap(old_frame.pixels)
            && !reclaimed_pixels.is_empty()
        {
            self.channel.store_spare(hwnd, reclaimed_pixels);
        }
        if self.channel.is_covered(hwnd) || peer_windows::publish(hwnd, &channel_frame) {
            return;
        }
        // Mirror the frame into the host channel (latest-wins slot) and decide
        // the wake. The gate fires only when the host has taken this
        // window's previous frame (a redraw in flight takes the latest slot
        // anyway); the displaced channel slot's buffer is reclaimed as a
        // spare when nothing holds it. The published insert above happens
        // BEFORE this wake — a presenter taking on the wake always sees the
        // fresh frame.
        let (old_slot, should_wake) = self.channel.publish_frame(hwnd, channel_frame);
        if let Some(old_slot) = old_slot
            && let Ok(reclaimed_pixels) = Arc::try_unwrap(old_slot.pixels)
            && !reclaimed_pixels.is_empty()
        {
            self.channel.store_spare(hwnd, reclaimed_pixels);
        }
        if should_wake && let Some(wake) = &self.wake {
            wake();
        }
    }

    /// Blit a whole 0RGB frame into `hwnd`'s surface and publish it — the
    /// shared tail of the D3D9 `Present` and `wglSwapBuffers` frame paths.
    ///
    /// A frame sized exactly like the ensured surface copies row-major (one
    /// `copy_from_slice` when the pitch matches, per-row otherwise — the
    /// surface pitch is 64-padded, the source frame is not); anything else is
    /// nearest-neighbour stretched to the surface dimensions. No allocation:
    /// pixels go straight into the retained surface buffer (Q9/C: pooled
    /// WindowSurface slice as render target — no intermediate `Vec<u32>`
    /// copy; stretch writes directly into the pooled slice when sizes
    /// differ).
    pub(crate) fn blit_frame(
        &mut self,
        hwnd: crate::handles::Hwnd,
        frame: &[u32],
        frame_width: u32,
        frame_height: u32,
    ) {
        if let Some(surface) = self.surfaces.get_mut(&hwnd) {
            publish_tail::blit_frame_into(
                &mut surface.pixels,
                surface.stride,
                surface.width,
                surface.height,
                frame,
                frame_width,
                frame_height,
            );
        }
        self.publish(hwnd);
    }

    /// Request a host-side registry sync without publishing a frame.
    ///
    /// The host reconciles its window registry on every publish wake; a guest
    /// `DestroyWindow` of a top-level window emits no frame, so the stale
    /// winit window would linger until some unrelated repaint. This fires the
    /// same stored wake the publish path uses, so the event-loop thread
    /// re-runs the Frame diff and drops the dead window (L3 wake-on-destroy).
    pub fn request_host_sync(&mut self) {
        if let Some(wake) = &self.wake {
            wake();
        }
    }

    /// A top-level window was shown or hidden: have the host look at the whole
    /// window set again.
    pub(crate) fn top_level_visibility_changed(&mut self) {
        self.windows_rev = self.windows_rev.wrapping_add(1);
        self.sync_channel_z();
        self.request_host_sync();
    }

    /// Bump the top-level content revision for `hwnd` and wake the presenter —
    /// the push half of the pull-based repaint latch.
    ///
    /// Every visible-state mutation routes through here (the control
    /// invalidation seams, the SetWindowText/WM_SETTEXT handlers, the
    /// font/show-window paths): the mutation marks its dirty region exactly as
    /// before, and this records that the window's content CHANGED since the
    /// last publish. The idle loop's [`Self::reconcile_and_publish`] then
    /// republishes any top-level whose revision advanced, so a visible change
    /// can never silently fail to reach the host (the stale-surface class of
    /// repaint bugs).
    ///
    /// Children resolve to their top-level ancestor — the surface that
    /// actually composites them, so a control's mutation marks the frame the
    /// host presents. Unknown windows and the legacy fake window resolve to
    /// nothing and are silently ignored: they have no surface to publish. The
    /// wake fires the same stored callback the publish path fires
    /// (`request_host_sync`'s idempotent pattern); a headless run with no wake
    /// is a silent no-op.
    pub fn request_paint(state: &mut WinApiState, hwnd: u64) {
        let Some(top) = crate::gdi32::resolve_window_ancestor(state, hwnd) else {
            return;
        };
        let present = state.present();
        let before = present.revisions.content_rev.get(&top.hwnd).copied();
        let after = ContentRev(before.map_or(0, |r| r.0).wrapping_add(1));
        assert_mutation_bumped_rev(before, after);
        present.revisions.content_rev.insert(top.hwnd, after);
        if let Some(wake) = &present.wake {
            wake();
        }
    }

    /// Sync the z-order / revision mirrors into the host channel. Call after
    /// every mutation of `z_order`, `z_rev`, or `windows_rev` — the channel
    /// clone is what the presenter actually reads.
    fn sync_channel_z(&self) {
        self.channel
            .sync_z(self.z_rev, &self.z_order, self.windows_rev);
    }

    /// Mark `hwnd` GPU-class: the guest bound a D3D9 device or a current WGL
    /// context to it.
    ///
    /// This is the signal the host presenter selects on — a window with a GPU
    /// client is the one whose frames a GPU presenter should carry. The mark
    /// itself changes nothing about the CPU frame path (the device and GL
    /// renderers still rasterize as they did); it only travels to the host
    /// through the [`PresentChannel`] mirror, so the presenter can read it
    /// without the big lock. Called by `d3d9::handle_create_device` and
    /// `opengl32_wgl::handle_wgl_make_current`.
    pub fn mark_gpu_class(&mut self, hwnd: crate::handles::Hwnd) {
        self.channel.mark_gpu_class(hwnd);
    }

    /// Register a newly created top-level window at the TOP of the z-order.
    ///
    /// Bumps BOTH revisions: the window-set revision (the presenter
    /// reconciles its host window registry on this create) and the z-order
    /// revision (a new topmost window re-stacks the whole set). The guest
    /// `CreateWindowExA/W` handlers call this for `parent_handle == 0`
    /// windows only — children composite into their parent's surface and
    /// have no host window.
    pub fn register_top_level(&mut self, hwnd: crate::handles::Hwnd) {
        self.z_order.push(hwnd);
        self.z_rev = self.z_rev.wrapping_add(1);
        self.windows_rev = self.windows_rev.wrapping_add(1);
        self.sync_channel_z();
    }

    /// Unregister a destroyed top-level window.
    ///
    /// Always bumps the window-set revision (the presenter drops the stale
    /// host window); the z-order revision bumps only when the window was
    /// actually tracked. The guest `DestroyWindow` handler calls this for
    /// parentless windows at the same site it wakes the presenter.
    pub fn unregister_top_level(&mut self, hwnd: crate::handles::Hwnd) {
        let old_len = self.z_order.len();
        self.z_order.retain(|h| *h != hwnd);
        if self.z_order.len() != old_len {
            self.z_rev = self.z_rev.wrapping_add(1);
        }
        self.windows_rev = self.windows_rev.wrapping_add(1);
        // Drop the revision bookkeeping with the window: a destroyed top-level
        // must not stay stale (an idle reconcile would republish its ghost
        // surface) or leak its entries.
        self.revisions.content_rev.remove(&hwnd);
        self.revisions.last_published_rev.remove(&hwnd);
        // The GPU-class mark belongs to the window's lifetime: a destroyed
        // handle must not keep presenting on the GPU path.
        self.channel.clear_gpu_class(hwnd);
        self.sync_channel_z();
    }

    /// Let go of the pictures of a window that is gone. A handle never comes
    /// back, so they would stay for the life of the process, some megabytes for
    /// each menu or dialog.
    pub(crate) fn forget_window(&mut self, hwnd: crate::handles::Hwnd) {
        self.surfaces.remove(&hwnd);
        self.published.remove(&hwnd);
        self.background_colors.remove(&hwnd);
        self.pending_publishes.remove(&hwnd);
        let mut inner = self.channel.lock_inner();
        inner.latest.remove(&hwnd);
        inner.spare_buffers.remove(&hwnd);
        inner.covered.remove(&hwnd);
    }

    /// Move `hwnd` to the TOP of the z-order (`SetWindowPos` HWND_TOP).
    ///
    /// Returns whether the order changed — a window already on top (or not
    /// tracked at all) is a no-op that must NOT bump [`Self::z_rev`] (a
    /// spurious bump would re-trigger the host reorder for no change).
    pub fn z_order_to_top(&mut self, hwnd: crate::handles::Hwnd) -> bool {
        if self.z_order.last() == Some(&hwnd) {
            return false;
        }
        let Some(pos) = self.z_order.iter().position(|h| *h == hwnd) else {
            return false;
        };
        self.z_order.remove(pos);
        self.z_order.push(hwnd);
        self.z_rev = self.z_rev.wrapping_add(1);
        self.sync_channel_z();
        true
    }

    /// Move `hwnd` to the BOTTOM of the z-order (`SetWindowPos` HWND_BOTTOM).
    ///
    /// Returns whether the order changed (see [`Self::z_order_to_top`]).
    pub fn z_order_to_bottom(&mut self, hwnd: crate::handles::Hwnd) -> bool {
        if self.z_order.first() == Some(&hwnd) {
            return false;
        }
        let Some(pos) = self.z_order.iter().position(|h| *h == hwnd) else {
            return false;
        };
        self.z_order.remove(pos);
        self.z_order.insert(0, hwnd);
        self.z_rev = self.z_rev.wrapping_add(1);
        self.sync_channel_z();
        true
    }

    /// B9: record one BitBlt mask-copy (`mask_bgra_to_0rgb`) duration (ns).
    pub fn record_blit_copy(&mut self, ns: u128) {
        self.blit_copy_ns = self.blit_copy_ns.saturating_add(ns);
        self.blit_copy_ns_last = ns;
    }

    /// B9: record one host present (upload + present) duration (ns).
    ///
    /// Written by the host presenter through the channel — no big lock.
    pub fn record_present(&mut self, ns: u128) {
        self.channel.record_present(ns);
    }

    /// B3.6: defer a publish for `hwnd` to the next
    /// [`Self::drain_pending_publishes`] (one frame per repaint cycle).
    ///
    /// The surface keeps its pixel buffer and the `dirty` accumulator keeps
    /// unioning writes until the drain, so a WM_PAINT cycle that paints in
    /// several calls (BitBlt, window-DC text, child control paints) publishes
    /// exactly once, with the union region and the fully-painted surface. The
    /// HWND is deduplicated — repeated calls in one cycle are a no-op.
    pub fn publish_deferred(&mut self, hwnd: crate::handles::Hwnd) {
        self.pending_publishes.insert(hwnd);
    }

    /// B3.6: publish every HWND that deferred a frame since the last drain.
    ///
    /// Each pending HWND is published once, in insertion order; the dirty
    /// accumulator carries the union of every write since the last publish, so
    /// the emitted region is correct. Returns how many frames were published.
    pub fn drain_pending_publishes(&mut self) -> usize {
        let pending: Vec<crate::handles::Hwnd> = self.pending_publishes.drain().collect();
        for hwnd in &pending {
            self.publish(*hwnd);
        }
        pending.len()
    }

    /// Publish every top-level whose content revision advanced past its last
    /// published revision — the pull half of the repaint latch.
    ///
    /// Runs at the empty-queue idle boundary immediately after
    /// [`Self::drain_pending_publishes`]. A mutation that already painted and
    /// deferred a frame is a no-op here (the drain's publish moved the surface
    /// buffer into the Arc, so [`Self::publish`] early-returns on the empty
    /// buffer); a mutation whose paint produced no deferred publish still
    /// republishes the surface, so the host always sees the change. Advances
    /// `last_published_rev` for every stale window, so a caught-up window is
    /// skipped until the next mutation. Returns how many windows were
    /// considered (whether or not `publish` emitted).
    pub fn reconcile_and_publish(&mut self) -> usize {
        let stale: Vec<(crate::handles::Hwnd, ContentRev)> = self
            .revisions
            .content_rev
            .iter()
            .filter_map(|(hwnd, rev)| {
                (self.revisions.last_published_rev.get(hwnd) != Some(rev)).then_some((*hwnd, *rev))
            })
            .collect();
        let count = stale.len();
        for (hwnd, rev) in stale {
            self.publish(hwnd);
            self.revisions.last_published_rev.insert(hwnd, rev);
        }
        count
    }
}

/// Debug-only invariant: [`PresentState::request_paint`] must advance the
/// content revision. A mutation that fails to bump leaves the window's
/// revision equal to its last published revision, so the idle reconcile would
/// skip it and the visible change could never reach the host — this assertion
/// catches that silently-dropped-frame class in debug builds. The release
/// twin below is a no-op so call sites stay uniform.
#[cfg(debug_assertions)]
fn assert_mutation_bumped_rev(before: Option<ContentRev>, after: ContentRev) {
    debug_assert!(
        before.is_none_or(|r| r.0 != after.0),
        "request_paint did not advance the content revision (before {before:?}, after {after:?})"
    );
}

/// Release twin of `assert_mutation_bumped_rev`: the invariant checks only in
/// debug builds.
#[cfg(not(debug_assertions))]
fn assert_mutation_bumped_rev(_before: Option<ContentRev>, _after: ContentRev) {}

impl Default for PresentState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
