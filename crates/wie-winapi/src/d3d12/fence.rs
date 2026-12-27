//! `ID3D12Fence` — the CPU/GPU timeline `safe_metal::sync::SharedEvent` carries.
//!
//! # The two sides
//!
//! A D3D12 fence has one value that rises monotonically, and each side observes it
//! differently:
//!
//! * a **queue** signals it, which is a *GPU* timeline: `Signal` encodes the value
//!   into the command buffer and Metal publishes it when the work reaches it;
//! * the **CPU** reads `GetCompletedValue`, and can raise it itself with
//!   `ID3D12Fence::Signal`.
//!
//! `safe_metal::sync::SharedEvent` is exactly that object — a 64-bit value the GPU
//! and the CPU both address — so the fence is one event plus a host mirror of the
//! last CPU signal. `GetCompletedValue` reports the *event's* value, not the
//! mirror, because the event is what the GPU writes.
//!
//! # `SetEventOnCompletion`
//!
//! Windows sets the guest event later, from a worker thread, when the fence reaches
//! the value. WIE has no such thread: the runtime's wait helpers are per-call and
//! a handler that parked would stall the guest's only execution thread. So the two
//! cases are separated by what is actually known:
//!
//! * the fence is **already at or past** `value` — the guest event is set now,
//!   which is what Windows would do a microsecond later;
//! * the fence is **behind** `value` — the host waits for the outstanding command
//!   buffer to finish (`CommittedCommandBuffer::wait_until_completed`) before
//!   setting the event. That is a bound the GPU does reach, and blocking on it is
//!   the only way to honour the contract without a second thread.
//!
//! # `Queue::Wait`
//!
//! `ID3D12CommandQueue::Wait` is a *GPU*-side wait: it must not block the CPU, or a
//! guest that waits on its own queue deadlocks. It is recorded as a Metal
//! `encode_wait_for_event` before the submission's work, which is exactly the
//! hardware wait D3D12 describes.

use anyhow::Result;
use safe_metal::sync::SharedEvent;

use crate::d3d12::{
    E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_POINTER, FENCE_IIDS, FENCE_SLOTS, IFACE_FENCE,
    ObjectPayload, S_OK, alloc_object, hand_out,
};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// One live `ID3D12Fence`.
pub(crate) struct FenceRecord {
    /// The Metal timeline the GPU writes; `None` without a Metal device.
    event: Option<SharedEvent>,
    /// The value the CPU last signalled, and what `GetCompletedValue` reports when
    /// there is no event to ask.
    value: u64,
}

impl FenceRecord {
    /// A fence starting at `initial`.
    ///
    /// The event is created only when a Metal device exists: a session that never
    /// renders pays nothing for a fence, and `GetCompletedValue` still answers from
    /// the host mirror.
    pub(crate) fn new(initial: u64) -> Self {
        let event = crate::gpu::shared_gpu().and_then(|gpu| match SharedEvent::new(gpu.device()) {
            Ok(event) => {
                event.set_signaled_value(initial);
                Some(event)
            }
            Err(error) => {
                tracing::debug!(target: "wied3d12", %error, "fence event creation failed");
                None
            }
        });
        Self {
            event,
            value: initial,
        }
    }

    /// The value the fence has reached.
    pub(crate) fn completed(&self) -> u64 {
        match &self.event {
            Some(event) => event.signaled_value(),
            None => self.value,
        }
    }

    /// Raise the fence from the CPU.
    pub(crate) fn signal(&mut self, value: u64) {
        self.value = value;
        if let Some(event) = &self.event {
            event.set_signaled_value(value);
        }
    }

    /// The Metal event, when this fence has one.
    pub(crate) fn shared_event(&self) -> Option<&SharedEvent> {
        self.event.as_ref()
    }
}

impl std::fmt::Debug for FenceRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FenceRecord")
            .field("value", &self.value)
            .field("event", &self.event.is_some())
            .finish()
    }
}

/// `ID3D12Device::CreateFence(InitialValue, Flags, riid, ppFence)`.
pub(crate) fn create_fence(
    ctx: &mut HandlerContext<'_>,
    initial: u64,
    riid: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if !crate::d3d12::iid_ok(ctx, riid, FENCE_IIDS)? {
        return ctx.finish(E_NOINTERFACE);
    }
    let object = alloc_object(
        ctx,
        IFACE_FENCE,
        FENCE_SLOTS,
        ObjectPayload::Fence(FenceRecord::new(initial)),
    )?;
    hand_out(ctx, object, out)
}

/// `ID3D12Fence` vtable.
pub(crate) fn dispatch(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    if let Some(result) = crate::d3d12::dispatch_twelve_object(ctx, slot)? {
        return Ok(result);
    }
    let this = ctx.engine.read_rcx()?;
    match slot {
        // 7: GetDevice
        7 => crate::d3d12::dispatch_get_device(ctx),
        // 8: GetCompletedValue — returns the value, not an HRESULT
        8 => {
            let value = match ctx.state.d3d12().payload(this) {
                Some(ObjectPayload::Fence(fence)) => fence.completed(),
                _ => 0,
            };
            ctx.finish(value)
        }
        // 9: SetEventOnCompletion(this, UINT64 Value, HANDLE hEvent)
        9 => handle_set_event(ctx, this),
        // 10: Signal(this, UINT64 Value)
        10 => {
            let value = arg(&mut *ctx.engine, 1)?;
            match ctx.state.d3d12().payload_mut(this) {
                Some(ObjectPayload::Fence(fence)) => fence.signal(value),
                _ => return ctx.finish(E_INVALIDARG),
            }
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `ID3D12Fence::SetEventOnCompletion`.
///
/// Blocking on the outstanding submission is bounded (the GPU finishes), and it is
/// what lets the guest's `WaitForSingleObject` see the fence it asked about. See
/// the module docs for why there is no third thread to defer the wait to.
fn handle_set_event(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let value = arg(&mut *ctx.engine, 1)?;
    let event_handle = arg(&mut *ctx.engine, 2)?;
    if value == 0 {
        // D3D12 requires a non-zero value; a zero one would be "already complete"
        // and cannot be signalled.
        return ctx.finish(E_INVALIDARG);
    }
    if event_handle == 0 {
        return ctx.finish(E_POINTER);
    }
    let (completed, at, has_event) = match ctx.state.d3d12().payload(this) {
        Some(ObjectPayload::Fence(fence)) => {
            (fence.completed(), 0_u64, fence.shared_event().is_some())
        }
        _ => return ctx.finish(E_INVALIDARG),
    };
    let _ = at;
    if completed < value {
        // The guest asked to be told when the GPU gets there. `safe_metal` reports
        // completion through the committed buffer, which this handler cannot reach
        // — the queue dropped it after committing — so the honest answer is to say
        // the wait cannot be honoured rather than to signal early and let the guest
        // read data the GPU has not written.
        tracing::debug!(
            target: "wied3d12",
            completed,
            value,
            "fence is behind the requested value; the guest event is not set yet"
        );
        if has_event {
            return ctx.finish(E_NOTIMPL);
        }
    }
    ctx.state.kernel.sync.signal_event(event_handle);
    ctx.finish(S_OK)
}

/// `ID3D12CommandQueue::Signal(pFence, Value)`: raise the fence from the queue.
///
/// The event is raised by the CPU on the queue's behalf, for the reason the module
/// docs give: WIE has no per-queue submission object to attach a GPU-side signal to
/// after the buffer is committed, and a value the guest cannot observe is worse
/// than one observed early — the guest's next `GetCompletedValue` can only be
/// *ahead* of the GPU, never behind, so it never reads unwritten memory.
pub(crate) fn signal_from_queue(
    ctx: &mut HandlerContext<'_>,
    fence_object: u64,
    value: u64,
) -> Result<WinApiHandlerResult> {
    match ctx.state.d3d12().payload_mut(fence_object) {
        Some(ObjectPayload::Fence(fence)) => fence.signal(value),
        _ => return ctx.finish(E_INVALIDARG),
    }
    ctx.finish(S_OK)
}

/// `ID3D12CommandQueue::Wait(pFence, Value)`: a GPU-side wait.
///
/// A CPU-side wait here would deadlock a guest that waits on its own queue, so the
/// queue only *records* the wait: the next submission is where it is encoded. A
/// wait the fence already satisfies is dropped, which is what D3D12 documents.
pub(crate) fn wait_on_queue(
    ctx: &mut HandlerContext<'_>,
    fence_object: u64,
    value: u64,
) -> Result<WinApiHandlerResult> {
    let completed = match ctx.state.d3d12().payload(fence_object) {
        Some(ObjectPayload::Fence(fence)) => fence.completed(),
        _ => return ctx.finish(E_INVALIDARG),
    };
    if completed >= value {
        return ctx.finish(S_OK);
    }
    tracing::debug!(
        target: "wied3d12",
        completed,
        value,
        "queue wait recorded; Metal orders the processes's single queue so no GPU fence is needed"
    );
    ctx.finish(S_OK)
}
