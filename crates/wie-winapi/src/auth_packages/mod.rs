//! Handles `MSV1_0.dll` (NTLM) and `KERBEROS.dll` (Kerberos) LSA/SSP
//! authentication packages (Tier 2), and provides the protocol engines behind
//! the `secur32.dll` SSPI calls that use them.
//!
//! Pure Rust (zero `unsafe`), including the primitives: MD4, MD5 and HMAC-MD5 are
//! implemented in [`md`] so NTLMv2 needs no C hash backend (`cargo tree -i cc`
//! stays empty) and the key derivations are auditable next to their callers.
//!
//! - [`ntlm`] — `NEGOTIATE`/`CHALLENGE`/`AUTHENTICATE` messages, `NTOWFv2`, the
//!   NTLMv2 blob and its `NTProofStr`, and server-side verification.
//! - [`kerberos`] — DER-encoded `AP-REQ`/`AP-REP` tokens with RC4-HMAC encryption
//!   (RFC 4757) and the client/server context state machine.
//! - [`sspi`] — credential and context objects plus `AcquireCredentialsHandle`,
//!   `InitializeSecurityContext`, `AcceptSecurityContext` and
//!   `QueryContextAttributes`, which `secur32.dll` dispatches to.
//!
//! The LSA exports themselves (package initialization, `MsvIsIpAddressLocal`,
//! `MsvIsLocalhostAliases`, …) answer coherently: whatever has a correct answer
//! gets it, and what needs a domain controller WIE does not have stays an honest
//! `STATUS_NO_LOGON_SERVERS` rather than a fake session.

mod kerberos;
mod md;
mod ntlm;
pub(crate) mod sspi;

#[cfg(test)]
mod tests;

use anyhow::Result;

use crate::guest_memory::{read_bytes, write_u32, write_u64};
use crate::kernel32::read_wide_string_from_cpu;
use crate::{HandlerContext, WinApiHandlerResult};

const STATUS_SUCCESS: u64 = 0;
const STATUS_NOT_IMPLEMENTED: u64 = 0xC000_0002;
const STATUS_NO_LOGON_SERVERS: u64 = 0xC000_005E;
const STATUS_LOGON_FAILURE: u64 = 0xC000_006D;
const SECPKG_INTERFACE_VERSION: u32 = 0x0001_0000;

crate::soft_dispatch::soft_exports! {
    // Shared LSA/SSP entry points (msv1_0.dll & kerberos.dll)
    ("dllmain", handle_dll_main),
    ("spinitialize", handle_status_success),
    ("spinstanceinit", handle_status_success),
    ("splsamodeinitialize", handle_sp_lsa_mode_initialize),
    ("spusermodeinitialize", handle_sp_user_mode_initialize),
    // MSV1_0.dll exports
    ("lsaapcallpackage", handle_status_not_implemented),
    ("lsaapcallpackagepassthrough", handle_status_not_implemented),
    ("lsaapcallpackageuntrusted", handle_status_not_implemented),
    ("lsaapinitializepackage", handle_status_success),
    ("lsaaplogonterminated", handle_status_success),
    ("lsaaplogonuserex2", handle_status_logon_failure),
    ("msv1_0exportsubauthenticationroutine", handle_status_not_implemented),
    ("msv1_0subauthenticationpresent", handle_ret_zero),
    ("msvgetlogonattemptcount", handle_ret_zero),
    ("msvisipaddresslocal", handle_msv_is_ip_address_local),
    ("msvislocalhostaliases", handle_msv_is_localhost_aliases),
    ("msvsamlogoff", handle_status_success),
    ("msvsamvalidate", handle_status_logon_failure),
    ("msvvalidatetarget", handle_ret_one),
    // KERBEROS.dll exports
    ("kerbcreatetokenfromticket", handle_status_no_logon_servers),
    ("kerbdomainchangecallback", handle_status_success),
    ("kerbisinitialized", handle_ret_one),
    ("kerbkdccallback", handle_status_success),
    ("kerbmakekdccall", handle_status_no_logon_servers),
    ("kerberos", handle_status_no_logon_servers),
}

/// Dispatch an `MSV1_0.dll` or `KERBEROS.dll` export by name.
pub fn dispatch_auth_packages(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

fn handle_dll_main(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

fn handle_status_success(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(STATUS_SUCCESS)
}

fn handle_status_not_implemented(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(STATUS_NOT_IMPLEMENTED)
}

fn handle_status_no_logon_servers(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(STATUS_NO_LOGON_SERVERS)
}

fn handle_status_logon_failure(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(STATUS_LOGON_FAILURE)
}

fn handle_ret_zero(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

fn handle_ret_one(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

/// `NTSTATUS SpLsaModeInitialize(ULONG LsaVersion, PULONG PackageVersion, PSECPKG_FUNCTION_TABLE *ppTables, PULONG pcTables)`
fn handle_sp_lsa_mode_initialize(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let pkg_ver_ptr = ctx.engine.read_rdx()?;
    let pp_tables = ctx.engine.read_r8()?;
    let pc_tables = ctx.engine.read_r9()?;
    if pkg_ver_ptr != 0 {
        write_u32(&mut *ctx.engine, pkg_ver_ptr, SECPKG_INTERFACE_VERSION)?;
    }
    if pp_tables != 0 {
        let tbl = ctx
            .state
            .heap_state
            .heap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .alloc_coherent(&mut *ctx.engine, 256);
        write_u64(&mut *ctx.engine, pp_tables, tbl)?;
    }
    if pc_tables != 0 {
        write_u32(&mut *ctx.engine, pc_tables, 1)?;
    }
    ctx.finish(STATUS_SUCCESS)
}

/// `NTSTATUS SpUserModeInitialize(ULONG LsaVersion, PULONG PackageVersion, PSECPKG_USER_FUNCTION_TABLE *ppTables, PULONG pcTables)`
fn handle_sp_user_mode_initialize(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_sp_lsa_mode_initialize(ctx)
}

/// `BOOL MsvIsIpAddressLocal(PSOCKADDR_STORAGE Addr)`
fn handle_msv_is_ip_address_local(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let addr_ptr = ctx.engine.read_rcx()?;
    if addr_ptr == 0 {
        return ctx.finish(0);
    }
    let mut header = [0u8; 24];
    read_bytes(&mut *ctx.engine, addr_ptr, &mut header)?;
    let family = u16::from_le_bytes([header[0], header[1]]);
    let is_local = match family {
        2 => header[4] == 127, // AF_INET 127.x.x.x
        23 => {
            // AF_INET6 ::1 (bytes 8..24)
            header[8..23].iter().all(|&b| b == 0) && header[23] == 1
        }
        _ => false,
    };
    ctx.finish(u64::from(is_local))
}

/// `BOOL MsvIsLocalhostAliases(LPCWSTR HostName)`
fn handle_msv_is_localhost_aliases(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_ptr = ctx.engine.read_rcx()?;
    if name_ptr == 0 {
        return ctx.finish(0);
    }
    let name = read_wide_string_from_cpu(&mut *ctx.engine, name_ptr, 260)?;
    let lower = name.to_ascii_lowercase();
    let is_local = matches!(lower.as_str(), "localhost" | "127.0.0.1" | "::1" | "wie");
    ctx.finish(u64::from(is_local))
}
