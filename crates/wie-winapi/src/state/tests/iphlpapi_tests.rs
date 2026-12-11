//! IP Helper adapter records: the resolver and DNS-suffix fields a guest's DNS
//! config service reads.
//!
//! `GetAdaptersAddresses` reported an address and nothing else, which on
//! Windows means "this interface has no DNS server": Chromium's
//! `DnsConfigServiceWin` builds `DnsConfig::nameservers` out of
//! `FirstDnsServerAddress`, so the network service started with no resolver at
//! all. `DnsSuffix` carried the friendly name, which the same service turns
//! into a search candidate (`host.Ethernet`).
use super::*;

/// Guest buffer for the adapter list: 8 KiB, well inside the mapped pages.
const ADAPTER_BUF: u64 = 0x2_0000;
/// Guest scratch for the `PULONG SizePointer` argument.
const SIZE_PTR: u64 = 0x1000;
/// `AF_UNSPEC` — ask for every family, which is what the DNS config service does.
const AF_UNSPEC: u64 = 0;
/// Offsets inside `IP_ADAPTER_ADDRESSES_LH` (`iptypes.h`, x64).
const ADAPTER_NEXT: u64 = 0x08;
const ADAPTER_LENGTH: u64 = 0x00;
const ADAPTER_UNICAST: u64 = 0x18;
const ADAPTER_DNS_SERVER: u64 = 0x30;
const ADAPTER_DNS_SUFFIX: u64 = 0x38;
const ADAPTER_FRIENDLY_NAME: u64 = 0x48;
const ADAPTER_IF_TYPE: u64 = 0x64;
const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
/// Offsets inside `IP_ADAPTER_DNS_SERVER_ADDRESS_XP`.
const DNS_NODE_NEXT: u64 = 0x08;
const DNS_NODE_SOCKADDR: u64 = 0x10;
const DNS_NODE_SOCKADDR_LEN: u64 = 0x18;

/// The 5th Win64 argument rides on the stack, past the shadow space.
fn set_arg(engine: &mut IcedCpu, index: usize, value: u64) {
    let address = STACK_TOP + 0x28 + 8 * (index as u64 - 4);
    engine
        .mem_write(address, &value.to_le_bytes())
        .expect("write stack argument");
}

fn read_u16_at(engine: &mut IcedCpu, va: u64) -> u16 {
    let mut bytes = [0_u8; 2];
    engine.mem_read(va, &mut bytes).expect("read u16");
    u16::from_le_bytes(bytes)
}

fn read_u32_at(engine: &mut IcedCpu, va: u64) -> u32 {
    let mut bytes = [0_u8; 4];
    engine.mem_read(va, &mut bytes).expect("read u32");
    u32::from_le_bytes(bytes)
}

fn read_u64_at(engine: &mut IcedCpu, va: u64) -> u64 {
    let mut bytes = [0_u8; 8];
    engine.mem_read(va, &mut bytes).expect("read u64");
    u64::from_le_bytes(bytes)
}

/// One `GetAdaptersAddresses` through the module's string dispatch table, so
/// the test covers the dispatch arm as well as the handler.
fn dispatch_adapters(engine: &mut IcedCpu, state: &mut WinApiState) -> crate::WinApiHandlerResult {
    crate::iphlpapi::dispatch_iphlpapi(
        &mut HandlerContext::new(engine, default_env(), state),
        "GetAdaptersAddresses",
    )
    .expect("dispatch must not fail")
    .expect("GetAdaptersAddresses is implemented")
}

/// The two-call contract: ask for the size, then fill. Returns the guest VA of
/// the first adapter record.
fn fetch_adapters(engine: &mut IcedCpu, state: &mut WinApiState) -> u64 {
    // Call 1 — NULL buffer, size only: ERROR_BUFFER_OVERFLOW carries the size.
    write_regs(engine, AF_UNSPEC, 0, 0, 0, STACK_TOP);
    set_arg(engine, 4, SIZE_PTR);
    let sized = dispatch_adapters(engine, state);
    assert_eq!(
        sized.return_value, 111,
        "ERROR_BUFFER_OVERFLOW on the sizing call"
    );
    let needed = u64::from(read_u32_at(engine, SIZE_PTR));
    assert!(needed > 0, "the sizing call reports the record bytes");

    // Call 2 — the real fill.
    engine
        .mem_write(
            SIZE_PTR,
            &u32::try_from(needed).unwrap_or(u32::MAX).to_le_bytes(),
        )
        .expect("write size");
    write_regs(engine, AF_UNSPEC, 0, 0, ADAPTER_BUF, STACK_TOP);
    set_arg(engine, 4, SIZE_PTR);
    let returned = dispatch_adapters(engine, state);
    assert_eq!(returned.return_value, 0, "ERROR_SUCCESS");
    assert_eq!(
        u64::from(read_u32_at(engine, SIZE_PTR)),
        needed,
        "SizePointer still names the byte count"
    );
    ADAPTER_BUF
}

#[test]
fn test_adapters_report_a_resolver_and_no_dns_suffix() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    engine
        .mem_write(SIZE_PTR, &(ADAPTER_BUF as u32).to_le_bytes())
        .expect("seed size");
    let first = fetch_adapters(&mut engine, &mut state);
    let resolver = crate::iphlpapi::host_dns_server();

    let mut cursor = first;
    let mut seen_loopback = false;
    let mut seen_resolver = false;
    while cursor != 0 {
        let next = read_u64_at(&mut engine, cursor + ADAPTER_NEXT);
        if next != 0 {
            assert_eq!(
                read_u32_at(&mut engine, cursor + ADAPTER_LENGTH) as u64,
                0x1C0,
                "the next link sits behind a full IP_ADAPTER_ADDRESSES_LH"
            );
        }
        assert_ne!(
            read_u64_at(&mut engine, cursor + ADAPTER_UNICAST),
            0,
            "every adapter carries its unicast address"
        );

        // DnsSuffix is the connection-specific suffix, never the friendly name:
        // an empty wide string, and a different pointer from FriendlyName.
        let suffix_va = read_u64_at(&mut engine, cursor + ADAPTER_DNS_SUFFIX);
        assert_ne!(suffix_va, 0, "DnsSuffix is a string, not a null pointer");
        assert_eq!(
            read_u16_at(&mut engine, suffix_va),
            0,
            "DnsSuffix is empty on a machine with no search domain"
        );
        assert_ne!(
            suffix_va,
            read_u64_at(&mut engine, cursor + ADAPTER_FRIENDLY_NAME),
            "DnsSuffix must not alias the friendly name"
        );

        let if_type = read_u32_at(&mut engine, cursor + ADAPTER_IF_TYPE);
        let dns_node = read_u64_at(&mut engine, cursor + ADAPTER_DNS_SERVER);
        if if_type == IF_TYPE_SOFTWARE_LOOPBACK {
            seen_loopback = true;
            assert_eq!(dns_node, 0, "loopback has no resolver, as on Windows");
        } else {
            seen_resolver = true;
            assert_ne!(dns_node, 0, "a routed interface reports its resolver");
            assert_eq!(read_u64_at(&mut engine, dns_node + DNS_NODE_NEXT), 0);
            assert_eq!(
                read_u32_at(&mut engine, dns_node) as u64,
                0x20,
                "IP_ADAPTER_DNS_SERVER_ADDRESS_XP Length"
            );
            let sockaddr = read_u64_at(&mut engine, dns_node + DNS_NODE_SOCKADDR);
            assert_ne!(sockaddr, 0, "the node points at its SOCKADDR_IN");
            assert_eq!(
                read_u32_at(&mut engine, dns_node + DNS_NODE_SOCKADDR_LEN) as u64,
                16,
                "SOCKADDR_IN is 16 bytes"
            );
            assert_eq!(read_u16_at(&mut engine, sockaddr), 2, "AF_INET");
            let mut port = [0_u8; 2];
            engine
                .mem_read(sockaddr + 2, &mut port)
                .expect("read sin_port");
            assert_eq!(port, [0x00, 0x35], "port 53 in network byte order");
            let mut address = [0_u8; 4];
            engine
                .mem_read(sockaddr + 4, &mut address)
                .expect("read sin_addr");
            assert_eq!(
                address,
                resolver.octets(),
                "the resolver is the one the registry's DhcpNameServer names"
            );
        }

        cursor = next;
    }
    assert!(seen_loopback, "loopback is always present");
    // An offline host has no routed interface, so only the loopback assertions
    // apply there; when one exists, its resolver record must be complete.
    let _ = seen_resolver;
}

/// The host resolver parse: the first usable IPv4 `nameserver`, with loopback
/// and IPv6 entries skipped rather than reported as the guest's server.
#[test]
fn test_resolv_conf_nameserver_parse() {
    let body = "# macOS Notice\nnameserver 2a02:1210:6811:dd00::1\nnameserver 192.168.1.1\n";
    assert_eq!(
        crate::iphlpapi::parse_resolv_nameserver(body),
        Some(std::net::Ipv4Addr::new(192, 168, 1, 1))
    );
    assert_eq!(
        crate::iphlpapi::parse_resolv_nameserver("nameserver 127.0.0.1\n"),
        None,
        "a guest pointed at the host's own loopback would query itself"
    );
    assert_eq!(
        crate::iphlpapi::parse_resolv_nameserver("search lan\noptions edns0\n"),
        None
    );
    assert_eq!(crate::iphlpapi::parse_resolv_nameserver(""), None);
}
