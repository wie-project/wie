//! Handles `NETAPI32.dll` — Windows LanMan / workstation / user / share APIs
//! (string dispatch).
//!
//! Host strategy: pure Rust backed by the guest heap (`NetApiBuffer*` allocates
//! and frees real guest-heap blocks). Local machine queries (`NetWkstaGetInfo`,
//! `NetGetJoinInformation`, `NetServerGetInfo`) return coherent workgroup
//! answers; domain-controller lookups fail cleanly with `ERROR_NO_SUCH_DOMAIN`.

use anyhow::Result;

use crate::guest_memory::{write_u32, write_u64};
use crate::kernel32::low_u32;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const NERR_SUCCESS: u64 = 0;
const ERROR_INVALID_PARAMETER: u64 = 87;
const ERROR_INVALID_LEVEL: u64 = 124;
const ERROR_NOT_ENOUGH_MEMORY: u64 = 8;
const ERROR_NO_SUCH_DOMAIN: u64 = 1355;
const PLATFORM_ID_NT: u32 = 500;
const NET_SETUP_WORKGROUP_NAME: u32 = 2;

crate::soft_dispatch::soft_exports! {
    ("dsgetdcnamea", handle_ds_get_dc_name),
    ("dsgetdcnamew", handle_ds_get_dc_name),
    ("netapibufferallocate", handle_net_api_buffer_allocate),
    ("netapibufferfree", handle_net_api_buffer_free),
    ("netapibufferreallocate", handle_net_api_buffer_reallocate),
    ("netapibuffersize", handle_net_api_buffer_size),
    ("netgetjoininformation", handle_net_get_join_information),
    ("netgetdcname", handle_ds_get_dc_name),
    ("netlocalgroupenum", handle_net_empty_enum),
    ("netservergetinfo", handle_net_server_get_info),
    ("netshareenum", handle_net_empty_enum),
    ("netuseenum", handle_net_empty_enum),
    ("netuserenum", handle_net_empty_enum),
    ("netusergetgroups", handle_net_empty_enum),
    ("netusergetinfo", handle_net_user_get_info),
    ("netusergetlocalgroups", handle_net_empty_enum),
    ("netwkstagetinfo", handle_net_wksta_get_info),
    ("dsrolefreememory", handle_net_api_buffer_free),
    ("dsrolegetprimarydomaininformation", handle_not_joined),
    ("netfreeaadjoininformation", handle_net_api_buffer_free),
    ("netgetaadjoininformation", handle_no_aad_join),
}

fn encode_wide_nul(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity((text.len() + 1) * 2);
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn alloc_guest(ctx: &mut HandlerContext<'_>, size: u64) -> u64 {
    ctx.state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .alloc_coherent(&mut *ctx.engine, size.max(1))
}

/// `NET_API_STATUS NetApiBufferAllocate(DWORD ByteCount, LPVOID *Buffer)`
fn handle_net_api_buffer_allocate(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let bytes = u64::from(low_u32(ctx.engine.read_rcx()?, "NetApiBufferAllocate")?);
    let out_ptr = ctx.engine.read_rdx()?;
    if out_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let ptr = alloc_guest(ctx, bytes);
    if ptr == 0 {
        return ctx.finish(ERROR_NOT_ENOUGH_MEMORY);
    }
    write_u64(&mut *ctx.engine, out_ptr, ptr)?;
    ctx.finish(NERR_SUCCESS)
}

/// `NET_API_STATUS NetApiBufferFree(LPVOID Buffer)`
fn handle_net_api_buffer_free(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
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
    ctx.finish(NERR_SUCCESS)
}

/// `NET_API_STATUS NetApiBufferReallocate(LPVOID OldBuffer, DWORD NewByteCount, LPVOID *NewBuffer)`
fn handle_net_api_buffer_reallocate(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let old_ptr = ctx.engine.read_rcx()?;
    let new_bytes = u64::from(low_u32(ctx.engine.read_rdx()?, "NetApiBufferReallocate")?);
    let out_ptr = ctx.engine.read_r8()?;
    if out_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let ptr = if old_ptr == 0 {
        alloc_guest(ctx, new_bytes)
    } else {
        ctx.state
            .heap_state
            .heap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .realloc_coherent(&mut *ctx.engine, old_ptr, new_bytes.max(1))?
            .0
    };
    if ptr == 0 {
        return ctx.finish(ERROR_NOT_ENOUGH_MEMORY);
    }
    write_u64(&mut *ctx.engine, out_ptr, ptr)?;
    ctx.finish(NERR_SUCCESS)
}

/// `NET_API_STATUS NetApiBufferSize(LPVOID Buffer, LPDWORD ByteCount)`
fn handle_net_api_buffer_size(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ptr = ctx.engine.read_rcx()?;
    let out_size = ctx.engine.read_rdx()?;
    if ptr == 0 || out_size == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let size = ctx
        .state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .size_of(ptr)
        .unwrap_or(0);
    write_u32(&mut *ctx.engine, out_size, u32::try_from(size).unwrap_or(0))?;
    ctx.finish(NERR_SUCCESS)
}

/// `NET_API_STATUS NetWkstaGetInfo(LMSTR servername, DWORD level, LPBYTE *bufptr)`
fn handle_net_wksta_get_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _server = ctx.engine.read_rcx()?;
    let level = low_u32(ctx.engine.read_rdx()?, "NetWkstaGetInfo level")?;
    let out_ptr = ctx.engine.read_r8()?;
    if out_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    if !matches!(level, 100..=102) {
        return ctx.finish(ERROR_INVALID_LEVEL);
    }
    let host_wide = encode_wide_nul(&crate::kernel32::misc::netbios_name());
    let group_wide = encode_wide_nul("WORKGROUP");
    let struct_size: u64 = 0x30; // covers WKSTA_INFO_100 (0x20), 101 (0x28), 102 (0x30)
    let total = struct_size + host_wide.len() as u64 + group_wide.len() as u64;
    let buf = alloc_guest(ctx, total);
    if buf == 0 {
        return ctx.finish(ERROR_NOT_ENOUGH_MEMORY);
    }
    let engine = &mut *ctx.engine;
    let zeros = vec![0u8; usize::try_from(struct_size).unwrap_or(0x30)];
    engine.mem_write(buf, &zeros)?;
    let host_va = buf + struct_size;
    let group_va = host_va + host_wide.len() as u64;
    engine.mem_write(host_va, &host_wide)?;
    engine.mem_write(group_va, &group_wide)?;

    write_u32(engine, buf, PLATFORM_ID_NT)?;
    write_u64(engine, buf + 0x08, host_va)?;
    write_u64(engine, buf + 0x10, group_va)?;
    write_u32(engine, buf + 0x18, 10)?;
    write_u32(engine, buf + 0x1C, 0)?;
    if level >= 101 {
        write_u64(engine, buf + 0x20, host_va)?; // lanroot
    }
    if level >= 102 {
        write_u32(engine, buf + 0x28, 1)?; // logged_on_users
    }
    write_u64(engine, out_ptr, buf)?;
    ctx.finish(NERR_SUCCESS)
}

/// `NET_API_STATUS NetServerGetInfo(LMSTR servername, DWORD level, LPBYTE *bufptr)`
fn handle_net_server_get_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _server = ctx.engine.read_rcx()?;
    let level = low_u32(ctx.engine.read_rdx()?, "NetServerGetInfo level")?;
    let out_ptr = ctx.engine.read_r8()?;
    if out_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    if !matches!(level, 100 | 101) {
        return ctx.finish(ERROR_INVALID_LEVEL);
    }
    let host_wide = encode_wide_nul(&crate::kernel32::misc::netbios_name());
    let struct_size: u64 = 0x28;
    let buf = alloc_guest(ctx, struct_size + host_wide.len() as u64);
    if buf == 0 {
        return ctx.finish(ERROR_NOT_ENOUGH_MEMORY);
    }
    let engine = &mut *ctx.engine;
    let zeros = vec![0u8; usize::try_from(struct_size).unwrap_or(0x28)];
    engine.mem_write(buf, &zeros)?;
    let host_va = buf + struct_size;
    engine.mem_write(host_va, &host_wide)?;
    write_u32(engine, buf, PLATFORM_ID_NT)?;
    write_u64(engine, buf + 0x08, host_va)?;
    if level >= 101 {
        write_u32(engine, buf + 0x10, 10)?;
        write_u32(engine, buf + 0x14, 0)?;
        write_u32(engine, buf + 0x18, 1)?; // SV_TYPE_WORKSTATION
    }
    write_u64(engine, out_ptr, buf)?;
    ctx.finish(NERR_SUCCESS)
}

/// `NET_API_STATUS NetGetJoinInformation(LPCWSTR lpServer, LPWSTR *lpNameBuffer,
/// PNETSETUP_JOIN_STATUS BufferType)`
fn handle_net_get_join_information(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _server = ctx.engine.read_rcx()?;
    let name_out = ctx.engine.read_rdx()?;
    let status_out = ctx.engine.read_r8()?;
    if name_out == 0 || status_out == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let wide = encode_wide_nul("WORKGROUP");
    let buf = alloc_guest(ctx, wide.len() as u64);
    if buf == 0 {
        return ctx.finish(ERROR_NOT_ENOUGH_MEMORY);
    }
    let engine = &mut *ctx.engine;
    engine.mem_write(buf, &wide)?;
    write_u64(engine, name_out, buf)?;
    write_u32(engine, status_out, NET_SETUP_WORKGROUP_NAME)?;
    ctx.finish(NERR_SUCCESS)
}

/// `NET_API_STATUS NetUserGetInfo(LPCWSTR servername, LPCWSTR username, DWORD level, LPBYTE *bufptr)`
fn handle_net_user_get_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _server = ctx.engine.read_rcx()?;
    let _user = ctx.engine.read_rdx()?;
    let level = low_u32(ctx.engine.read_r8()?, "NetUserGetInfo level")?;
    let out_ptr = ctx.engine.read_r9()?;
    if out_ptr == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    if level > 4 {
        return ctx.finish(ERROR_INVALID_LEVEL);
    }
    let user_wide = encode_wide_nul("user");
    let struct_size: u64 = 0x100;
    let buf = alloc_guest(ctx, struct_size + user_wide.len() as u64);
    if buf == 0 {
        return ctx.finish(ERROR_NOT_ENOUGH_MEMORY);
    }
    let engine = &mut *ctx.engine;
    let zeros = vec![0u8; usize::try_from(struct_size).unwrap_or(0x100)];
    engine.mem_write(buf, &zeros)?;
    let name_va = buf + struct_size;
    engine.mem_write(name_va, &user_wide)?;
    write_u64(engine, buf, name_va)?;
    write_u64(engine, out_ptr, buf)?;
    ctx.finish(NERR_SUCCESS)
}

/// Shared empty-enumeration handler (`NetShareEnum`, `NetUserEnum`, `NetLocalGroupEnum`, …).
fn handle_net_empty_enum(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    // Standard LanMan enum signature places bufptr at arg 2..3 and entriesread/totalentries after.
    // Zero-filling the common output pointers when non-null is safe only if we know exact arg slot;
    // since NetShareEnum/NetLocalGroupEnum/NetUseEnum all have (server, level, &buf, prefmaxlen,
    // &entriesread, &totalentries, &resume), write 0 to bufptr/entriesread/totalentries.
    let buf_out = engine.read_r8()?;
    let entries_out = arg(engine, 4)?;
    let total_out = arg(engine, 5)?;
    if buf_out != 0 {
        drop(write_u64(engine, buf_out, 0));
    }
    if entries_out != 0 {
        drop(write_u32(engine, entries_out, 0));
    }
    if total_out != 0 {
        drop(write_u32(engine, total_out, 0));
    }
    ctx.finish(NERR_SUCCESS)
}

fn handle_ds_get_dc_name(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(ERROR_NO_SUCH_DOMAIN)
}

/// `DsRoleGetPrimaryDomainInformation`: `RPC_S_SERVER_UNAVAILABLE`, as on a
/// machine without the role service.
fn handle_not_joined(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1722)
}

/// `NetGetAadJoinInformation(tenant, **information)`: `S_OK` and no information,
/// which is how Windows says "not joined".
fn handle_no_aad_join(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = ctx.engine.read_rdx()?;
    write_u64(&mut *ctx.engine, out, 0)?;
    ctx.finish(0)
}
