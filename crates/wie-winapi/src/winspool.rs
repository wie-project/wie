//! Handles `WINSPOOL.DRV` — Windows Print Spooler APIs (string dispatch).
//!
//! Wine 11.0's `winspool.drv` calls CUPS through a unixlib. On WIE, printing
//! panels live on the host (`wie-cli/src/gui/print.rs`), while spooler queries
//! (`EnumPrinters`, `GetDefaultPrinter`, `OpenPrinter`, `DocumentProperties`,
//! `StartDocPrinter`, `WritePrinter`) return honest empty/stub answers so apps
//! probing printers or exporting documents do not fail on missing DLLs.

use anyhow::Result;

use crate::guest_memory::write_u32;
use crate::{HandlerContext, WinApiHandlerResult};

const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_INVALID_PRINTER_NAME: u32 = 1801;

crate::soft_dispatch::soft_exports! {
    ("closeprinter", handle_return_true),
    ("devicecapabilitiesa", handle_return_neg1),
    ("devicecapabilitiesw", handle_return_neg1),
    ("documentpropertiesa", handle_return_neg1),
    ("documentpropertiesw", handle_return_neg1),
    ("enddocprinter", handle_return_true),
    ("endpageprinter", handle_return_true),
    ("enumprintersa", handle_enum_printers),
    ("enumprintersw", handle_enum_printers),
    ("getdefaultprintera", handle_get_default_printer),
    ("getdefaultprinterw", handle_get_default_printer),
    ("getprintera", handle_fail_invalid_printer),
    ("getprinterdrivera", handle_fail_invalid_printer),
    ("getprinterdriverw", handle_fail_invalid_printer),
    ("getprinterw", handle_fail_invalid_printer),
    ("openprintera", handle_fail_invalid_printer),
    ("openprinterw", handle_fail_invalid_printer),
    ("setdefaultprintera", handle_fail_invalid_printer),
    ("setdefaultprinterw", handle_fail_invalid_printer),
    ("startdocprintera", handle_fail_invalid_printer),
    ("startdocprinterw", handle_fail_invalid_printer),
    ("startpageprinter", handle_return_false),
    ("writeprinter", handle_return_false),
}

/// Dispatch a `WINSPOOL.DRV` export by name (case-insensitive).
pub fn dispatch_winspool(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

/// `BOOL EnumPrintersW/A(DWORD Flags, LPTSTR Name, DWORD Level, LPBYTE pPrinterEnum,
/// DWORD cbBuf, LPDWORD pcbNeeded, LPDWORD pcReturned)` — 0 printers.
fn handle_enum_printers(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let needed_ptr = crate::win64_args::arg(&mut *ctx.engine, 5)?;
    let returned_ptr = crate::win64_args::arg(&mut *ctx.engine, 6)?;
    if needed_ptr != 0 {
        write_u32(&mut *ctx.engine, needed_ptr, 0)?;
    }
    if returned_ptr != 0 {
        write_u32(&mut *ctx.engine, returned_ptr, 0)?;
    }
    ctx.finish(1)
}

/// `BOOL GetDefaultPrinterW/A(LPTSTR pszBuffer, LPDWORD pcchBuffer)` — no default printer.
fn handle_get_default_printer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_FILE_NOT_FOUND);
    ctx.finish(0)
}

fn handle_fail_invalid_printer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_INVALID_PRINTER_NAME);
    ctx.finish(0)
}

fn handle_return_true(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

fn handle_return_false(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

fn handle_return_neg1(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(u64::MAX)
}
