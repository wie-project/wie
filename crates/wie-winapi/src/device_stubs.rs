//! Handles hardware-probe and optional-service host builtins:
//! `WLANAPI.dll`, `BLUETOOTHAPIS.dll`, `WINSCARD.dll`, and `ODBC32.dll`.
//!
//! Each returns honest empty-device-list or service-unavailable status codes
//! so applications probing optional peripherals do not crash on missing DLLs.

use anyhow::Result;

use crate::guest_memory::{write_u32, write_u64};
use crate::{HandlerContext, WinApiHandlerResult};

const ERROR_SUCCESS: u64 = 0;
const ERROR_NO_MORE_ITEMS: u32 = 259;
const SCARD_E_NO_SERVICE: u64 = 0x8010_001D;
const SQL_ERROR: u64 = 0xFFFF; // (SQLRETURN)(-1)

crate::soft_dispatch::soft_exports! {
    // WLANAPI.dll
    ("wlanclosehandle", handle_ret_zero),
    ("wlanenuminterfaces", handle_wlan_enum_interfaces),
    ("wlanfreememory", handle_ret_zero),
    ("wlanopenhandle", handle_wlan_open_handle),
    ("wlanqueryinterface", handle_ret_not_supported),
    // BLUETOOTHAPIS.dll
    ("bluetoothfindfirstdevice", handle_bt_no_more),
    ("bluetoothfindfirstradio", handle_bt_no_more),
    ("bluetoothfinddeviceclose", handle_ret_one),
    ("bluetoothfindradioclose", handle_ret_one),
    ("bluetoothgetdeviceinfo", handle_ret_not_supported),
    ("bluetoothgetradioinfo", handle_ret_not_supported),
    // WINSCARD.dll
    ("scardestablishcontext", handle_scard_no_service),
    ("scardlistreadersa", handle_scard_no_service),
    ("scardlistreadersw", handle_scard_no_service),
    ("scardreleasecontext", handle_ret_zero),
    // ODBC32.dll
    ("sqlallochandle", handle_sql_error),
    ("sqlconnect", handle_sql_error),
    ("sqlconnectw", handle_sql_error),
    ("sqldisconnect", handle_ret_zero),
    ("sqldriverconnect", handle_sql_error),
    ("sqldriverconnectw", handle_sql_error),
    ("sqlfreehandle", handle_ret_zero),
}

/// Dispatch a `WLANAPI` / `BLUETOOTHAPIS` / `WINSCARD` / `ODBC32` export.
pub fn dispatch_device_stubs(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

fn handle_wlan_open_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ver_out = ctx.engine.read_r8()?;
    let handle_out = ctx.engine.read_r9()?;
    if ver_out != 0 {
        write_u32(&mut *ctx.engine, ver_out, 2)?;
    }
    if handle_out != 0 {
        write_u64(&mut *ctx.engine, handle_out, 0x5500_0001)?;
    }
    ctx.finish(ERROR_SUCCESS)
}

fn handle_wlan_enum_interfaces(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let list_out = ctx.engine.read_r8()?;
    if list_out != 0 {
        let buf = ctx
            .state
            .heap_state
            .heap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .alloc_coherent(&mut *ctx.engine, 16);
        if buf != 0 {
            write_u32(&mut *ctx.engine, buf, 0)?; // dwNumberOfItems = 0
            write_u32(&mut *ctx.engine, buf + 4, 0)?; // dwIndex = 0
            write_u64(&mut *ctx.engine, list_out, buf)?;
        }
    }
    ctx.finish(ERROR_SUCCESS)
}

fn handle_bt_no_more(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_NO_MORE_ITEMS);
    ctx.finish(0)
}

fn handle_scard_no_service(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(SCARD_E_NO_SERVICE)
}

fn handle_sql_error(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(SQL_ERROR)
}

fn handle_ret_zero(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

fn handle_ret_one(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

fn handle_ret_not_supported(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(50) // ERROR_NOT_SUPPORTED
}
