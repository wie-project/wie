//! `IsBadStringPtr*`: pointer probes Wine's CRT runs before trusting a string.

use crate::{HandlerContext, WinApiHandlerResult};

/// True when the string at `RCX` faults before its NUL or `RDX` characters.
fn is_string_unreadable(ctx: &mut HandlerContext<'_>, unit_bytes: usize) -> anyhow::Result<bool> {
    let mut address = ctx.engine.read_rcx()?;
    let limit = ctx.engine.read_rdx()?;
    if limit == 0 {
        return Ok(false);
    }
    if address == 0 {
        return Ok(true);
    }
    let mut unit = [0_u8; 2];
    let Some(unit) = unit.get_mut(..unit_bytes) else {
        return Ok(true);
    };
    let step = u64::try_from(unit_bytes).unwrap_or(1);
    for _ in 0..limit {
        if ctx.engine.mem_read(address, unit).is_err() {
            return Ok(true);
        }
        if unit.iter().all(|&b| b == 0) {
            break;
        }
        address = address.wrapping_add(step);
    }
    Ok(false)
}

pub fn handle_is_bad_string_ptr_a(
    ctx: &mut HandlerContext<'_>,
) -> anyhow::Result<WinApiHandlerResult> {
    let is_bad = is_string_unreadable(ctx, 1)?;
    ctx.finish(u64::from(is_bad))
}

pub fn handle_is_bad_string_ptr_w(
    ctx: &mut HandlerContext<'_>,
) -> anyhow::Result<WinApiHandlerResult> {
    let is_bad = is_string_unreadable(ctx, 2)?;
    ctx.finish(u64::from(is_bad))
}

/// `VerifyConsoleIoHandle`: always false, which makes Wine's CRT use
/// `WriteFile`/`ReadFile`. Its console path widens "C" locale text byte by byte,
/// garbling the UTF-8 the host terminal would otherwise show.
pub fn handle_verify_console_io_handle(
    ctx: &mut HandlerContext<'_>,
) -> anyhow::Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// `DisableThreadLibraryCalls(hLibModule)`.
pub fn handle_disable_thread_library_calls(
    ctx: &mut HandlerContext<'_>,
) -> anyhow::Result<WinApiHandlerResult> {
    let module = ctx.engine.read_rcx()?;
    let known = crate::dll_lifecycle::disable_thread_calls(ctx.state, module);
    ctx.finish(u64::from(known))
}
