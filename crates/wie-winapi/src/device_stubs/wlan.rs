//! `WLANAPI.dll` — one interface, a live connection state, a profile store and a
//! scan that moves the visible networks' signal qualities.

use anyhow::Result;

use crate::guest_memory::{write_bytes, write_u32, write_u64};
use crate::kernel32::read_wide_string_from_cpu;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

use super::{
    ERROR_ALREADY_EXISTS, ERROR_BAD_PROFILE, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER,
    ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_FOUND, ERROR_NOT_SUPPORTED, ERROR_SUCCESS, alloc_zeroed,
    free_block, write_wide_field,
};

/// `wlan_interface_state_connected`.
pub(crate) const WLAN_STATE_CONNECTED: u32 = 1;
/// `wlan_interface_state_disconnected`.
pub(crate) const WLAN_STATE_DISCONNECTED: u32 = 0;
/// `dot11_auth_algorithm_open`.
pub(crate) const DOT11_AUTH_OPEN: u32 = 1;
/// `dot11_auth_algorithm_wpa2_psK`.
pub(crate) const DOT11_AUTH_WPA2_PSK: u32 = 7;
/// `dot11_cipher_algorithm_none`.
pub(crate) const DOT11_CIPHER_NONE: u32 = 1;
/// `dot11_cipher_algorithm_ccmp`.
pub(crate) const DOT11_CIPHER_CCMP: u32 = 6;

/// `sizeof(WLAN_AVAILABLE_NETWORK)` on x64.
pub(crate) const WLAN_AVAILABLE_NETWORK_SIZE: usize = 632;
/// `sizeof(WLAN_PROFILE_INFO)` on x64 — `WCHAR[256]` + `DWORD`.
pub(crate) const WLAN_PROFILE_INFO_SIZE: usize = 516;
/// `sizeof(WLAN_INTERFACE_INFO)` on x64 — GUID, `WCHAR[256]`, state.
pub(crate) const WLAN_INTERFACE_INFO_SIZE: usize = 532;
/// `offsetof(WLAN_AVAILABLE_NETWORK, dot11Ssid)` — after `strProfileName[256]`.
const NETWORK_SSID: usize = 512;
/// `offsetof(WLAN_AVAILABLE_NETWORK, dot11BssType)`.
const NETWORK_BSS_TYPE: usize = 548;
/// `offsetof(WLAN_AVAILABLE_NETWORK, bNetworkConnectable)`.
const NETWORK_CONNECTABLE: usize = 556;
/// `offsetof(WLAN_AVAILABLE_NETWORK, wlanSignalQuality)`.
const NETWORK_SIGNAL: usize = 608;
/// `offsetof(WLAN_AVAILABLE_NETWORK, bSecurityEnabled)`.
const NETWORK_SECURITY: usize = 612;
/// `offsetof(WLAN_AVAILABLE_NETWORK, dot11DefaultAuthAlgorithm)`.
const NETWORK_AUTH: usize = 616;
/// `offsetof(WLAN_AVAILABLE_NETWORK, dot11DefaultCipherAlgorithm)`.
const NETWORK_CIPHER: usize = 620;

/// The one Wi-Fi adapter this model publishes.
pub(crate) const WLAN_IFACE_GUID: [u8; 16] = [
    0x57, 0x49, 0x45, 0x10, 0xF1, 0xAA, 0x4B, 0x40, 0x80, 0x01, 0x00, 0xAA, 0x00, 0x57, 0x49, 0x46,
];
/// The BSSID a synthetic network reports.
const WLAN_BSSID: [u8; 6] = [0x02, 0x00, 0x57, 0x49, 0x45, 0x10];

/// One scan result (a network the adapter can see).
#[derive(Debug, Clone)]
pub(crate) struct WlanNetwork {
    pub(crate) ssid: String,
    /// `wlanSignalQuality`, 0..=100.
    pub(crate) signal: u32,
    pub(crate) security: bool,
    pub(crate) auth: u32,
    pub(crate) cipher: u32,
}

/// One stored profile.
#[derive(Debug, Clone)]
pub(crate) struct WlanProfile {
    pub(crate) name: String,
    pub(crate) ssid: String,
    pub(crate) auth: u32,
    pub(crate) cipher: u32,
}

/// The Wi-Fi adapter's state.
#[derive(Debug)]
pub(crate) struct WlanInterface {
    /// `wlan_interface_state_*`.
    pub(crate) state: u32,
    /// The SSID of the current connection, when connected.
    pub(crate) ssid: String,
    /// `wlan_intf_opcode_rssi` — a negative dBm reading.
    pub(crate) rssi: i32,
    /// The channel the connection is on.
    pub(crate) channel: u32,
    /// The visible networks, refreshed by a scan.
    pub(crate) networks: Vec<WlanNetwork>,
    /// The stored profiles.
    pub(crate) profiles: Vec<WlanProfile>,
    /// Scans performed so far.
    pub(crate) scans: u32,
}

impl Default for WlanInterface {
    fn default() -> Self {
        Self {
            state: WLAN_STATE_DISCONNECTED,
            ssid: String::new(),
            rssi: -60,
            channel: 6,
            networks: vec![
                WlanNetwork {
                    ssid: "WIE-Lab".to_string(),
                    signal: 92,
                    security: true,
                    auth: DOT11_AUTH_WPA2_PSK,
                    cipher: DOT11_CIPHER_CCMP,
                },
                WlanNetwork {
                    ssid: "WIE-Guest".to_string(),
                    signal: 61,
                    security: false,
                    auth: DOT11_AUTH_OPEN,
                    cipher: DOT11_CIPHER_NONE,
                },
            ],
            profiles: vec![WlanProfile {
                name: "WIE-Lab".to_string(),
                ssid: "WIE-Lab".to_string(),
                auth: DOT11_AUTH_WPA2_PSK,
                cipher: DOT11_CIPHER_CCMP,
            }],
            scans: 0,
        }
    }
}

/// `DWORD WlanOpenHandle(DWORD dwClientVersion, PVOID pReserved,
/// PDWORD pdwNegotiatedVersion, PHANDLE phClientHandle)`
pub(super) fn handle_open_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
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

/// `DWORD WlanCloseHandle(HANDLE hClientHandle, PVOID pReserved)`
pub(super) fn handle_close_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let removed = ctx.state.devices().wlan_handles.remove(&h).is_some();
    ctx.finish(if removed {
        ERROR_SUCCESS
    } else {
        ERROR_INVALID_HANDLE
    })
}

/// `DWORD WlanEnumInterfaces(HANDLE hClientHandle, PVOID pReserved,
/// PWLAN_INTERFACE_INFO_LIST *ppInterfaceList)`
///
/// One interface: the adapter GUID, its friendly name and its live
/// `wlan_interface_state_*`.
pub(super) fn handle_enum_interfaces(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let list_out = ctx.engine.read_r8()?;
    if !ctx.state.devices().wlan_handles.contains_key(&h) {
        return ctx.finish(ERROR_INVALID_HANDLE);
    }
    if list_out == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let state = ctx.state.devices().wlan.state;
    // WLAN_INTERFACE_INFO_LIST: dwNumberOfItems, dwIndex, then the array.
    let size = 8 + WLAN_INTERFACE_INFO_SIZE;
    let mut raw = vec![0u8; size];
    raw[0..4].copy_from_slice(&1u32.to_le_bytes());
    raw[4..8].copy_from_slice(&0u32.to_le_bytes());
    raw[8..24].copy_from_slice(&WLAN_IFACE_GUID);
    write_wide_field(&mut raw, 24, "WIE Virtual Wi-Fi Adapter", 256);
    raw[size - 4..].copy_from_slice(&state.to_le_bytes());
    let buf = alloc_zeroed(ctx, u64::try_from(size).unwrap_or(0));
    if buf == 0 {
        return ctx.finish(ERROR_NOT_ENOUGH_MEMORY);
    }
    write_bytes(&mut *ctx.engine, buf, &raw)?;
    write_u64(&mut *ctx.engine, list_out, buf)?;
    ctx.finish(ERROR_SUCCESS)
}

/// A `WLAN_CONNECTION_ATTRIBUTES` record: state, mode, profile name, association
/// (SSID, BSS type, BSSID, PHY, quality, rates) and security.
pub(crate) fn connection_attributes(interface: &WlanInterface) -> Vec<u8> {
    let mut raw = vec![0u8; 8 + 512 + 68 + 16];
    raw[0..4].copy_from_slice(&interface.state.to_le_bytes());
    raw[4..8].copy_from_slice(&1u32.to_le_bytes()); // wlan_connection_mode_profile
    write_wide_field(&mut raw, 8, &interface.ssid, 256);
    let association = 8 + 512;
    let ssid = interface.ssid.as_bytes();
    let ssid_len = u32::try_from(ssid.len()).unwrap_or(0).min(32);
    raw[association..association + 4].copy_from_slice(&ssid_len.to_le_bytes());
    let take = usize::try_from(ssid_len).unwrap_or(0);
    if let Some(slot) = raw.get_mut(association + 4..association + 4 + take) {
        for (target, source) in slot.iter_mut().zip(ssid.iter()) {
            *target = *source;
        }
    }
    raw[association + 36..association + 40].copy_from_slice(&1u32.to_le_bytes()); // bss type
    if let Some(slot) = raw.get_mut(association + 40..association + 46) {
        slot.copy_from_slice(&WLAN_BSSID);
    }
    raw[association + 48..association + 52].copy_from_slice(&4u32.to_le_bytes()); // OFDM
    let quality = interface.rssi.saturating_add(60).clamp(0, 100);
    raw[association + 56..association + 60].copy_from_slice(&(quality as u32).to_le_bytes());
    raw[association + 60..association + 64].copy_from_slice(&144_400_000u32.to_le_bytes());
    raw[association + 64..association + 68].copy_from_slice(&144_400_000u32.to_le_bytes());
    let security = association + 68;
    let secured = interface.state == WLAN_STATE_CONNECTED && !interface.ssid.is_empty();
    raw[security..security + 4].copy_from_slice(&u32::from(secured).to_le_bytes());
    raw[security + 8..security + 12].copy_from_slice(&DOT11_AUTH_OPEN.to_le_bytes());
    raw[security + 12..security + 16].copy_from_slice(&DOT11_CIPHER_NONE.to_le_bytes());
    raw
}

/// `DWORD WlanQueryInterface(HANDLE hClientHandle, const GUID *pInterfaceGuid,
/// WLAN_INTF_OPCODE OpCode, PVOID pReserved, PDWORD pdwDataSize, PVOID *ppData,
/// PWLAN_OPCODE_VALUE_TYPE pWlanOpcodeValueType)`
///
/// The opcodes a status UI asks for are answered from the interface's live state:
/// interface state, current connection, channel, RSSI and operation mode. Every
/// buffer is guest memory the caller releases with `WlanFreeMemory`.
pub(super) fn handle_query_interface(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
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
    let interface = &ctx.state.devices().wlan;
    let payload: Vec<u8> = match opcode {
        // autoconf_enabled / background_scan_enabled / media_streaming_mode: BOOL
        1..=3 => 1u32.to_le_bytes().to_vec(),
        // wlan_intf_opcode_interface_state
        6 => interface.state.to_le_bytes().to_vec(),
        // wlan_intf_opcode_current_connection: WLAN_CONNECTION_ATTRIBUTES
        7 => connection_attributes(interface),
        // wlan_intf_opcode_channel_number
        8 => interface.channel.to_le_bytes().to_vec(),
        // wlan_intf_opcode_rssi
        10 => interface.rssi.to_le_bytes().to_vec(),
        // wlan_intf_opcode_current_operation_mode: auto
        11 => 0u32.to_le_bytes().to_vec(),
        _ => return ctx.finish(ERROR_NOT_SUPPORTED),
    };
    let buf = alloc_zeroed(ctx, u64::try_from(payload.len()).unwrap_or(0));
    if buf == 0 {
        return ctx.finish(ERROR_NOT_ENOUGH_MEMORY);
    }
    write_bytes(&mut *ctx.engine, buf, &payload)?;
    write_u32(
        &mut *ctx.engine,
        size_out,
        u32::try_from(payload.len()).unwrap_or(u32::MAX),
    )?;
    write_u64(&mut *ctx.engine, data_out, buf)?;
    if vtype_out != 0 {
        write_u32(&mut *ctx.engine, vtype_out, 1)?; // query_only
    }
    ctx.finish(ERROR_SUCCESS)
}

/// `DWORD WlanGetAvailableNetworkList(HANDLE hClientHandle, const GUID
/// *pInterfaceGuid, DWORD dwFlags, PVOID pReserved,
/// PWLAN_AVAILABLE_NETWORK_LIST *ppAvailableNetworkList)`
pub(super) fn handle_get_available_network_list(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let list_out = arg(&mut *ctx.engine, 6)?;
    if !ctx.state.devices().wlan_handles.contains_key(&h) {
        return ctx.finish(ERROR_INVALID_HANDLE);
    }
    if list_out == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let networks = ctx.state.devices().wlan.networks.clone();
    let count = networks.len();
    let size = 8 + count.saturating_mul(WLAN_AVAILABLE_NETWORK_SIZE);
    let mut raw = vec![0u8; size];
    raw[0..4].copy_from_slice(&u32::try_from(count).unwrap_or(0).to_le_bytes());
    raw[4..8].copy_from_slice(&0u32.to_le_bytes());
    for (index, network) in networks.iter().enumerate() {
        let base = 8 + index * WLAN_AVAILABLE_NETWORK_SIZE;
        write_wide_field(&mut raw, base, &network.ssid, 256);
        let ssid = network.ssid.as_bytes();
        let ssid_len = u32::try_from(ssid.len()).unwrap_or(0).min(32);
        raw[base + NETWORK_SSID..base + NETWORK_SSID + 4].copy_from_slice(&ssid_len.to_le_bytes());
        let take = usize::try_from(ssid_len).unwrap_or(0);
        if let Some(slot) = raw.get_mut(base + NETWORK_SSID + 4..base + NETWORK_SSID + 4 + take) {
            for (target, source) in slot.iter_mut().zip(ssid.iter()) {
                *target = *source;
            }
        }
        // dot11BssType = infrastructure, one BSSID, network is connectable.
        raw[base + NETWORK_BSS_TYPE..base + NETWORK_BSS_TYPE + 8]
            .copy_from_slice(&[1, 0, 0, 0, 1, 0, 0, 0]);
        raw[base + NETWORK_CONNECTABLE..base + NETWORK_CONNECTABLE + 4]
            .copy_from_slice(&1u32.to_le_bytes());
        raw[base + NETWORK_SIGNAL..base + NETWORK_SIGNAL + 4]
            .copy_from_slice(&network.signal.to_le_bytes());
        raw[base + NETWORK_SECURITY..base + NETWORK_SECURITY + 4]
            .copy_from_slice(&u32::from(network.security).to_le_bytes());
        raw[base + NETWORK_AUTH..base + NETWORK_AUTH + 4]
            .copy_from_slice(&network.auth.to_le_bytes());
        raw[base + NETWORK_CIPHER..base + NETWORK_CIPHER + 4]
            .copy_from_slice(&network.cipher.to_le_bytes());
    }
    let buf = alloc_zeroed(ctx, u64::try_from(size).unwrap_or(0));
    if buf == 0 {
        return ctx.finish(ERROR_NOT_ENOUGH_MEMORY);
    }
    write_bytes(&mut *ctx.engine, buf, &raw)?;
    write_u64(&mut *ctx.engine, list_out, buf)?;
    ctx.finish(ERROR_SUCCESS)
}

/// `DWORD WlanRegisterNotification(HANDLE hClientHandle, DWORD dwNotifSource,
/// BOOL bIgnoreDuplicate, WLAN_NOTIFICATION_CALLBACK funcCallback,
/// PVOID pCallbackContext, PVOID pReserved, PDWORD pdwPrevNotifSource)`
///
/// The callback is stored, not invoked: WIE has no asynchronous notification bus
/// to drive it. `pdwPrevNotifSource` reports whether a callback was registered
/// before.
pub(super) fn handle_register_notification(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let callback = ctx.engine.read_r9()?;
    let context = arg(&mut *ctx.engine, 4)?;
    let prev_out = arg(&mut *ctx.engine, 6)?;
    if !ctx.state.devices().wlan_handles.contains_key(&h) {
        return ctx.finish(ERROR_INVALID_HANDLE);
    }
    let state = ctx.state.devices();
    let previous = state.wlan_notification_callback;
    state.wlan_notification_callback = callback;
    state.wlan_notification_context = context;
    if prev_out != 0 {
        write_u32(
            &mut *ctx.engine,
            prev_out,
            if previous != 0 { 0xF } else { 0 },
        )?;
    }
    ctx.finish(ERROR_SUCCESS)
}

/// `DWORD WlanScan(HANDLE hClientHandle, const GUID *pInterfaceGuid,
/// const PDOT11_SSID pDot11Ssid, const PIWLAN_IE_DATA pIeData,
/// DWORD dwIeDataSize)`
///
/// A scan refreshes the visible networks: their signal qualities move with the
/// scan counter, which is what a UI's "scan again" button exercises.
pub(super) fn handle_scan(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    if !ctx.state.devices().wlan_handles.contains_key(&h) {
        return ctx.finish(ERROR_INVALID_HANDLE);
    }
    let interface = &mut ctx.state.devices().wlan;
    interface.scans = interface.scans.wrapping_add(1);
    let scan = interface.scans;
    for (index, network) in interface.networks.iter_mut().enumerate() {
        let drift = i64::from(scan.wrapping_mul(3).wrapping_add(index as u32) % 7) - 3;
        network.signal = network
            .signal
            .saturating_add_signed(i32::try_from(drift).unwrap_or(0))
            .clamp(1, 100);
    }
    ctx.finish(ERROR_SUCCESS)
}

/// `DWORD WlanConnect(HANDLE hClientHandle, const GUID *pInterfaceGuid,
/// const PWLAN_CONNECTION_PARAMETERS pConnectionParameters, PVOID pReserved)`
///
/// Connects when the profile (or SSID) names a network the adapter can see;
/// `ERROR_NOT_FOUND` otherwise, which is what a caller's retry path expects.
pub(super) fn handle_connect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let parameters = ctx.engine.read_r8()?;
    if !ctx.state.devices().wlan_handles.contains_key(&h) {
        return ctx.finish(ERROR_INVALID_HANDLE);
    }
    if parameters == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    // WLAN_CONNECTION_PARAMETERS::strProfile is at offset 8 (after the mode).
    let profile_ptr = crate::guest_memory::read_u64(&mut *ctx.engine, parameters.wrapping_add(8))?;
    let wanted = if profile_ptr != 0 {
        read_wide_string_from_cpu(&mut *ctx.engine, profile_ptr, 256)?
    } else {
        String::new()
    };
    let interface = &mut ctx.state.devices().wlan;
    let known = interface
        .networks
        .iter()
        .any(|network| network.ssid.eq_ignore_ascii_case(&wanted))
        || interface
            .profiles
            .iter()
            .any(|profile| profile.name.eq_ignore_ascii_case(&wanted));
    if wanted.is_empty() || !known {
        return ctx.finish(ERROR_NOT_FOUND);
    }
    interface.state = WLAN_STATE_CONNECTED;
    interface.ssid = wanted;
    ctx.finish(ERROR_SUCCESS)
}

/// `DWORD WlanDisconnect(HANDLE hClientHandle, const GUID *pInterfaceGuid,
/// PVOID pReserved)`
pub(super) fn handle_disconnect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    if !ctx.state.devices().wlan_handles.contains_key(&h) {
        return ctx.finish(ERROR_INVALID_HANDLE);
    }
    let interface = &mut ctx.state.devices().wlan;
    interface.state = WLAN_STATE_DISCONNECTED;
    interface.ssid.clear();
    ctx.finish(ERROR_SUCCESS)
}

/// `DWORD WlanGetProfileList(HANDLE hClientHandle, const GUID *pInterfaceGuid,
/// PVOID pReserved, PWLAN_PROFILE_INFO_LIST *ppProfileList)`
pub(super) fn handle_get_profile_list(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let list_out = ctx.engine.read_r9()?;
    if !ctx.state.devices().wlan_handles.contains_key(&h) {
        return ctx.finish(ERROR_INVALID_HANDLE);
    }
    if list_out == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let profiles = ctx.state.devices().wlan.profiles.clone();
    let size = 8 + profiles.len().saturating_mul(WLAN_PROFILE_INFO_SIZE);
    let mut raw = vec![0u8; size];
    raw[0..4].copy_from_slice(&u32::try_from(profiles.len()).unwrap_or(0).to_le_bytes());
    for (index, profile) in profiles.iter().enumerate() {
        let base = 8 + index * WLAN_PROFILE_INFO_SIZE;
        write_wide_field(&mut raw, base, &profile.name, 256);
        // dwFlags is 0: these are per-user profiles, not group policy.
        raw[base + 512..base + 516].copy_from_slice(&0u32.to_le_bytes());
    }
    let buf = alloc_zeroed(ctx, u64::try_from(size).unwrap_or(0));
    if buf == 0 {
        return ctx.finish(ERROR_NOT_ENOUGH_MEMORY);
    }
    write_bytes(&mut *ctx.engine, buf, &raw)?;
    write_u64(&mut *ctx.engine, list_out, buf)?;
    ctx.finish(ERROR_SUCCESS)
}

/// `DWORD WlanGetProfile(HANDLE hClientHandle, const GUID *pInterfaceGuid,
/// LPCWSTR strProfileName, PVOID pReserved, LPWSTR *pstrProfileXml,
/// DWORD *pdwFlags, DWORD *pdwGrantedAccess)`
///
/// The XML is generated from the stored profile: the fields a caller parses
/// (name, SSID, authentication, encryption) are the ones it set.
pub(super) fn handle_get_profile(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let name_ptr = ctx.engine.read_r8()?;
    let xml_out = arg(&mut *ctx.engine, 4)?;
    let flags_out = arg(&mut *ctx.engine, 5)?;
    let access_out = arg(&mut *ctx.engine, 6)?;
    if !ctx.state.devices().wlan_handles.contains_key(&h) {
        return ctx.finish(ERROR_INVALID_HANDLE);
    }
    if name_ptr == 0 || xml_out == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let wanted = read_wide_string_from_cpu(&mut *ctx.engine, name_ptr, 256)?;
    let Some(profile) = ctx
        .state
        .devices()
        .wlan
        .profiles
        .iter()
        .find(|profile| profile.name.eq_ignore_ascii_case(&wanted))
        .cloned()
    else {
        return ctx.finish(ERROR_NOT_FOUND);
    };
    let units: Vec<u16> = profile_xml(&profile)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let bytes: Vec<u8> = units.iter().flat_map(|unit| unit.to_le_bytes()).collect();
    let block = alloc_zeroed(ctx, u64::try_from(bytes.len()).unwrap_or(0));
    if block == 0 {
        return ctx.finish(ERROR_NOT_ENOUGH_MEMORY);
    }
    write_bytes(&mut *ctx.engine, block, &bytes)?;
    write_u64(&mut *ctx.engine, xml_out, block)?;
    if flags_out != 0 {
        write_u32(&mut *ctx.engine, flags_out, 0)?;
    }
    if access_out != 0 {
        write_u32(&mut *ctx.engine, access_out, 3)?; // WLAN_ACCESS_ALLOWED
    }
    ctx.finish(ERROR_SUCCESS)
}

/// The profile XML for a stored profile.
pub(crate) fn profile_xml(profile: &WlanProfile) -> String {
    let authentication = if profile.auth == DOT11_AUTH_OPEN {
        "open"
    } else {
        "WPA2PSK"
    };
    let encryption = if profile.cipher == DOT11_CIPHER_NONE {
        "none"
    } else {
        "AES"
    };
    format!(
        "<?xml version=\"1.0\"?><WLANProfile xmlns=\"http://www.microsoft.com/networking/WLAN/profile/v1\">\
<name>{}</name><SSIDConfig><SSID><name>{}</name></SSID></SSIDConfig>\
<connectionType>ESS</connectionType><MSM><security><authEncryption>\
<authentication>{authentication}</authentication><encryption>{encryption}</encryption>\
</authEncryption></security></MSM></WLANProfile>",
        profile.name, profile.ssid
    )
}

/// `DWORD WlanSetProfile(HANDLE hClientHandle, const GUID *pInterfaceGuid,
/// DWORD dwFlags, LPCWSTR strProfileXml, LPCWSTR strAllUserProfileSecurity,
/// BOOL bOverwrite, PVOID pReserved, DWORD *pdwReasonCode)`
///
/// Stores (or replaces) a profile. The XML is scanned for its `<name>` and
/// `<authentication>` elements — enough for the round trip a caller performs —
/// and a malformed profile is refused with a reason code rather than silently
/// accepted.
pub(super) fn handle_set_profile(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let xml_ptr = ctx.engine.read_r9()?;
    let overwrite = arg(&mut *ctx.engine, 5)? != 0;
    let reason_out = arg(&mut *ctx.engine, 7)?;
    if !ctx.state.devices().wlan_handles.contains_key(&h) {
        return ctx.finish(ERROR_INVALID_HANDLE);
    }
    if xml_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let xml = read_wide_string_from_cpu(&mut *ctx.engine, xml_ptr, 8192)?;
    let Some(name) = xml_element(&xml, "name") else {
        if reason_out != 0 {
            write_u32(&mut *ctx.engine, reason_out, 0x0001_0003)?; // bad profile
        }
        return ctx.finish(ERROR_BAD_PROFILE);
    };
    let authentication = xml_element(&xml, "authentication").unwrap_or_default();
    let open = authentication.eq_ignore_ascii_case("open");
    let profile = WlanProfile {
        ssid: xml_element(&xml, "SSID").unwrap_or_else(|| name.clone()),
        name,
        auth: if open {
            DOT11_AUTH_OPEN
        } else {
            DOT11_AUTH_WPA2_PSK
        },
        cipher: if open {
            DOT11_CIPHER_NONE
        } else {
            DOT11_CIPHER_CCMP
        },
    };
    let interface = &mut ctx.state.devices().wlan;
    match interface
        .profiles
        .iter()
        .position(|existing| existing.name.eq_ignore_ascii_case(&profile.name))
    {
        Some(index) => {
            if !overwrite {
                if reason_out != 0 {
                    write_u32(&mut *ctx.engine, reason_out, 0x0001_0004)?; // exists
                }
                return ctx.finish(ERROR_ALREADY_EXISTS);
            }
            if let Some(slot) = interface.profiles.get_mut(index) {
                *slot = profile;
            }
        }
        None => interface.profiles.push(profile),
    }
    if reason_out != 0 {
        write_u32(&mut *ctx.engine, reason_out, 0)?;
    }
    ctx.finish(ERROR_SUCCESS)
}

/// The text of the first `<element>` in `xml`.
pub(crate) fn xml_element(xml: &str, element: &str) -> Option<String> {
    let open = format!("<{element}>");
    let close = format!("</{element}>");
    let start = xml.find(&open)?.saturating_add(open.len());
    let rest = xml.get(start..)?;
    let end = rest.find(&close)?;
    rest.get(..end).map(|text| text.trim().to_string())
}

/// `DWORD WlanDeleteProfile(HANDLE hClientHandle, const GUID *pInterfaceGuid,
/// LPCWSTR strProfileName, PVOID pReserved)`
pub(super) fn handle_delete_profile(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let name_ptr = ctx.engine.read_r8()?;
    if !ctx.state.devices().wlan_handles.contains_key(&h) {
        return ctx.finish(ERROR_INVALID_HANDLE);
    }
    if name_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let wanted = read_wide_string_from_cpu(&mut *ctx.engine, name_ptr, 256)?;
    let interface = &mut ctx.state.devices().wlan;
    let before = interface.profiles.len();
    interface
        .profiles
        .retain(|profile| !profile.name.eq_ignore_ascii_case(&wanted));
    let remaining = interface.profiles.len();
    ctx.finish(if remaining == before {
        ERROR_NOT_FOUND
    } else {
        ERROR_SUCCESS
    })
}

/// `VOID WlanFreeMemory(PVOID pMemory)`
pub(super) fn handle_free_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ptr = ctx.engine.read_rcx()?;
    free_block(ctx, ptr);
    ctx.finish(ERROR_SUCCESS)
}
