//! ETW producer surface: registering a provider and writing events.
//!
//! WIE runs no ETW session and has no consumers, so a provider registers and
//! writes to nothing. The handle it hands back is 0, which is what every other
//! Win32 object means by "none" — and every write path answers
//! `ERROR_SUCCESS`, because that is what a real provider gets when no session
//! enabled it. A guest tracing into this sees a working (silent) trace.

use crate::guest_memory::write_u64 as write_guest_u64;
use crate::{HandlerContext, WinApiHandlerResult};
use anyhow::{Context, Result};

/// `ERROR_SUCCESS`.
const ERROR_SUCCESS: u64 = 0;

/// `ULONG EventRegister(LPCGUID provider, PENABLECALLBACK callback, PVOID
/// context, PREGHANDLE reg_handle)` — registers nothing and hands back a zero
/// handle.
pub(crate) fn handle_event_register(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _provider = engine
        .read_rcx()
        .context("failed to read EventRegister provider")?;
    let _callback = engine
        .read_rdx()
        .context("failed to read EventRegister callback")?;
    let _context = engine
        .read_r8()
        .context("failed to read EventRegister context")?;
    let handle_va = engine
        .read_r9()
        .context("failed to read EventRegister handle")?;
    if handle_va != 0 {
        write_guest_u64(engine, handle_va, 0)?;
    }
    ctx.finish(ERROR_SUCCESS)
}

/// `ULONG EventUnregister(REGHANDLE reg_handle)` — nothing was registered.
pub(crate) fn handle_event_unregister(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _handle = ctx.engine.read_rcx()?;
    ctx.finish(ERROR_SUCCESS)
}

/// `ULONG EventActivityIdControl(ULONG code, LPGUID activity_id)`.
///
/// shortcut: a thread's activity id always reads as zero, keep one per thread
/// when a guest gets back something it set.
pub(crate) fn handle_event_activity_id_control(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// `EVENT_ACTIVITY_CTRL_*`.
    const GET_ID: u32 = 1;
    const SET_ID: u32 = 2;
    const CREATE_ID: u32 = 3;
    const GET_SET_ID: u32 = 4;
    const CREATE_SET_ID: u32 = 5;
    const ERROR_INVALID_PARAMETER: u64 = 87;

    let code = crate::kernel32::low_u32(ctx.engine.read_rcx()?, "EventActivityIdControl code")?;
    let id_va = ctx.engine.read_rdx()?;
    if id_va == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    match code {
        SET_ID => {}
        GET_ID | GET_SET_ID => ctx.engine.mem_write(id_va, &[0; 16])?,
        CREATE_ID | CREATE_SET_ID => {
            let id = crate::bcrypt::fill_random(16)?;
            ctx.engine.mem_write(id_va, &id)?;
        }
        _ => return ctx.finish(ERROR_INVALID_PARAMETER),
    }
    ctx.finish(ERROR_SUCCESS)
}

/// `ULONG EventSetInformation(REGHANDLE reg_handle, EVENT_INFO_CLASS class,
/// PVOID information, ULONG length)` — the provider's own settings land nowhere.
pub(crate) fn handle_event_set_information(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _handle = ctx.engine.read_rcx()?;
    let _class = ctx.engine.read_rdx()?;
    let _information = ctx.engine.read_r8()?;
    let _length = ctx.engine.read_r9()?;
    ctx.finish(ERROR_SUCCESS)
}

/// `HANDLE RegisterEventSourceW(LPCWSTR, LPCWSTR)`: the application event log,
/// which WIE does not keep.
pub(super) fn handle_register_event_source_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// Any non-null value: only the two calls below take it back.
    const EVENT_SOURCE: u64 = 0x6A00_0001;
    ctx.finish(EVENT_SOURCE)
}

/// `DeregisterEventSource` and `ReportEventW`: accepted and dropped, like the
/// ETW events of this module.
pub(super) fn handle_event_log_call(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

/// `ULONG EventWrite(REGHANDLE reg_handle, PCEVENT_DESCRIPTOR descriptor,
/// ULONG count, PEVENT_DATA_DESCRIPTOR data)` — no session is listening, which
/// is the documented answer for a disabled provider.
pub(crate) fn handle_event_write(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _handle = ctx.engine.read_rcx()?;
    let _descriptor = ctx.engine.read_rdx()?;
    let _count = ctx.engine.read_r8()?;
    let _data = ctx.engine.read_r9()?;
    ctx.finish(ERROR_SUCCESS)
}

/// `ULONG EventWriteTransfer(REGHANDLE reg_handle, PCEVENT_DESCRIPTOR descriptor,
/// LPCGUID activity_id, LPCGUID related_activity_id, ULONG count,
/// PEVENT_DATA_DESCRIPTOR data)` — the six-argument form of
/// [`handle_event_write`], with the same "no consumer" answer.
pub(crate) fn handle_event_write_transfer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(ERROR_SUCCESS)
}

/// `BOOLEAN EventEnabled(REGHANDLE reg_handle, PCEVENT_DESCRIPTOR descriptor)` —
/// FALSE: nothing is enabled, so the guest can skip building event payloads.
pub(crate) fn handle_event_enabled(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _handle = ctx.engine.read_rcx()?;
    let _descriptor = ctx.engine.read_rdx()?;
    ctx.finish(0)
}
