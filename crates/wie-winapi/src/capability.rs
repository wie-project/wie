//! Named capability traits off [`WinApiState`] (ADR-0005).
//!
//! # Why
//!
//! [`HandlerContext`](crate::state::HandlerContext) is a real port — four
//! fields, one of them `&mut dyn CpuEngine` — but its `state` field is
//! `&mut WinApiState`, so narrowness holds only at the top: any handler that
//! holds a context can reach all eight top-level sub-states and every DLL slot.
//! The measured consequence (ADR-0005 Context) is that two clusters dominate
//! the crate's cross-boundary reach, and both are boundary errors rather than
//! necessities:
//!
//! - `kernel32` reached `ConsoleState` 70 times, though `DllId::Console` is
//!   owned by [`crate::console`].
//! - `comdlg32` reached `WindowState` 146 times for dialog plumbing — a
//!   `user32`-owned struct with 31 public fields.
//!
//! This module names those two capabilities, plus the presenter's, and
//! [`HandlerContext`](crate::state::HandlerContext) hands them out. A cluster
//! converted to a capability can no longer reach anything else: the seam is
//! the *static type of the field it holds*, not a convention.
//!
//! Stage 3 added a fourth, [`LastErrorAccess`], after stage 2 measured which
//! single member was blocking the most handlers: 138 whole-state bindings wrote
//! the process last-error alias and 33 of them did nothing else. It is the
//! template for however this continues — one capability per *state cluster*,
//! sized by measurement, added only when a cluster's reach is otherwise one
//! scalar or one verb list.
//!
//! # What a capability is not
//!
//! A trait that hands back `&mut WindowState` would be the current `&mut` with
//! a new name — the failure mode this design exists to avoid. So
//! [`WindowDialogAccess`] exposes one accessor per dialog-plumbing value, never
//! the struct, and [`PresentAccess`] exposes the presenter's verbs, never
//! [`PresentState`](crate::present::PresentState).
//!
//! [`ConsoleAccess`] is the one place a whole struct is reachable, and only
//! because after stage 1 of ADR-0005 the console *is* [`crate::console`]:
//! `DllId::Console`'s owner and its callers finally agree, and
//! [`ConsoleState`] has no other owner to cross into.
//!
//! # What is deliberately not reachable
//!
//! No capability exposes `&mut WinApiState`, and none exposes `process`,
//! `kernel`, `heap_state`, `module_state`, or `dll_states`. A cluster that
//! needs one of those is reaching past its capability — which is the point:
//! the compiler says so instead of a reviewer noticing.
//!
//! The one exception is a *scalar* inside `process`: the last-error alias,
//! which [`LastErrorAccess`] reads and writes by name. It is not a hole in the
//! rule above — the trait hands out two verbs over one `u32`, never the struct
//! — and it exists because 138 handlers reached all eight sub-states to touch
//! exactly that `u32`, 33 of them to touch nothing else.

use wie_cpu::CpuEngine;

use crate::console::ConsoleState;
use crate::gdi32::IRect;
use crate::handles::Hwnd;
use crate::present::WindowSurface;
use crate::state::WinApiState;

// ── Last error ─────────────────────────────────────────────────────────────

/// The Win32 last-error slot a handler may read and write, and nothing else.
///
/// This is the crate's most-used state touch by a wide margin: 138 of the 476
/// whole-state bindings ADR-0005 stage 2 counted wrote the last-error alias, and
/// for 33 of them that write was their *entire* reach — an eight-sub-state
/// borrow to store one `u32`. Two verbs cover every one of those sites.
///
/// # What the two verbs are, and why there are only two
///
/// The last-error value exists in three places, and the split between them is
/// load-bearing rather than incidental:
///
/// | Place | Who writes it | How a handler reaches it |
/// | --- | --- | --- |
/// | `process.last_error` (the alias) | handlers, through [`Self::set_process_last_error`] | this trait |
/// | the active thread's own slot | the dispatch boundary (`absorb_guest_last_error`) | not reachable — no handler needs it |
/// | the guest TEB page | the dispatch boundary (`publish_last_error_to_guest`) | not reachable — no handler needs it |
///
/// So [`Self::last_error`] reads the alias and
/// [`Self::set_process_last_error`] writes it, and neither touches the thread
/// slot. That is correct *because of the fold-at-boundary rule*: after every
/// handler dispatch `publish_last_error_to_guest` copies `process.last_error`
/// into the active thread's slot and then into the engine's GS-relative TEB
/// word, so a handler that stored the value in the alias has published it to
/// the guest by the time the guest runs again. A handler that also wrote the
/// thread slot would be duplicating a write the boundary makes anyway.
///
/// The runtime's thread-activation seam is the opposite case — there the alias
/// deliberately still holds the PREVIOUS thread's value, so
/// `WinApiState::set_active_last_error` writes the slot alone. That seam holds
/// `&mut WinApiState` (it is `wie-runtime`'s dispatch code, not a handler), so
/// it needs no verb here and gets none: `active_last_error`,
/// `set_active_last_error`, `publish_last_error_to_guest` and
/// `absorb_guest_last_error` stay inherent methods on `WinApiState`.
///
/// # Relationship to [`ConsoleAccess`]
///
/// `ConsoleAccess` used to declare its own `set_process_last_error`, with the
/// fold-at-boundary reasoning written out on it. That verb *is* this verb — same
/// receiver, same effect, same justification — so [`ConsoleAccess`] is now a
/// subtrait of this one and console handlers keep calling it unchanged. One
/// spelling, one doc, one implementation.
pub trait LastErrorAccess {
    /// The process last-error alias — what `GetLastError`/`WSAGetLastError`
    /// report, and the value the dispatch boundary folds into the guest's TEB.
    fn last_error(&self) -> u32;

    /// Overwrite the process last-error alias.
    ///
    /// Deliberately not `WinApiState::set_last_error`, which also overwrites the
    /// active thread's slot: the handlers that clear or set an error write the
    /// alias, and `publish_last_error_to_guest` folds it into the thread slot at
    /// the dispatch boundary. Writing both here would be the same value stored
    /// twice, and it would make the activation seam's "slot only" write
    /// indistinguishable from a handler's write.
    fn set_process_last_error(&mut self, error: u32);
}

impl LastErrorAccess for WinApiState {
    fn last_error(&self) -> u32 {
        self.process.last_error
    }

    fn set_process_last_error(&mut self, error: u32) {
        self.process.last_error = error;
    }
}

// ── Console ────────────────────────────────────────────────────────────────

/// Everything a `kernel32.dll` console handler needs, and nothing else.
///
/// Before ADR-0005 stage 1 the console cluster reached 70 `State`-relative
/// sites from `kernel32`, every one of them through `&mut WinApiState`. What it
/// actually uses is the console's own state (its `DllId` slot), the console
/// stdin buffer, the process last-error alias, and the buffered-output flush.
///
/// The stdin verbs exist because the console stdin buffer lives in
/// [`FileIoState`](crate::state::FileIoState) — a file-I/O struct — while every
/// reader of it is a console call. Naming the operations the console performs on
/// it is narrower than handing out `&mut FileIoState`, which is what the
/// unmigrated code did.
pub trait ConsoleAccess: LastErrorAccess {
    /// The console's own state. Lazily allocated on first call.
    ///
    /// This is the one whole struct a capability hands back, and it is the
    /// subject of the cluster rather than a neighbour's god object: see the
    /// module docs.
    fn console(&mut self) -> &mut ConsoleState;

    /// The console's state without allocating it.
    ///
    /// The handle→buffer resolver runs on read paths (`GetConsoleMode`,
    /// `WriteConsole`) that must not create the slot as a side effect of
    /// answering "not a console handle".
    fn console_if_loaded(&self) -> Option<&ConsoleState>;

    // `set_process_last_error` (every console failure path) is inherited from
    // the [`LastErrorAccess`] supertrait rather than re-declared: it is the same
    // verb over the same field, and one spelling of it is enough.

    /// Unconsumed bytes in the console stdin buffer.
    fn stdin_available(&self) -> usize;

    /// Refill the console stdin buffer from one host line.
    ///
    /// `Ok(false)` is host EOF, `Err(())` a read failure — the two are
    /// distinguished because `ReadConsole` reports them differently.
    fn stdin_refill(&mut self, max_line: usize) -> Result<bool, ()>;

    /// Take up to `capacity` bytes from the console stdin buffer, advancing it.
    fn stdin_take(&mut self, capacity: usize) -> Vec<u8>;

    /// Flush buffered Stream-mode console output to the host terminal.
    fn flush_console(&mut self);
}

impl ConsoleAccess for WinApiState {
    fn console(&mut self) -> &mut ConsoleState {
        WinApiState::console(self)
    }

    fn console_if_loaded(&self) -> Option<&ConsoleState> {
        self.try_console()
    }

    fn stdin_available(&self) -> usize {
        self.file_io
            .stdin_bytes
            .len()
            .saturating_sub(self.file_io.stdin_cursor)
    }

    fn stdin_refill(&mut self, max_line: usize) -> Result<bool, ()> {
        crate::console::stdin::refill_stdin_from_host(&mut self.file_io, max_line)
    }

    fn stdin_take(&mut self, capacity: usize) -> Vec<u8> {
        let io_state = &mut self.file_io;
        let cursor = io_state.stdin_cursor;
        let available = io_state.stdin_bytes.get(cursor..).unwrap_or(&[]);
        let take = available.len().min(capacity);
        let chunk: Vec<u8> = available.get(..take).unwrap_or(&[]).to_vec();
        io_state.stdin_cursor = cursor.saturating_add(take);
        chunk
    }

    fn flush_console(&mut self) {
        WinApiState::flush_console(self);
    }
}

/// A console handler's whole world: the CPU port and the console capability.
///
/// Two fields, both narrow — the same shape that makes
/// [`HandlerContext`](crate::state::HandlerContext) the crate's strongest asset,
/// minus its `&mut WinApiState`. Handlers in [`crate::console`] take this and
/// therefore cannot name window, present, heap, module, kernel, or any other
/// DLL slot, which is what ADR-0005 asks the compiler to enforce.
///
/// The fields are separate (rather than the struct implementing
/// [`ConsoleAccess`] and hiding the engine) so the existing borrow discipline
/// carries over verbatim: `cx.engine.read_rcx()?` and `cx.state.console()` are
/// disjoint borrows, so a handler reads an argument, pokes the console, and
/// writes a result in any order — exactly as it did through `ctx.engine` /
/// `ctx.state`.
pub struct ConsoleCall<'a> {
    /// CPU engine (mem_read / mem_write / register access).
    pub engine: &'a mut dyn CpuEngine,
    /// Everything this call may reach outside the CPU.
    pub state: &'a mut dyn ConsoleAccess,
}

// ── Presenter ──────────────────────────────────────────────────────────────

/// The presenter verbs a paint or frame handler needs, and nothing else.
///
/// Outside `state/` and `present/` the crate reached `PresentState` 55 times
/// (user32 20, gdi32 16, d3d9 10, opengl32_wgl 8). Every one is a
/// verb — publish this window, mark this region dirty, hand me the surface to
/// paint into — so the capability is a verb list rather than a struct.
///
/// What this does **not** yet do: `WinApiState::present()` remains `pub` and
/// still hands back `&mut PresentState`, so the fields are reachable from any
/// handler that asks for the whole state. The trait narrows the handlers that
/// take it as a `dyn` parameter; it is not a closure of the surface. There is
/// deliberately no `HandlerContext::present()` (ADR-0005's stage-1 note: every
/// present-only handler also needs the CPU port or another capability, so the
/// accessor would be dead code), which is why present narrowing happens at
/// helper signatures — see `user32::window::geom_ops::apply_z_order`.
///
/// ADR-0005's stage-2 note counts the whole-state bindings that gap leaves, per
/// cluster.
///
/// Every method takes `&mut self` even where it only reads: the presenter slot
/// is lazily allocated, so `PresentState::windows_rev()` through a `&self`
/// accessor would answer for a different (absent) slot than the one the
/// handlers see.
pub trait PresentAccess {
    /// Queue `window` for the coalesced publish the runtime drains at the idle
    /// boundary.
    fn publish_deferred(&mut self, window: Hwnd);

    /// Publish `window` immediately (one vsync-blocking present).
    fn publish(&mut self, window: Hwnd);

    /// Publish every queued window; returns how many were queued.
    fn drain_pending_publishes(&mut self) -> usize;

    /// Publish every window whose content revision moved.
    fn reconcile_and_publish(&mut self);

    /// Make sure `window` has a paint surface of at least this size.
    fn ensure_surface(&mut self, window: Hwnd, width: u32, height: u32);

    /// [`Self::ensure_surface`] for a painter that overwrites every pixel, so
    /// the previous frame is not copied into the paint base.
    fn ensure_surface_for_full_repaint(&mut self, window: Hwnd, width: u32, height: u32);

    /// The paint surface for `window`, if one was created.
    fn surface(&mut self, window: Hwnd) -> Option<&WindowSurface>;

    /// The paint surface for `window`, mutably, if one was created.
    fn surface_mut(&mut self, window: Hwnd) -> Option<&mut WindowSurface>;

    /// Union `rect` into `window`'s dirty accumulator.
    fn mark_dirty(&mut self, window: Hwnd, rect: IRect);

    /// Composite a whole frame into `window`'s surface and publish it.
    fn blit_frame(&mut self, window: Hwnd, frame: &[u32], frame_width: u32, frame_height: u32);

    /// Record how long one BitBlt mask copy took, for the frame-timing report.
    fn record_blit_copy(&mut self, nanoseconds: u128);

    /// Record the erase background colour the window's class brush implies.
    fn set_background_color(&mut self, window: Hwnd, color: u32);

    /// Ask the host presenter to repaint now.
    fn request_host_sync(&mut self);

    /// Add `window` to the top-level window set (a parentless window was
    /// created), bumping the set revision the host presenter reconciles on.
    fn register_top_level(&mut self, window: Hwnd);

    /// Drop `window` from the top-level window set (it was destroyed).
    fn unregister_top_level(&mut self, window: Hwnd);

    /// Move `window` to the top of the top-level z-order.
    fn z_order_to_top(&mut self, window: Hwnd);

    /// Move `window` to the bottom of the top-level z-order.
    fn z_order_to_bottom(&mut self, window: Hwnd);

    /// Top-level handles in back-to-front z-order.
    fn top_level_z_order(&mut self) -> &[Hwnd];

    /// Mark `window` GPU-class: the guest bound a D3D9 device or made a WGL
    /// context current on it, so the host may present this window on the GPU.
    ///
    /// Nothing the guest can observe changes — the device and GL handlers keep
    /// rasterizing on the CPU exactly as they did. The mark only travels to the
    /// host presenter (through the [`crate::present::PresentChannel`] mirror),
    /// which uses it to pick the window's present backend.
    fn mark_gpu_class(&mut self, window: Hwnd);

    /// Invoke the host presenter's wake callback, if one is registered.
    fn wake_presenter(&mut self);
}

impl PresentAccess for WinApiState {
    fn publish_deferred(&mut self, window: Hwnd) {
        self.present().publish_deferred(window);
    }

    fn publish(&mut self, window: Hwnd) {
        self.present().publish(window);
    }

    fn drain_pending_publishes(&mut self) -> usize {
        self.present().drain_pending_publishes()
    }

    fn reconcile_and_publish(&mut self) {
        self.present().reconcile_and_publish();
    }

    fn ensure_surface(&mut self, window: Hwnd, width: u32, height: u32) {
        self.present().ensure_surface(window, width, height);
    }

    fn ensure_surface_for_full_repaint(&mut self, window: Hwnd, width: u32, height: u32) {
        self.present()
            .ensure_surface_for_full_repaint(window, width, height);
    }

    fn surface(&mut self, window: Hwnd) -> Option<&WindowSurface> {
        self.present().surfaces.get(&window)
    }

    fn surface_mut(&mut self, window: Hwnd) -> Option<&mut WindowSurface> {
        self.present().surfaces.get_mut(&window)
    }

    fn mark_dirty(&mut self, window: Hwnd, rect: IRect) {
        self.present().mark_dirty(window, rect);
    }

    fn blit_frame(&mut self, window: Hwnd, frame: &[u32], frame_width: u32, frame_height: u32) {
        self.present()
            .blit_frame(window, frame, frame_width, frame_height);
    }

    fn record_blit_copy(&mut self, nanoseconds: u128) {
        self.present().record_blit_copy(nanoseconds);
    }

    fn set_background_color(&mut self, window: Hwnd, color: u32) {
        self.present().set_background_color(window, color);
    }

    fn request_host_sync(&mut self) {
        self.present().request_host_sync();
    }

    fn register_top_level(&mut self, window: Hwnd) {
        self.present().register_top_level(window);
    }

    fn unregister_top_level(&mut self, window: Hwnd) {
        self.present().unregister_top_level(window);
    }

    fn z_order_to_top(&mut self, window: Hwnd) {
        let _ = self.present().z_order_to_top(window);
    }

    fn z_order_to_bottom(&mut self, window: Hwnd) {
        let _ = self.present().z_order_to_bottom(window);
    }

    fn top_level_z_order(&mut self) -> &[Hwnd] {
        self.present().z_order.as_slice()
    }

    fn mark_gpu_class(&mut self, window: Hwnd) {
        self.present().mark_gpu_class(window);
    }

    fn wake_presenter(&mut self) {
        if let Some(wake) = self.present().wake.as_ref() {
            wake();
        }
    }
}
