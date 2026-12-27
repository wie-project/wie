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
    write_guest_u32, write_guest_u64,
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

/// Handles `KERNEL32.dll!InitOnceBeginInitialize`.
///
/// `BOOL InitOnceBeginInitialize(PINIT_ONCE InitOnce, DWORD Flags, PBOOL Pending,
/// PVOID *Context)` — the split form of [`handle_init_once_execute_once`], used
/// where the initializer cannot be expressed as one callback (Chromium's
/// `OnceCallback`s). The word is the same `INIT_ONCE` encoding, so the two
/// entry points observe each other's state.
///
/// * Already complete: `*Pending = FALSE`, `*Context` = the stored context,
///   `TRUE`.
/// * Uninitialized: the word is claimed in progress, `*Pending = TRUE`,
///   `*Context = 0`, `TRUE` — the caller initializes and finishes with
///   [`handle_init_once_complete`].
/// * Another caller is mid-initialization: `FALSE`, matching the in-progress
///   answer `InitOnceExecuteOnce` gives (WIE has no park for this primitive, so
///   it reports the failure instead of blocking until it becomes one).
pub(crate) fn handle_init_once_begin_initialize(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let init_once_va = engine
        .read_rcx()
        .context("failed to read RCX for InitOnceBeginInitialize")?;
    let _flags = engine
        .read_rdx()
        .context("failed to read RDX for InitOnceBeginInitialize")?;
    let pending_out_va = engine
        .read_r8()
        .context("failed to read R8 for InitOnceBeginInitialize")?;
    let context_out_va = engine
        .read_r9()
        .context("failed to read R9 for InitOnceBeginInitialize")?;

    if init_once_va == 0 {
        return ctx.finish(0);
    }

    let word = read_u64(engine, init_once_va).context("failed to read the INIT_ONCE word")?;
    let state = word & INIT_ONCE_STATE_MASK;
    let store_context = |engine: &mut dyn wie_cpu::CpuEngine, value: u64| -> Result<()> {
        if context_out_va != 0 {
            write_guest_u64(engine, context_out_va, value)
                .context("failed to write the INIT_ONCE context")?;
        }
        Ok(())
    };

    if state == INIT_ONCE_COMPLETE {
        store_context(engine, word & !INIT_ONCE_STATE_MASK)?;
        if pending_out_va != 0 {
            write_guest_u32(engine, pending_out_va, 0)
                .context("failed to clear the INIT_ONCE pending flag")?;
        }
        return ctx.finish(1);
    }

    // `Flags` (`INIT_ONCE_ASYNC`, `INIT_ONCE_CHECK_ONLY`) only changes whether a
    // caller may be told "pending" or is made to wait for completion; WIE never
    // blocks on this primitive, so both values take the same path.
    if state == INIT_ONCE_IN_PROGRESS {
        return ctx.finish(0);
    }

    write_guest_u64(engine, init_once_va, INIT_ONCE_IN_PROGRESS)
        .context("failed to claim the INIT_ONCE word")?;
    store_context(engine, 0)?;
    if pending_out_va != 0 {
        write_guest_u32(engine, pending_out_va, 1)
            .context("failed to set the INIT_ONCE pending flag")?;
    }
    ctx.finish(1)
}

/// Handles `KERNEL32.dll!InitOnceComplete`.
///
/// `BOOL InitOnceComplete(PINIT_ONCE InitOnce, DWORD Flags, PVOID Context)` —
/// publish the context a successful [`handle_init_once_begin_initialize`] left
/// pending and mark the word complete, which makes every later
/// `InitOnceExecuteOnce` / `BeginInitialize` hand back the same context.
pub(crate) fn handle_init_once_complete(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let init_once_va = engine
        .read_rcx()
        .context("failed to read RCX for InitOnceComplete")?;
    let _flags = engine
        .read_rdx()
        .context("failed to read RDX for InitOnceComplete")?;
    let context = engine
        .read_r8()
        .context("failed to read R8 for InitOnceComplete")?;

    if init_once_va == 0 {
        return ctx.finish(0);
    }
    write_guest_u64(
        engine,
        init_once_va,
        (context & !INIT_ONCE_STATE_MASK) | INIT_ONCE_COMPLETE,
    )
    .context("failed to store the completed INIT_ONCE")?;
    ctx.finish(1)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use wie_cpu::CpuEngine;

    /// Guest address of the 8-byte `INIT_ONCE` word and of its `Pending` /
    /// `Context` out-slots.
    const WORD_VA: u64 = 0x3000;
    const PENDING_VA: u64 = 0x3020;
    const CONTEXT_VA: u64 = 0x3028;

    fn read(engine: &mut wie_cpu::IcedCpu, va: u64) -> u64 {
        let mut bytes = [0_u8; 8];
        engine.mem_read(va, &mut bytes).expect("read word");
        u64::from_le_bytes(bytes)
    }

    /// `InitOnceBeginInitialize` → `InitOnceComplete` → a second begin: the
    /// first caller is told it must initialize, the next one is handed the
    /// context without initializing again.
    #[test]
    fn begin_then_complete_publishes_the_context_once() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();

        // First begin: pending, no context yet.
        engine.write_rcx(WORD_VA).ok();
        engine.write_rdx(0).ok();
        engine.write_r8(PENDING_VA).ok();
        engine.write_r9(CONTEXT_VA).ok();
        let first = handle_init_once_begin_initialize(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("InitOnceBeginInitialize");
        assert_eq!(first.return_value, 1);
        assert_eq!(read(&mut engine, PENDING_VA), 1, "the caller initializes");
        assert_eq!(read(&mut engine, WORD_VA), INIT_ONCE_IN_PROGRESS);

        // A second begin while in progress reports failure instead of blocking.
        let concurrent = handle_init_once_begin_initialize(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("concurrent InitOnceBeginInitialize");
        assert_eq!(concurrent.return_value, 0);

        // Complete with a context; the word carries it above the state bits.
        engine.write_rcx(WORD_VA).ok();
        engine.write_rdx(0).ok();
        engine.write_r8(0x1234_5670).ok();
        let complete = handle_init_once_complete(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("InitOnceComplete");
        assert_eq!(complete.return_value, 1);
        assert_eq!(read(&mut engine, WORD_VA), 0x1234_5672);

        // Third begin: complete, context handed back, not pending.
        engine.write_rcx(WORD_VA).ok();
        engine.write_rdx(0).ok();
        engine.write_r8(PENDING_VA).ok();
        engine.write_r9(CONTEXT_VA).ok();
        let after = handle_init_once_begin_initialize(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("completed InitOnceBeginInitialize");
        assert_eq!(after.return_value, 1);
        assert_eq!(read(&mut engine, PENDING_VA), 0, "already initialized");
        assert_eq!(read(&mut engine, CONTEXT_VA), 0x1234_5670);
    }
}
