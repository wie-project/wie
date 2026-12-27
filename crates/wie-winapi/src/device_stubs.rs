//! Handles hardware-probe and optional-service host builtins:
//! `WLANAPI.dll`, `BLUETOOTHAPIS.dll`, `WINSCARD.dll`, and `ODBC32.dll`.
//!
//! Host strategy: pure Rust (zero `unsafe`) over **stateful** device models, not
//! bare `ERROR_NOT_SUPPORTED` probes. The handlers live in one submodule per API
//! ([`wlan`], [`ble`], [`scard`], [`odbc`]) and share the single [`DeviceState`]
//! below, so a guest sees one coherent machine:
//!
//! - **ODBC**: a real in-memory relational engine ([`sql`]). `SQLConnect` attaches
//!   a connection to it, `SQLExecDirect` runs DDL and DML, and a statement keeps
//!   its result set, cursor and column bindings, so the classic
//!   `SQLBindCol`/`SQLFetch` loop hands the guest the rows it inserted.
//! - **Smart cards**: one virtual ISO 7816 card (see [`crate::ctapi32::icc`]),
//!   reachable as a PC/SC reader. `SCardConnect`, `SCardStatus`, `SCardTransmit`
//!   and `SCardGetStatusChange` report that one reader and card, and an APDU runs
//!   the same dispatcher `CT_data` uses.
//! - **WLAN**: one interface whose state, current connection, SSID, channel and
//!   RSSI move as `WlanConnect`/`WlanDisconnect`/`WlanScan` are called, plus a
//!   profile store.
//! - **Bluetooth**: one radio and two paired devices with real
//!   `BLUETOOTH_DEVICE_INFO` records, and discovery/connectable state that
//!   `BluetoothEnableDiscovery` actually changes.
//!
//! Everything a guest dereferences is real guest memory the matching free call
//! releases; handles are opaque host values, as they are on Windows.

use anyhow::Result;
use foldhash::{HashMap, HashMapExt};

use crate::{HandlerContext, WinApiHandlerResult};

mod ble;
mod odbc;
mod scard;
mod sql;
mod wlan;

#[cfg(test)]
mod tests;

pub(crate) const ERROR_SUCCESS: u64 = 0;
pub(crate) const ERROR_INVALID_HANDLE: u64 = 6;
pub(crate) const ERROR_NOT_ENOUGH_MEMORY: u64 = 8;
pub(crate) const ERROR_INVALID_PARAMETER: u64 = 87;
pub(crate) const ERROR_NOT_FOUND: u64 = 1168;
pub(crate) const ERROR_ALREADY_EXISTS: u64 = 183;
pub(crate) const ERROR_BAD_PROFILE: u64 = 1206;
pub(crate) const ERROR_NO_MORE_ITEMS: u32 = 259;
pub(crate) const ERROR_NOT_SUPPORTED: u64 = 50;

/// `sizeof(SCARD_READERSTATE)` on x64.
pub(crate) const READER_STATE_SIZE: u64 = 64;

/// Shared handle table and device models.
#[derive(Debug)]
pub struct DeviceState {
    pub(crate) next_handle: u64,
    pub(crate) wlan_handles: HashMap<u64, u32>,
    pub(crate) wlan: wlan::WlanInterface,
    pub(crate) wlan_notification_callback: u64,
    pub(crate) wlan_notification_context: u64,
    pub(crate) bt_radio_finds: HashMap<u64, bool>,
    pub(crate) bt_device_finds: HashMap<u64, ble::BtFind>,
    pub(crate) bt_radios: HashMap<u64, bool>,
    pub(crate) bt_devices: Vec<ble::BtDevice>,
    pub(crate) bt_discoverable: bool,
    pub(crate) bt_connectable: bool,
    pub(crate) scard_contexts: HashMap<u64, u32>,
    pub(crate) scard_cards: HashMap<u64, u64>,
    pub(crate) odbc_handles: HashMap<u64, odbc::OdbcHandle>,
    pub(crate) database: sql::Database,
}

impl Default for DeviceState {
    fn default() -> Self {
        Self {
            next_handle: 0x5500_0001,
            wlan_handles: HashMap::new(),
            wlan: wlan::WlanInterface::default(),
            wlan_notification_callback: 0,
            wlan_notification_context: 0,
            bt_radio_finds: HashMap::new(),
            bt_device_finds: HashMap::new(),
            bt_radios: HashMap::new(),
            bt_devices: ble::default_devices(),
            bt_discoverable: false,
            bt_connectable: true,
            scard_contexts: HashMap::new(),
            scard_cards: HashMap::new(),
            odbc_handles: HashMap::new(),
            database: sql::Database::default(),
        }
    }
}

impl DeviceState {
    /// Reserve the next make-believe handle value.
    pub(crate) fn alloc_handle(&mut self) -> u64 {
        let h = self.next_handle;
        self.next_handle = h.saturating_add(1);
        h
    }
}

crate::soft_dispatch::soft_exports! {
    // WLANAPI.dll
    ("wlanclosehandle", wlan::handle_close_handle),
    ("wlanconnect", wlan::handle_connect),
    ("wlandeleteprofile", wlan::handle_delete_profile),
    ("wlandisconnect", wlan::handle_disconnect),
    ("wlanenuminterfaces", wlan::handle_enum_interfaces),
    ("wlanfreememory", wlan::handle_free_memory),
    ("wlangetavailablenetworklist", wlan::handle_get_available_network_list),
    ("wlangetprofile", wlan::handle_get_profile),
    ("wlangetprofilelist", wlan::handle_get_profile_list),
    ("wlanopenhandle", wlan::handle_open_handle),
    ("wlanqueryinterface", wlan::handle_query_interface),
    ("wlanregisternotification", wlan::handle_register_notification),
    ("wlanscan", wlan::handle_scan),
    ("wlansetprofile", wlan::handle_set_profile),
    // BLUETOOTHAPIS.dll
    ("bluetoothenablediscovery", ble::handle_enable_discovery),
    ("bluetoothenableincomingconnections", ble::handle_enable_incoming),
    ("bluetoothfinddeviceclose", ble::handle_find_device_close),
    ("bluetoothfindfirstdevice", ble::handle_find_first_device),
    ("bluetoothfindfirstradio", ble::handle_find_first_radio),
    ("bluetoothfindnextdevice", ble::handle_find_next_device),
    ("bluetoothfindnextradio", ble::handle_find_next_radio),
    ("bluetoothfindradioclose", ble::handle_find_radio_close),
    ("bluetoothgetdeviceinfo", ble::handle_get_device_info),
    ("bluetoothgetradioinfo", ble::handle_get_radio_info),
    ("bluetoothisconnectable", ble::handle_is_connectable),
    ("bluetoothisdiscoverable", ble::handle_is_discoverable),
    // WINSCARD.dll
    ("scardbegintransaction", scard::handle_success),
    ("scardcancel", scard::handle_cancel),
    ("scardconnecta", scard::handle_connect),
    ("scardconnectw", scard::handle_connect),
    ("scarddisconnect", scard::handle_disconnect),
    ("scardendtransaction", scard::handle_success),
    ("scardestablishcontext", scard::handle_establish_context),
    ("scardfreememory", scard::handle_free_memory),
    ("scardgetattrib", scard::handle_get_attrib),
    ("scardgetstatuschangea", scard::handle_get_status_change),
    ("scardgetstatuschangew", scard::handle_get_status_change),
    ("scardisvalidcontext", scard::handle_is_valid_context),
    ("scardlistcardsa", scard::handle_list_cards),
    ("scardlistcardsw", scard::handle_list_cards),
    ("scardlistreadergroupsa", scard::handle_list_groups_a),
    ("scardlistreadergroupsw", scard::handle_list_groups_w),
    ("scardlistreadersa", scard::handle_list_readers_a),
    ("scardlistreadersw", scard::handle_list_readers_w),
    ("scardreconnect", scard::handle_reconnect),
    ("scardreleasecontext", scard::handle_release_context),
    ("scardsetattrib", scard::handle_set_attrib),
    ("scardstatusa", scard::handle_status),
    ("scardstatusw", scard::handle_status),
    ("scardtransmit", scard::handle_transmit),
    // ODBC32.dll
    ("sqlallochandle", odbc::handle_alloc_handle),
    ("sqlbindcol", odbc::handle_bind_col),
    ("sqlclosecursor", odbc::handle_close_cursor),
    ("sqlconnect", odbc::handle_connect),
    ("sqlconnectw", odbc::handle_connect),
    ("sqldatasources", odbc::handle_no_data),
    ("sqldatasourcesw", odbc::handle_no_data),
    ("sqldescribecol", odbc::handle_describe_col),
    ("sqldescribecolw", odbc::handle_describe_col_w),
    ("sqldisconnect", odbc::handle_disconnect),
    ("sqldriverconnect", odbc::handle_driver_connect),
    ("sqldriverconnectw", odbc::handle_driver_connect),
    ("sqldrivers", odbc::handle_no_data),
    ("sqldriversw", odbc::handle_no_data),
    ("sqlexecdirect", odbc::handle_exec_direct),
    ("sqlexecdirectw", odbc::handle_exec_direct_w),
    ("sqlexecute", odbc::handle_execute),
    ("sqlfetch", odbc::handle_fetch),
    ("sqlfreehandle", odbc::handle_free_handle),
    ("sqlfreestmt", odbc::handle_free_stmt),
    ("sqlgetconnectattr", odbc::handle_get_connect_attr),
    ("sqlgetconnectattrw", odbc::handle_get_connect_attr),
    ("sqlgetdata", odbc::handle_get_data),
    ("sqlgetdiagrec", odbc::handle_get_diag_rec_a),
    ("sqlgetdiagrecw", odbc::handle_get_diag_rec_w),
    ("sqlgetenvattr", odbc::handle_get_env_attr),
    ("sqlgetstmtattr", odbc::handle_success),
    ("sqlnumresultcols", odbc::handle_num_result_cols),
    ("sqlprepare", odbc::handle_prepare),
    ("sqlpreparew", odbc::handle_prepare_w),
    ("sqlrowcount", odbc::handle_row_count),
    ("sqlsetconnectattr", odbc::handle_set_connect_attr),
    ("sqlsetconnectattrw", odbc::handle_set_connect_attr),
    ("sqlsetenvattr", odbc::handle_set_env_attr),
    ("sqlsetstmtattr", odbc::handle_success),
    ("sqltables", odbc::handle_tables),
    ("sqltablesw", odbc::handle_tables),
}

/// Dispatch a `WLANAPI` / `BLUETOOTHAPIS` / `WINSCARD` / `ODBC32` export.
pub fn dispatch_device_stubs(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

// ── Shared guest-memory helpers ─────────────────────────────────────────────

/// Allocate `size` zeroed bytes from the session heap, or 0.
pub(crate) fn alloc_zeroed(ctx: &mut HandlerContext<'_>, size: u64) -> u64 {
    ctx.state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .alloc_coherent(&mut *ctx.engine, size.max(1))
}

/// Release a block [`alloc_zeroed`] handed out (a zero pointer is a no-op).
pub(crate) fn free_block(ctx: &mut HandlerContext<'_>, address: u64) {
    if address == 0 {
        return;
    }
    let _released = ctx
        .state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .free(address);
}

/// Write a UTF-16 string into a fixed `WCHAR[count]` field at `offset` of `raw`.
pub(crate) fn write_wide_field(raw: &mut [u8], offset: usize, text: &str, count: usize) {
    for (index, unit) in text
        .encode_utf16()
        .take(count.saturating_sub(1))
        .enumerate()
    {
        let at = offset.saturating_add(index * 2);
        if let Some(slot) = raw.get_mut(at..at + 2) {
            slot.copy_from_slice(&unit.to_le_bytes());
        }
    }
}

/// The bytes of a guest `WCHAR` multi-string (one string plus the two NULs that
/// terminate the list).
pub(crate) fn wide_multistring(items: &[&str]) -> Vec<u8> {
    let mut units: Vec<u16> = Vec::new();
    for item in items {
        units.extend(item.encode_utf16());
        units.push(0);
    }
    units.push(0);
    units.iter().flat_map(|unit| unit.to_le_bytes()).collect()
}

/// The bytes of a guest ANSI multi-string.
pub(crate) fn ansi_multistring(items: &[&str]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for item in items {
        bytes.extend_from_slice(item.as_bytes());
        bytes.push(0);
    }
    bytes.push(0);
    bytes
}
