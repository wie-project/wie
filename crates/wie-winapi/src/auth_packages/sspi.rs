//! The SSPI side of the authentication packages: credential and context objects,
//! and the four calls a client/server pair actually makes — `AcquireCredentials
//! Handle`, `InitializeSecurityContext`, `AcceptSecurityContext` and
//! `QueryContextAttributes`.
//!
//! # Why this lives here and not in `secur32`
//!
//! `secur32.dll` owns the handle table (it is the export surface), but the
//! *protocol* behind a handle is NTLM or Kerberos, and both of those live in this
//! module tree. Keeping the state machine next to the messages means a change to
//! a token layout cannot leave the SSPI glue behind, and `secur32` stays a thin
//! dispatcher.
//!
//! # Buffer plumbing
//!
//! SSPI hands tokens over in a `SecBufferDesc`: a version, a count, and a pointer
//! to an array of `SecBuffer { cbBuffer, BufferType, pvBuffer }`. Both structs are
//! Win64; the decoders here read them field by field from guest memory instead of
//! through a `#[repr(C)]` struct so a wrong offset is one visible constant rather
//! than an invisible padding accident.

use anyhow::{Context, Result};

use crate::guest_memory::{read_u32, read_u64, write_u32, write_u64};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

use super::kerberos::KerberosContext;
use super::ntlm::{self, AuthenticateMessage, ChallengeMessage, NegotiateMessage, NtlmError};
use super::schannel;

/// `SEC_E_OK`.
const SEC_E_OK: u64 = 0;
/// `SEC_I_CONTINUE_NEEDED` — hand the output token to the peer and call again.
const SEC_I_CONTINUE_NEEDED: u64 = 0x0009_0312;
/// `SEC_E_INTERNAL_ERROR`.
const SEC_E_INTERNAL_ERROR: u64 = 0x8009_0304;
/// `SEC_E_INVALID_TOKEN` — the peer's token does not parse.
const SEC_E_INVALID_TOKEN: u64 = 0x8009_0308;
/// `SEC_E_LOGON_DENIED` — the NTLMv2 response did not verify.
const SEC_E_LOGON_DENIED: u64 = 0x8009_030C;
/// `SEC_E_INVALID_HANDLE`.
const SEC_E_INVALID_HANDLE: u64 = 0x8009_0301;
/// `SEC_E_UNSUPPORTED_FUNCTION`.
const SEC_E_UNSUPPORTED_FUNCTION: u64 = 0x8009_0302;

/// `SECBUFFER_VERSION`.
const SECBUFFER_VERSION: u32 = 0;
/// `SecBufferDesc::ulVersion` @0x00, `cBuffers` @0x04, `pBuffers` @0x08 (16 bytes).
const DESC_BUFFERS: u64 = 0x08;
/// `sizeof(SecBuffer)` on Win64: `cbBuffer` @0x00, `BufferType` @0x04,
/// `pvBuffer` @0x08.
const SEC_BUFFER_SIZE: u64 = 0x10;
/// `SECBUFFER_EMPTY`.
const SECBUFFER_EMPTY: u32 = 0;
/// `SECBUFFER_TOKEN`.
const SECBUFFER_TOKEN: u32 = 2;

/// `SECPKG_ATTR_SIZES`.
const SECPKG_ATTR_SIZES: u32 = 0;
/// `SECPKG_ATTR_NAMES`.
const SECPKG_ATTR_NAMES: u32 = 1;
/// `SECPKG_ATTR_PACKAGE_INFO`.
const SECPKG_ATTR_PACKAGE_INFO: u32 = 10;

/// `FILETIME` of the Unix epoch, in 100 ns ticks — the offset between `time_t` and
/// the timestamp NTLM and Kerberos both carry.
const FILETIME_EPOCH_OFFSET: u64 = 11_644_473_600;

/// Today, as a `FILETIME` (100 ns ticks since 1601-01-01).
///
/// A clock before the Unix epoch floors at zero rather than wrapping, which keeps
/// the value monotonic on a machine whose clock is wrong.
fn filetime_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| {
            since
                .as_secs()
                .saturating_add(FILETIME_EPOCH_OFFSET)
                .saturating_mul(10_000_000)
        })
        .unwrap_or(0)
}

/// The authentication package a credential or context was acquired for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Package {
    /// `NTLM`.
    Ntlm,
    /// `Kerberos`.
    Kerberos,
    /// `Negotiate` — WIE's negotiator always picks NTLM, which is what Windows
    /// does for a localhost peer that offers both.
    Negotiate,
}

impl Package {
    /// Match a package name from `AcquireCredentialsHandle`, case-insensitively.
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("ntlm") {
            Some(Self::Ntlm)
        } else if name.eq_ignore_ascii_case("kerberos") {
            Some(Self::Kerberos)
        } else if name.eq_ignore_ascii_case("negotiate") {
            Some(Self::Negotiate)
        } else {
            None
        }
    }

    /// The concrete protocol a `Negotiate` credential really speaks.
    pub(crate) fn resolve(self) -> Self {
        match self {
            Self::Negotiate => Self::Ntlm,
            other => other,
        }
    }
}

/// What `AcquireCredentialsHandle` stored: the package and the identity the caller
/// supplied (or WIE's local default).
#[derive(Debug, Clone)]
pub(crate) struct Credential {
    /// The requested package (possibly `Negotiate`).
    pub(crate) package: Package,
    /// `SEC_WINNT_AUTH_IDENTITY` user name.
    pub(crate) user: String,
    /// `SEC_WINNT_AUTH_IDENTITY` domain.
    pub(crate) domain: String,
    /// `SEC_WINNT_AUTH_IDENTITY` password.
    pub(crate) password: String,
}

impl Credential {
    /// A credential for `package` with the current host user and no password,
    /// which is what an application that passes `pAuthData == NULL` gets.
    pub(crate) fn local(package: Package) -> Self {
        Self {
            package,
            user: local_user(),
            domain: "WORKGROUP".to_string(),
            password: String::new(),
        }
    }

    /// The `NTOWFv2` key for this identity.
    fn response_key(&self) -> [u8; 16] {
        ntlm::ntowf_v2(&self.password, &self.user, &self.domain)
    }
}

/// The current user name, matching `secur32`'s identity helpers.
fn local_user() -> String {
    crate::state::GUEST_USER_NAME.to_owned()
}

/// One live security context.
///
/// Only what the *next* call needs is kept: the server's challenge (to verify the
/// Type 3 against), the identity (to derive that user's `NTOWFv2`), and whether
/// the exchange finished. The client-side blob is already gone with the Type 3 it
/// was sent in.
#[derive(Debug, Clone)]
pub(crate) enum SecurityContext {
    /// NTLM: the Type 1/2/3 exchange.
    Ntlm {
        /// Set once the peer verified.
        established: bool,
        /// The credential this context borrowed its identity from.
        credential: Credential,
        /// The challenge this side minted (server) or received (client).
        server_challenge: [u8; 8],
    },
    /// Kerberos: the AP-REQ/AP-REP exchange.
    Kerberos {
        /// The protocol state machine.
        inner: KerberosContext,
        /// The principal this side claims.
        principal: String,
    },
}

impl SecurityContext {
    /// Whether the context finished its exchange.
    pub(crate) fn is_established(&self) -> bool {
        match self {
            Self::Ntlm { established, .. } => *established,
            Self::Kerberos { inner, .. } => inner.is_established(),
        }
    }

    /// The package name this context speaks.
    pub(crate) fn package_name(&self) -> &'static str {
        match self {
            Self::Ntlm { .. } => "NTLM",
            Self::Kerberos { .. } => "Kerberos",
        }
    }
}

/// Read a `SecBufferDesc`'s `(version, count, buffers pointer)`.
fn read_desc(ctx: &mut HandlerContext<'_>, desc_va: u64) -> Result<(u32, u32, u64)> {
    let engine = &mut *ctx.engine;
    let version = read_u32(engine, desc_va).context("failed to read SecBufferDesc::ulVersion")?;
    let count = read_u32(engine, desc_va + 4).context("failed to read SecBufferDesc::cBuffers")?;
    let buffers = read_u64(engine, desc_va + DESC_BUFFERS)
        .context("failed to read SecBufferDesc::pBuffers")?;
    Ok((version, count, buffers))
}

/// The first `SECBUFFER_TOKEN` (or, for input, any non-empty `SECBUFFER_DATA`)
/// payload in a descriptor.
fn read_token(ctx: &mut HandlerContext<'_>, desc_va: u64) -> Result<Option<Vec<u8>>> {
    let (_, count, buffers) = read_desc(ctx, desc_va)?;
    if buffers == 0 {
        return Ok(None);
    }
    for index in 0..count {
        let entry = buffers.saturating_add(u64::from(index).saturating_mul(SEC_BUFFER_SIZE));
        let engine = &mut *ctx.engine;
        let length = read_u32(engine, entry).context("failed to read SecBuffer::cbBuffer")?;
        let kind = read_u32(engine, entry + 4).context("failed to read SecBuffer::BufferType")?;
        let data = read_u64(engine, entry + 8).context("failed to read SecBuffer::pvBuffer")?;
        if length == 0 || data == 0 || kind == SECBUFFER_EMPTY {
            continue;
        }
        let mut bytes = vec![0_u8; usize::try_from(length).unwrap_or(0)];
        ctx.engine
            .mem_read(data, &mut bytes)
            .context("failed to read a SecBuffer payload")?;
        return Ok(Some(bytes));
    }
    Ok(None)
}

/// Write `token` into the descriptor's first writable buffer, allocating the
/// guest buffer from the heap.
///
/// A descriptor with no `SECBUFFER_TOKEN` entry is a caller bug and reports
/// `SEC_E_INTERNAL_ERROR`: there is nowhere to put the token.
pub(super) fn write_token(ctx: &mut HandlerContext<'_>, desc_va: u64, token: &[u8]) -> Result<u64> {
    let (version, count, buffers) = read_desc(ctx, desc_va)?;
    if version != SECBUFFER_VERSION || buffers == 0 {
        return Ok(SEC_E_INTERNAL_ERROR);
    }
    for index in 0..count {
        let entry = buffers.saturating_add(u64::from(index).saturating_mul(SEC_BUFFER_SIZE));
        let engine = &mut *ctx.engine;
        let kind = read_u32(engine, entry + 4).context("failed to read SecBuffer::BufferType")?;
        if kind != SECBUFFER_TOKEN && kind != SECBUFFER_EMPTY {
            continue;
        }
        let capacity = read_u32(engine, entry).context("failed to read SecBuffer::cbBuffer")?;
        let existing = read_u64(engine, entry + 8).context("failed to read SecBuffer::pvBuffer")?;
        // Reuse the caller's buffer when it is big enough; otherwise allocate a
        // coherent one. An established context has an empty token, and then the
        // caller's buffer is simply reported as zero-length.
        let reusable = existing != 0
            && (token.is_empty() || usize::try_from(capacity).unwrap_or(0) >= token.len());
        let target = if reusable {
            existing
        } else {
            let allocated = ctx
                .state
                .heap_state
                .heap
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .alloc_coherent(
                    &mut *ctx.engine,
                    u64::try_from(token.len()).unwrap_or(0).max(1),
                );
            if allocated == 0 {
                return Ok(SEC_E_INTERNAL_ERROR);
            }
            allocated
        };
        if !token.is_empty() {
            ctx.engine
                .mem_write(target, token)
                .context("failed to write the output token")?;
        }
        let engine = &mut *ctx.engine;
        write_u32(
            engine,
            entry,
            u32::try_from(token.len()).unwrap_or(u32::MAX),
        )?;
        write_u32(engine, entry + 4, SECBUFFER_TOKEN)?;
        write_u64(engine, entry + 8, target)?;
        return Ok(SEC_E_OK);
    }
    Ok(SEC_E_INTERNAL_ERROR)
}

/// Read a `SEC_WINNT_AUTH_IDENTITY_A`/`W` at `auth_data`.
///
/// Only the fields the protocol needs are read: user, domain and password. A
/// malformed struct reports the local identity rather than failing the acquire —
/// a credential handle is still usable, just without an explicit identity.
fn read_auth_identity(
    ctx: &mut HandlerContext<'_>,
    auth_data: u64,
) -> Option<(String, String, String)> {
    if auth_data == 0 {
        return None;
    }
    let engine = &mut *ctx.engine;
    // User @0x00, UserLength @0x08, Domain @0x10, DomainLength @0x18,
    // Password @0x20, PasswordLength @0x28, Flags @0x30.
    let user_ptr = read_u64(engine, auth_data).ok()?;
    let user_len = read_u32(engine, auth_data + 8).ok()?;
    let domain_ptr = read_u64(engine, auth_data + 0x10).ok()?;
    let domain_len = read_u32(engine, auth_data + 0x18).ok()?;
    let password_ptr = read_u64(engine, auth_data + 0x20).ok()?;
    let password_len = read_u32(engine, auth_data + 0x28).ok()?;
    let flags = read_u32(engine, auth_data + 0x30).ok()?;
    // `SEC_WINNT_AUTH_IDENTITY_UNICODE` (2) means the lengths are in characters.
    let wide = flags & 2 != 0;

    let read = |engine: &mut dyn wie_cpu::CpuEngine, pointer: u64, length: u32| -> Option<String> {
        if pointer == 0 || length == 0 {
            return Some(String::new());
        }
        let count = usize::try_from(length).ok()?;
        if wide {
            let mut bytes = vec![0_u8; count.checked_mul(2)?];
            engine.mem_read(pointer, &mut bytes).ok()?;
            let units: Vec<u16> = bytes
                .chunks(2)
                .filter_map(|pair| <[u8; 2]>::try_from(pair).ok())
                .map(u16::from_le_bytes)
                .collect();
            Some(String::from_utf16_lossy(&units))
        } else {
            let mut bytes = vec![0_u8; count];
            engine.mem_read(pointer, &mut bytes).ok()?;
            // A counted ANSI string is not NUL-terminated; trim any stray NUL a
            // caller left in the count.
            while bytes.last() == Some(&0) {
                bytes.pop();
            }
            Some(String::from_utf8_lossy(&bytes).into_owned())
        }
    };

    let engine = &mut *ctx.engine;
    let user = read(engine, user_ptr, user_len)?;
    let domain = read(engine, domain_ptr, domain_len)?;
    let password = read(engine, password_ptr, password_len)?;
    Some((user, domain, password))
}

/// `SECURITY_STATUS AcquireCredentialsHandleW/A(..., PCredHandle phCredential,
/// PTimeStamp ptsExpiry)`.
///
/// Stores the package and the caller's identity, and writes a handle the later
/// calls can look up. `ptsExpiry` is reported far in the future: a local
/// credential does not expire while the process lives.
pub(crate) fn handle_acquire_credentials_handle(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let package_ptr = arg(&mut *ctx.engine, 1)?;
    let auth_data = arg(&mut *ctx.engine, 4)?;
    let ph_cred = arg(&mut *ctx.engine, 7)?;
    let pts_expiry = arg(&mut *ctx.engine, 8)?;
    if ph_cred == 0 {
        return ctx.finish(SEC_E_INVALID_HANDLE);
    }

    let package = if package_ptr == 0 {
        Package::Negotiate
    } else {
        // The name may be ANSI or UTF-16; try wide first because the W entry
        // point is the common one, then fall back to ANSI.
        let wide = crate::kernel32::read_wide_string_from_cpu(&mut *ctx.engine, package_ptr, 64)
            .unwrap_or_default();
        let ansi = crate::kernel32::read_ansi_string_from_cpu(&mut *ctx.engine, package_ptr, 64)
            .unwrap_or_default();
        if schannel::is_package(&wide) || schannel::is_package(&ansi) {
            return schannel::acquire(ctx);
        }
        Package::from_name(&wide)
            .or_else(|| Package::from_name(&ansi))
            .unwrap_or(Package::Negotiate)
    };

    let mut credential = Credential::local(package);
    if let Some((user, domain, password)) = read_auth_identity(ctx, auth_data) {
        if !user.is_empty() {
            credential.user = user;
        }
        if !domain.is_empty() {
            credential.domain = domain;
        }
        credential.password = password;
    }

    let handle = ctx.state.secur32().alloc_credential(credential);
    let engine = &mut *ctx.engine;
    write_u64(engine, ph_cred, handle)?;
    write_u64(engine, ph_cred + 8, handle)?;
    if pts_expiry != 0 {
        write_u64(engine, pts_expiry, u64::MAX)?;
    }
    ctx.finish(SEC_E_OK)
}

/// The step a `InitializeSecurityContext` call is in, from its inputs.
fn ntlm_client_step(has_context: bool) -> u32 {
    if has_context { 1 } else { 0 }
}

/// `InitializeSecurityContextA`: only the name of a TLS server is read as text.
pub(crate) fn handle_initialize_security_context_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    match schannel::initialize(ctx, false)? {
        Some(done) => Ok(done),
        None => handle_initialize_security_context(ctx),
    }
}

/// `SECURITY_STATUS InitializeSecurityContextW/A(...)` — the client side.
///
/// First call (`phContext == NULL`) emits the package's first token and returns
/// `SEC_I_CONTINUE_NEEDED`; the call that supplies the peer's token completes the
/// exchange and returns `SEC_E_OK` with the final token.
#[expect(
    clippy::too_many_lines,
    reason = "one linear transcript of the SSPI call, argument by argument"
)]
pub(crate) fn handle_initialize_security_context(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    if let Some(done) = schannel::initialize(ctx, true)? {
        return Ok(done);
    }
    let ph_credential = arg(&mut *ctx.engine, 0)?;
    let ph_context = arg(&mut *ctx.engine, 1)?;
    let target_name_ptr = arg(&mut *ctx.engine, 2)?;
    let input_desc = arg(&mut *ctx.engine, 6)?;
    let ph_new_context = arg(&mut *ctx.engine, 8)?;
    let output_desc = arg(&mut *ctx.engine, 9)?;
    let context_attr = arg(&mut *ctx.engine, 10)?;
    let pts_expiry = arg(&mut *ctx.engine, 11)?;

    if ph_credential == 0 || output_desc == 0 {
        return ctx.finish(SEC_E_INVALID_HANDLE);
    }
    let credential_handle = read_u64(&mut *ctx.engine, ph_credential)
        .context("failed to read the credential handle")?;
    let Some(credential) = ctx.state.secur32().credential(credential_handle).cloned() else {
        return ctx.finish(SEC_E_INVALID_HANDLE);
    };

    // An existing context continues the exchange; a null one starts it.
    let existing = if ph_context == 0 {
        None
    } else {
        read_u64(&mut *ctx.engine, ph_context).ok()
    };
    let input = if input_desc == 0 {
        None
    } else {
        read_token(ctx, input_desc)?
    };

    let target = if target_name_ptr == 0 {
        "localhost".to_string()
    } else {
        crate::kernel32::read_wide_string_from_cpu(&mut *ctx.engine, target_name_ptr, 256)
            .unwrap_or_else(|_| "localhost".to_string())
    };
    let timestamp = filetime_now();

    match credential.package.resolve() {
        Package::Kerberos => {
            let mut inner =
                match existing.and_then(|handle| ctx.state.secur32().take_context(handle)) {
                    Some(SecurityContext::Kerberos { inner, .. }) => inner,
                    _ => KerberosContext::client(
                        &credential.password,
                        "WIE.LOCAL",
                        timestamp ^ u64::try_from(credential.user.len()).unwrap_or(0),
                    ),
                };
            let token = match inner.advance(input.as_deref(), &credential.user, timestamp) {
                Ok(token) => token,
                Err(error) => return ctx.finish(security_status_for(error.code)),
            };
            let handle = ctx
                .state
                .secur32()
                .alloc_context(SecurityContext::Kerberos {
                    inner,
                    principal: credential.user.clone(),
                });
            write_new_context(ctx, ph_new_context, handle)?;
            let hr = write_token(ctx, output_desc, &token)?;
            let established = context_is_established(ctx, handle);
            write_context_attrs(ctx, context_attr, pts_expiry)?;
            finish_step(ctx, hr, established)
        }
        Package::Ntlm | Package::Negotiate => {
            let step = ntlm_client_step(existing.is_some());
            if credential.package.resolve() == Package::Negotiate && !target.is_empty() {
                // The negotiator warns the caller it could not reach a KDC; the
                // protocol it actually runs is still NTLM.
                let _ = &target;
            }
            match step {
                0 => {
                    let negotiate = NegotiateMessage::client();
                    let handle = ctx.state.secur32().alloc_context(SecurityContext::Ntlm {
                        established: false,
                        credential,
                        server_challenge: [0; 8],
                    });
                    write_new_context(ctx, ph_new_context, handle)?;
                    let hr = write_token(ctx, output_desc, &negotiate.encode())?;
                    write_context_attrs(ctx, context_attr, pts_expiry)?;
                    ctx.finish(if hr != SEC_E_OK {
                        hr
                    } else {
                        SEC_I_CONTINUE_NEEDED
                    })
                }
                _ => {
                    let Some(token) = input else {
                        return ctx.finish(SEC_E_INVALID_TOKEN);
                    };
                    let challenge = match ChallengeMessage::parse(&token) {
                        Ok(challenge) => challenge,
                        Err(_) => return ctx.finish(SEC_E_INVALID_TOKEN),
                    };
                    let response_key = credential.response_key();
                    let client_challenge =
                        client_challenge_from(timestamp, credential.user.len() as u32);
                    let blob = ntlm::v2_blob(&challenge.target_info, client_challenge, timestamp);
                    let proof = ntlm::nt_proof(&response_key, &challenge.server_challenge, &blob);
                    let mut nt_response = proof.to_vec();
                    nt_response.extend_from_slice(&blob);
                    let mut lm_data = Vec::with_capacity(16);
                    lm_data.extend_from_slice(&challenge.server_challenge);
                    lm_data.extend_from_slice(&client_challenge);
                    let lm_proof = super::md::hmac_md5(&response_key, &lm_data);
                    let mut lm_response = lm_proof.to_vec();
                    lm_response.extend_from_slice(&client_challenge);

                    let authenticate = AuthenticateMessage {
                        flags: ntlm::NEGOTIATED_FLAGS,
                        lm_response,
                        nt_response: nt_response.clone(),
                        domain: credential.domain.clone(),
                        user: credential.user.clone(),
                        workstation: "WIE-HOST".to_string(),
                        session_key: Vec::new(),
                    };
                    let handle = ctx.state.secur32().alloc_context(SecurityContext::Ntlm {
                        established: true,
                        credential,
                        server_challenge: challenge.server_challenge,
                    });
                    write_new_context(ctx, ph_new_context, handle)?;
                    let hr = write_token(ctx, output_desc, &authenticate.encode())?;
                    write_context_attrs(ctx, context_attr, pts_expiry)?;
                    finish_step(ctx, hr, true)
                }
            }
        }
    }
}

/// The client challenge half of an NTLMv2 blob, derived from the clock and the
/// user name so two clients on one host do not send the same 8 bytes.
fn client_challenge_from(timestamp: u64, salt: u32) -> [u8; 8] {
    let mut state = timestamp ^ (u64::from(salt) << 32);
    let mut challenge = [0_u8; 8];
    for slot in challenge.iter_mut() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *slot = u8::try_from((state >> 19) & 0xff).unwrap_or(0);
    }
    challenge
}

/// Map a `KRB_AP_ERR_*` code to the `SEC_E_*` an SSPI caller expects.
fn security_status_for(code: i32) -> u64 {
    match code {
        super::kerberos::KRB_AP_ERR_BAD_INTEGRITY => SEC_E_LOGON_DENIED,
        super::kerberos::KRB_AP_ERR_MODIFIED | super::kerberos::KRB_AP_ERR_BADMSG => {
            SEC_E_INVALID_TOKEN
        }
        _ => SEC_E_INTERNAL_ERROR,
    }
}

/// Write `phNewContext` when the caller asked for it.
fn write_new_context(ctx: &mut HandlerContext<'_>, ph_new_context: u64, handle: u64) -> Result<()> {
    if ph_new_context == 0 {
        return Ok(());
    }
    let engine = &mut *ctx.engine;
    write_u64(engine, ph_new_context, handle)?;
    write_u64(engine, ph_new_context + 8, handle)
}

/// Whether the context just stored has finished its exchange.
fn context_is_established(ctx: &mut HandlerContext<'_>, handle: u64) -> bool {
    ctx.state
        .secur32()
        .context_clone(handle)
        .is_some_and(|context| context.is_established())
}

/// Turn a write result and the context state into the call's `SECURITY_STATUS`.
///
/// `SEC_I_CONTINUE_NEEDED` is not an error: it means "hand this token to the peer
/// and call me again", which is the whole shape of an authentication handshake.
fn finish_step(
    ctx: &mut HandlerContext<'_>,
    written: u64,
    established: bool,
) -> Result<WinApiHandlerResult> {
    if written != SEC_E_OK {
        ctx.finish(written)
    } else if established {
        ctx.finish(SEC_E_OK)
    } else {
        ctx.finish(SEC_I_CONTINUE_NEEDED)
    }
}

/// Fill `pfContextAttr` and `ptsExpiry`.
///
/// The attribute word is zero: every `ISC_RET_*` bit names an optional service
/// (delegation, mutual auth, extended error, stream sizes) and WIE negotiates
/// none of them, so claiming one would be a lie a caller acts on. Whether the
/// context completed is carried by the `SECURITY_STATUS`, which is where SSPI
/// reports it.
fn write_context_attrs(
    ctx: &mut HandlerContext<'_>,
    context_attr: u64,
    pts_expiry: u64,
) -> Result<()> {
    let engine = &mut *ctx.engine;
    if context_attr != 0 {
        write_u32(engine, context_attr, 0)?;
    }
    if pts_expiry != 0 {
        write_u64(engine, pts_expiry, u64::MAX)?;
    }
    Ok(())
}

/// `SECURITY_STATUS AcceptSecurityContext(...)` — the server side.
pub(crate) fn handle_accept_security_context(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let ph_credential = arg(&mut *ctx.engine, 0)?;
    let ph_context = arg(&mut *ctx.engine, 1)?;
    let input_desc = arg(&mut *ctx.engine, 2)?;
    let ph_new_context = arg(&mut *ctx.engine, 5)?;
    let output_desc = arg(&mut *ctx.engine, 6)?;
    let context_attr = arg(&mut *ctx.engine, 7)?;
    let pts_expiry = arg(&mut *ctx.engine, 8)?;

    if ph_credential == 0 || input_desc == 0 || output_desc == 0 {
        return ctx.finish(SEC_E_INVALID_HANDLE);
    }
    let credential_handle = read_u64(&mut *ctx.engine, ph_credential)
        .context("failed to read the credential handle")?;
    let Some(credential) = ctx.state.secur32().credential(credential_handle).cloned() else {
        return ctx.finish(SEC_E_INVALID_HANDLE);
    };
    let Some(input) = read_token(ctx, input_desc)? else {
        return ctx.finish(SEC_E_INVALID_TOKEN);
    };
    let existing = if ph_context == 0 {
        None
    } else {
        read_u64(&mut *ctx.engine, ph_context).ok()
    };
    let timestamp = filetime_now();

    match credential.package.resolve() {
        Package::Kerberos => {
            let mut inner = match existing
                .and_then(|handle| ctx.state.secur32().take_context(handle))
            {
                Some(SecurityContext::Kerberos { inner, .. }) => inner,
                _ => KerberosContext::server(&credential.password, "WIE.LOCAL", timestamp ^ 0x5a5a),
            };
            let token = match inner.advance(Some(&input), &credential.user, timestamp) {
                Ok(token) => token,
                Err(error) => return ctx.finish(security_status_for(error.code)),
            };
            let handle = ctx
                .state
                .secur32()
                .alloc_context(SecurityContext::Kerberos {
                    inner,
                    principal: credential.user.clone(),
                });
            write_new_context(ctx, ph_new_context, handle)?;
            let hr = write_token(ctx, output_desc, &token)?;
            let established = context_is_established(ctx, handle);
            write_context_attrs(ctx, context_attr, pts_expiry)?;
            finish_step(ctx, hr, established)
        }
        Package::Ntlm | Package::Negotiate => match existing {
            // Step 1: a Type 1 in, a Type 2 out.
            None => {
                if NegotiateMessage::parse(&input).is_err() {
                    return ctx.finish(SEC_E_INVALID_TOKEN);
                }
                let server_challenge = client_challenge_from(timestamp ^ 0x1234, 0x5eed);
                let challenge = ChallengeMessage::server(
                    server_challenge,
                    &credential.domain,
                    "WIE-HOST",
                    timestamp,
                );
                let handle = ctx.state.secur32().alloc_context(SecurityContext::Ntlm {
                    established: false,
                    credential,
                    server_challenge,
                });
                write_new_context(ctx, ph_new_context, handle)?;
                let hr = write_token(ctx, output_desc, &challenge.encode())?;
                write_context_attrs(ctx, context_attr, pts_expiry)?;
                ctx.finish(if hr != SEC_E_OK {
                    hr
                } else {
                    SEC_I_CONTINUE_NEEDED
                })
            }
            // Step 2: a Type 3 in, verified against the challenge this side minted.
            Some(handle) => {
                let Some(SecurityContext::Ntlm {
                    server_challenge,
                    credential: stored,
                    ..
                }) = ctx.state.secur32().context_clone(handle)
                else {
                    return ctx.finish(SEC_E_INVALID_HANDLE);
                };
                ctx.state.secur32().free_ctxt(handle);
                let authenticate = match AuthenticateMessage::parse(&input) {
                    Ok(message) => message,
                    Err(_) => return ctx.finish(SEC_E_INVALID_TOKEN),
                };
                // The identity in the message is the one being authenticated, so
                // the key comes from *that* user's password, not the request's.
                let response_key =
                    ntlm::ntowf_v2(&stored.password, &authenticate.user, &authenticate.domain);
                match ntlm::verify_response(&authenticate, &response_key, &server_challenge) {
                    Ok(()) => {}
                    Err(NtlmError::AuthenticationFailed) => {
                        return ctx.finish(SEC_E_LOGON_DENIED);
                    }
                    Err(_) => return ctx.finish(SEC_E_INVALID_TOKEN),
                }
                let handle = ctx.state.secur32().alloc_context(SecurityContext::Ntlm {
                    established: true,
                    credential: Credential {
                        user: authenticate.user.clone(),
                        domain: authenticate.domain.clone(),
                        ..stored
                    },
                    server_challenge,
                });
                write_new_context(ctx, ph_new_context, handle)?;
                let hr = write_token(ctx, output_desc, &[])?;
                write_context_attrs(ctx, context_attr, pts_expiry)?;
                finish_step(ctx, hr, true)
            }
        },
    }
}

/// `SECURITY_STATUS QueryContextAttributes(PCtxtHandle phContext, ULONG
/// ulAttribute, PVOID pBuffer)`.
///
/// Supports the three attributes an application uses to size its buffers and to
/// label a session: `SECPKG_ATTR_SIZES`, `SECPKG_ATTR_NAMES` and
/// `SECPKG_ATTR_PACKAGE_INFO`. Anything else stays `SEC_E_UNSUPPORTED_FUNCTION`
/// rather than returning a zeroed struct a caller would read as "no limits".
pub(crate) fn handle_query_context_attributes(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    if let Some(done) = schannel::query(ctx)? {
        return Ok(done);
    }
    let ph_context = arg(&mut *ctx.engine, 0)?;
    let attribute = u32::try_from(arg(&mut *ctx.engine, 1)?).unwrap_or(u32::MAX);
    let buffer = arg(&mut *ctx.engine, 2)?;
    if ph_context == 0 || buffer == 0 {
        return ctx.finish(SEC_E_INVALID_HANDLE);
    }
    let handle = read_u64(&mut *ctx.engine, ph_context).context("failed to read the context")?;
    let Some(context) = ctx.state.secur32().context_clone(handle) else {
        return ctx.finish(SEC_E_INVALID_HANDLE);
    };

    match attribute {
        SECPKG_ATTR_SIZES => {
            // SecPkgContext_Sizes { cbMaxToken, cbMaxSignature, cbBlockSize,
            // cbSecurityTrailer } — 16 bytes.
            let engine = &mut *ctx.engine;
            write_u32(engine, buffer, 16_384)?;
            write_u32(engine, buffer + 4, 16)?;
            write_u32(engine, buffer + 8, 0)?;
            write_u32(engine, buffer + 0x0C, 16)?;
            ctx.finish(SEC_E_OK)
        }
        SECPKG_ATTR_NAMES => {
            // SecPkgContext_NamesW { LPWSTR sUserName } — a heap string.
            let name = match &context {
                SecurityContext::Ntlm { credential, .. } => {
                    format!("{}\\{}", credential.domain, credential.user)
                }
                SecurityContext::Kerberos { principal, .. } => principal.clone(),
            };
            let mut bytes = Vec::with_capacity((name.len() + 1) * 2);
            for unit in name.encode_utf16() {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            bytes.extend_from_slice(&0_u16.to_le_bytes());
            let allocated = ctx
                .state
                .heap_state
                .heap
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .alloc_coherent(&mut *ctx.engine, u64::try_from(bytes.len()).unwrap_or(0));
            if allocated == 0 {
                return ctx.finish(SEC_E_INTERNAL_ERROR);
            }
            ctx.engine
                .mem_write(allocated, &bytes)
                .context("failed to write the context user name")?;
            write_u64(&mut *ctx.engine, buffer, allocated)?;
            ctx.finish(SEC_E_OK)
        }
        SECPKG_ATTR_PACKAGE_INFO => {
            // A minimal SecPkgContext_PackageInfoW: a pointer to a SecPkgInfoW the
            // caller frees with FreeContextBuffer.
            let info = ctx
                .state
                .heap_state
                .heap
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .alloc_coherent(&mut *ctx.engine, 0x20);
            if info == 0 {
                return ctx.finish(SEC_E_INTERNAL_ERROR);
            }
            // SecPkgInfoW: fCapabilities @0x00, wVersion @0x04, wRPCID @0x06,
            // cbMaxToken @0x08, pszName @0x10, pszComment @0x18.
            let mut name_bytes = Vec::new();
            for unit in context.package_name().encode_utf16() {
                name_bytes.extend_from_slice(&unit.to_le_bytes());
            }
            name_bytes.extend_from_slice(&0_u16.to_le_bytes());
            let name_va = ctx
                .state
                .heap_state
                .heap
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .alloc_coherent(
                    &mut *ctx.engine,
                    u64::try_from(name_bytes.len()).unwrap_or(0),
                );
            if name_va == 0 {
                return ctx.finish(SEC_E_INTERNAL_ERROR);
            }
            ctx.engine
                .mem_write(name_va, &name_bytes)
                .context("failed to write the package name")?;
            let engine = &mut *ctx.engine;
            write_u32(engine, info, 0x0001_0000)?;
            write_u32(engine, info + 0x08, 16_384)?;
            write_u64(engine, info + 0x10, name_va)?;
            write_u64(engine, buffer, info)?;
            ctx.finish(SEC_E_OK)
        }
        _ => ctx.finish(SEC_E_UNSUPPORTED_FUNCTION),
    }
}
