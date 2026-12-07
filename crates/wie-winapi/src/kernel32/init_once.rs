//! `InitOnceExecuteOnce` / `InitOnceInitialize` — one-time initialization.
//!
//! `INIT_ONCE` is a single `PVOID` word (`winnt.h` `RTL_RUN_ONCE`): the low two
//! bits are the state (`0` uninitialized, `1` in progress, `2` complete) and the
//! upper bits hold the guest's 4-byte-aligned `Context` pointer. All of the
//! state therefore lives in guest memory; the handler only serialises the
//! transition through the guest callback and
//! [`complete_init_once`] folds the result back in.
//!
//! Wine's `ole32.dll` (and most of its `combase`/`d3d`/`xinput` peers) import
//! `InitOnceExecuteOnce`, so a guest that reaches any of them needs this to run
//! at all.

use super::{
    Context, HandlerContext, InitOnceCallbackRequest, Result, WinApiHandlerResult, read_u64,
    write_guest_u64,
};

/// Low two bits of the `INIT_ONCE` word.
const INIT_ONCE_STATE_MASK: u64 = 0b11;
/// `INIT_ONCE` state: an `INIT_ONCE_FN` is running.
const INIT_ONCE_IN_PROGRESS: u64 = 1;
/// `INIT_ONCE` state: the context is stored, the callback never runs again.
const INIT_ONCE_COMPLETE: u64 = 2;

/// Handles `KERNEL32.dll!InitOnceInitialize`.
///
/// `void InitOnceInitialize(PINIT_ONCE InitOnce)`. `INIT_ONCE_STATIC_INIT` is
/// all-zero, so this is just the explicit form of the same state.
pub(crate) fn handle_init_once_initialize(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let init_once_va = engine
        .read_rcx()
        .context("failed to read RCX for InitOnceInitialize")?;

    if init_once_va != 0 {
        write_guest_u64(engine, init_once_va, 0).context("failed to zero the INIT_ONCE word")?;
    }

    // void return; RAX is unused but cleared for determinism.
    ctx.finish(0)
}

/// Handles `KERNEL32.dll!InitOnceExecuteOnce`.
///
/// `BOOL InitOnceExecuteOnce(PINIT_ONCE InitOnce, PINIT_ONCE_FN InitFn,
/// PVOID Parameter, LPVOID *Context)` — RCX/RDX/R8/R9.
///
/// * Already complete: the stored context is handed back without running
///   `InitFn` again.
/// * Uninitialized: the word is claimed as in-progress, the context slot is
///   zeroed, and the callback is bridged to the runtime, which returns here
///   through [`complete_init_once`].
pub(crate) fn handle_init_once_execute_once(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let init_once_va = engine
        .read_rcx()
        .context("failed to read RCX for InitOnceExecuteOnce")?;
    let init_fn = engine
        .read_rdx()
        .context("failed to read RDX for InitOnceExecuteOnce")?;
    let parameter = engine
        .read_r8()
        .context("failed to read R8 for InitOnceExecuteOnce")?;
    let context_out_va = engine
        .read_r9()
        .context("failed to read R9 for InitOnceExecuteOnce")?;

    // Windows would fault on either null; fail soft with FALSE so a guest
    // probing the ABI is told the initialization did not happen.
    if init_once_va == 0 || init_fn == 0 {
        return ctx.finish(0);
    }

    let word = read_u64(engine, init_once_va).context("failed to read the INIT_ONCE word")?;
    let state = word & INIT_ONCE_STATE_MASK;

    // Fast path: another call — or an earlier one — already completed it.
    if state == INIT_ONCE_COMPLETE {
        if context_out_va != 0 {
            write_guest_u64(engine, context_out_va, word & !INIT_ONCE_STATE_MASK)
                .context("failed to write the INIT_ONCE context")?;
        }
        return ctx.finish(1);
    }

    // Windows blocks a second caller until the first one finishes. WIE has no
    // park for this primitive, so a re-entrant call (an `INIT_ONCE_FN` that
    // reaches its own word) reports FALSE instead of spinning forever.
    if state == INIT_ONCE_IN_PROGRESS {
        return ctx.finish(0);
    }

    write_guest_u64(
        engine,
        init_once_va,
        (word & !INIT_ONCE_STATE_MASK) | INIT_ONCE_IN_PROGRESS,
    )
    .context("failed to claim the INIT_ONCE word")?;
    // The callback receives the caller's `Context` pointer as its slot; every
    // assignment it makes is what the completion reads back.
    if context_out_va != 0 {
        write_guest_u64(engine, context_out_va, 0)
            .context("failed to clear the INIT_ONCE context slot")?;
    }

    Err(crate::WinApiControlSignal::InitOnceCallbackRequested {
        request: InitOnceCallbackRequest {
            callback_address: init_fn,
            init_once_va,
            parameter,
            context_out_va,
        },
    }
    .into())
}

/// Fold a completed `INIT_ONCE_FN` result into the guest `INIT_ONCE` word.
///
/// Returns what `InitOnceExecuteOnce` returns to its caller: the callback's BOOL.
/// A `FALSE` result clears the word (so a later call retries, which is the
/// documented failure contract); `TRUE` stores the callback's `Context` with the
/// low two bits set to complete.
pub fn complete_init_once(
    engine: &mut dyn wie_cpu::CpuEngine,
    request: InitOnceCallbackRequest,
    callback_result: u64,
) -> Result<u64> {
    if callback_result == 0 {
        write_guest_u64(engine, request.init_once_va, 0)
            .context("failed to reset the INIT_ONCE word")?;
        return Ok(0);
    }

    let context = if request.context_out_va == 0 {
        0
    } else {
        read_u64(engine, request.context_out_va).context("failed to read the INIT_ONCE context")?
            & !INIT_ONCE_STATE_MASK
    };

    write_guest_u64(engine, request.init_once_va, context | INIT_ONCE_COMPLETE)
        .context("failed to store the completed INIT_ONCE")?;
    if request.context_out_va != 0 {
        write_guest_u64(engine, request.context_out_va, context)
            .context("failed to write the INIT_ONCE context")?;
    }

    Ok(1)
}
