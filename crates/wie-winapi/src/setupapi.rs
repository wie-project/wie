//! Handles `SETUPAPI.dll` + `CFGMGR32.dll` — device setup (string dispatch).
//!
//! No host devices: enumeration APIs return an empty device list.
//! Stateless (handles are opaque), so no `DllStateMap` slot is needed.

use anyhow::{Context, Result};

use crate::{HandlerContext, WinApiHandlerResult};

/// Opaque `HDEVINFO` fake handle returned by `SetupDiGetClassDevs*`.
///
/// Nothing dereferences it; callers only pass it back to us. The value is
/// deliberately outside any real guest allocation range.
const FAKE_DEVINFO_SET: u64 = 0x5200_0001;
/// Win32 `ERROR_NO_MORE_ITEMS` (259) — the device list is empty.
const ERROR_NO_MORE_ITEMS: u32 = 259;

crate::soft_dispatch::soft_exports! {
    // Phase-3 stub wave: devnode-level queries report no such device.
    ("cm_get_device_ida", handle_cm_no_such_devnode),
    ("cm_get_device_id_lista", handle_cm_get_device_id_list_a),
    ("cm_get_device_id_listw", handle_cm_get_device_id_list_w),
    // SDL's HID layer looks for its devices again on every poll while one of
    // these is missing.
    ("cm_get_device_interface_list_sizew", handle_cm_get_device_interface_list_size),
    ("cm_get_device_interface_listw", handle_cm_get_device_interface_list_w),
    ("cm_get_device_interface_propertyw", handle_cm_no_such_devnode),
    ("cm_get_devnode_propertyw", handle_cm_no_such_devnode),
    ("cm_get_parent", handle_cm_no_such_devnode),
    ("cm_locate_devnodea", handle_cm_no_such_devnode),
    ("cm_locate_devnodew", handle_cm_no_such_devnode),
    ("setupdidestroydeviceinfolist", handle_setup_di_destroy_device_info_list),
    ("setupdienumdeviceinfo", handle_setup_di_enum_device_info),
    ("setupdienumdeviceinterfaces", handle_setup_di_no_more_items),
    ("setupdigetclassdevsa", handle_setup_di_get_class_devs),
    ("setupdigetclassdevsw", handle_setup_di_get_class_devs),
    ("setupdigetdeviceinterfacedetaila", handle_setup_di_no_more_items),
    ("setupdigetdeviceregistrypropertya", handle_setup_di_no_more_items),
    ("cm_get_device_idw", handle_cm_no_such_devnode),
    ("cm_get_child", handle_cm_no_such_devnode),
    ("cm_get_sibling", handle_cm_no_such_devnode),
    ("cm_get_devnode_status", handle_cm_no_such_devnode),
    ("cm_get_devnode_registry_propertyw", handle_cm_no_such_devnode),
    ("cm_get_device_id_list_sizew", handle_cm_no_such_devnode),
    ("cm_open_devnode_key", handle_cm_no_such_devnode),
    ("cm_register_notification", handle_cm_register_notification),
    ("cm_unregister_notification", handle_cm_success),
}

/// Dispatch a `SETUPAPI.dll` / `CFGMGR32.dll` export by name.
///
/// CFGMGR32 exports arrive as `CM_Get_Device_ID_List*`, which lowercase to
/// the `cm_*` rows above.
#[cfg(test)]
pub fn dispatch_setupapi(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

/// `CM_Get_Device_ID_ListW` — the wide half of the shared body.
fn handle_cm_get_device_id_list_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_cm_get_device_id_list(ctx, true)
}

/// `CM_Get_Device_ID_ListA` — the ANSI half of the shared body.
fn handle_cm_get_device_id_list_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_cm_get_device_id_list(ctx, false)
}

/// `HDEVINFO SetupDiGetClassDevsW/A(ClassGuid*, Enumerator, HWND, DWORD Flags)`.
///
/// Returns a fake non-null handle so callers proceed with an (empty) device
/// set instead of bailing on `INVALID_HANDLE_VALUE`.
fn handle_setup_di_get_class_devs(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _class_guid = engine
        .read_rcx()
        .context("failed to read RCX for SetupDiGetClassDevs")?;
    let _enumerator = engine
        .read_rdx()
        .context("failed to read RDX for SetupDiGetClassDevs")?;
    let _hwnd_parent = engine
        .read_r8()
        .context("failed to read R8 for SetupDiGetClassDevs")?;
    let _flags = engine
        .read_r9()
        .context("failed to read R9 for SetupDiGetClassDevs")?;
    ctx.finish(FAKE_DEVINFO_SET)
}

/// `BOOL SetupDiEnumDeviceInfo(HDEVINFO, DWORD MemberIndex, PSP_DEVINFO_DATA)`.
///
/// No host devices — always FALSE with `ERROR_NO_MORE_ITEMS`.
fn handle_setup_di_enum_device_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _dev_info_set = engine
        .read_rcx()
        .context("failed to read RCX for SetupDiEnumDeviceInfo")?;
    let _member_index = engine
        .read_rdx()
        .context("failed to read RDX for SetupDiEnumDeviceInfo")?;
    let _dev_info_data = engine
        .read_r8()
        .context("failed to read R8 for SetupDiEnumDeviceInfo")?;
    ctx.state.process.last_error = ERROR_NO_MORE_ITEMS;
    ctx.finish(0)
}

/// `BOOL SetupDiDestroyDeviceInfoList(HDEVINFO)` — TRUE.
fn handle_setup_di_destroy_device_info_list(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _dev_info_set = engine
        .read_rcx()
        .context("failed to read RCX for SetupDiDestroyDeviceInfoList")?;
    ctx.finish(1)
}

/// `CONFIGRET CM_Get_Device_ID_ListW/A(Buffer, BufferLen, Flags)`.
///
/// Empty device list: leave a single NUL terminator in the buffer and return
/// `CR_SUCCESS`. A too-small buffer is left untouched (the caller re-queries
/// with `CR_BUFFER_SMALL` semantics elsewhere — the first byte stays 0 from
/// the zero-filled BSS either way).
fn handle_cm_get_device_id_list(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let buffer = engine
        .read_rcx()
        .context("failed to read RCX for CM_Get_Device_ID_List")?;
    let buffer_len = engine
        .read_rdx()
        .context("failed to read RDX for CM_Get_Device_ID_List")?;
    let _flags = engine
        .read_r8()
        .context("failed to read R8 for CM_Get_Device_ID_List")?;
    if buffer != 0 {
        if wide {
            if buffer_len >= 2 {
                engine.mem_write(buffer, &[0_u8; 2])?;
            }
        } else if buffer_len >= 1 {
            engine.mem_write(buffer, &[0_u8; 1])?;
        }
    }
    ctx.finish(0) // CR_SUCCESS
}

/// `CM_Get_Device_Interface_List_SizeW(pulLen, InterfaceClassGuid, pDeviceID,
/// ulFlags)`: an empty multi-string is its terminator.
fn handle_cm_get_device_interface_list_size(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let length_va = ctx.engine.read_rcx()?;
    if length_va == 0 {
        return ctx.finish(CR_INVALID_POINTER);
    }
    ctx.engine.mem_write(length_va, &1_u32.to_le_bytes())?;
    ctx.finish(0)
}

/// `CM_Get_Device_Interface_ListW(InterfaceClassGuid, pDeviceID, Buffer,
/// BufferLen, ulFlags)`: no interfaces.
fn handle_cm_get_device_interface_list_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let buffer = ctx.engine.read_r8()?;
    if buffer == 0 || ctx.engine.read_r9()? & 0xFFFF_FFFF == 0 {
        return ctx.finish(CR_INVALID_POINTER);
    }
    ctx.engine.mem_write(buffer, &[0_u8; 2])?;
    ctx.finish(0)
}

/// `CR_INVALID_POINTER` (cfgmgr32.h).
const CR_INVALID_POINTER: u64 = 0x03;
/// `CR_NO_SUCH_DEVNODE` (cfgmgr32.h) — the devnode does not exist.
const CR_NO_SUCH_DEVNODE: u64 = 0x0E;

/// Shared `CONFIGRET` for the `CM_*` devnode queries — no host devices.
fn handle_cm_no_such_devnode(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _arg0 = ctx.engine.read_rcx()?;
    let _arg1 = ctx.engine.read_rdx()?;
    let _arg2 = ctx.engine.read_r8()?;
    let _arg3 = ctx.engine.read_r9()?;
    ctx.finish(CR_NO_SUCH_DEVNODE)
}

/// Shared FALSE for the `SetupDiGet*` interface/property queries — the empty
/// device set yields no interfaces, so `ERROR_NO_MORE_ITEMS`.
fn handle_setup_di_no_more_items(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _arg0 = ctx.engine.read_rcx()?;
    let _arg1 = ctx.engine.read_rdx()?;
    let _arg2 = ctx.engine.read_r8()?;
    let _arg3 = ctx.engine.read_r9()?;
    ctx.state.process.last_error = ERROR_NO_MORE_ITEMS;
    ctx.finish(0)
}

/// `CM_Register_Notification(filter, context, callback, *notification)`: taken,
/// and never called, since no device comes or goes.
fn handle_cm_register_notification(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = ctx.engine.read_r9()?;
    crate::guest_memory::write_u64(&mut *ctx.engine, out, 1)?;
    ctx.finish(0)
}

fn handle_cm_success(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}
