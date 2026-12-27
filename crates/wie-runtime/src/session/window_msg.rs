//! Host → guest message posting on [`GuestHandle`]: the queue writes and the
//! wake signal, moved out of `window.rs` (file-size cap).
//!
//! Posting locks ONLY the dedicated message-queue mutex — never the big
//! `WinApiState` mutex the guest thread holds during API-handler execution —
//! so input events never block on guest work. The post wakes the thread that
//! owns the window.

use super::window::GuestHandle;

impl GuestHandle {
    /// Post a message to the guest message queue.
    ///
    /// Locks ONLY the dedicated queue mutex, so the host never blocks on guest
    /// API execution.
    pub fn post_message(&self, hwnd: u64, msg: u32, wparam: u64, lparam: u64) {
        self.post_message_at(hwnd, msg, wparam, lparam, 0, 0);
    }

    /// Post a message with a cursor position (fills `MSG.pt`).
    ///
    /// Mouse messages carry the cursor position at post time, matching the
    /// `MSG` layout Windows fills; keyboard/window messages use `(0, 0)`.
    pub fn post_message_at(
        &self,
        hwnd: u64,
        msg: u32,
        wparam: u64,
        lparam: u64,
        point_x: i32,
        point_y: i32,
    ) {
        if let Ok(mut queue) = self.queue.lock() {
            // Routed to the queue of the thread that owns `hwnd` (the queue's
            // routing mirror, fed at window creation) — the host knows no
            // "current thread", so an unknown window falls back to the
            // primary.
            queue.push_host(
                wie_winapi::port::Hwnd::from(hwnd),
                msg,
                wparam,
                lparam,
                point_x,
                point_y,
            );
        }
    }

    /// Post what the input method did as a `WM_IME_COMPOSITION`.
    pub fn post_composition(&self, hwnd: u64, composition: wie_winapi::port::Composition) {
        let message = wie_winapi::port::WinMsg::WM_IME_COMPOSITION.as_u32();
        let text = self.present_channel.announce_composition(composition);
        self.post_message(hwnd, message, 0, text);
    }

    /// Tell the guest's windows that the host went light or dark
    /// ([`wie_winapi::port::set_host_dark`]).
    pub fn post_colors_changed(&self) {
        let message = wie_winapi::port::WinMsg::WM_SETTINGCHANGE.as_u32();
        for (hwnd, ..) in self.visible_top_levels() {
            self.post_message(hwnd, message, wie_winapi::port::HOST_COLORS_WPARAM, 0);
        }
    }

    /// Tell the guest about the displays the Mac has now.
    pub fn set_displays(&self, display: wie_winapi::port::DisplayMetrics) {
        if let Ok(mut state) = self.state.lock() {
            state.set_display_metrics(display);
        }
        let message = wie_winapi::port::WinMsg::WM_DISPLAYCHANGE.as_u32();
        let half = |side: i32| u64::from(side as u16);
        let size = half(display.width) | half(display.height) << 16;
        for (hwnd, ..) in self.guest_top_level_windows() {
            self.post_message(hwnd, message, 32, size);
        }
    }

    /// Whether a thread still has `(message, wparam)` in its queue. After a mark posted behind other messages is gone, those were dispatched.
    #[must_use]
    pub fn is_queued(&self, message: u32, wparam: u64) -> bool {
        let queue = self.queue.lock();
        queue.is_ok_and(|queue| queue.queues.holds(message, wparam))
    }
}
