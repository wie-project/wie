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

/// Handles `KERNEL32.dll!IsBadReadPtr` — TRUE when any byte of the range cannot
/// be read.
///
/// One probe per page the range touches, not per byte: a guest that asks about
/// a 1 MiB block costs 256 reads instead of a million, and a fault anywhere in
/// a page is a fault at its first byte for a contiguous range.
pub fn handle_is_bad_read_ptr(ctx: &mut HandlerContext<'_>) -> anyhow::Result<WinApiHandlerResult> {
    /// Host page granularity — the unit a mapping is present or absent in.
    const PAGE_SIZE: u64 = 4096;

    let engine = &mut *ctx.engine;
    let address = engine.read_rcx()?;
    let byte_count = engine.read_rdx()?;
    // A zero-length range touches no memory, so nothing about it can be bad.
    if byte_count == 0 {
        return ctx.finish(0);
    }
    if address == 0 {
        return ctx.finish(1);
    }
    let last = address.wrapping_add(byte_count.saturating_sub(1));
    // A range that wrapped the address space is not a readable block.
    if last < address {
        return ctx.finish(1);
    }
    let last_page = last & !(PAGE_SIZE - 1);
    let mut page = address & !(PAGE_SIZE - 1);
    let mut probe = [0_u8; 1];
    loop {
        // The first probe sits at `address` itself; every later one at a page
        // start, which is what makes a partially-mapped first page correct.
        let at = page.max(address);
        if engine.mem_read(at, &mut probe).is_err() {
            return ctx.finish(1);
        }
        if page >= last_page {
            return ctx.finish(0);
        }
        page = page.saturating_add(PAGE_SIZE);
    }
}

/// `VerifyConsoleIoHandle`: false for output, which makes Wine's CRT use
/// `WriteFile`. Its console path widens "C" locale text byte by byte, garbling
/// the UTF-8 the terminal would otherwise show. True for the input of a pseudo
/// console: a shell completes names only on a console that has `ReadConsole`'s
/// wake-up keys, which the host terminal has not.
pub fn handle_verify_console_io_handle(
    ctx: &mut HandlerContext<'_>,
) -> anyhow::Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let is_input = handle == crate::kernel32::FAKE_STDIN_HANDLE;
    let completes = is_input && ctx.state.console().pty.is_some();
    ctx.finish(u64::from(completes))
}

/// `DisableThreadLibraryCalls(hLibModule)`.
pub fn handle_disable_thread_library_calls(
    ctx: &mut HandlerContext<'_>,
) -> anyhow::Result<WinApiHandlerResult> {
    let module = ctx.engine.read_rcx()?;
    let known = crate::dll_lifecycle::disable_thread_calls(ctx.state, module);
    ctx.finish(u64::from(known))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use wie_cpu::CpuEngine;

    fn write_regs(engine: &mut wie_cpu::IcedCpu, rcx: u64, rdx: u64) {
        engine.write_rcx(rcx).ok();
        engine.write_rdx(rdx).ok();
    }

    /// A readable range inside the mapped guest pages is not bad, a NULL pointer
    /// is, and a range that runs off the end of the mapping is.
    #[test]
    fn is_bad_read_ptr_checks_the_whole_range() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();

        write_regs(&mut engine, 0x3000, 16);
        let mapped = handle_is_bad_read_ptr(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("IsBadReadPtr");
        assert_eq!(mapped.return_value, 0, "mapped guest memory is readable");

        write_regs(&mut engine, 0, 16);
        let null = handle_is_bad_read_ptr(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("IsBadReadPtr");
        assert_eq!(null.return_value, 1);

        // The guest pages end at 0x10_1000; a range that crosses the end is bad.
        write_regs(&mut engine, 0x10_0ff0, 0x100);
        let overrun = handle_is_bad_read_ptr(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("IsBadReadPtr");
        assert_eq!(overrun.return_value, 1);
    }
}
