//! Handles `SECUR32.dll`, `SSPICLI.dll`, and `SCHANNEL.dll` — Security Support
//! Provider Interface (SSPI), identity name helpers, and LSA stubs (string
//! dispatch).
//!
//! Host strategy: pure Rust (zero `unsafe`). Identity helpers
//! (`GetUserNameExW/A`, `GetComputerObjectNameW/A`) answer with coherent local
//! machine/user strings; package enumeration (`EnumerateSecurityPackagesW/A`,
//! `QuerySecurityPackageInfoW/A`) exposes `Schannel`, `Negotiate`, and `NTLM`
//! in guest-heap `SecPkgInfo` buffers; credential/context handles are tracked
//! in [`Secur32State`], and the authentication calls are real: the NTLM and
//! Kerberos protocol engines live in [`crate::auth_packages`], so
//! `InitializeSecurityContext` / `AcceptSecurityContext` run an NTLMv2 or
//! Kerberos AP-REQ/AP-REP exchange end to end, and `QueryContextAttributes`
//! answers with the resulting identity. Schannel's TLS client is in
//! [`crate::auth_packages::schannel`].

use anyhow::Result;
use foldhash::{HashMap, HashMapExt};

use crate::auth_packages::schannel::{self, TlsContext, TlsCredential};
use crate::auth_packages::sspi;
use crate::auth_packages::sspi::{Credential, SecurityContext};
use crate::guest_memory::{read_u32, write_u16, write_u32, write_u64};
use crate::kernel32::low_u32;
use crate::kernel32::misc::netbios_name;
use crate::{HandlerContext, WinApiHandlerResult};

const SEC_E_OK: u64 = 0;
const SEC_E_UNSUPPORTED_FUNCTION: u64 = 0x8009_0302;
const SEC_E_SECPKG_NOT_FOUND: u64 = 0x8009_0305;
const ERROR_MORE_DATA: u32 = 234;
const ERROR_INVALID_PARAMETER: u32 = 87;

const FIRST_SEC_HANDLE: u64 = 0x5300_0001;
/// Size of `SecPkgInfoW` / `SecPkgInfoA` on x64 (`sspi.h`).
const SEC_PKG_INFO_SIZE: u64 = 0x20;

/// Handle table for `secur32.dll` / `sspicli.dll` / `schannel.dll`.
///
/// Credentials and contexts are keyed by the handle the guest holds; the records
/// themselves are the authentication packages' objects
/// ([`Credential`] / [`Context`]), because the protocol state behind a handle is
/// what the next call has to continue from.
#[derive(Debug)]
pub struct Secur32State {
    creds: HashMap<u64, Credential>,
    ctxts: HashMap<u64, SecurityContext>,
    tls_creds: HashMap<u64, TlsCredential>,
    tls_ctxts: HashMap<u64, TlsContext>,
    next_handle: u64,
}

impl Default for Secur32State {
    fn default() -> Self {
        Self {
            creds: HashMap::new(),
            ctxts: HashMap::new(),
            tls_creds: HashMap::new(),
            tls_ctxts: HashMap::new(),
            next_handle: FIRST_SEC_HANDLE,
        }
    }
}

impl Secur32State {
    /// Store a credential handle and return it.
    pub(crate) fn alloc_credential(&mut self, credential: Credential) -> u64 {
        let handle = self.next_handle;
        self.next_handle = handle.saturating_add(1);
        self.creds.insert(handle, credential);
        handle
    }

    /// The credential behind `handle`.
    pub(crate) fn credential(&self, handle: u64) -> Option<&Credential> {
        self.creds.get(&handle)
    }

    /// Store a Schannel credential and return its handle.
    pub(crate) fn alloc_tls_credential(&mut self, credential: TlsCredential) -> u64 {
        let handle = self.next_handle;
        self.next_handle = handle.saturating_add(1);
        self.tls_creds.insert(handle, credential);
        handle
    }

    /// The Schannel credential behind `handle`.
    pub(crate) fn tls_credential(&self, handle: u64) -> Option<TlsCredential> {
        self.tls_creds.get(&handle).copied()
    }

    /// Store a TLS connection and return its handle.
    pub(crate) fn alloc_tls_context(&mut self, context: TlsContext) -> u64 {
        let handle = self.next_handle;
        self.next_handle = handle.saturating_add(1);
        self.tls_ctxts.insert(handle, context);
        handle
    }

    /// The TLS connection behind `handle`.
    pub(crate) fn tls_context(&mut self, handle: u64) -> Option<&mut TlsContext> {
        self.tls_ctxts.get_mut(&handle)
    }

    /// Release a credential handle; `false` if it was not live.
    pub(crate) fn free_cred(&mut self, handle: u64) -> bool {
        self.creds.remove(&handle).is_some() || self.tls_creds.remove(&handle).is_some()
    }

    /// Store a security context and return its handle.
    pub(crate) fn alloc_context(&mut self, context: SecurityContext) -> u64 {
        let handle = self.next_handle;
        self.next_handle = handle.saturating_add(1);
        self.ctxts.insert(handle, context);
        handle
    }

    /// Remove a context so the next call can continue it (the state machine is
    /// owned by value, and a continued context is a *move*, not an edit).
    pub(crate) fn take_context(&mut self, handle: u64) -> Option<SecurityContext> {
        self.ctxts.remove(&handle)
    }

    /// A copy of the context for a read-only answer (`QueryContextAttributes`).
    pub(crate) fn context_clone(&self, handle: u64) -> Option<SecurityContext> {
        self.ctxts.get(&handle).cloned()
    }

    /// Release a context handle; `false` if it was not live.
    pub(crate) fn free_ctxt(&mut self, handle: u64) -> bool {
        self.ctxts.remove(&handle).is_some() || self.tls_ctxts.remove(&handle).is_some()
    }
}

crate::soft_dispatch::soft_exports! {
    ("acceptsecuritycontext", sspi::handle_accept_security_context),
    ("acquirecredentialshandlea", sspi::handle_acquire_credentials_handle),
    ("acquirecredentialshandlew", sspi::handle_acquire_credentials_handle),
    ("applycontroltoken", schannel::handle_apply_control_token),
    ("completeauthtoken", handle_sec_ok),
    ("decryptmessage", schannel::handle_decrypt_message),
    ("deletesecuritycontext", handle_delete_security_context),
    ("encryptmessage", schannel::handle_encrypt_message),
    ("enumeratesecuritypackagesa", handle_enumerate_security_packages_a),
    ("enumeratesecuritypackagesw", handle_enumerate_security_packages_w),
    ("freecontextbuffer", handle_free_context_buffer),
    ("freecredentialshandle", handle_free_credentials_handle),
    ("getcomputerobjectnamea", handle_get_computer_object_name_a),
    ("getcomputerobjectnamew", handle_get_computer_object_name_w),
    ("getusernameexa", handle_get_user_name_ex_a),
    ("getusernameexw", handle_get_user_name_ex_w),
    ("impersonatesecuritycontext", handle_sec_ok),
    ("initializesecuritycontexta", sspi::handle_initialize_security_context_a),
    ("initializesecuritycontextw", sspi::handle_initialize_security_context),
    ("initsecurityinterfacea", handle_init_security_interface),
    ("initsecurityinterfacew", handle_init_security_interface),
    ("lsacallauthenticationpackage", handle_lsa_unsupported),
    ("lsaconnectuntrusted", handle_lsa_connect_untrusted),
    ("lsaderegisterlogonprocess", handle_sec_ok),
    ("lsaenumeratelogonsessions", handle_lsa_enumerate_logon_sessions),
    ("lsafreereturnbuffer", handle_free_context_buffer),
    ("lsagetlogonsessiondata", handle_lsa_get_logon_session_data),
    ("lsalogonuser", handle_lsa_unsupported),
    ("lsalookupauthenticationpackage", handle_lsa_lookup_package),
    ("lsaregisterlogonprocess", handle_lsa_connect_untrusted),
    ("makesignature", handle_sec_unsupported),
    ("querycontextattributesa", sspi::handle_query_context_attributes),
    ("querycontextattributesexw", sspi::handle_query_context_attributes),
    ("querycontextattributesw", sspi::handle_query_context_attributes),
    ("querysecuritycontexttoken", handle_sec_unsupported),
    ("querysecuritypackageinfoa", handle_query_security_package_info_a),
    ("querysecuritypackageinfow", handle_query_security_package_info_w),
    ("revertsecuritycontext", handle_sec_ok),
    ("setcontextattributesa", handle_sec_unsupported),
    ("setcontextattributesw", handle_sec_unsupported),
    ("setcredentialsattributesw", handle_sec_unsupported),
    ("translatenamea", handle_translate_name_fail),
    ("translatenamew", handle_translate_name_fail),
    ("verifysignature", handle_sec_unsupported),
}

fn current_user_name() -> String {
    crate::state::GUEST_USER_NAME.to_owned()
}

fn formatted_user_name(name_format: u32) -> String {
    let user = current_user_name();
    match name_format {
        2 => format!("{}\\{user}", netbios_name()), // NameSamCompatible
        8 => format!("{user}@local"),               // NameUserPrincipal
        _ => user,
    }
}

fn write_wide_sized(
    ctx: &mut HandlerContext<'_>,
    text: &str,
    buf: u64,
    size_ptr: u64,
) -> Result<u64> {
    if size_ptr == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return Ok(0);
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    let needed = u32::try_from(units.len().saturating_add(1)).unwrap_or(u32::MAX);
    let cap = read_u32(&mut *ctx.engine, size_ptr)?;
    if buf == 0 || cap < needed {
        write_u32(&mut *ctx.engine, size_ptr, needed)?;
        ctx.state.set_last_error(ERROR_MORE_DATA);
        return Ok(0);
    }
    let mut bytes = Vec::with_capacity((units.len() + 1) * 2);
    for u in units {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    bytes.extend_from_slice(&0u16.to_le_bytes());
    ctx.engine.mem_write(buf, &bytes)?;
    write_u32(&mut *ctx.engine, size_ptr, needed)?;
    Ok(1)
}

fn write_ansi_sized(
    ctx: &mut HandlerContext<'_>,
    text: &str,
    buf: u64,
    size_ptr: u64,
) -> Result<u64> {
    if size_ptr == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return Ok(0);
    }
    let needed = u32::try_from(text.len().saturating_add(1)).unwrap_or(u32::MAX);
    let cap = read_u32(&mut *ctx.engine, size_ptr)?;
    if buf == 0 || cap < needed {
        write_u32(&mut *ctx.engine, size_ptr, needed)?;
        ctx.state.set_last_error(ERROR_MORE_DATA);
        return Ok(0);
    }
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    ctx.engine.mem_write(buf, &bytes)?;
    write_u32(&mut *ctx.engine, size_ptr, needed)?;
    Ok(1)
}

/// `BOOLEAN GetUserNameExW(EXTENDED_NAME_FORMAT NameFormat, LPWSTR lpNameBuffer, PULONG nSize)`
fn handle_get_user_name_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let fmt = low_u32(ctx.engine.read_rcx()?, "GetUserNameExW")?;
    let buf = ctx.engine.read_rdx()?;
    let size_ptr = ctx.engine.read_r8()?;
    let text = formatted_user_name(fmt);
    let ok = write_wide_sized(ctx, &text, buf, size_ptr)?;
    ctx.finish(ok)
}

/// `BOOLEAN GetUserNameExA(EXTENDED_NAME_FORMAT NameFormat, LPSTR lpNameBuffer, PULONG nSize)`
fn handle_get_user_name_ex_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let fmt = low_u32(ctx.engine.read_rcx()?, "GetUserNameExA")?;
    let buf = ctx.engine.read_rdx()?;
    let size_ptr = ctx.engine.read_r8()?;
    let text = formatted_user_name(fmt);
    let ok = write_ansi_sized(ctx, &text, buf, size_ptr)?;
    ctx.finish(ok)
}

fn computer_object_name() -> String {
    format!("WORKGROUP\\{}$", netbios_name())
}

fn handle_get_computer_object_name_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _fmt = ctx.engine.read_rcx()?;
    let buf = ctx.engine.read_rdx()?;
    let size_ptr = ctx.engine.read_r8()?;
    let ok = write_wide_sized(ctx, &computer_object_name(), buf, size_ptr)?;
    ctx.finish(ok)
}

fn handle_get_computer_object_name_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _fmt = ctx.engine.read_rcx()?;
    let buf = ctx.engine.read_rdx()?;
    let size_ptr = ctx.engine.read_r8()?;
    let ok = write_ansi_sized(ctx, &computer_object_name(), buf, size_ptr)?;
    ctx.finish(ok)
}

fn encode_string(text: &str, wide: bool) -> Vec<u8> {
    if wide {
        let mut out = Vec::with_capacity((text.len() + 1) * 2);
        for u in text.encode_utf16() {
            out.extend_from_slice(&u.to_le_bytes());
        }
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    } else {
        let mut out = text.as_bytes().to_vec();
        out.push(0);
        out
    }
}

fn write_pkg_infos(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    pkgs: &[(&str, &str, u16)],
) -> Result<u64> {
    let count = u64::try_from(pkgs.len()).unwrap_or(0);
    let mut strings_bytes = Vec::new();
    let mut offsets = Vec::with_capacity(pkgs.len());
    for (name, comment, _) in pkgs {
        let name_off = u64::try_from(strings_bytes.len()).unwrap_or(0);
        strings_bytes.extend_from_slice(&encode_string(name, wide));
        let comment_off = u64::try_from(strings_bytes.len()).unwrap_or(0);
        strings_bytes.extend_from_slice(&encode_string(comment, wide));
        offsets.push((name_off, comment_off));
    }
    let header_bytes = count.saturating_mul(SEC_PKG_INFO_SIZE);
    let total = header_bytes.saturating_add(u64::try_from(strings_bytes.len()).unwrap_or(0));
    let buf = ctx
        .state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .alloc_coherent(&mut *ctx.engine, total.max(1));
    if buf == 0 {
        return Ok(0);
    }
    let engine = &mut *ctx.engine;
    let str_base = buf.saturating_add(header_bytes);
    engine.mem_write(str_base, &strings_bytes)?;
    for (idx, ((_, _, rpc_id), (name_off, comment_off))) in
        pkgs.iter().zip(offsets.iter()).enumerate()
    {
        let rec = buf.saturating_add(SEC_PKG_INFO_SIZE.saturating_mul(idx as u64));
        write_u32(engine, rec, 0x0001_0000)?; // fCapabilities
        write_u16(engine, rec + 0x04, 1)?; // wVersion
        write_u16(engine, rec + 0x06, *rpc_id)?; // wRPCID
        write_u32(engine, rec + 0x08, 16384)?; // cbMaxToken
        write_u32(engine, rec + 0x0C, 0)?; // padding
        write_u64(engine, rec + 0x10, str_base.saturating_add(*name_off))?;
        write_u64(engine, rec + 0x18, str_base.saturating_add(*comment_off))?;
    }
    Ok(buf)
}

const DEFAULT_PKGS: &[(&str, &str, u16)] = &[
    (
        "Schannel",
        "Microsoft Unified Security Protocol Provider",
        14,
    ),
    ("Negotiate", "Microsoft Package Negotiator", 9),
    ("NTLM", "NTLM Security Package", 10),
];

fn handle_enumerate_security_packages_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let count_out = ctx.engine.read_rcx()?;
    let pkg_out = ctx.engine.read_rdx()?;
    if count_out == 0 || pkg_out == 0 {
        return ctx.finish(SEC_E_UNSUPPORTED_FUNCTION);
    }
    let buf = write_pkg_infos(ctx, true, DEFAULT_PKGS)?;
    if buf == 0 {
        return ctx.finish(SEC_E_UNSUPPORTED_FUNCTION);
    }
    write_u32(
        &mut *ctx.engine,
        count_out,
        u32::try_from(DEFAULT_PKGS.len()).unwrap_or(0),
    )?;
    write_u64(&mut *ctx.engine, pkg_out, buf)?;
    ctx.finish(SEC_E_OK)
}

fn handle_enumerate_security_packages_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let count_out = ctx.engine.read_rcx()?;
    let pkg_out = ctx.engine.read_rdx()?;
    if count_out == 0 || pkg_out == 0 {
        return ctx.finish(SEC_E_UNSUPPORTED_FUNCTION);
    }
    let buf = write_pkg_infos(ctx, false, DEFAULT_PKGS)?;
    if buf == 0 {
        return ctx.finish(SEC_E_UNSUPPORTED_FUNCTION);
    }
    write_u32(
        &mut *ctx.engine,
        count_out,
        u32::try_from(DEFAULT_PKGS.len()).unwrap_or(0),
    )?;
    write_u64(&mut *ctx.engine, pkg_out, buf)?;
    ctx.finish(SEC_E_OK)
}

fn handle_query_security_package_info_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name_ptr = ctx.engine.read_rcx()?;
    let out_ptr = ctx.engine.read_rdx()?;
    if name_ptr == 0 || out_ptr == 0 {
        return ctx.finish(SEC_E_SECPKG_NOT_FOUND);
    }
    let requested = crate::kernel32::read_wide_string_from_cpu(&mut *ctx.engine, name_ptr, 128)?;
    let Some(pkg) = DEFAULT_PKGS
        .iter()
        .find(|(n, _, _)| n.eq_ignore_ascii_case(&requested))
    else {
        return ctx.finish(SEC_E_SECPKG_NOT_FOUND);
    };
    let buf = write_pkg_infos(ctx, true, &[*pkg])?;
    write_u64(&mut *ctx.engine, out_ptr, buf)?;
    ctx.finish(SEC_E_OK)
}

fn handle_query_security_package_info_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name_ptr = ctx.engine.read_rcx()?;
    let out_ptr = ctx.engine.read_rdx()?;
    if name_ptr == 0 || out_ptr == 0 {
        return ctx.finish(SEC_E_SECPKG_NOT_FOUND);
    }
    let requested = crate::kernel32::read_ansi_string_from_cpu(&mut *ctx.engine, name_ptr, 128)?;
    let Some(pkg) = DEFAULT_PKGS
        .iter()
        .find(|(n, _, _)| n.eq_ignore_ascii_case(&requested))
    else {
        return ctx.finish(SEC_E_SECPKG_NOT_FOUND);
    };
    let buf = write_pkg_infos(ctx, false, &[*pkg])?;
    write_u64(&mut *ctx.engine, out_ptr, buf)?;
    ctx.finish(SEC_E_OK)
}

fn handle_free_credentials_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ph_cred = ctx.engine.read_rcx()?;
    if ph_cred != 0 {
        let handle = crate::guest_memory::read_u64(&mut *ctx.engine, ph_cred).unwrap_or(0);
        ctx.state.secur32().free_cred(handle);
    }
    ctx.finish(SEC_E_OK)
}

fn handle_delete_security_context(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ph_ctxt = ctx.engine.read_rcx()?;
    if ph_ctxt != 0 {
        let handle = crate::guest_memory::read_u64(&mut *ctx.engine, ph_ctxt).unwrap_or(0);
        ctx.state.secur32().free_ctxt(handle);
    }
    ctx.finish(SEC_E_OK)
}

fn handle_free_context_buffer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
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
    ctx.finish(SEC_E_OK)
}

fn handle_init_security_interface(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    // Returning NULL tells callers (e.g. curl/OpenSSL) to resolve SSPI exports
    // directly via GetProcAddress on secur32.dll, which are all implemented above.
    ctx.finish(0)
}

fn handle_lsa_connect_untrusted(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out_handle = ctx.engine.read_rcx()?;
    if out_handle != 0 {
        write_u64(&mut *ctx.engine, out_handle, FIRST_SEC_HANDLE)?;
    }
    ctx.finish(SEC_E_OK)
}

fn handle_lsa_lookup_package(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _lsa = ctx.engine.read_rcx()?;
    let _name = ctx.engine.read_rdx()?;
    let out_pkg = ctx.engine.read_r8()?;
    if out_pkg != 0 {
        write_u32(&mut *ctx.engine, out_pkg, 1)?;
    }
    ctx.finish(SEC_E_OK)
}

fn handle_lsa_enumerate_logon_sessions(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let count_out = ctx.engine.read_rcx()?;
    let list_out = ctx.engine.read_rdx()?;
    if count_out != 0 {
        write_u32(&mut *ctx.engine, count_out, 0)?;
    }
    if list_out != 0 {
        write_u64(&mut *ctx.engine, list_out, 0)?;
    }
    ctx.finish(SEC_E_OK)
}

fn handle_lsa_get_logon_session_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let data_out = ctx.engine.read_rdx()?;
    if data_out != 0 {
        write_u64(&mut *ctx.engine, data_out, 0)?;
    }
    ctx.finish(0xC000_0002) // STATUS_NOT_IMPLEMENTED
}

fn handle_lsa_unsupported(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0xC000_0002) // STATUS_NOT_IMPLEMENTED
}

fn handle_translate_name_fail(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
    ctx.finish(0)
}

fn handle_sec_ok(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(SEC_E_OK)
}

fn handle_sec_unsupported(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(SEC_E_UNSUPPORTED_FUNCTION)
}
