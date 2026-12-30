//! Handles `DNSAPI.dll` — Windows DNS client APIs (string dispatch).
//!
//! Host strategy: pure Rust resolution via `std::net::ToSocketAddrs` (zero
//! `unsafe`). `DnsQuery_W` / `DnsQuery_A` / `DnsQuery_UTF8` resolve `A` and
//! `AAAA` records into guest-heap `DNS_RECORD` linked lists matching the Win64
//! `windns.h` layout; `DnsRecordListFree` / `DnsFree` free those chains.

use std::net::{IpAddr, ToSocketAddrs};

use anyhow::Result;

use crate::guest_memory::{read_u64, write_u16, write_u32, write_u64};
use crate::kernel32::{low_u32, read_ansi_string_from_cpu, read_wide_string_from_cpu};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const ERROR_SUCCESS: u64 = 0;
const ERROR_INVALID_PARAMETER: u64 = 87;
const DNS_ERROR_RCODE_NAME_ERROR: u64 = 9003;
const DNS_INFO_NO_RECORDS: u64 = 9501;

const DNS_TYPE_A: u16 = 1;
const DNS_TYPE_AAAA: u16 = 28;
const DNS_TYPE_ANY: u16 = 255;

/// Size of `DNS_RECORD` header + A/AAAA payload on x64 (`windns.h`).
const DNS_RECORD_SIZE: u64 = 0x38;

crate::soft_dispatch::soft_exports! {
    ("dnsextractrecordsfrommessage_w", handle_dns_unsupported),
    ("dnsflushresolvercache", handle_dns_flush_resolver_cache),
    ("dnsfree", handle_dns_free),
    ("dnsnamecompare_a", handle_dns_name_compare_a),
    ("dnsnamecompare_w", handle_dns_name_compare_w),
    ("dnsquery_a", handle_dns_query_a),
    ("dnsquery_utf8", handle_dns_query_a),
    ("dnsquery_w", handle_dns_query_w),
    ("dnsqueryex", handle_dns_query_ex),
    ("dnsrecordlistfree", handle_dns_record_list_free),
    ("dnsvalidatename_a", handle_dns_validate_name),
    ("dnsvalidatename_w", handle_dns_validate_name),
    ("dnswritequestiontobuffer_w", handle_dns_write_question_fail),
}

fn resolve_and_write_records(
    ctx: &mut HandlerContext<'_>,
    host: &str,
    w_type: u16,
    out_ptr: u64,
    wide_names: bool,
) -> Result<u64> {
    if host.is_empty() || out_ptr == 0 {
        return Ok(ERROR_INVALID_PARAMETER);
    }
    let Ok(addrs) = (host, 0u16).to_socket_addrs() else {
        return Ok(DNS_ERROR_RCODE_NAME_ERROR);
    };
    let ips: Vec<IpAddr> = addrs
        .map(|sa| sa.ip())
        .filter(|ip| match w_type {
            DNS_TYPE_A => ip.is_ipv4(),
            DNS_TYPE_AAAA => ip.is_ipv6(),
            DNS_TYPE_ANY => true,
            _ => false,
        })
        .collect();
    if ips.is_empty() {
        return Ok(DNS_INFO_NO_RECORDS);
    }

    let engine = &mut *ctx.engine;
    let name_bytes: Vec<u8> = if wide_names {
        let mut buf = Vec::new();
        for u in host.encode_utf16() {
            buf.extend_from_slice(&u.to_le_bytes());
        }
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf
    } else {
        let mut buf = host.as_bytes().to_vec();
        buf.push(0);
        buf
    };

    let alloc_size = DNS_RECORD_SIZE.saturating_add(u64::try_from(name_bytes.len()).unwrap_or(0));
    let mut head: u64 = 0;
    for ip in ips.into_iter().rev() {
        let node = ctx
            .state
            .heap_state
            .heap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .alloc_coherent(engine, alloc_size);
        if node == 0 {
            return Ok(DNS_INFO_NO_RECORDS);
        }
        let zeros = vec![0u8; usize::try_from(DNS_RECORD_SIZE).unwrap_or(0x38)];
        engine.mem_write(node, &zeros)?;
        let name_va = node.saturating_add(DNS_RECORD_SIZE);
        engine.mem_write(name_va, &name_bytes)?;

        write_u64(engine, node, head)?;
        write_u64(engine, node + 0x08, name_va)?;
        match ip {
            IpAddr::V4(v4) => {
                write_u16(engine, node + 0x10, DNS_TYPE_A)?;
                write_u16(engine, node + 0x12, 4)?;
                write_u32(engine, node + 0x14, 0x0009)?; // Section=Answer, CharSet=Unicode/Ansi
                write_u32(engine, node + 0x18, 60)?;
                engine.mem_write(node + 0x20, &v4.octets())?;
            }
            IpAddr::V6(v6) => {
                write_u16(engine, node + 0x10, DNS_TYPE_AAAA)?;
                write_u16(engine, node + 0x12, 16)?;
                write_u32(engine, node + 0x14, 0x0009)?;
                write_u32(engine, node + 0x18, 60)?;
                engine.mem_write(node + 0x20, &v6.octets())?;
            }
        }
        head = node;
    }
    write_u64(engine, out_ptr, head)?;
    Ok(ERROR_SUCCESS)
}

/// `DNS_STATUS DnsQuery_W(PCWSTR pszName, WORD wType, DWORD Options, PVOID pExtra,
/// PDNS_RECORD *ppQueryResults, PVOID *pReserved)`
fn handle_dns_query_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_ptr = ctx.engine.read_rcx()?;
    let w_type = u16::try_from(low_u32(ctx.engine.read_rdx()?, "DnsQuery_W wType")?).unwrap_or(0);
    let _options = ctx.engine.read_r8()?;
    let _extra = ctx.engine.read_r9()?;
    let out_ptr = arg(&mut *ctx.engine, 4)?;
    let host = if name_ptr != 0 {
        read_wide_string_from_cpu(&mut *ctx.engine, name_ptr, 512)?
    } else {
        String::new()
    };
    let status = resolve_and_write_records(ctx, &host, w_type, out_ptr, true)?;
    ctx.finish(status)
}

/// `DNS_STATUS DnsQuery_A / DnsQuery_UTF8(...)`
fn handle_dns_query_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_ptr = ctx.engine.read_rcx()?;
    let w_type = u16::try_from(low_u32(ctx.engine.read_rdx()?, "DnsQuery_A wType")?).unwrap_or(0);
    let _options = ctx.engine.read_r8()?;
    let _extra = ctx.engine.read_r9()?;
    let out_ptr = arg(&mut *ctx.engine, 4)?;
    let host = if name_ptr != 0 {
        read_ansi_string_from_cpu(&mut *ctx.engine, name_ptr, 512)?
    } else {
        String::new()
    };
    let status = resolve_and_write_records(ctx, &host, w_type, out_ptr, false)?;
    ctx.finish(status)
}

/// `DNS_STATUS DnsQueryEx(...)` — reports no records cleanly for async queries.
fn handle_dns_query_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _req = ctx.engine.read_rcx()?;
    let _res = ctx.engine.read_rdx()?;
    let _cancel = ctx.engine.read_r8()?;
    ctx.finish(DNS_INFO_NO_RECORDS)
}

/// `VOID DnsRecordListFree(PDNS_RECORD pRecordList, DNS_FREE_TYPE FreeType)`
fn handle_dns_record_list_free(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let mut cur = engine.read_rcx()?;
    let _free_type = engine.read_rdx()?;
    let mut guard = 0usize;
    while cur != 0 && guard < 1024 {
        let next = read_u64(engine, cur).unwrap_or(0);
        let _ = ctx
            .state
            .heap_state
            .heap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .free(cur);
        cur = next;
        guard += 1;
    }
    ctx.finish(0)
}

/// `VOID DnsFree(PVOID pData, DNS_FREE_TYPE FreeType)`
fn handle_dns_free(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_dns_record_list_free(ctx)
}

fn handle_dns_flush_resolver_cache(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

fn handle_dns_validate_name(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_ptr = ctx.engine.read_rcx()?;
    let _format = ctx.engine.read_rdx()?;
    if name_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    ctx.finish(ERROR_SUCCESS)
}

fn handle_dns_name_compare_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let a_ptr = ctx.engine.read_rcx()?;
    let b_ptr = ctx.engine.read_rdx()?;
    if a_ptr == 0 || b_ptr == 0 {
        return ctx.finish(u64::from(a_ptr == b_ptr));
    }
    let a = read_wide_string_from_cpu(&mut *ctx.engine, a_ptr, 512)?;
    let b = read_wide_string_from_cpu(&mut *ctx.engine, b_ptr, 512)?;
    ctx.finish(u64::from(a.eq_ignore_ascii_case(&b)))
}

fn handle_dns_name_compare_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let a_ptr = ctx.engine.read_rcx()?;
    let b_ptr = ctx.engine.read_rdx()?;
    if a_ptr == 0 || b_ptr == 0 {
        return ctx.finish(u64::from(a_ptr == b_ptr));
    }
    let a = read_ansi_string_from_cpu(&mut *ctx.engine, a_ptr, 512)?;
    let b = read_ansi_string_from_cpu(&mut *ctx.engine, b_ptr, 512)?;
    ctx.finish(u64::from(a.eq_ignore_ascii_case(&b)))
}

fn handle_dns_unsupported(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(50) // ERROR_NOT_SUPPORTED
}

fn handle_dns_write_question_fail(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0) // FALSE
}
