//! Guest WndProc bridging types.
//!
//! The enter/complete logic lives in `pump.rs` (the primary-thread hook state
//! owns the pending-callback stack); this module keeps the two frame types the
//! pump manipulates. The frame installation itself is in `crate::guest_callback`.

use std::sync::Arc;
use wie_winapi::port::{GuestCallbackRequest, InitOnceCallbackRequest, OuterReturn};

/// What a pending guest callback is, and what happens when it returns.
///
/// Three ABI shapes share one guest-callback frame; they differ in the enter
/// arguments and in the way back out, so the variant is the single
/// description of both.
#[derive(Debug, Clone, Copy)]
pub(super) enum CallbackKind {
    /// Complete the outer API immediately: with the callback's value, or with
    /// the request's [`OuterReturn`] (`DispatchMessage`, `CreateWindowEx`,
    /// `timeSetEvent`, …).
    OneShot {
        /// The WndProc-shaped callback that was invoked.
        request: GuestCallbackRequest,
    },
    /// One item of a multi-item enumeration: re-enter with the next item while
    /// the callback returns non-zero, then complete.
    Enumeration {
        /// The enumeration callback that was invoked.
        request: GuestCallbackRequest,
        /// Host-side enumeration state key (see `gdi32::enumerate`).
        id: u64,
    },
    /// `kernel32!InitOnceExecuteOnce` slow path: the callback's BOOL decides
    /// whether the guest `INIT_ONCE` word completes or is reset, and that same
    /// BOOL is what the outer API returns.
    InitOnce(InitOnceCallbackRequest),
}

impl CallbackKind {
    /// Guest address of the function this callback invokes.
    pub(super) fn callback_address(self) -> u64 {
        match self {
            Self::OneShot { request } | Self::Enumeration { request, .. } => {
                request.callback_address
            }
            Self::InitOnce(request) => request.callback_address,
        }
    }

    /// What the outer API returns once the callback completes.
    ///
    /// [`Self::InitOnce`] reports [`OuterReturn::Passthrough`] because its
    /// return value is the callback's own BOOL, computed by the completion.
    pub(super) fn outer_return(self) -> OuterReturn {
        match self {
            Self::OneShot { request } | Self::Enumeration { request, .. } => request.outer_return,
            Self::InitOnce(_) => OuterReturn::Passthrough,
        }
    }
}

/// Saved frame for one in-flight guest callback.
#[derive(Debug, Clone)]
pub(super) struct PendingGuestCallback {
    /// `RSP` at the outer host API entry (return address of the caller).
    pub(super) dispatch_rsp: u64,
    /// Outer host API that requested the callback (`DispatchMessageA`, `SendMessageA`, …).
    pub(super) outer_library: Arc<str>,
    /// Outer host API export name.
    pub(super) outer_name: Arc<str>,
    /// Fake VA of the outer host API entry.
    pub(super) outer_fake_va: u64,
    /// The callback that is running, and how it completes.
    pub(super) kind: CallbackKind,
    /// Set for an asynchronous callback (a due WINMM timer) that interrupted
    /// the API stop at `outer_fake_va`: the thread's registers at that stop.
    /// Completion restores them and re-executes the stop, so the interrupted
    /// API runs as if the callback had never happened, instead of returning
    /// the callback's value as its own.
    pub(super) resume: Option<Box<wie_cpu::ThreadContext>>,
}

/// Result of finishing one bridged guest callback.
pub(super) struct GuestCallbackCompletion {
    pub(super) outer_library: Arc<str>,
    pub(super) outer_name: Arc<str>,
    pub(super) outer_fake_va: u64,
    pub(super) return_value: u64,
    pub(super) return_address: u64,
}
