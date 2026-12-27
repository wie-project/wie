//! Handles hardware-probe and optional-service host builtins:
//! `WLANAPI.dll`, `BLUETOOTHAPIS.dll`, `WINSCARD.dll`, and `ODBC32.dll`.
//!
//! Host strategy: pure Rust (zero `unsafe`) with stateful handle tables so
//! applications querying Wi-Fi interfaces, Bluetooth radios, smart-card
//! contexts, or ODBC environments get coherent handles, populated descriptors,
//! and proper Windows/SQLSTATE error semantics.

use ahash::{HashMap, HashMapExt};
use anyhow::Result;

use crate::guest_memory::{read_u32, write_bytes, write_u16, write_u32, write_u64};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const ERROR_SUCCESS: u64 = 0;
const ERROR_INVALID_HANDLE: u64 = 6;
const ERROR_NOT_SUPPORTED: u64 = 50;
const ERROR_INVALID_PARAMETER: u64 = 87;
const ERROR_NO_MORE_ITEMS: u32 = 259;

const SCARD_S_SUCCESS: u64 = 0;
const SCARD_E_INVALID_HANDLE: u64 = 0x8010_0003;
const SCARD_E_INVALID_PARAMETER: u64 = 0x8010_0004;
const SCARD_E_INSUFFICIENT_BUFFER: u64 = 0x8010_0008;
const SCARD_E_NO_SMARTCARD: u64 = 0x8010_000C;
const SCARD_E_NO_READERS_AVAILABLE: u64 = 0x8010_002E;
const SCARD_AUTOALLOCATE: u32 = 0xFFFF_FFFF;

const SQL_SUCCESS: u64 = 0;
const SQL_NO_DATA: u64 = 100;
const SQL_ERROR: u64 = 0xFFFF; // (SQLRETURN)(-1)
const SQL_INVALID_HANDLE: u64 = 0xFFFE; // (SQLRETURN)(-2)

const SQL_HANDLE_ENV: u16 = 1;
const SQL_HANDLE_DBC: u16 = 2;
const SQL_HANDLE_STMT: u16 = 3;
const SQL_HANDLE_DESC: u16 = 4;

const WLAN_IFACE_GUID: [u8; 16] = [
    0x57, 0x49, 0x45, 0x10, 0xF1, 0xAA, 0x4B, 0x40, 0x80, 0x01, 0x00, 0xAA, 0x00, 0x57, 0x49, 0x46,
];

#[derive(Debug, Clone)]
struct OdbcHandle {
    kind: u16,
    parent: u64,
    odbc_version: u32,
    last_sqlstate: [u8; 5],
    last_message: String,
    connected: bool,
}

/// Stateful handle tables for `wlanapi`, `bluetoothapis`, `winscard`, and `odbc32`.
#[derive(Debug)]
pub struct DeviceState {
    next_handle: u64,
    wlan_handles: HashMap<u64, u32>,
    bt_radio_finds: HashMap<u64, bool>,
    bt_device_finds: HashMap<u64, bool>,
    bt_radios: HashMap<u64, bool>,
    bt_discoverable: bool,
    bt_connectable: bool,
    scard_contexts: HashMap<u64, u32>,
    odbc_handles: HashMap<u64, OdbcHandle>,
}

impl Default for DeviceState {
    fn default() -> Self {
        Self {
            next_handle: 0x5500_0001,
            wlan_handles: HashMap::new(),
            bt_radio_finds: HashMap::new(),
            bt_device_finds: HashMap::new(),
            bt_radios: HashMap::new(),
            bt_discoverable: false,
            bt_connectable: true,
            scard_contexts: HashMap::new(),
            odbc_handles: HashMap::new(),
        }
    }
}

impl DeviceState {
    fn alloc_handle(&mut self) -> u64 {
        let h = self.next_handle;
        self.next_handle = h.saturating_add(1);
        h
    }
}

crate::soft_dispatch::soft_exports! {
    // WLANAPI.dll
    ("wlanclosehandle", handle_wlan_close_handle),
    ("wlanenuminterfaces", handle_wlan_enum_interfaces),
    ("wlanfreememory", handle_wlan_free_memory),
    ("wlangetavailablenetworklist", handle_wlan_get_available_network_list),
    ("wlanopenhandle", handle_wlan_open_handle),
    ("wlanqueryinterface", handle_wlan_query_interface),
    ("wlanregisternotification", handle_wlan_register_notification),
    // BLUETOOTHAPIS.dll
    ("bluetoothenablediscovery", handle_bt_enable_discovery),
    ("bluetoothenableincomingconnections", handle_bt_enable_incoming),
    ("bluetoothfinddeviceclose", handle_bt_find_device_close),
    ("bluetoothfindfirstdevice", handle_bt_find_first_device),
    ("bluetoothfindfirstradio", handle_bt_find_first_radio),
    ("bluetoothfindnextdevice", handle_bt_find_next_device),
    ("bluetoothfindnextradio", handle_bt_find_next_radio),
    ("bluetoothfindradioclose", handle_bt_find_radio_close),
    ("bluetoothgetdeviceinfo", handle_bt_get_device_info),
    ("bluetoothgetradioinfo", handle_bt_get_radio_info),
    ("bluetoothisconnectable", handle_bt_is_connectable),
    ("bluetoothisdiscoverable", handle_bt_is_discoverable),
    // WINSCARD.dll
    ("scardcancel", handle_scard_cancel),
    ("scardconnecta", handle_scard_no_smartcard),
    ("scardconnectw", handle_scard_no_smartcard),
    ("scarddisconnect", handle_scard_success),
    ("scardestablishcontext", handle_scard_establish_context),
    ("scardfreememory", handle_scard_free_memory),
    ("scardgetstatuschangea", handle_scard_success),
    ("scardgetstatuschangew", handle_scard_success),
    ("scardisvalidcontext", handle_scard_is_valid_context),
    ("scardlistreadergroupsa", handle_scard_list_groups_a),
    ("scardlistreadergroupsw", handle_scard_list_groups_w),
    ("scardlistreadersa", handle_scard_list_readers_a),
    ("scardlistreadersw", handle_scard_list_readers_w),
    ("scardreleasecontext", handle_scard_release_context),
    ("scardtransmit", handle_scard_no_smartcard),
    // ODBC32.dll
    ("sqlallochandle", handle_sql_alloc_handle),
    ("sqlclosecursor", handle_sql_success),
    ("sqlconnect", handle_sql_connect),
    ("sqlconnectw", handle_sql_connect),
    ("sqldatasources", handle_sql_no_data),
    ("sqldatasourcesw", handle_sql_no_data),
    ("sqldisconnect", handle_sql_disconnect),
    ("sqldriverconnect", handle_sql_connect),
    ("sqldriverconnectw", handle_sql_connect),
    ("sqldrivers", handle_sql_no_data),
    ("sqldriversw", handle_sql_no_data),
    ("sqlexecdirect", handle_sql_exec_direct),
    ("sqlexecdirectw", handle_sql_exec_direct),
    ("sqlfetch", handle_sql_no_data),
    ("sqlfreehandle", handle_sql_free_handle),
    ("sqlgetconnectattr", handle_sql_get_connect_attr),
    ("sqlgetconnectattrw", handle_sql_get_connect_attr),
    ("sqlgetdiagrec", handle_sql_get_diag_rec_a),
    ("sqlgetdiagrecw", handle_sql_get_diag_rec_w),
    ("sqlgetenvattr", handle_sql_get_env_attr),
    ("sqlnumresultcols", handle_sql_num_result_cols),
    ("sqlsetconnectattr", handle_sql_set_connect_attr),
    ("sqlsetconnectattrw", handle_sql_set_connect_attr),
    ("sqlsetenvattr", handle_sql_set_env_attr),
}

/// Dispatch a `WLANAPI` / `BLUETOOTHAPIS` / `WINSCARD` / `ODBC32` export.
pub fn dispatch_device_stubs(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

// ── WLANAPI.dll ───────────────────────────────────────────────────────────────

fn handle_wlan_open_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let client_ver = crate::kernel32::low_u32(ctx.engine.read_rcx()?, "WlanOpenHandle")?;
    let ver_out = ctx.engine.read_r8()?;
    let handle_out = ctx.engine.read_r9()?;
    if ver_out == 0 || handle_out == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let negotiated = if client_ver == 1 { 1 } else { 2 };
    let h = ctx.state.devices().alloc_handle();
    ctx.state.devices().wlan_handles.insert(h, negotiated);
    write_u32(&mut *ctx.engine, ver_out, negotiated)?;
    write_u64(&mut *ctx.engine, handle_out, h)?;
    ctx.finish(ERROR_SUCCESS)
}

fn handle_wlan_close_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let removed = ctx.state.devices().wlan_handles.remove(&h).is_some();
    ctx.finish(if removed {
        ERROR_SUCCESS
    } else {
        ERROR_INVALID_HANDLE
    })
}

/// `DWORD WlanEnumInterfaces(HANDLE hClientHandle, PVOID pReserved, PWLAN_INTERFACE_INFO_LIST *ppInterfaceList)`
fn handle_wlan_enum_interfaces(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let list_out = ctx.engine.read_r8()?;
    if !ctx.state.devices().wlan_handles.contains_key(&h) {
        return ctx.finish(ERROR_INVALID_HANDLE);
    }
    if list_out == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    // WLAN_INTERFACE_INFO_LIST: dwNumberOfItems(4) + dwIndex(4) + 1 * WLAN_INTERFACE_INFO(532) = 540
    let buf = ctx
        .state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .alloc_coherent(&mut *ctx.engine, 540);
    if buf == 0 {
        return ctx.finish(ERROR_NOT_SUPPORTED);
    }
    let mut raw = vec![0u8; 540];
    raw[0..4].copy_from_slice(&1u32.to_le_bytes()); // dwNumberOfItems = 1
    raw[4..8].copy_from_slice(&0u32.to_le_bytes()); // dwIndex = 0
    raw[8..24].copy_from_slice(&WLAN_IFACE_GUID);
    for (i, ch) in "WIE Virtual Wi-Fi Adapter".encode_utf16().enumerate() {
        let off = 24 + i * 2;
        if off + 2 <= 536 {
            raw[off..off + 2].copy_from_slice(&ch.to_le_bytes());
        }
    }
    raw[536..540].copy_from_slice(&1u32.to_le_bytes()); // wlan_interface_state_connected
    write_bytes(&mut *ctx.engine, buf, &raw)?;
    write_u64(&mut *ctx.engine, list_out, buf)?;
    ctx.finish(ERROR_SUCCESS)
}

/// `DWORD WlanQueryInterface(HANDLE hClientHandle, const GUID *pInterfaceGuid, WLAN_INTF_OPCODE OpCode, PVOID pReserved, PDWORD pdwDataSize, PVOID *ppData, PWLAN_OPCODE_VALUE_TYPE pWlanOpcodeValueType)`
fn handle_wlan_query_interface(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let opcode = crate::kernel32::low_u32(ctx.engine.read_r8()?, "WlanQueryInterface")?;
    let size_out = arg(&mut *ctx.engine, 4)?;
    let data_out = arg(&mut *ctx.engine, 5)?;
    let vtype_out = arg(&mut *ctx.engine, 6)?;
    if !ctx.state.devices().wlan_handles.contains_key(&h) {
        return ctx.finish(ERROR_INVALID_HANDLE);
    }
    if size_out == 0 || data_out == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    // 6 = wlan_intf_opcode_interface_state, 8 = wlan_intf_opcode_channel_number
    let val: u32 = match opcode {
        6 => 1, // wlan_interface_state_connected
        8 => 6, // 2.4 GHz channel 6
        _ => return ctx.finish(ERROR_NOT_SUPPORTED),
    };
    let buf = ctx
        .state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .alloc_coherent(&mut *ctx.engine, 4);
    if buf == 0 {
        return ctx.finish(ERROR_NOT_SUPPORTED);
    }
    write_u32(&mut *ctx.engine, buf, val)?;
    write_u32(&mut *ctx.engine, size_out, 4)?;
    write_u64(&mut *ctx.engine, data_out, buf)?;
    if vtype_out != 0 {
        write_u32(&mut *ctx.engine, vtype_out, 1)?; // wlan_opcode_value_type_query_only
    }
    ctx.finish(ERROR_SUCCESS)
}

fn handle_wlan_get_available_network_list(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let list_out = arg(&mut *ctx.engine, 4)?;
    if !ctx.state.devices().wlan_handles.contains_key(&h) {
        return ctx.finish(ERROR_INVALID_HANDLE);
    }
    if list_out == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let buf = ctx
        .state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .alloc_coherent(&mut *ctx.engine, 16);
    if buf != 0 {
        write_u32(&mut *ctx.engine, buf, 0)?; // dwNumberOfItems = 0
        write_u32(&mut *ctx.engine, buf + 4, 0)?;
        write_u64(&mut *ctx.engine, list_out, buf)?;
    }
    ctx.finish(ERROR_SUCCESS)
}

fn handle_wlan_register_notification(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let prev_out = arg(&mut *ctx.engine, 5)?;
    if !ctx.state.devices().wlan_handles.contains_key(&h) {
        return ctx.finish(ERROR_INVALID_HANDLE);
    }
    if prev_out != 0 {
        write_u32(&mut *ctx.engine, prev_out, 0)?;
    }
    ctx.finish(ERROR_SUCCESS)
}

fn handle_wlan_free_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ptr = ctx.engine.read_rcx()?;
    if ptr != 0 {
        let _ = ctx
            .state
            .heap_state
            .heap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .free(ptr);
    }
    ctx.finish(0)
}

// ── BLUETOOTHAPIS.dll ─────────────────────────────────────────────────────────

/// `HBLUETOOTH_RADIO_FIND BluetoothFindFirstRadio(const BLUETOOTH_FIND_RADIO_PARAMS *pbtfrp, HANDLE *phRadio)`
fn handle_bt_find_first_radio(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ph_radio = ctx.engine.read_rdx()?;
    if ph_radio == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER as u32);
        return ctx.finish(0);
    }
    let radio_h = ctx.state.devices().alloc_handle();
    let find_h = ctx.state.devices().alloc_handle();
    ctx.state.devices().bt_radios.insert(radio_h, true);
    ctx.state.devices().bt_radio_finds.insert(find_h, true);
    write_u64(&mut *ctx.engine, ph_radio, radio_h)?;
    ctx.finish(find_h)
}

fn handle_bt_find_next_radio(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_NO_MORE_ITEMS);
    ctx.finish(0)
}

fn handle_bt_find_radio_close(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let ok = ctx.state.devices().bt_radio_finds.remove(&h).is_some();
    ctx.finish(u64::from(ok))
}

fn handle_bt_find_first_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_NO_MORE_ITEMS);
    ctx.finish(0)
}

fn handle_bt_find_next_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_NO_MORE_ITEMS);
    ctx.finish(0)
}

fn handle_bt_find_device_close(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let _ = ctx.state.devices().bt_device_finds.remove(&h);
    ctx.finish(1)
}

/// `DWORD BluetoothGetRadioInfo(HANDLE hRadio, PBLUETOOTH_RADIO_INFO pRadioInfo)`
fn handle_bt_get_radio_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let info_ptr = ctx.engine.read_rdx()?;
    if info_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    // BLUETOOTH_RADIO_INFO (520 bytes on x64):
    // dwSize@0 (u32=520), pad@4, address@8 (u64), szName@16 ([u16; 248]),
    // ulClassofDevice@512 (u32), lmpSubversion@516 (u16), manufacturer@518 (u16)
    let mut raw = vec![0u8; 520];
    raw[0..4].copy_from_slice(&520u32.to_le_bytes());
    raw[8..16].copy_from_slice(&0x0000_5749_4500_0001u64.to_le_bytes());
    for (i, ch) in "WIE Bluetooth Radio".encode_utf16().enumerate() {
        let off = 16 + i * 2;
        if off + 2 <= 510 {
            raw[off..off + 2].copy_from_slice(&ch.to_le_bytes());
        }
    }
    raw[512..516].copy_from_slice(&0x0000_0104u32.to_le_bytes()); // Desktop computer
    raw[516..518].copy_from_slice(&0x000Au16.to_le_bytes()); // LMP 5.0
    raw[518..520].copy_from_slice(&0x004Cu16.to_le_bytes()); // Apple Inc. Bluetooth SIG ID
    write_bytes(&mut *ctx.engine, info_ptr, &raw)?;
    ctx.finish(ERROR_SUCCESS)
}

fn handle_bt_get_device_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(ERROR_NOT_SUPPORTED)
}

fn handle_bt_is_connectable(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let val = ctx.state.devices().bt_connectable;
    ctx.finish(u64::from(val))
}

fn handle_bt_is_discoverable(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let val = ctx.state.devices().bt_discoverable;
    ctx.finish(u64::from(val))
}

fn handle_bt_enable_discovery(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let enable = ctx.engine.read_rdx()? != 0;
    let prev = ctx.state.devices().bt_discoverable;
    ctx.state.devices().bt_discoverable = enable;
    ctx.finish(u64::from(prev))
}

fn handle_bt_enable_incoming(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let enable = ctx.engine.read_rdx()? != 0;
    let prev = ctx.state.devices().bt_connectable;
    ctx.state.devices().bt_connectable = enable;
    ctx.finish(u64::from(prev))
}

// ── WINSCARD.dll ──────────────────────────────────────────────────────────────

/// `LONG SCardEstablishContext(DWORD dwScope, LPCVOID pvReserved1, LPCVOID pvReserved2, LPSCARDCONTEXT phContext)`
fn handle_scard_establish_context(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let scope = crate::kernel32::low_u32(ctx.engine.read_rcx()?, "SCardEstablishContext")?;
    let ph_ctx = ctx.engine.read_r9()?;
    if ph_ctx == 0 {
        return ctx.finish(SCARD_E_INVALID_PARAMETER);
    }
    let h = ctx.state.devices().alloc_handle();
    ctx.state.devices().scard_contexts.insert(h, scope);
    write_u64(&mut *ctx.engine, ph_ctx, h)?;
    ctx.finish(SCARD_S_SUCCESS)
}

fn handle_scard_release_context(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let removed = ctx.state.devices().scard_contexts.remove(&h).is_some();
    ctx.finish(if removed {
        SCARD_S_SUCCESS
    } else {
        SCARD_E_INVALID_HANDLE
    })
}

fn handle_scard_is_valid_context(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let valid = ctx.state.devices().scard_contexts.contains_key(&h);
    ctx.finish(if valid {
        SCARD_S_SUCCESS
    } else {
        SCARD_E_INVALID_HANDLE
    })
}

fn handle_scard_cancel(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let valid = ctx.state.devices().scard_contexts.contains_key(&h);
    ctx.finish(if valid {
        SCARD_S_SUCCESS
    } else {
        SCARD_E_INVALID_HANDLE
    })
}

fn handle_scard_free_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ptr = ctx.engine.read_rdx()?;
    if ptr != 0 {
        let _ = ctx
            .state
            .heap_state
            .heap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .free(ptr);
    }
    ctx.finish(SCARD_S_SUCCESS)
}

fn write_scard_multistring_a(
    ctx: &mut HandlerContext<'_>,
    buf_ptr: u64,
    pcch: u64,
    items: &[&str],
) -> Result<WinApiHandlerResult> {
    if pcch == 0 {
        return ctx.finish(SCARD_E_INVALID_PARAMETER);
    }
    let mut bytes = Vec::new();
    for item in items {
        bytes.extend_from_slice(item.as_bytes());
        bytes.push(0);
    }
    bytes.push(0);
    let needed = bytes.len() as u32;
    let cap = read_u32(&mut *ctx.engine, pcch)?;
    if cap == SCARD_AUTOALLOCATE {
        if buf_ptr == 0 {
            return ctx.finish(SCARD_E_INVALID_PARAMETER);
        }
        let alloc = ctx
            .state
            .heap_state
            .heap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .alloc_coherent(&mut *ctx.engine, bytes.len() as u64);
        if alloc == 0 {
            return ctx.finish(SCARD_E_INSUFFICIENT_BUFFER);
        }
        write_bytes(&mut *ctx.engine, alloc, &bytes)?;
        write_u64(&mut *ctx.engine, buf_ptr, alloc)?;
        write_u32(&mut *ctx.engine, pcch, needed)?;
        return ctx.finish(SCARD_S_SUCCESS);
    }
    write_u32(&mut *ctx.engine, pcch, needed)?;
    if buf_ptr == 0 {
        return ctx.finish(SCARD_S_SUCCESS);
    }
    if cap < needed {
        return ctx.finish(SCARD_E_INSUFFICIENT_BUFFER);
    }
    write_bytes(&mut *ctx.engine, buf_ptr, &bytes)?;
    ctx.finish(SCARD_S_SUCCESS)
}

fn write_scard_multistring_w(
    ctx: &mut HandlerContext<'_>,
    buf_ptr: u64,
    pcch: u64,
    items: &[&str],
) -> Result<WinApiHandlerResult> {
    if pcch == 0 {
        return ctx.finish(SCARD_E_INVALID_PARAMETER);
    }
    let mut units: Vec<u16> = Vec::new();
    for item in items {
        units.extend(item.encode_utf16());
        units.push(0);
    }
    units.push(0);
    let needed = units.len() as u32;
    let raw: Vec<u8> = units.iter().flat_map(|c| c.to_le_bytes()).collect();
    let cap = read_u32(&mut *ctx.engine, pcch)?;
    if cap == SCARD_AUTOALLOCATE {
        if buf_ptr == 0 {
            return ctx.finish(SCARD_E_INVALID_PARAMETER);
        }
        let alloc = ctx
            .state
            .heap_state
            .heap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .alloc_coherent(&mut *ctx.engine, raw.len() as u64);
        if alloc == 0 {
            return ctx.finish(SCARD_E_INSUFFICIENT_BUFFER);
        }
        write_bytes(&mut *ctx.engine, alloc, &raw)?;
        write_u64(&mut *ctx.engine, buf_ptr, alloc)?;
        write_u32(&mut *ctx.engine, pcch, needed)?;
        return ctx.finish(SCARD_S_SUCCESS);
    }
    write_u32(&mut *ctx.engine, pcch, needed)?;
    if buf_ptr == 0 {
        return ctx.finish(SCARD_S_SUCCESS);
    }
    if cap < needed {
        return ctx.finish(SCARD_E_INSUFFICIENT_BUFFER);
    }
    write_bytes(&mut *ctx.engine, buf_ptr, &raw)?;
    ctx.finish(SCARD_S_SUCCESS)
}

fn handle_scard_list_readers_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    if h != 0 && !ctx.state.devices().scard_contexts.contains_key(&h) {
        return ctx.finish(SCARD_E_INVALID_HANDLE);
    }
    let buf_ptr = ctx.engine.read_r8()?;
    let pcch = ctx.engine.read_r9()?;
    if pcch == 0 {
        return ctx.finish(SCARD_E_NO_READERS_AVAILABLE);
    }
    write_scard_multistring_a(ctx, buf_ptr, pcch, &["WIE Virtual Smart Card Reader 0"])
}

fn handle_scard_list_readers_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    if h != 0 && !ctx.state.devices().scard_contexts.contains_key(&h) {
        return ctx.finish(SCARD_E_INVALID_HANDLE);
    }
    let buf_ptr = ctx.engine.read_r8()?;
    let pcch = ctx.engine.read_r9()?;
    if pcch == 0 {
        return ctx.finish(SCARD_E_NO_READERS_AVAILABLE);
    }
    write_scard_multistring_w(ctx, buf_ptr, pcch, &["WIE Virtual Smart Card Reader 0"])
}

fn handle_scard_list_groups_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let buf_ptr = ctx.engine.read_rdx()?;
    let pcch = ctx.engine.read_r8()?;
    write_scard_multistring_a(ctx, buf_ptr, pcch, &["SCard$DefaultReaders"])
}

fn handle_scard_list_groups_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let buf_ptr = ctx.engine.read_rdx()?;
    let pcch = ctx.engine.read_r8()?;
    write_scard_multistring_w(ctx, buf_ptr, pcch, &["SCard$DefaultReaders"])
}

fn handle_scard_no_smartcard(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(SCARD_E_NO_SMARTCARD)
}

fn handle_scard_success(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(SCARD_S_SUCCESS)
}

// ── ODBC32.dll ────────────────────────────────────────────────────────────────

/// `SQLRETURN SQLAllocHandle(SQLSMALLINT HandleType, SQLHANDLE InputHandle, SQLHANDLE *OutputHandlePtr)`
fn handle_sql_alloc_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle_type = (ctx.engine.read_rcx()? & 0xFFFF) as u16;
    let input_handle = ctx.engine.read_rdx()?;
    let out_ptr = ctx.engine.read_r8()?;
    if out_ptr == 0 {
        return ctx.finish(SQL_ERROR);
    }
    match handle_type {
        SQL_HANDLE_ENV => {}
        SQL_HANDLE_DBC | SQL_HANDLE_STMT | SQL_HANDLE_DESC => {
            if !ctx.state.devices().odbc_handles.contains_key(&input_handle) {
                write_u64(&mut *ctx.engine, out_ptr, 0)?;
                return ctx.finish(SQL_INVALID_HANDLE);
            }
        }
        _ => {
            write_u64(&mut *ctx.engine, out_ptr, 0)?;
            return ctx.finish(SQL_ERROR);
        }
    }
    let h = ctx.state.devices().alloc_handle();
    ctx.state.devices().odbc_handles.insert(
        h,
        OdbcHandle {
            kind: handle_type,
            parent: input_handle,
            odbc_version: 3,
            last_sqlstate: *b"00000",
            last_message: String::new(),
            connected: false,
        },
    );
    write_u64(&mut *ctx.engine, out_ptr, h)?;
    ctx.finish(SQL_SUCCESS)
}

fn handle_sql_free_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rdx()?;
    let removed = ctx.state.devices().odbc_handles.remove(&handle).is_some();
    ctx.finish(if removed {
        SQL_SUCCESS
    } else {
        SQL_INVALID_HANDLE
    })
}

fn handle_sql_set_env_attr(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let attr = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SQLSetEnvAttr")?;
    let val = ctx.engine.read_r8()?;
    let Some(entry) = ctx.state.devices().odbc_handles.get_mut(&h) else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    if attr == 200 {
        // SQL_ATTR_ODBC_VERSION
        entry.odbc_version = (val & 0xFFFF_FFFF) as u32;
    }
    ctx.finish(SQL_SUCCESS)
}

fn handle_sql_get_env_attr(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let val_ptr = ctx.engine.read_r8()?;
    let len_ptr = arg(&mut *ctx.engine, 4)?;
    let Some(ver) = ctx
        .state
        .devices()
        .odbc_handles
        .get(&h)
        .map(|e| e.odbc_version)
    else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    if val_ptr != 0 {
        write_u32(&mut *ctx.engine, val_ptr, ver)?;
    }
    if len_ptr != 0 {
        write_u32(&mut *ctx.engine, len_ptr, 4)?;
    }
    ctx.finish(SQL_SUCCESS)
}

fn handle_sql_set_connect_attr(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    if !ctx.state.devices().odbc_handles.contains_key(&h) {
        return ctx.finish(SQL_INVALID_HANDLE);
    }
    ctx.finish(SQL_SUCCESS)
}

fn handle_sql_get_connect_attr(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let val_ptr = ctx.engine.read_r8()?;
    let len_ptr = arg(&mut *ctx.engine, 4)?;
    if !ctx.state.devices().odbc_handles.contains_key(&h) {
        return ctx.finish(SQL_INVALID_HANDLE);
    }
    if val_ptr != 0 {
        write_u32(&mut *ctx.engine, val_ptr, 0)?;
    }
    if len_ptr != 0 {
        write_u32(&mut *ctx.engine, len_ptr, 4)?;
    }
    ctx.finish(SQL_SUCCESS)
}

fn handle_sql_connect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let Some(entry) = ctx.state.devices().odbc_handles.get_mut(&h) else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    let _ = (entry.kind, entry.parent);
    entry.connected = false;
    entry.last_sqlstate = *b"IM002";
    entry.last_message =
        "[WIE ODBC] Data source name not found and no default driver specified".into();
    ctx.finish(SQL_ERROR)
}

fn handle_sql_disconnect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let Some(entry) = ctx.state.devices().odbc_handles.get_mut(&h) else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    entry.connected = false;
    ctx.finish(SQL_SUCCESS)
}

fn handle_sql_exec_direct(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let Some(entry) = ctx.state.devices().odbc_handles.get_mut(&h) else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    entry.last_sqlstate = *b"08003";
    entry.last_message = "[WIE ODBC] Connection does not exist".into();
    ctx.finish(SQL_ERROR)
}

fn handle_sql_num_result_cols(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_rdx()?;
    if !ctx.state.devices().odbc_handles.contains_key(&h) {
        return ctx.finish(SQL_INVALID_HANDLE);
    }
    if out != 0 {
        write_u16(&mut *ctx.engine, out, 0)?;
    }
    ctx.finish(SQL_SUCCESS)
}

fn handle_sql_get_diag_rec_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rdx()?;
    let rec_num = (ctx.engine.read_r8()? & 0xFFFF) as u16;
    let state_ptr = ctx.engine.read_r9()?;
    let native_ptr = arg(&mut *ctx.engine, 4)?;
    let msg_ptr = arg(&mut *ctx.engine, 5)?;
    let msg_cap = (arg(&mut *ctx.engine, 6)? & 0xFFFF) as usize;
    let text_len_ptr = arg(&mut *ctx.engine, 7)?;
    let Some(entry) = ctx.state.devices().odbc_handles.get(&h).cloned() else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    if rec_num != 1 || entry.last_message.is_empty() {
        return ctx.finish(SQL_NO_DATA);
    }
    if state_ptr != 0 {
        let mut s = [0u8; 6];
        s[..5].copy_from_slice(&entry.last_sqlstate);
        write_bytes(&mut *ctx.engine, state_ptr, &s)?;
    }
    if native_ptr != 0 {
        write_u32(&mut *ctx.engine, native_ptr, 0)?;
    }
    let msg_bytes = entry.last_message.as_bytes();
    if text_len_ptr != 0 {
        write_u16(&mut *ctx.engine, text_len_ptr, msg_bytes.len() as u16)?;
    }
    if msg_ptr != 0 && msg_cap > 0 {
        let take = msg_bytes.len().min(msg_cap.saturating_sub(1));
        let mut out = Vec::with_capacity(take + 1);
        out.extend_from_slice(&msg_bytes[..take]);
        out.push(0);
        write_bytes(&mut *ctx.engine, msg_ptr, &out)?;
    }
    ctx.finish(SQL_SUCCESS)
}

fn handle_sql_get_diag_rec_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rdx()?;
    let rec_num = (ctx.engine.read_r8()? & 0xFFFF) as u16;
    let state_ptr = ctx.engine.read_r9()?;
    let native_ptr = arg(&mut *ctx.engine, 4)?;
    let msg_ptr = arg(&mut *ctx.engine, 5)?;
    let msg_cap = (arg(&mut *ctx.engine, 6)? & 0xFFFF) as usize;
    let text_len_ptr = arg(&mut *ctx.engine, 7)?;
    let Some(entry) = ctx.state.devices().odbc_handles.get(&h).cloned() else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    if rec_num != 1 || entry.last_message.is_empty() {
        return ctx.finish(SQL_NO_DATA);
    }
    if state_ptr != 0 {
        let mut s = [0u16; 6];
        for (i, b) in entry.last_sqlstate.iter().enumerate() {
            s[i] = u16::from(*b);
        }
        let raw: Vec<u8> = s.iter().flat_map(|c| c.to_le_bytes()).collect();
        write_bytes(&mut *ctx.engine, state_ptr, &raw)?;
    }
    if native_ptr != 0 {
        write_u32(&mut *ctx.engine, native_ptr, 0)?;
    }
    let units: Vec<u16> = entry.last_message.encode_utf16().collect();
    if text_len_ptr != 0 {
        write_u16(&mut *ctx.engine, text_len_ptr, units.len() as u16)?;
    }
    if msg_ptr != 0 && msg_cap > 0 {
        let take = units.len().min(msg_cap.saturating_sub(1));
        let mut raw = Vec::with_capacity((take + 1) * 2);
        for u in &units[..take] {
            raw.extend_from_slice(&u.to_le_bytes());
        }
        raw.extend_from_slice(&0u16.to_le_bytes());
        write_bytes(&mut *ctx.engine, msg_ptr, &raw)?;
    }
    ctx.finish(SQL_SUCCESS)
}

fn handle_sql_success(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(SQL_SUCCESS)
}

fn handle_sql_no_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(SQL_NO_DATA)
}
