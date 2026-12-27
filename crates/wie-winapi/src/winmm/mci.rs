//! The `mci*` driver services — the calls a multimedia device driver makes back
//! into winmm while winmm is driving it.
//!
//! Wine 11's `mciavi32.dll` and `mciqtz32.dll` import five of them and use them
//! exactly as the Win32 MCI contract intends: `mciLoadCommandResource` at device
//! open to obtain the `MCIAVI` command table, `mciSetDriverData` to park the
//! driver's private struct on the device and `mciGetDriverData` to get it back,
//! and `mciDriverNotify` to deliver `MM_MCINOTIFY` to the application when a
//! `MCI_NOTIFY` command finishes.
//!
//! WIE does not implement `mciSendCommandW`/`mciSendCommandA` (no DLL in the
//! import set imports them — they are what `mciavi32`/`mciqtz32` *export*), so
//! winmm here has no MCI device table, and nothing calls these services on a
//! device WIE opened. They are implemented so a driver that reaches them gets
//! the Windows answer for the states WIE can produce — a per-device data slot, a
//! command-table handle, and a posted notification — instead of the
//! unsupported-API hard failure. The per-device slot is a plain map: it is
//! populated by whichever id the driver names, because the id would otherwise
//! have to be one winmm itself allocated.

use anyhow::{Context, Result};

use crate::handles::Hwnd;
use crate::{HandlerContext, WinApiHandlerResult};

/// `MM_MCINOTIFY` — the message `mciDriverNotify` posts to the callback window,
/// with `wParam` = the notification code and `lParam` = the device id.
const MM_MCINOTIFY: u32 = 0x3B9;

/// `MCI_ALL_DEVICE_ID` — the broadcast device id, which names no single device
/// and so has no driver data slot.
const MCI_ALL_DEVICE_ID: u64 = 0xFFFF;

/// First command-table handle `mciLoadCommandResource` hands out (0 =
/// unseeded). Nonzero — 0 is the documented failure answer.
const MCI_RESOURCE_TABLE_BASE: u64 = 0x5500_2001;

impl super::WinmmState {
    /// Set the `mciSetDriverData` slot for `device_id`, replacing any prior
    /// value.
    fn set_mci_driver_data(&mut self, device_id: u64, data: u64) {
        match self
            .mci_driver_data
            .iter_mut()
            .find(|(id, _)| *id == device_id)
        {
            Some(slot) => slot.1 = data,
            None => self.mci_driver_data.push((device_id, data)),
        }
    }

    /// The `mciGetDriverData` slot for `device_id`, if one was ever set.
    fn mci_driver_data(&self, device_id: u64) -> Option<u64> {
        self.mci_driver_data
            .iter()
            .find(|(id, _)| *id == device_id)
            .map(|(_, data)| *data)
    }

    /// Allocate a command-table handle for `mciLoadCommandResource`.
    fn load_mci_command_resource(&mut self) -> u64 {
        if self.next_mci_resource_table == 0 {
            self.next_mci_resource_table = MCI_RESOURCE_TABLE_BASE;
        }
        let handle = self.next_mci_resource_table;
        self.next_mci_resource_table = self.next_mci_resource_table.saturating_add(1);
        self.mci_resource_tables.push(handle);
        handle
    }

    /// Release a command-table handle, reporting whether it was live.
    fn free_mci_command_resource(&mut self, table: u64) -> bool {
        let before = self.mci_resource_tables.len();
        self.mci_resource_tables.retain(|live| *live != table);
        self.mci_resource_tables.len() != before
    }

    /// How many command tables `mciLoadCommandResource` has live
    /// (test/verification accessor).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn live_mci_command_resources(&self) -> usize {
        self.mci_resource_tables.len()
    }
}

/// Handles `WINMM.dll!mciSetDriverData`.
///
/// Signature: `BOOL mciSetDriverData(MCIDEVICEID mciId, DWORD_PTR dwData)`.
/// Stores the driver's instance pointer against the device and reports success.
/// Id 0 and `MCI_ALL_DEVICE_ID` name no single device, so the set fails as it
/// does on Windows.
pub(crate) fn handle_mci_set_driver_data(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let device_id = engine
        .read_rcx()
        .context("failed to read RCX for mciSetDriverData")?;
    let data = engine
        .read_rdx()
        .context("failed to read RDX for mciSetDriverData")?;
    let stored = if device_id == 0 || device_id == MCI_ALL_DEVICE_ID {
        false
    } else {
        ctx.state.winmm().set_mci_driver_data(device_id, data);
        true
    };
    ctx.finish(u64::from(stored))
}

/// Handles `WINMM.dll!mciGetDriverData`.
///
/// Signature: `DWORD_PTR mciGetDriverData(MCIDEVICEID mciId)`. Returns the
/// pointer `mciSetDriverData` stored for the device, or 0 when there is none —
/// the documented "no data" answer, which the drivers test the way they test a
/// NULL request.
pub(crate) fn handle_mci_get_driver_data(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device_id = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for mciGetDriverData")?;
    let data = ctx.state.winmm().mci_driver_data(device_id).unwrap_or(0);
    ctx.finish(data)
}

/// Handles `WINMM.dll!mciDriverNotify`.
///
/// Signature: `BOOL mciDriverNotify(HWND hwndCallback, MCIDEVICEID wDeviceID,
/// UINT uStatus)`. Posts `MM_MCINOTIFY` (`wParam` = `uStatus`, `lParam` =
/// `wDeviceID`) to the application's callback window, which is what Windows
/// routes through the device's notify list and what the MCI drivers rely on for
/// `MCI_NOTIFY` completion. A zero `hwndCallback` delivers nothing, as in
/// Windows, and reports failure.
pub(crate) fn handle_mci_driver_notify(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let callback_window = engine
        .read_rcx()
        .context("failed to read RCX for mciDriverNotify")?;
    let device_id = engine
        .read_rdx()
        .context("failed to read RDX for mciDriverNotify")?;
    let status = engine
        .read_r8()
        .context("failed to read R8 for mciDriverNotify")?;

    if callback_window == 0 {
        return ctx.finish(0);
    }
    // The MCI drivers pass `HWND_32(LOWORD(dwCallback))`, so the window comes in
    // as a small handle; posting is routed by the window records, which is where
    // the owner thread comes from.
    let posted = ctx
        .state
        .post_message(
            Hwnd::from(callback_window),
            MM_MCINOTIFY,
            status & u64::from(u32::MAX),
            device_id & u64::from(u32::MAX),
        )
        .is_ok();
    ctx.finish(u64::from(posted))
}

/// Handles `WINMM.dll!mciLoadCommandResource`.
///
/// Signature: `HANDLE mciLoadCommandResource(HINSTANCE hInstance,
/// LPCWSTR lpResName, UINT wType)`. Returns a live command-table handle.
///
/// The table's contents are not materialised: WIE has no `mciSendCommand*`, so
/// nothing ever parses the string commands the table describes, and the drivers
/// only store the handle (in `MCI_OPEN_PARMS::wCustomCommandTable`) and hand it
/// back to `mciFreeCommandResource`. A load that names neither a module nor a
/// resource has nothing to load and reports failure.
pub(crate) fn handle_mci_load_command_resource(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let instance = engine
        .read_rcx()
        .context("failed to read RCX for mciLoadCommandResource")?;
    let resource_name = engine
        .read_rdx()
        .context("failed to read RDX for mciLoadCommandResource")?;
    let _resource_type = engine
        .read_r8()
        .context("failed to read R8 for mciLoadCommandResource")?;

    let table = if instance == 0 && resource_name == 0 {
        0
    } else {
        ctx.state.winmm().load_mci_command_resource()
    };
    ctx.finish(table)
}

/// Handles `WINMM.dll!mciFreeCommandResource`.
///
/// Signature: `BOOL mciFreeCommandResource(UINT wTable)`. Releases a table
/// `mciLoadCommandResource` handed out and reports whether it was live.
pub(crate) fn handle_mci_free_command_resource(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let table = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for mciFreeCommandResource")?;
    let freed = ctx.state.winmm().free_mci_command_resource(table);
    ctx.finish(u64::from(freed))
}
