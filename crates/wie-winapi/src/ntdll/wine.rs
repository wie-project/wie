//! `__wine_dbg_*`: the debug channel Wine's own PE builds import from ntdll.

use anyhow::{Context, Result};

use crate::guest_string::read_ansi_lossy;
use crate::{HandlerContext, WinApiHandlerResult};

/// Longest debug line Wine formats before it calls `__wine_dbg_output`.
const MAX_DEBUG_TEXT: usize = 1024;

/// `__WINE_DBCL_FIXME` and `__WINE_DBCL_ERR`: the classes below `WARN`.
const ENABLED_CLASSES: u8 = 0b0011;

/// `__wine_dbg_get_channel_flags`: only FIXME and ERR are on.
pub(super) fn handle_get_channel_flags(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(u64::from(ENABLED_CLASSES))
}

/// `__wine_dbg_header(cls, channel, function)`: -1 drops the message. Channels
/// start with every class set, and their first byte is the flags the inline
/// check reads, so storing the real set keeps TRACE and WARN from calling again.
pub(super) fn handle_header(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let class = ctx.engine.read_rcx()? & 0xff;
    let channel = ctx.engine.read_rdx()?;
    if channel != 0 {
        ctx.engine.mem_write(channel, &[ENABLED_CLASSES])?;
    }
    let enabled = class < 8 && ENABLED_CLASSES & (1 << class) != 0;
    ctx.finish(if enabled { 0 } else { u64::from(u32::MAX) })
}

/// `__wine_dbg_output`: forward Wine's own diagnostics to the host log, where
/// they name the behaviour Wine finds missing in WIE.
pub(super) fn handle_output(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let text_va = ctx.engine.read_rcx()?;
    let text = read_ansi_lossy(ctx.engine, text_va, MAX_DEBUG_TEXT)
        .context("failed to read __wine_dbg_output text")?;
    tracing::debug!(target: "wine_dbg", "{}", text.trim_end());
    ctx.finish(u64::try_from(text.len()).unwrap_or(0))
}

/// `__wine_dbg_strdup`: Wine passes a stack buffer and keeps the result, so the
/// copy has to outlive the call. It is never freed; only FIXME and ERR
/// messages reach it.
pub(super) fn handle_strdup(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let source = ctx.engine.read_rcx()?;
    let mut bytes = read_ansi_lossy(ctx.engine, source, MAX_DEBUG_TEXT)
        .context("failed to read __wine_dbg_strdup source")?
        .into_bytes();
    bytes.push(0);
    let size = u64::try_from(bytes.len()).context("__wine_dbg_strdup length")?;
    let copy = ctx
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .alloc_coherent(ctx.engine, size);
    if copy != 0 {
        ctx.engine.mem_write(copy, &bytes)?;
    }
    ctx.finish(copy)
}

/// `ntdll!_vsnprintf(buffer, count, format, args)`: Wine formats its own debug
/// messages through it. The text is copied unexpanded, which keeps a FIXME
/// recognisable without a formatter on the host.
pub(super) fn handle_vsnprintf(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let buffer = ctx.engine.read_rcx()?;
    let count = usize::try_from(ctx.engine.read_rdx()?).unwrap_or(0);
    let format = ctx.engine.read_r8()?;
    let mut text = read_ansi_lossy(ctx.engine, format, MAX_DEBUG_TEXT)
        .context("failed to read _vsnprintf format")?
        .into_bytes();
    let length = text.len();
    text.push(0);
    if buffer != 0
        && let Some(fits) = text.get(..text.len().min(count))
    {
        ctx.engine.mem_write(buffer, fits)?;
    }
    // Truncation reports -1, as the msvcrt contract has it.
    ctx.finish(if length < count {
        u64::try_from(length).unwrap_or(0)
    } else {
        u64::from(u32::MAX)
    })
}
