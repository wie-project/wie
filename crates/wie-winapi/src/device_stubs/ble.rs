//! `BLUETOOTHAPIS.dll` — one radio, two paired devices, a discovery state that
//! actually changes, and real `BLUETOOTH_DEVICE_INFO` records.

use anyhow::Result;

use crate::guest_memory::{read_u64, write_bytes, write_u64};
use crate::{HandlerContext, WinApiHandlerResult};

use super::{
    ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_ITEMS, ERROR_NOT_FOUND,
    ERROR_SUCCESS, write_wide_field,
};

/// `sizeof(BLUETOOTH_DEVICE_INFO)` on x64.
pub(crate) const BT_DEVICE_INFO_SIZE: usize = 560;
/// `offsetof(BLUETOOTH_DEVICE_INFO, szName)`.
pub(crate) const BT_DEVICE_NAME: usize = 64;
/// `sizeof(BLUETOOTH_RADIO_INFO)` on x64.
pub(crate) const BT_RADIO_INFO_SIZE: usize = 520;

/// One paired/visible Bluetooth device.
#[derive(Debug, Clone)]
pub(crate) struct BtDevice {
    pub(crate) address: u64,
    pub(crate) name: String,
    pub(crate) class_of_device: u32,
    pub(crate) connected: bool,
}

/// A device find's position in [`super::DeviceState::bt_devices`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct BtFind {
    pub(crate) index: usize,
}

/// The devices a fresh session pairs with.
pub(crate) fn default_devices() -> Vec<BtDevice> {
    vec![
        BtDevice {
            address: 0xa4c1_3850_0e01,
            name: "WIE Keyboard".to_string(),
            class_of_device: 0x0000_0540, // peripheral, keyboard
            connected: false,
        },
        BtDevice {
            address: 0xa4c1_3850_0e02,
            name: "WIE Mouse".to_string(),
            class_of_device: 0x0000_0580, // peripheral, mouse
            connected: false,
        },
    ]
}

/// `HBLUETOOTH_RADIO_FIND BluetoothFindFirstRadio(
/// const BLUETOOTH_FIND_RADIO_PARAMS *pbtfrp, HANDLE *phRadio)`
pub(super) fn handle_find_first_radio(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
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

/// `BOOL BluetoothFindNextRadio(HBLUETOOTH_RADIO_FIND hFind, HANDLE *phRadio)` —
/// one radio exists, so the second find is `ERROR_NO_MORE_ITEMS`.
pub(super) fn handle_find_next_radio(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_NO_MORE_ITEMS);
    ctx.finish(0)
}

/// `BOOL BluetoothFindRadioClose(HBLUETOOTH_RADIO_FIND hFind)`
pub(super) fn handle_find_radio_close(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let ok = ctx.state.devices().bt_radio_finds.remove(&h).is_some();
    ctx.finish(u64::from(ok))
}

/// `HBLUETOOTH_DEVICE_FIND BluetoothFindFirstDevice(
/// const BLUETOOTH_DEVICE_SEARCH_PARAMS *pbtsp, BLUETOOTH_DEVICE_INFO *pbtdi)`
///
/// Fills the caller's `BLUETOOTH_DEVICE_INFO` with the first paired device.
pub(super) fn handle_find_first_device(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let info_ptr = ctx.engine.read_rdx()?;
    if info_ptr == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER as u32);
        return ctx.finish(0);
    }
    let devices = ctx.state.devices().bt_devices.clone();
    let Some(first) = devices.first() else {
        ctx.state.set_last_error(ERROR_NO_MORE_ITEMS);
        return ctx.finish(0);
    };
    write_device_info(ctx, info_ptr, first)?;
    let find_h = ctx.state.devices().alloc_handle();
    ctx.state
        .devices()
        .bt_device_finds
        .insert(find_h, BtFind { index: 0 });
    ctx.finish(find_h)
}

/// `BOOL BluetoothFindNextDevice(HBLUETOOTH_DEVICE_FIND hFind,
/// BLUETOOTH_DEVICE_INFO *pbtdi)`
pub(super) fn handle_find_next_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let info_ptr = ctx.engine.read_rdx()?;
    if info_ptr == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER as u32);
        return ctx.finish(0);
    }
    let Some(current) = ctx.state.devices().bt_device_finds.get(&h).copied() else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE as u32);
        return ctx.finish(0);
    };
    let next = current.index.saturating_add(1);
    let devices = ctx.state.devices().bt_devices.clone();
    let Some(device) = devices.get(next) else {
        ctx.state.set_last_error(ERROR_NO_MORE_ITEMS);
        return ctx.finish(0);
    };
    write_device_info(ctx, info_ptr, device)?;
    if let Some(find) = ctx.state.devices().bt_device_finds.get_mut(&h) {
        find.index = next;
    }
    ctx.finish(1)
}

/// `BOOL BluetoothFindDeviceClose(HBLUETOOTH_DEVICE_FIND hFind)`
pub(super) fn handle_find_device_close(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let removed = ctx.state.devices().bt_device_finds.remove(&h).is_some();
    ctx.finish(u64::from(removed))
}

/// `DWORD BluetoothGetDeviceInfo(HANDLE hRadio, BLUETOOTH_DEVICE_INFO *pbtdi)`
///
/// The address in the incoming record selects the device, which is how the API is
/// used: `FindFirst` fills the record, the caller edits it, `GetDeviceInfo`
/// refreshes it.
pub(super) fn handle_get_device_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let info_ptr = ctx.engine.read_rdx()?;
    if info_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let address = read_u64(&mut *ctx.engine, info_ptr.wrapping_add(8))?;
    let devices = ctx.state.devices().bt_devices.clone();
    let Some(device) = devices
        .iter()
        .find(|device| device.address == address)
        .cloned()
    else {
        return ctx.finish(ERROR_NOT_FOUND);
    };
    write_device_info(ctx, info_ptr, &device)?;
    ctx.finish(ERROR_SUCCESS)
}

/// Write one `BLUETOOTH_DEVICE_INFO` record.
pub(crate) fn write_device_info(
    ctx: &mut HandlerContext<'_>,
    info_ptr: u64,
    device: &BtDevice,
) -> Result<()> {
    let mut raw = vec![0u8; BT_DEVICE_INFO_SIZE];
    raw[0..4].copy_from_slice(
        &u32::try_from(BT_DEVICE_INFO_SIZE)
            .unwrap_or(0)
            .to_le_bytes(),
    );
    raw[8..16].copy_from_slice(&device.address.to_le_bytes());
    raw[16..20].copy_from_slice(&device.class_of_device.to_le_bytes());
    raw[20..24].copy_from_slice(&u32::from(device.connected).to_le_bytes());
    raw[24..28].copy_from_slice(&1u32.to_le_bytes()); // fRemembered
    raw[28..32].copy_from_slice(&1u32.to_le_bytes()); // fAuthenticated
    write_wide_field(&mut raw, BT_DEVICE_NAME, &device.name, 248);
    write_bytes(&mut *ctx.engine, info_ptr, &raw)
}

/// `DWORD BluetoothGetRadioInfo(HANDLE hRadio, PBLUETOOTH_RADIO_INFO pRadioInfo)`
pub(super) fn handle_get_radio_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let info_ptr = ctx.engine.read_rdx()?;
    if info_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let mut raw = vec![0u8; BT_RADIO_INFO_SIZE];
    raw[0..4].copy_from_slice(&u32::try_from(BT_RADIO_INFO_SIZE).unwrap_or(0).to_le_bytes());
    raw[8..16].copy_from_slice(&0x0000_5749_4500_0001u64.to_le_bytes());
    write_wide_field(&mut raw, 16, "WIE Bluetooth Radio", 248);
    raw[512..516].copy_from_slice(&0x0000_0104u32.to_le_bytes()); // Desktop computer
    raw[516..518].copy_from_slice(&0x000Au16.to_le_bytes()); // LMP 5.0
    raw[518..520].copy_from_slice(&0x004Cu16.to_le_bytes()); // Apple Inc. SIG ID
    write_bytes(&mut *ctx.engine, info_ptr, &raw)?;
    ctx.finish(ERROR_SUCCESS)
}

/// `BOOL BluetoothIsConnectable(HANDLE hRadio)`
pub(super) fn handle_is_connectable(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let val = ctx.state.devices().bt_connectable;
    ctx.finish(u64::from(val))
}

/// `BOOL BluetoothIsDiscoverable(HANDLE hRadio)`
pub(super) fn handle_is_discoverable(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let val = ctx.state.devices().bt_discoverable;
    ctx.finish(u64::from(val))
}

/// `BOOL BluetoothEnableDiscovery(HANDLE hRadio, BOOL fEnabled)` — returns the
/// *previous* state, as the API does.
pub(super) fn handle_enable_discovery(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let enable = ctx.engine.read_rdx()? != 0;
    let state = ctx.state.devices();
    let prev = state.bt_discoverable;
    state.bt_discoverable = enable;
    ctx.finish(u64::from(prev))
}

/// `BOOL BluetoothEnableIncomingConnections(HANDLE hRadio, BOOL fEnabled)`.
pub(super) fn handle_enable_incoming(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let enable = ctx.engine.read_rdx()? != 0;
    let state = ctx.state.devices();
    let prev = state.bt_connectable;
    state.bt_connectable = enable;
    ctx.finish(u64::from(prev))
}
