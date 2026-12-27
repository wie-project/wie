//! Handles `IPHLPAPI.dll`, `NSI.dll`, and `ICMP.dll` — IP Helper, adapter
//! enumeration, routing, and ICMP APIs (string dispatch).
//!
//! Host strategy: pure Rust via `std::net` (zero `unsafe`). Primary IPv4
//! interface discovery probes a non-connecting UDP socket's local address, and
//! loopback (`127.0.0.1`) is always present. Structures written to guest memory
//! follow exact Win64 SDK layouts (`iptypes.h`, `ipmib.h`, `tcpmib.h`).

use std::net::{Ipv4Addr, UdpSocket};

use anyhow::Result;

use crate::guest_memory::{read_u32, write_u16, write_u32, write_u64};
use crate::kernel32::low_u32;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const ERROR_SUCCESS: u64 = 0;
const ERROR_INVALID_PARAMETER: u64 = 87;
const ERROR_BUFFER_OVERFLOW: u64 = 111;
const ERROR_INSUFFICIENT_BUFFER: u64 = 122;
const ERROR_NOT_SUPPORTED: u64 = 50;
const ERROR_NO_DATA: u64 = 232;

const AF_INET: u16 = 2;
const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
const IF_OPER_STATUS_UP: u32 = 1;
const IP_DAD_STATE_PREFERRED: u32 = 4;

/// Size of `IP_ADAPTER_ADDRESSES_LH` on x64 (`iptypes.h`).
const IP_ADAPTER_ADDRESSES_SIZE: u64 = 0x1C0;
/// Size of `IP_ADAPTER_UNICAST_ADDRESS_LH` on x64 (`iptypes.h`).
const IP_ADAPTER_UNICAST_SIZE: u64 = 0x40;
/// Size of `SOCKADDR_IN` (`ws2def.h`).
const SOCKADDR_IN_SIZE: u64 = 16;
/// Size of `IP_ADAPTER_INFO` on x64 (`iptypes.h`).
const IP_ADAPTER_INFO_SIZE: u64 = 648;
/// Size of `FIXED_INFO` on x64 (`iptypes.h`).
const FIXED_INFO_SIZE: u64 = 592;

const FAKE_ICMP_HANDLE: u64 = 0x5200_0001;

crate::soft_dispatch::soft_exports! {
    ("cancelipchangenotify", handle_cancel_ip_change_notify),
    ("cancelmibchangenotify2", handle_return_success),
    ("convertinterfaceindextoluid", handle_convert_interface_index_to_luid),
    ("convertinterfaceluidtoindex", handle_convert_interface_luid_to_index),
    ("convertinterfaceluidtonamew", handle_convert_interface_luid_to_name_w),
    ("convertinterfacenametoluidw", handle_convert_interface_name_to_luid_w),
    ("freemibtable", handle_free_mib_table),
    ("getadaptersaddresses", handle_get_adapters_addresses),
    ("getadaptersinfo", handle_get_adapters_info),
    ("getbestinterface", handle_get_best_interface),
    ("getbestinterfaceex", handle_get_best_interface),
    ("getiftable", handle_get_if_table),
    ("getiftable2", handle_get_if_table2),
    ("getipaddrtable", handle_get_ip_addr_table),
    ("getipforwardtable", handle_get_empty_mib_table),
    ("getnetworkparams", handle_get_network_params),
    ("getnumberofinterfaces", handle_get_number_of_interfaces),
    ("gettcptable", handle_get_empty_mib_table),
    ("gettcptable2", handle_get_empty_mib_table),
    ("getudptable", handle_get_empty_mib_table),
    ("icmpclosehandle", handle_icmp_close_handle),
    ("icmpcreatefile", handle_icmp_create_file),
    ("icmpsendecho", handle_icmp_send_echo),
    ("if_indextoname", handle_if_indextoname),
    ("if_nametoindex", handle_if_nametoindex),
    ("notifyaddrchange", handle_notify_addr_change),
    ("notifyipinterfacechange", handle_return_not_supported),
    ("nsiallocateandgettable", handle_nsi_empty),
    ("nsifreetable", handle_return_void),
    ("nsigetallparameters", handle_return_not_supported),
    ("nsigetparameter", handle_return_not_supported),
    ("sendarp", handle_return_not_supported),
}

/// Dispatch an `IPHLPAPI.dll` / `NSI.dll` / `ICMP.dll` export by name.
pub fn dispatch_iphlpapi(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

#[derive(Clone, Copy)]
struct AdapterDesc {
    index: u32,
    if_type: u32,
    name: &'static str,
    friendly: &'static str,
    ip: Ipv4Addr,
    prefix_len: u8,
}

fn discover_adapters() -> Vec<AdapterDesc> {
    let mut list = Vec::with_capacity(2);
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
        && sock.connect("1.1.1.1:80").is_ok()
        && let Ok(std::net::SocketAddr::V4(v4)) = sock.local_addr()
        && !v4.ip().is_loopback()
    {
        list.push(AdapterDesc {
            index: 1,
            if_type: IF_TYPE_ETHERNET_CSMACD,
            name: "{00000000-0000-0000-0000-000000000001}",
            friendly: "Ethernet",
            ip: *v4.ip(),
            prefix_len: 24,
        });
    }
    list.push(AdapterDesc {
        index: if list.is_empty() { 1 } else { 2 },
        if_type: IF_TYPE_SOFTWARE_LOOPBACK,
        name: "{00000000-0000-0000-0000-000000000002}",
        friendly: "Loopback Pseudo-Interface 1",
        ip: Ipv4Addr::LOCALHOST,
        prefix_len: 8,
    });
    list
}

fn align8(v: u64) -> u64 {
    (v.saturating_add(7)) & !7
}

fn adapter_record_bytes(adapter: &AdapterDesc) -> u64 {
    let name_bytes = align8(u64::try_from(adapter.name.len().saturating_add(1)).unwrap_or(0));
    let friendly_bytes = align8(
        u64::try_from(adapter.friendly.encode_utf16().count().saturating_add(1) * 2).unwrap_or(0),
    );
    IP_ADAPTER_ADDRESSES_SIZE
        + IP_ADAPTER_UNICAST_SIZE
        + SOCKADDR_IN_SIZE
        + name_bytes
        + friendly_bytes
}

/// `ULONG GetAdaptersAddresses(ULONG Family, ULONG Flags, PVOID Reserved,
/// PIP_ADAPTER_ADDRESSES AdapterAddresses, PULONG SizePointer)`
fn handle_get_adapters_addresses(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _family = engine.read_rcx()?;
    let _flags = engine.read_rdx()?;
    let _reserved = engine.read_r8()?;
    let out_buf = engine.read_r9()?;
    let size_ptr = arg(engine, 4)?;
    if size_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }

    let adapters = discover_adapters();
    let needed: u64 = adapters.iter().map(adapter_record_bytes).sum();
    let needed_u32 = u32::try_from(needed).unwrap_or(u32::MAX);
    let supplied = u64::from(read_u32(engine, size_ptr)?);

    if out_buf == 0 || supplied < needed {
        write_u32(engine, size_ptr, needed_u32)?;
        return ctx.finish(ERROR_BUFFER_OVERFLOW);
    }

    // Zero the caller buffer span we will populate.
    let zeros = vec![0u8; usize::try_from(needed).unwrap_or(0)];
    engine.mem_write(out_buf, &zeros)?;

    let mut cursor = out_buf;
    for (idx, adapter) in adapters.iter().enumerate() {
        let rec_size = adapter_record_bytes(adapter);
        let next_va = if idx + 1 < adapters.len() {
            cursor.saturating_add(rec_size)
        } else {
            0
        };
        let unicast_va = cursor.saturating_add(IP_ADAPTER_ADDRESSES_SIZE);
        let sockaddr_va = unicast_va.saturating_add(IP_ADAPTER_UNICAST_SIZE);
        let name_va = sockaddr_va.saturating_add(SOCKADDR_IN_SIZE);
        let name_bytes = align8(u64::try_from(adapter.name.len().saturating_add(1)).unwrap_or(0));
        let friendly_va = name_va.saturating_add(name_bytes);

        // IP_ADAPTER_ADDRESSES_LH fields
        write_u32(
            engine,
            cursor,
            u32::try_from(IP_ADAPTER_ADDRESSES_SIZE).unwrap_or(0),
        )?;
        write_u32(engine, cursor + 0x04, adapter.index)?;
        write_u64(engine, cursor + 0x08, next_va)?;
        write_u64(engine, cursor + 0x10, name_va)?;
        write_u64(engine, cursor + 0x18, unicast_va)?;
        write_u64(engine, cursor + 0x38, friendly_va)?; // DnsSuffix (non-null empty/friendly)
        write_u64(engine, cursor + 0x40, friendly_va)?; // Description
        write_u64(engine, cursor + 0x48, friendly_va)?; // FriendlyName
        write_u32(engine, cursor + 0x60, 1500)?; // Mtu
        write_u32(engine, cursor + 0x64, adapter.if_type)?;
        write_u32(engine, cursor + 0x68, IF_OPER_STATUS_UP)?;

        // IP_ADAPTER_UNICAST_ADDRESS_LH fields
        write_u32(
            engine,
            unicast_va,
            u32::try_from(IP_ADAPTER_UNICAST_SIZE).unwrap_or(0),
        )?;
        write_u64(engine, unicast_va + 0x10, sockaddr_va)?;
        write_u32(
            engine,
            unicast_va + 0x18,
            u32::try_from(SOCKADDR_IN_SIZE).unwrap_or(16),
        )?;
        write_u32(engine, unicast_va + 0x28, IP_DAD_STATE_PREFERRED)?;
        write_u32(engine, unicast_va + 0x2C, u32::MAX)?;
        write_u32(engine, unicast_va + 0x30, u32::MAX)?;
        engine.mem_write(unicast_va + 0x38, &[adapter.prefix_len])?;

        // SOCKADDR_IN
        write_u16(engine, sockaddr_va, AF_INET)?;
        write_u16(engine, sockaddr_va + 2, 0)?;
        engine.mem_write(sockaddr_va + 4, &adapter.ip.octets())?;

        // AdapterName (ANSI)
        let mut ansi = adapter.name.as_bytes().to_vec();
        ansi.push(0);
        engine.mem_write(name_va, &ansi)?;

        // FriendlyName (UTF-16LE)
        let mut wide = Vec::new();
        for unit in adapter.friendly.encode_utf16() {
            wide.extend_from_slice(&unit.to_le_bytes());
        }
        wide.extend_from_slice(&0u16.to_le_bytes());
        engine.mem_write(friendly_va, &wide)?;

        cursor = cursor.saturating_add(rec_size);
    }

    write_u32(engine, size_ptr, needed_u32)?;
    ctx.finish(ERROR_SUCCESS)
}

/// `ULONG GetAdaptersInfo(PIP_ADAPTER_INFO AdapterInfo, PULONG SizePointer)`
fn handle_get_adapters_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let out_buf = engine.read_rcx()?;
    let size_ptr = engine.read_rdx()?;
    if size_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let adapters = discover_adapters();
    let needed = IP_ADAPTER_INFO_SIZE.saturating_mul(u64::try_from(adapters.len()).unwrap_or(1));
    let needed_u32 = u32::try_from(needed).unwrap_or(u32::MAX);
    let supplied = u64::from(read_u32(engine, size_ptr)?);
    if out_buf == 0 || supplied < needed {
        write_u32(engine, size_ptr, needed_u32)?;
        return ctx.finish(ERROR_BUFFER_OVERFLOW);
    }
    let zeros = vec![0u8; usize::try_from(needed).unwrap_or(0)];
    engine.mem_write(out_buf, &zeros)?;
    for (idx, adapter) in adapters.iter().enumerate() {
        let base = out_buf.saturating_add(IP_ADAPTER_INFO_SIZE.saturating_mul(idx as u64));
        let next = if idx + 1 < adapters.len() {
            base.saturating_add(IP_ADAPTER_INFO_SIZE)
        } else {
            0
        };
        write_u64(engine, base, next)?;
        write_u32(engine, base + 8, adapter.index)?;
        let name_bytes = adapter.name.as_bytes();
        engine.mem_write(base + 12, &name_bytes[..name_bytes.len().min(255)])?;
        let desc_bytes = adapter.friendly.as_bytes();
        engine.mem_write(base + 272, &desc_bytes[..desc_bytes.len().min(127)])?;
        // Index at +0x19C (412), Type at +0x1A0 (416), IpAddressList.IpAddress at +0x1B0 (432)
        write_u32(engine, base + 412, adapter.index)?;
        write_u32(engine, base + 416, adapter.if_type)?;
        let ip_str = adapter.ip.to_string();
        engine.mem_write(base + 432, ip_str.as_bytes())?;
        engine.mem_write(base + 448, b"255.255.255.0")?;
    }
    write_u32(engine, size_ptr, needed_u32)?;
    ctx.finish(ERROR_SUCCESS)
}

/// `DWORD GetNetworkParams(PFIXED_INFO pFixedInfo, PULONG pOutBufLen)`
fn handle_get_network_params(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let out_buf = engine.read_rcx()?;
    let size_ptr = engine.read_rdx()?;
    if size_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let needed_u32 = u32::try_from(FIXED_INFO_SIZE).unwrap_or(592);
    let supplied = read_u32(engine, size_ptr)?;
    if out_buf == 0 || supplied < needed_u32 {
        write_u32(engine, size_ptr, needed_u32)?;
        return ctx.finish(ERROR_BUFFER_OVERFLOW);
    }
    let zeros = vec![0u8; usize::try_from(FIXED_INFO_SIZE).unwrap_or(592)];
    engine.mem_write(out_buf, &zeros)?;
    // HostName[132] at +0x00, DomainName[132] at +0x84
    engine.mem_write(out_buf, b"wie-host")?;
    write_u32(engine, size_ptr, needed_u32)?;
    ctx.finish(ERROR_SUCCESS)
}

/// `DWORD GetBestInterface(IPAddr dwDestAddr, PDWORD pdwBestIfIndex)`
fn handle_get_best_interface(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _dest = engine.read_rcx()?;
    let idx_ptr = engine.read_rdx()?;
    if idx_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    write_u32(engine, idx_ptr, 1)?;
    ctx.finish(ERROR_SUCCESS)
}

/// `DWORD GetNumberOfInterfaces(PDWORD pdwNumIf)`
fn handle_get_number_of_interfaces(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let out = engine.read_rcx()?;
    if out == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let count = u32::try_from(discover_adapters().len()).unwrap_or(1);
    write_u32(engine, out, count)?;
    ctx.finish(ERROR_SUCCESS)
}

/// `DWORD GetIpAddrTable(PMIB_IPADDRTABLE pIpAddrTable, PULONG pdwSize, BOOL bOrder)`
fn handle_get_ip_addr_table(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let table_ptr = engine.read_rcx()?;
    let size_ptr = engine.read_rdx()?;
    let _order = engine.read_r8()?;
    if size_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let adapters = discover_adapters();
    // MIB_IPADDRTABLE: dwNumEntries (4) + N * MIB_IPADDRROW (24 bytes each)
    let needed =
        4u32.saturating_add(24u32.saturating_mul(u32::try_from(adapters.len()).unwrap_or(1)));
    let supplied = read_u32(engine, size_ptr)?;
    if table_ptr == 0 || supplied < needed {
        write_u32(engine, size_ptr, needed)?;
        return ctx.finish(ERROR_INSUFFICIENT_BUFFER);
    }
    write_u32(
        engine,
        table_ptr,
        u32::try_from(adapters.len()).unwrap_or(0),
    )?;
    for (idx, adapter) in adapters.iter().enumerate() {
        let row = table_ptr + 4 + (idx as u64) * 24;
        let ip_u32 = u32::from_le_bytes(adapter.ip.octets());
        let mask_u32 = if adapter.ip.is_loopback() {
            u32::from_le_bytes([255, 0, 0, 0])
        } else {
            u32::from_le_bytes([255, 255, 255, 0])
        };
        write_u32(engine, row, ip_u32)?;
        write_u32(engine, row + 4, adapter.index)?;
        write_u32(engine, row + 8, mask_u32)?;
        write_u32(engine, row + 12, 1)?; // dwBCastAddr
        write_u32(engine, row + 16, 65535)?; // dwReasmSize
        write_u16(engine, row + 20, 0)?;
        write_u16(engine, row + 22, 0x0001)?; // MIB_IPADDR_PRIMARY
    }
    write_u32(engine, size_ptr, needed)?;
    ctx.finish(ERROR_SUCCESS)
}

/// `DWORD GetIfTable(PMIB_IFTABLE pIfTable, PULONG pdwSize, BOOL bOrder)` —
/// returns an empty table (`dwNumEntries = 0`) cleanly.
fn handle_get_if_table(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_get_empty_mib_table(ctx)
}

/// `NETIOAPI_API GetIfTable2(PMIB_IF_TABLE2 *Table)` — allocates a zero-entry table.
fn handle_get_if_table2(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let out_ptr = engine.read_rcx()?;
    if out_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let table = ctx
        .state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .alloc_coherent(engine, 16);
    if table == 0 {
        return ctx.finish(ERROR_INSUFFICIENT_BUFFER);
    }
    write_u32(engine, table, 0)?; // NumEntries = 0
    write_u64(engine, out_ptr, table)?;
    ctx.finish(ERROR_SUCCESS)
}

/// `VOID FreeMibTable(PVOID Memory)` — frees guest-heap MIB tables.
fn handle_free_mib_table(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let ptr = engine.read_rcx()?;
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

/// Shared empty-table handler for `GetTcpTable` / `GetUdpTable` / `GetIpForwardTable`.
fn handle_get_empty_mib_table(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let table_ptr = engine.read_rcx()?;
    let size_ptr = engine.read_rdx()?;
    if size_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let supplied = read_u32(engine, size_ptr)?;
    if table_ptr == 0 || supplied < 4 {
        write_u32(engine, size_ptr, 4)?;
        return ctx.finish(ERROR_INSUFFICIENT_BUFFER);
    }
    write_u32(engine, table_ptr, 0)?;
    write_u32(engine, size_ptr, 4)?;
    ctx.finish(ERROR_SUCCESS)
}

fn handle_convert_interface_index_to_luid(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let index = low_u32(engine.read_rcx()?, "ConvertInterfaceIndexToLuid")?;
    let luid_ptr = engine.read_rdx()?;
    if luid_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let luid = (u64::from(IF_TYPE_ETHERNET_CSMACD) << 48) | (u64::from(index) << 24);
    write_u64(engine, luid_ptr, luid)?;
    ctx.finish(ERROR_SUCCESS)
}

fn handle_convert_interface_luid_to_index(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let luid_ptr = engine.read_rcx()?;
    let idx_ptr = engine.read_rdx()?;
    if luid_ptr == 0 || idx_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let luid = crate::guest_memory::read_u64(engine, luid_ptr)?;
    let index = u32::try_from((luid >> 24) & 0x00FF_FFFF)
        .unwrap_or(1)
        .max(1);
    write_u32(engine, idx_ptr, index)?;
    ctx.finish(ERROR_SUCCESS)
}

fn handle_convert_interface_luid_to_name_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _luid_ptr = engine.read_rcx()?;
    let name_buf = engine.read_rdx()?;
    let len = engine.read_r8()?;
    if name_buf == 0 || len < 11 {
        return ctx.finish(ERROR_INSUFFICIENT_BUFFER);
    }
    let mut wide = Vec::new();
    for unit in "ethernet_1".encode_utf16() {
        wide.extend_from_slice(&unit.to_le_bytes());
    }
    wide.extend_from_slice(&0u16.to_le_bytes());
    engine.mem_write(name_buf, &wide)?;
    ctx.finish(ERROR_SUCCESS)
}

fn handle_convert_interface_name_to_luid_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _name = engine.read_rcx()?;
    let luid_ptr = engine.read_rdx()?;
    if luid_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let luid = (u64::from(IF_TYPE_ETHERNET_CSMACD) << 48) | (1u64 << 24);
    write_u64(engine, luid_ptr, luid)?;
    ctx.finish(ERROR_SUCCESS)
}

fn handle_if_nametoindex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _name = ctx.engine.read_rcx()?;
    ctx.finish(1)
}

fn handle_if_indextoname(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _idx = engine.read_rcx()?;
    let buf = engine.read_rdx()?;
    if buf == 0 {
        return ctx.finish(0);
    }
    engine.mem_write(buf, b"ethernet_1\0")?;
    ctx.finish(buf)
}

fn handle_notify_addr_change(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _handle = ctx.engine.read_rcx()?;
    let _overlapped = ctx.engine.read_rdx()?;
    ctx.finish(ERROR_NOT_SUPPORTED)
}

fn handle_cancel_ip_change_notify(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _overlapped = ctx.engine.read_rcx()?;
    ctx.finish(1)
}

fn handle_icmp_create_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(FAKE_ICMP_HANDLE)
}

fn handle_icmp_close_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _handle = ctx.engine.read_rcx()?;
    ctx.finish(1)
}

fn handle_icmp_send_echo(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_NOT_SUPPORTED as u32);
    ctx.finish(0)
}

fn handle_nsi_empty(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(ERROR_NO_DATA)
}

fn handle_return_success(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(ERROR_SUCCESS)
}

fn handle_return_not_supported(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(ERROR_NOT_SUPPORTED)
}

fn handle_return_void(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}
