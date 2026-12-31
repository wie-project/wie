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
/// `ERROR_IO_PENDING` — `NotifyAddrChange` queued the request on the guest's
/// `OVERLAPPED` instead of waiting for the change in the call.
const ERROR_IO_PENDING: u64 = 997;

/// `STATUS_PENDING` / `STATUS_CANCELLED` — what an armed request stores in
/// `OVERLAPPED.Internal`, and what `CancelIPChangeNotify` replaces it with.
const STATUS_PENDING: u64 = 0x0000_0103;
const STATUS_CANCELLED: u64 = 0xC000_0120;

/// First fake `NotifyAddrChange` request handle — clear of every other handle
/// namespace WIE hands out.
const FIRST_ADDR_CHANGE_HANDLE: u64 = 0x5300_0001;

const AF_INET: u16 = 2;
const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
const IF_OPER_STATUS_UP: u32 = 1;
const IP_DAD_STATE_PREFERRED: u32 = 4;

/// Size of `IP_ADAPTER_ADDRESSES_LH` on x64 (`iptypes.h`).
const IP_ADAPTER_ADDRESSES_SIZE: u64 = 0x1C0;
/// Size of `IP_ADAPTER_UNICAST_ADDRESS_LH` on x64 (`iptypes.h`).
const IP_ADAPTER_UNICAST_SIZE: u64 = 0x40;
/// Size of `IP_ADAPTER_DNS_SERVER_ADDRESS_XP` on x64 (`iptypes.h`): the
/// `{Length, Reserved}` union, `Next`, then the `SOCKET_ADDRESS *`.
const IP_ADAPTER_DNS_SERVER_SIZE: u64 = 0x20;
/// Offset of `FirstDnsServerAddress` in `IP_ADAPTER_ADDRESSES_LH`.
const ADAPTER_FIRST_DNS_SERVER: u64 = 0x30;
/// Offset of `DnsSuffix` in `IP_ADAPTER_ADDRESSES_LH`.
const ADAPTER_DNS_SUFFIX: u64 = 0x38;
/// `sin_port` a Windows adapter record carries for a DNS server: 53, in network
/// byte order, so the guest's resolver does not have to guess it.
const DNS_SERVER_PORT_BE: [u8; 2] = [0x00, 0x35];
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
    ("getbestroute2", handle_return_not_supported),
    ("getextendedtcptable", handle_get_empty_mib_table),
    ("getextendedudptable", handle_get_empty_mib_table),
    ("getiftable", handle_get_if_table),
    ("getiftable2", handle_get_if_table2),
    ("getinterfaceinfo", handle_get_interface_info),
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
    // Releasing or renewing a DHCP lease would change the host's network.
    ("ipreleaseaddress", handle_return_not_supported),
    ("iprenewaddress", handle_return_not_supported),
    ("notifyaddrchange", handle_notify_addr_change),
    ("notifyipinterfacechange", handle_return_not_supported),
    ("nsiallocateandgettable", handle_nsi_empty),
    ("nsifreetable", handle_return_void),
    ("nsigetallparameters", handle_return_not_supported),
    ("nsigetparameter", handle_return_not_supported),
    ("sendarp", handle_return_not_supported),
    ("getipinterfacetable", handle_return_not_supported),
    ("convertinterfaceluidtoguid", handle_convert_interface_luid_to_guid),
    ("getcurrentthreadcompartmentid", handle_get_current_thread_compartment_id),
    ("setcurrentthreadcompartmentid", handle_return_success),
    ("getifentry2", handle_return_not_supported),
    ("getiftable2ex", handle_return_not_supported),
    ("getipnetentry2", handle_return_not_supported),
    ("resolveipnetentry2", handle_return_not_supported),
    ("convertlengthtoipv4mask", handle_convert_length_to_ipv4_mask),
    ("getbestroute", handle_return_not_supported),
    ("getifstacktable", handle_return_not_supported),
    ("getipforwardtable2", handle_return_not_supported),
    ("gettcp6table2", handle_get_empty_mib_table),
    ("icmpparsereplies", handle_return_void),
    ("icmpsendecho2", handle_icmp_send_echo),
    ("icmpsendecho2ex", handle_icmp_send_echo),
    ("notifyroutechange2", handle_return_not_supported),
    ("getperadapterinfo", handle_return_not_supported),
    ("getunicastipaddresstable", handle_return_not_supported),
}

/// Dispatch an `IPHLPAPI.dll` / `NSI.dll` / `ICMP.dll` export by name.
#[cfg(test)]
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
    /// Resolver the guest's DNS client is pointed at for this interface, the
    /// way `GetAdaptersAddresses` reports the DHCP/DNS server on Windows.
    ///
    /// The loopback interface has none (Windows does not report one there),
    /// and a host with no route to the network has none either.
    dns_server: Option<Ipv4Addr>,
}

/// Nameserver this host resolves through, as an IPv4 address.
///
/// The guest's own DNS client sends UDP queries to whatever address it is
/// given (`ws2_32` sockets are real host sockets), so the record has to name a
/// server that answers for this host: `/etc/resolv.conf` is where the host's
/// configured resolvers are, and the first non-loopback IPv4 entry is the one
/// a Windows DHCP client would have been handed. A host whose resolvers are all
/// IPv6 (or that has no resolv.conf, as inside some sandboxes) falls back to the
/// public resolver [`discover_adapters`] already probes for its default route,
/// because "no nameserver at all" is what makes a guest's `DnsConfig` empty.
pub(crate) fn host_dns_server() -> Ipv4Addr {
    std::fs::read_to_string("/etc/resolv.conf")
        .ok()
        .as_deref()
        .and_then(parse_resolv_nameserver)
        .unwrap_or_else(|| Ipv4Addr::new(1, 1, 1, 1))
}

/// First `nameserver <ipv4>` in a resolv.conf body, skipping loopback and
/// unspecified entries: a guest pointed at 127.0.0.1 would query itself.
pub(crate) fn parse_resolv_nameserver(contents: &str) -> Option<Ipv4Addr> {
    contents.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.next()? != "nameserver" {
            return None;
        }
        let address: Ipv4Addr = fields.next()?.parse().ok()?;
        if address.is_loopback() || address.is_unspecified() {
            return None;
        }
        Some(address)
    })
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
            dns_server: Some(host_dns_server()),
        });
    }
    list.push(AdapterDesc {
        index: if list.is_empty() { 1 } else { 2 },
        if_type: IF_TYPE_SOFTWARE_LOOPBACK,
        name: "{00000000-0000-0000-0000-000000000002}",
        friendly: "Loopback Pseudo-Interface 1",
        ip: Ipv4Addr::LOCALHOST,
        prefix_len: 8,
        dns_server: None,
    });
    list
}

fn align8(v: u64) -> u64 {
    (v.saturating_add(7)) & !7
}

fn wide_len_bytes(text: &str) -> u64 {
    align8(u64::try_from(text.encode_utf16().count().saturating_add(1) * 2).unwrap_or(0))
}

/// Whether this host has a routed interface, i.e. whether a Windows network
/// location provider would report internet connectivity.
///
/// The same probe [`discover_adapters`] reports: the routed entry is the
/// non-loopback one, so the answer tracks `GetAdaptersAddresses` rather than
/// asserting connectivity unconditionally. `ws2_32`'s NLA provider asks this to
/// fill `NLA_CONNECTIVITY`.
pub(crate) fn host_has_routed_interface() -> bool {
    discover_adapters()
        .iter()
        .any(|adapter| adapter.if_type != IF_TYPE_SOFTWARE_LOOPBACK)
}

fn adapter_record_bytes(adapter: &AdapterDesc) -> u64 {
    let name_bytes = align8(u64::try_from(adapter.name.len().saturating_add(1)).unwrap_or(0));
    // AdapterName (ANSI), FriendlyName, then the empty `DnsSuffix` string that
    // is NOT the friendly name: it is the connection-specific suffix, which a
    // plain DHCP network does not have.
    let dns_bytes = if adapter.dns_server.is_some() {
        IP_ADAPTER_DNS_SERVER_SIZE + SOCKADDR_IN_SIZE
    } else {
        0
    };
    IP_ADAPTER_ADDRESSES_SIZE
        + IP_ADAPTER_UNICAST_SIZE
        + SOCKADDR_IN_SIZE
        + name_bytes
        + wide_len_bytes(adapter.friendly)
        + 8
        + dns_bytes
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
        // An EMPTY connection-specific suffix, not the friendly name: Chromium's
        // DNS config service turns `DnsSuffix` into a search candidate, so
        // advertising "Ethernet" there made it search `host.Ethernet`.
        let suffix_va = friendly_va.saturating_add(wide_len_bytes(adapter.friendly));
        let dns_node_va = suffix_va.saturating_add(8);
        let dns_sockaddr_va = dns_node_va.saturating_add(IP_ADAPTER_DNS_SERVER_SIZE);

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
        // A NULL `FirstDnsServerAddress` is "this interface has no resolver",
        // which is what every guest's DNS config service reads as "no DNS".
        if adapter.dns_server.is_some() {
            write_u64(engine, cursor + ADAPTER_FIRST_DNS_SERVER, dns_node_va)?;
        }
        write_u64(engine, cursor + ADAPTER_DNS_SUFFIX, suffix_va)?;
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

        // Empty DnsSuffix (UTF-16LE): the two NUL bytes are the whole string.
        engine.mem_write(suffix_va, &[0, 0])?;

        // IP_ADAPTER_DNS_SERVER_ADDRESS_XP + its SOCKADDR_IN.
        if let Some(server) = adapter.dns_server {
            write_u32(
                engine,
                dns_node_va,
                u32::try_from(IP_ADAPTER_DNS_SERVER_SIZE).unwrap_or(0),
            )?;
            write_u64(engine, dns_node_va + 0x10, dns_sockaddr_va)?;
            write_u32(
                engine,
                dns_node_va + 0x18,
                u32::try_from(SOCKADDR_IN_SIZE).unwrap_or(16),
            )?;
            write_u16(engine, dns_sockaddr_va, AF_INET)?;
            engine.mem_write(dns_sockaddr_va + 2, &DNS_SERVER_PORT_BE)?;
            engine.mem_write(dns_sockaddr_va + 4, &server.octets())?;
        }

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

/// Shared empty-table handler for `GetTcpTable`, `GetUdpTable`, their
/// `GetExtended` forms and `GetIpForwardTable`.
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

// ── Address-change notifications ────────────────────────────────────────────

/// The `NotifyAddrChange` requests a guest has armed and not cancelled.
///
/// Windows completes a request when the machine's IP address changes; WIE
/// detects no host address change, so a request stays pending until
/// `CancelIPChangeNotify` completes it. That is the state a machine on a stable
/// network is in on Windows, and it is what Chromium's
/// `NetworkChangeNotifierWin` parks on: it watches the `OVERLAPPED`'s event and
/// verifies the call answered `ERROR_IO_PENDING`.
#[derive(Debug)]
pub struct IphlpapiState {
    /// Armed requests: guest `OVERLAPPED` → the handle its caller's `PHANDLE`
    /// received.
    pending_addr_changes: foldhash::HashMap<u64, u64>,
    /// Next fake request handle to hand out.
    next_handle: u64,
}

impl Default for IphlpapiState {
    fn default() -> Self {
        Self {
            pending_addr_changes: foldhash::HashMap::default(),
            next_handle: FIRST_ADDR_CHANGE_HANDLE,
        }
    }
}

impl IphlpapiState {
    /// Record a request armed on `overlapped` and hand back the handle its
    /// caller's `PHANDLE` receives.
    ///
    /// Re-arming an `OVERLAPPED` that is already armed keeps one entry and one
    /// handle: Windows tracks one request per `OVERLAPPED`, and a second call
    /// on the same one replaces nothing.
    fn arm_addr_change(&mut self, overlapped: u64) -> u64 {
        if let Some(handle) = self.pending_addr_changes.get(&overlapped) {
            return *handle;
        }
        let handle = self.next_handle;
        self.next_handle = handle.wrapping_add(1);
        self.pending_addr_changes.insert(overlapped, handle);
        handle
    }

    /// Take the request armed on `overlapped`, if any.
    ///
    /// `None` — a request that was never armed, or was cancelled already — is
    /// what `CancelIPChangeNotify` reports as `FALSE`.
    fn take_addr_change(&mut self, overlapped: u64) -> Option<u64> {
        self.pending_addr_changes.remove(&overlapped)
    }
}

/// `DWORD NotifyAddrChange(PHANDLE Handle, LPOVERLAPPED Overlapped)`
///
/// The overlapped form is how a Windows app watches for an IP address change
/// without blocking a thread: it returns `ERROR_IO_PENDING`, writes a request
/// handle to `*Handle`, and completes the `OVERLAPPED` — signalling its
/// `hEvent` — when an address changes. WIE detects no host address change, so
/// the request stays pending until [`handle_cancel_ip_change_notify`], which is
/// exactly what Windows does on a machine whose addresses do not move.
///
/// Answering `ERROR_NOT_SUPPORTED` here instead made Chromium's
/// `NetworkChangeNotifierWin` re-arm the notification on a retry timer for the
/// life of the process.
///
/// The blocking form (`Overlapped == NULL`) is not implemented: it waits for a
/// change that never arrives, and a handler that parked would hold the WinAPI
/// mutex against a wait nothing can satisfy. It reports `ERROR_NOT_SUPPORTED`
/// rather than hanging the guest.
fn handle_notify_addr_change(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle_out = ctx.engine.read_rcx()?;
    let overlapped = ctx.engine.read_rdx()?;
    if overlapped == 0 {
        return ctx.finish(ERROR_NOT_SUPPORTED);
    }
    if handle_out == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let handle = ctx.state.iphlpapi().arm_addr_change(overlapped);
    write_u64(&mut *ctx.engine, handle_out, handle)?;
    crate::kernel32::os_floor::write_overlapped(&mut *ctx.engine, overlapped, STATUS_PENDING, 0);
    ctx.finish(ERROR_IO_PENDING)
}

/// `BOOL CancelIPChangeNotify(LPOVERLAPPED NotifyOverlapped)`
///
/// Completes the request armed on `NotifyOverlapped` with `STATUS_CANCELLED` —
/// which `GetOverlappedResult` reports as `ERROR_OPERATION_ABORTED` — and
/// signals its event, so a thread parked on the notification wakes instead of
/// waiting for a change that will never be read. `TRUE` when a request was in
/// flight, `FALSE` when there was nothing to cancel, as on Windows.
fn handle_cancel_ip_change_notify(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let overlapped = ctx.engine.read_rcx()?;
    if ctx.state.iphlpapi().take_addr_change(overlapped).is_none() {
        return ctx.finish(0);
    }
    crate::kernel32::os_floor::write_overlapped(&mut *ctx.engine, overlapped, STATUS_CANCELLED, 0);
    crate::kernel32::os_floor::signal_overlapped_event(&mut *ctx.engine, ctx.state, overlapped);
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

/// `DWORD GetInterfaceInfo(PIP_INTERFACE_INFO, PULONG)`: the adapters
/// `IpRenewAddress` and `IpReleaseAddress` act on. WIE can do neither, so it
/// lists none.
fn handle_get_interface_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(ERROR_NO_DATA)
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

fn handle_convert_interface_luid_to_guid(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let luid_ptr = ctx.engine.read_rcx()?;
    let guid_ptr = ctx.engine.read_rdx()?;
    if luid_ptr == 0 || guid_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let mut luid = [0u8; 8];
    ctx.engine.mem_read(luid_ptr, &mut luid)?;
    let mut guid = [0u8; 16];
    guid[..8].copy_from_slice(&luid);
    ctx.engine.mem_write(guid_ptr, &guid)?;
    ctx.finish(ERROR_SUCCESS)
}

fn handle_get_current_thread_compartment_id(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(1) // UNSPECIFIED_COMPARTMENT_ID=0, DEFAULT_COMPARTMENT_ID=1
}

fn handle_return_void(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// `NETIO_STATUS ConvertLengthToIpv4Mask(ULONG MaskLength, PULONG Mask)`.
fn handle_convert_length_to_ipv4_mask(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let len = low_u32(ctx.engine.read_rcx()?, "ConvertLengthToIpv4Mask MaskLength")?;
    let mask_out = ctx.engine.read_rdx()?;
    if len > 32 || mask_out == 0 {
        if mask_out != 0 {
            write_u32(&mut *ctx.engine, mask_out, u32::MAX)?;
        }
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let host_mask = if len == 0 {
        0_u32
    } else {
        !0_u32 << (32 - len)
    };
    write_u32(&mut *ctx.engine, mask_out, host_mask.to_be())?;
    ctx.finish(ERROR_SUCCESS)
}
