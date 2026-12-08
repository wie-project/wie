//! `IAsyncAction`, `IAsyncOperation<T>` and `IAsyncInfo`.
//!
//! Every asynchronous WinRT call WIE answers is already finished when the
//! caller receives it: the work behind `StorageFolder.GetFilesAsync`,
//! `BluetoothAdapter.GetDefaultAsync` and the rest is host-side bookkeeping, so
//! the operation object is created in the `Completed` state. That is the one
//! behaviour a guest can observe and it is deterministic, so the stack has no
//! timers, no completion thread and no reordering to reason about.
//!
//! # Shape
//!
//! ```text
//! IInspectable   0 QueryInterface  1 AddRef  2 Release
//!                3 GetIids  4 GetRuntimeClassName  5 GetTrustLevel
//! IAsyncAction   6 put_Completed  7 get_Completed  8 GetResults
//! IAsyncOperation 6 put_Completed 7 get_Completed  8 GetResults
//! IAsyncInfo     6 get_Id  7 get_Status  8 get_ErrorCode  9 Cancel  10 Close
//! ```
//!
//! The two halves collide: slot 6 is `put_Completed` on an action and `get_Id`
//! on its `IAsyncInfo`, so one vtable cannot serve both. WIE therefore allocates
//! the action/operation object as the primary interface and hands a guest that
//! asks for `IAsyncInfo` a **second object of the `IAsyncInfo` shape**, sharing
//! one [`AsyncOp`] body through an [`AsyncOpId`]. Both objects see one status
//! and one result, which is what the split exists to guarantee.
//!
//! # Completion handlers
//!
//! `put_Completed` on an already-complete operation has to run the guest's
//! delegate, and it does: the handler returns
//! [`WinApiControlSignal::GuestCallbackRequested`], whose frame the runtime
//! installs and runs with `(rcx = the async object, rdx = the status)` — the
//! documented `AsyncActionCompletedHandler::Invoke` ABI, with the outer call
//! answering `S_OK`.

use anyhow::Result;
use wie_cpu::CpuEngine;

use crate::guest_memory::{write_u32, write_u64};
use crate::state::{GuestCallbackRequest, OuterReturn, WinApiControlSignal};
use crate::{HandlerContext, WinApiHandlerResult};

use super::{
    E_BOUNDS, E_ILLEGAL_STATE, E_POINTER, IFACE_ASYNC_ACTION, IFACE_ASYNC_INFO,
    IFACE_ASYNC_OPERATION, Payload, S_OK, Value, alloc_object, inspectable_slot, write_hstring_out,
};

/// Identifier of one async body in [`super::WinrtState`].
pub(crate) type AsyncOpId = u64;

/// `AsyncStatus::Started`.
pub(crate) const STATUS_STARTED: u32 = 0;
/// `AsyncStatus::Completed`.
pub(crate) const STATUS_COMPLETED: u32 = 1;
/// `AsyncStatus::Canceled`.
pub(crate) const STATUS_CANCELED: u32 = 2;
/// `AsyncStatus::Error`.
pub(crate) const STATUS_ERROR: u32 = 3;

/// One asynchronous operation's body.
///
/// Shared by the action/operation object and its `IAsyncInfo` twin, so a status
/// read through one and a result read through the other always agree.
#[derive(Debug, Clone)]
pub(crate) struct AsyncOp {
    /// The status the guest reads through `IAsyncInfo::Status`.
    pub(crate) status: u32,
    /// `IAsyncInfo::ErrorCode` — an `HRESULT`, meaningful only when `status` is
    /// [`STATUS_ERROR`].
    pub(crate) error_code: u32,
    /// `IAsyncOperation::GetResults` — [`Value::Empty`] for an action.
    pub(crate) result: Value,
    /// `IAsyncInfo::Id`, unique per process.
    pub(crate) id: u32,
    /// The delegate installed by `put_Completed` (`0` when none).
    pub(crate) completed: u64,
    /// Whether this body answers `GetResults` at all.
    pub(crate) has_results: bool,
}

impl AsyncOp {
    /// A completed action (no result) or operation (with `result`).
    #[must_use]
    pub(crate) fn completed(id: u32, has_results: bool, result: Value) -> Self {
        Self {
            status: STATUS_COMPLETED,
            error_code: 0,
            result,
            id,
            completed: 0,
            has_results,
        }
    }

    /// A failed operation: `status` becomes [`STATUS_ERROR`] and `GetResults`
    /// reports `error_code`.
    #[must_use]
    pub(crate) fn failed(id: u32, error_code: u32) -> Self {
        Self {
            status: STATUS_ERROR,
            error_code,
            result: Value::Empty,
            id,
            completed: 0,
            has_results: true,
        }
    }

    /// Whether the body has finished, one way or another.
    #[must_use]
    pub(crate) fn is_complete(&self) -> bool {
        self.status != STATUS_STARTED
    }
}

/// Allocate a completed `IAsyncAction` and return its guest address.
pub(crate) fn completed_action(
    engine: &mut dyn CpuEngine,
    state: &mut crate::WinApiState,
    class: &str,
) -> Result<u64> {
    let op_id = state
        .winrt()
        .insert_async(AsyncOp::completed(0, false, Value::Empty));
    stamp_id(state, op_id);
    alloc_object(
        engine,
        state,
        IFACE_ASYNC_ACTION,
        class,
        Payload::Async(op_id),
    )
}

/// Allocate a completed `IAsyncOperation<T>` carrying `result`.
pub(crate) fn completed_operation(
    engine: &mut dyn CpuEngine,
    state: &mut crate::WinApiState,
    class: &str,
    result: Value,
) -> Result<u64> {
    let op_id = state
        .winrt()
        .insert_async(AsyncOp::completed(0, true, result));
    stamp_id(state, op_id);
    alloc_object(
        engine,
        state,
        IFACE_ASYNC_OPERATION,
        class,
        Payload::Async(op_id),
    )
}

/// Allocate an `IAsyncOperation<T>` that failed with `error_code`.
pub(crate) fn failed_operation(
    engine: &mut dyn CpuEngine,
    state: &mut crate::WinApiState,
    class: &str,
    error_code: u32,
) -> Result<u64> {
    let op_id = state.winrt().insert_async(AsyncOp::failed(0, error_code));
    stamp_id(state, op_id);
    alloc_object(
        engine,
        state,
        IFACE_ASYNC_OPERATION,
        class,
        Payload::Async(op_id),
    )
}

/// Give a freshly recorded body the id `IAsyncInfo::Id` reports.
///
/// The id is the body's key in [`super::WinrtState`], so one number identifies
/// the operation to both WIE and the guest.
fn stamp_id(state: &mut crate::WinApiState, op_id: AsyncOpId) {
    let id = u32::try_from(op_id).unwrap_or(u32::MAX);
    if let Some(op) = state.winrt().async_op_mut(op_id) {
        op.id = id;
    }
}

/// Answer one `IAsyncAction` / `IAsyncOperation` / `IAsyncInfo` vtable slot.
pub(crate) fn dispatch_slot(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = inspectable_slot(ctx, slot)? {
        return Ok(result);
    }
    let this = ctx.engine.read_rcx()?;
    let Some(op_id) = async_id(ctx, this) else {
        return ctx.finish(super::E_NOINTERFACE);
    };
    match slot {
        // 6: put_Completed(handler) — only the action/operation half has it.
        6 if iface != IFACE_ASYNC_INFO => put_completed(ctx, op_id, this),
        7 if iface != IFACE_ASYNC_INFO => {
            // get_Completed(HSTRING-typed delegate out): WIE reports the
            // installed delegate pointer, which is what a guest re-reads.
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let handler = ctx
                .state
                .winrt()
                .async_op(op_id)
                .map_or(0, |op| op.completed);
            write_u64(&mut *ctx.engine, out, handler)?;
            ctx.finish(S_OK)
        }
        8 if iface != IFACE_ASYNC_INFO => get_results(ctx, op_id),
        // IAsyncInfo's five methods.
        6 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let id = ctx.state.winrt().async_op(op_id).map_or(0, |op| op.id);
            write_u32(&mut *ctx.engine, out, id)?;
            ctx.finish(S_OK)
        }
        7 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let status = ctx
                .state
                .winrt()
                .async_op(op_id)
                .map_or(STATUS_ERROR, |op| op.status);
            write_u32(&mut *ctx.engine, out, status)?;
            ctx.finish(S_OK)
        }
        8 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let code = ctx
                .state
                .winrt()
                .async_op(op_id)
                .map_or(0, |op| op.error_code);
            write_u32(&mut *ctx.engine, out, code)?;
            ctx.finish(S_OK)
        }
        // 9: Cancel — a finished operation cannot be cancelled, which is
        // `E_ILLEGAL_STATE_CHANGE` and not a success: a guest that reports its
        // work as cancelled would otherwise wait for a completion that never
        // came.
        9 => {
            let finished = ctx
                .state
                .winrt()
                .async_op(op_id)
                .is_none_or(|op| op.is_complete());
            if finished {
                return ctx.finish(E_ILLEGAL_STATE);
            }
            if let Some(op) = ctx.state.winrt().async_op_mut(op_id) {
                op.status = STATUS_CANCELED;
                op.error_code = u32::try_from(E_BOUNDS).unwrap_or(u32::MAX);
            }
            ctx.finish(S_OK)
        }
        // 10: Close.
        10 => ctx.finish(S_OK),
        _ => ctx.finish(super::E_NOTIMPL),
    }
}

/// The async body behind the object at `this`.
fn async_id(ctx: &mut HandlerContext<'_>, this: u64) -> Option<AsyncOpId> {
    match ctx.state.winrt().payload(this)? {
        Payload::Async(id) => Some(*id),
        _ => None,
    }
}

/// `put_Completed(handler)`: record the delegate and, because every operation
/// WIE builds is already finished, hand it back to the runtime to invoke.
fn put_completed(
    ctx: &mut HandlerContext<'_>,
    op_id: AsyncOpId,
    this: u64,
) -> Result<WinApiHandlerResult> {
    let handler = ctx.engine.read_rdx()?;
    if handler == 0 {
        return ctx.finish(E_POINTER);
    }
    let status = match ctx.state.winrt().async_op_mut(op_id) {
        Some(op) => {
            op.completed = handler;
            op.status
        }
        None => return ctx.finish(E_ILLEGAL_STATE),
    };
    if status == STATUS_STARTED {
        // Nothing to report yet — the delegate stays installed.
        return ctx.finish(S_OK);
    }
    // `AsyncActionCompletedHandler::Invoke(IAsyncAction *, AsyncStatus)`:
    // rcx = the async object, rdx = the status. The outer slot call answers
    // S_OK once the delegate has run.
    Err(WinApiControlSignal::GuestCallbackRequested {
        request: GuestCallbackRequest {
            callback_address: handler,
            window_handle: this,
            message: status,
            word_parameter: 0,
            long_parameter: 0,
            unicode: false,
            outer_return: OuterReturn::Fixed(S_OK),
        },
    }
    .into())
}

/// `GetResults()`: the operation's value, or the failure it ended with.
fn get_results(ctx: &mut HandlerContext<'_>, op_id: AsyncOpId) -> Result<WinApiHandlerResult> {
    let Some((status, error_code, has_results, result)) = ctx
        .state
        .winrt()
        .async_op(op_id)
        .map(|op| (op.status, op.error_code, op.has_results, op.result.clone()))
    else {
        return ctx.finish(E_ILLEGAL_STATE);
    };
    match status {
        STATUS_COMPLETED => {
            if !has_results {
                // `IAsyncAction::GetResults` takes no out-parameter and only
                // reports whether the work succeeded.
                return ctx.finish(S_OK);
            }
            write_result(ctx, &result)
        }
        STATUS_CANCELED => ctx.finish(E_BOUNDS),
        STATUS_ERROR => ctx.finish(u64::from(error_code)),
        _ => ctx.finish(E_ILLEGAL_STATE),
    }
}

/// Marshal one [`Value`] into the out-parameter at `rdx`.
fn write_result(ctx: &mut HandlerContext<'_>, value: &Value) -> Result<WinApiHandlerResult> {
    let out = ctx.engine.read_rdx()?;
    match value {
        // A value-less result needs no out-pointer (and an action has none).
        Value::Empty => ctx.finish(S_OK),
        Value::Bool(flag) => {
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            crate::guest_memory::write_u8(&mut *ctx.engine, out, u8::from(*flag))?;
            ctx.finish(S_OK)
        }
        Value::I32(number) => write_scalar32(ctx, out, u32::from_le_bytes(number.to_le_bytes())),
        Value::U32(number) => write_scalar32(ctx, out, *number),
        Value::U64(number) => write_scalar64(ctx, out, *number),
        Value::F64(number) => write_scalar64(ctx, out, number.to_bits()),
        Value::Str(text) => {
            let code = write_hstring_out(&mut *ctx.engine, ctx.state, out, text)?;
            ctx.finish(code)
        }
        Value::Object(object) => {
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, out, *object)?;
            ctx.finish(S_OK)
        }
    }
}

/// Write a 32-bit scalar out-parameter.
fn write_scalar32(ctx: &mut HandlerContext<'_>, out: u64, raw: u32) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u32(&mut *ctx.engine, out, raw)?;
    ctx.finish(S_OK)
}

/// Write a 64-bit scalar out-parameter.
fn write_scalar64(ctx: &mut HandlerContext<'_>, out: u64, raw: u64) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, raw)?;
    ctx.finish(S_OK)
}
