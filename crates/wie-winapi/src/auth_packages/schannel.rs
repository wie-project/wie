//! Schannel: the TLS client behind SSPI, on rustls.
//!
//! A program that uses Schannel owns the socket. It hands the bytes it received
//! to `InitializeSecurityContext` until the handshake is over, then to
//! `DecryptMessage`, and sends what the calls give back. rustls works the same
//! way, on readers and writers, so a call here is one trip through it.
//!
//! The certificate of the peer goes back as a `CERT_CONTEXT`, which belongs to
//! `crypt32.dll`: guest code, so the guest makes it ([`remote_certificate`]).
//!
//! shortcut: TLS 1.2 only, like Schannel in Windows 10. TLS 1.3 needs the
//! `SEC_I_RENEGOTIATE` round trips; add it when a server refuses 1.2.
//! shortcut: no server side and no client certificates; add them when a program
//! listens for TLS or signs in with a certificate.

use std::io::{Read as _, Write as _};
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    AlertDescription, CertificateError, CipherSuite, ClientConfig, ClientConnection,
    DigitallySignedStruct, Error, SignatureScheme,
};

use super::sspi;
use crate::guest_call::{self, Arg, CallFrame, Outcome, Step, Verdict};
use crate::guest_memory::{read_u32, read_u64, write_u32, write_u64};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

const SEC_E_OK: u64 = 0;
const SEC_I_CONTINUE_NEEDED: u64 = 0x0009_0312;
const SEC_I_CONTEXT_EXPIRED: u64 = 0x0009_0317;
const SEC_E_INVALID_HANDLE: u64 = 0x8009_0301;
const SEC_E_UNSUPPORTED_FUNCTION: u64 = 0x8009_0302;
const SEC_E_INTERNAL_ERROR: u64 = 0x8009_0304;
const SEC_E_INVALID_TOKEN: u64 = 0x8009_0308;
const SEC_E_INCOMPLETE_MESSAGE: u64 = 0x8009_0318;
const SEC_E_WRONG_PRINCIPAL: u64 = 0x8009_0322;
const SEC_E_UNTRUSTED_ROOT: u64 = 0x8009_0325;
const SEC_E_ILLEGAL_MESSAGE: u64 = 0x8009_0326;
const SEC_E_CERT_UNKNOWN: u64 = 0x8009_0327;
const SEC_E_CERT_EXPIRED: u64 = 0x8009_0328;
const SEC_E_ENCRYPT_FAILURE: u64 = 0x8009_0329;
const SEC_E_DECRYPT_FAILURE: u64 = 0x8009_0330;
const SEC_E_ALGORITHM_MISMATCH: u64 = 0x8009_0331;

const SECBUFFER_EMPTY: u32 = 0;
const SECBUFFER_DATA: u32 = 1;
const SECBUFFER_TOKEN: u32 = 2;
const SECBUFFER_EXTRA: u32 = 5;
const SECBUFFER_STREAM_TRAILER: u32 = 6;
const SECBUFFER_STREAM_HEADER: u32 = 7;
const SECBUFFER_APPLICATION_PROTOCOLS: u32 = 18;
/// The high bits are flags such as `SECBUFFER_READONLY`.
const SECBUFFER_TYPE: u32 = 0x0FFF_FFFF;

const SECPKG_ATTR_SIZES: u32 = 0;
const SECPKG_ATTR_STREAM_SIZES: u32 = 4;
const SECPKG_ATTR_APPLICATION_PROTOCOL: u32 = 35;
const SECPKG_ATTR_REMOTE_CERT_CONTEXT: u32 = 0x53;
const SECPKG_ATTR_CONNECTION_INFO: u32 = 0x5A;
const SECPKG_ATTR_CIPHER_INFO: u32 = 0x64;

const SECPKG_CRED_INBOUND: u64 = 1;
const SCH_CRED_NO_SERVERNAME_CHECK: u32 = 0x4;
const SCH_CRED_MANUAL_CRED_VALIDATION: u32 = 0x8;
const ISC_REQ_MANUAL_CRED_VALIDATION: u32 = 0x0008_0000;
/// The requests every context here meets: replay and sequence detection,
/// confidentiality, supplied credentials, allocated memory, extended errors,
/// stream, integrity, manual validation. The `ISC_RET_*` bits are the same.
const ISC_MET: u32 = 0x0009_C19C;

const RECORD_HEADER: usize = 5;
const MAX_PLAINTEXT: usize = 16_384;
/// The largest record TLS allows, with its header.
const MAX_RECORD: usize = RECORD_HEADER + MAX_PLAINTEXT + 2048;
/// More than any flight of a handshake.
const MAX_INPUT: u32 = 1 << 20;

/// What `AcquireCredentialsHandle` was asked for.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TlsCredential {
    flags: u32,
}

/// One TLS connection.
#[derive(Debug)]
pub(crate) struct TlsContext {
    connection: ClientConnection,
    /// `ApplyControlToken(SCHANNEL_SHUTDOWN)` came: the next step says goodbye.
    closing: bool,
}

/// Whether `name` is one of the names of this package.
pub(crate) fn is_package(name: &str) -> bool {
    [
        "Microsoft Unified Security Protocol Provider",
        "Schannel",
        "Default TLS SSP",
    ]
    .iter()
    .any(|known| known.eq_ignore_ascii_case(name))
}

/// The checks of a certificate the caller left to Schannel.
#[derive(Debug)]
struct Verifier {
    inner: Arc<WebPkiServerVerifier>,
    /// The caller looks at the certificate itself.
    manual: bool,
    any_name: bool,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if self.manual {
            return Ok(ServerCertVerified::assertion());
        }
        let verified = self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        );
        // The name is the last thing the inner verifier checks.
        match verified {
            Err(Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) if self.any_name => Ok(ServerCertVerified::assertion()),
            verified => verified,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// The configuration for a pair of checks to leave out. Kept for the life of the
/// process, so a second connection to a server resumes its session.
fn config(manual: bool, any_name: bool) -> Result<Arc<ClientConfig>> {
    static CONFIGS: [OnceLock<Arc<ClientConfig>>; 3] = [const { OnceLock::new() }; 3];
    let index = if manual { 0 } else { 1 + usize::from(any_name) };
    let slot = CONFIGS.get(index).context("a TLS configuration slot")?;
    if let Some(config) = slot.get() {
        return Ok(Arc::clone(config));
    }
    let mut provider = rustls_rustcrypto::provider();
    // Some servers refuse a hello with TLS 1.3 suites that does not offer 1.3.
    provider
        .cipher_suites
        .retain(|suite| matches!(suite, rustls::SupportedCipherSuite::Tls12(_)));
    let provider = Arc::new(provider);
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let inner = WebPkiServerVerifier::builder_with_provider(roots.into(), Arc::clone(&provider))
        .build()
        .context("build the certificate verifier")?;
    let config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS12])
        .context("build the TLS configuration")?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Verifier {
            inner,
            manual,
            any_name,
        }))
        .with_no_client_auth();
    Ok(Arc::clone(slot.get_or_init(|| Arc::new(config))))
}

impl TlsContext {
    fn new(
        credential: TlsCredential,
        target: &str,
        manual: bool,
        alpn: Vec<Vec<u8>>,
    ) -> Result<Self> {
        let any_name = credential.flags & SCH_CRED_NO_SERVERNAME_CHECK != 0;
        let manual = manual || credential.flags & SCH_CRED_MANUAL_CRED_VALIDATION != 0;
        let mut config = config(manual, any_name)?;
        let name = ServerName::try_from(target.trim_end_matches('.').to_owned());
        if !alpn.is_empty() || name.is_err() {
            let own = Arc::make_mut(&mut config);
            own.alpn_protocols = alpn;
            // A name that cannot be sent is not: the caller may have none.
            own.enable_sni = name.is_ok();
        }
        // Checked against the certificate unless the caller does that itself.
        let name = name.unwrap_or(ServerName::try_from("invalid").context("placeholder name")?);
        Ok(Self {
            connection: ClientConnection::new(config, name).context("start a TLS connection")?,
            closing: false,
        })
    }

    /// Hand one record to rustls.
    fn receive(&mut self, record: &[u8]) -> Result<rustls::IoState, Error> {
        let mut rest = record;
        while !rest.is_empty() {
            match self.connection.read_tls(&mut rest) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        self.connection.process_new_packets()
    }

    /// What there is to send.
    fn outgoing(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        while self.connection.wants_write() {
            if !matches!(self.connection.write_tls(&mut out), Ok(1..)) {
                break;
            }
        }
        out
    }

    /// Go on with the handshake. The status, the token for the peer, and how
    /// much of `input` was used.
    fn handshake(&mut self, input: &[u8]) -> (u64, Vec<u8>, usize) {
        let mut used = 0;
        while self.connection.is_handshaking() {
            let rest = input.get(used..).unwrap_or(&[]);
            let Some(length) = record_length(rest) else {
                break;
            };
            used += length;
            if let Err(error) = self.receive(rest.get(..length).unwrap_or(&[])) {
                tracing::warn!(%error, "TLS handshake failed");
                // The alert that tells the peer why.
                return (status_of(&error), self.outgoing(), used);
            }
        }
        let status = if !self.connection.is_handshaking() {
            SEC_E_OK
        } else if used == 0 && !input.is_empty() {
            SEC_E_INCOMPLETE_MESSAGE
        } else {
            SEC_I_CONTINUE_NEEDED
        };
        (status, self.outgoing(), used)
    }

    /// Encrypt `data`, one record's worth at most.
    fn seal(&mut self, data: &[u8]) -> Option<Vec<u8>> {
        self.connection.writer().write_all(data).ok()?;
        Some(self.outgoing())
    }

    /// Decrypt the record `record`. `None` in place of the data when the peer
    /// closed the connection.
    fn open(&mut self, record: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        let state = self.receive(record)?;
        let mut plain = vec![0; state.plaintext_bytes_to_read()];
        if plain.is_empty() {
            return Ok((!state.peer_has_closed()).then_some(plain));
        }
        let read = self.connection.reader().read(&mut plain).unwrap_or(0);
        plain.truncate(read);
        Ok(Some(plain))
    }

    /// What a record carries around the data: before and after it.
    fn overhead(&self) -> (usize, usize) {
        match self.suite() {
            // The nonce of a GCM record goes with it, a ChaCha20 one is implied.
            Some(suite) if suite.chacha => (RECORD_HEADER, 16),
            _ => (RECORD_HEADER + 8, 16),
        }
    }

    fn suite(&self) -> Option<Suite> {
        let suite = self.connection.negotiated_cipher_suite()?.suite();
        Some(Suite::new(suite))
    }
}

/// The length of the whole record at the front of `bytes`, if all of it is there.
fn record_length(bytes: &[u8]) -> Option<usize> {
    let (high, low) = (*bytes.get(3)?, *bytes.get(4)?);
    let length = RECORD_HEADER + usize::from(u16::from_be_bytes([high, low]));
    (bytes.len() >= length).then_some(length)
}

fn status_of(error: &Error) -> u64 {
    match error {
        Error::InvalidCertificate(why) => match why {
            CertificateError::UnknownIssuer => SEC_E_UNTRUSTED_ROOT,
            CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
                SEC_E_CERT_EXPIRED
            }
            CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => {
                SEC_E_WRONG_PRINCIPAL
            }
            _ => SEC_E_CERT_UNKNOWN,
        },
        Error::PeerIncompatible(_)
        | Error::AlertReceived(
            AlertDescription::HandshakeFailure | AlertDescription::ProtocolVersion,
        ) => SEC_E_ALGORITHM_MISMATCH,
        Error::DecryptError => SEC_E_DECRYPT_FAILURE,
        _ => SEC_E_ILLEGAL_MESSAGE,
    }
}

/// What a TLS 1.2 suite is made of, in the terms of the CryptoAPI.
#[derive(Debug, Clone, Copy)]
struct Suite {
    id: u32,
    name: &'static str,
    chacha: bool,
    key_bits: u32,
    hash_bits: u32,
    certificate: &'static str,
}

impl Suite {
    fn new(suite: CipherSuite) -> Self {
        use CipherSuite as C;
        let id = u32::from(u16::from(suite));
        let ecdsa = matches!(
            suite,
            C::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256
                | C::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384
                | C::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256
        );
        let chacha = matches!(
            suite,
            C::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256
                | C::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256
        );
        let sha384 = matches!(
            suite,
            C::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384 | C::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384
        );
        Self {
            id,
            name: suite.as_str().unwrap_or(""),
            chacha,
            key_bits: if chacha || sha384 { 256 } else { 128 },
            hash_bits: if sha384 { 384 } else { 256 },
            certificate: if ecdsa { "ECDSA" } else { "RSA" },
        }
    }
}

/// `SP_PROT_TLS1_2_CLIENT`.
const PROTOCOL: u32 = 0x800;

/// `SecPkgContext_ConnectionInfo`.
fn connection_info(suite: Suite) -> Vec<u8> {
    const CALG_AES_128: u32 = 0x660E;
    const CALG_AES_256: u32 = 0x6610;
    const CALG_SHA_256: u32 = 0x800C;
    const CALG_SHA_384: u32 = 0x800D;
    const CALG_ECDH_EPHEM: u32 = 0xAE06;
    let cipher = match (suite.chacha, suite.key_bits) {
        // The CryptoAPI has no number for ChaCha20.
        (true, _) => 0,
        (false, 128) => CALG_AES_128,
        (false, _) => CALG_AES_256,
    };
    let hash = if suite.hash_bits == 384 {
        CALG_SHA_384
    } else {
        CALG_SHA_256
    };
    [
        PROTOCOL,
        cipher,
        suite.key_bits,
        hash,
        suite.hash_bits,
        CALG_ECDH_EPHEM,
        255,
    ]
    .iter()
    .flat_map(|field| field.to_le_bytes())
    .collect()
}

/// `SecPkgContext_CipherInfo`.
fn cipher_info(suite: Suite) -> Vec<u8> {
    let mut out = Vec::new();
    let numbers = |out: &mut Vec<u8>, values: &[u32]| {
        out.extend(values.iter().flat_map(|value| value.to_le_bytes()));
    };
    let text = |out: &mut Vec<u8>, value: &str| {
        let units = value.encode_utf16().chain(std::iter::repeat(0)).take(64);
        out.extend(units.flat_map(u16::to_le_bytes));
    };
    numbers(&mut out, &[1, 0x0303, suite.id, suite.id]);
    text(&mut out, suite.name);
    text(
        &mut out,
        if suite.chacha {
            "CHACHA20_POLY1305"
        } else {
            "AES"
        },
    );
    numbers(&mut out, &[suite.key_bits, 16]);
    text(
        &mut out,
        if suite.hash_bits == 384 {
            "SHA384"
        } else {
            "SHA256"
        },
    );
    numbers(&mut out, &[suite.hash_bits]);
    text(&mut out, "ECDH");
    numbers(&mut out, &[0, 0]);
    text(&mut out, suite.certificate);
    numbers(&mut out, &[0]);
    out
}

/// One entry of a `SecBufferDesc`.
#[derive(Debug, Clone, Copy)]
struct SecBuffer {
    /// Where the entry itself is.
    entry: u64,
    kind: u32,
    length: u32,
    data: u64,
}

impl SecBuffer {
    fn read_all(ctx: &mut HandlerContext<'_>, desc: u64) -> Result<Vec<Self>> {
        if desc == 0 {
            return Ok(Vec::new());
        }
        let engine = &mut *ctx.engine;
        let count = read_u32(engine, desc.wrapping_add(4)).context("SecBufferDesc::cBuffers")?;
        let first = read_u64(engine, desc.wrapping_add(8)).context("SecBufferDesc::pBuffers")?;
        (0..u64::from(count.min(16)))
            .map(|index| {
                let entry = first.wrapping_add(index * 16);
                Ok(Self {
                    entry,
                    length: read_u32(engine, entry).context("SecBuffer::cbBuffer")?,
                    kind: read_u32(engine, entry.wrapping_add(4))
                        .context("SecBuffer::BufferType")?
                        & SECBUFFER_TYPE,
                    data: read_u64(engine, entry.wrapping_add(8)).context("SecBuffer::pvBuffer")?,
                })
            })
            .collect()
    }

    fn bytes(self, ctx: &mut HandlerContext<'_>) -> Result<Vec<u8>> {
        let length = if self.data == 0 {
            0
        } else {
            self.length.min(MAX_INPUT)
        };
        let mut bytes = vec![0; usize::try_from(length)?];
        ctx.engine
            .mem_read(self.data, &mut bytes)
            .context("read a SecBuffer")?;
        Ok(bytes)
    }

    fn write(
        self,
        ctx: &mut HandlerContext<'_>,
        kind: u32,
        data: u64,
        length: usize,
    ) -> Result<()> {
        write_u32(ctx.engine, self.entry, u32::try_from(length)?)?;
        write_u32(ctx.engine, self.entry.wrapping_add(4), kind)?;
        write_u64(ctx.engine, self.entry.wrapping_add(8), data)
    }
}

fn find(buffers: &[SecBuffer], kind: u32) -> Option<SecBuffer> {
    buffers.iter().find(|buffer| buffer.kind == kind).copied()
}

/// The protocol names in a `SEC_APPLICATION_PROTOCOLS`.
fn application_protocols(bytes: &[u8]) -> Vec<Vec<u8>> {
    // ProtocolListsSize, ProtoNegoExt, ProtocolListSize, then the names, each
    // behind its length.
    let mut rest = bytes.get(10..).unwrap_or(&[]);
    let mut names = Vec::new();
    while let Some((&length, tail)) = rest.split_first() {
        let Some((name, tail)) = tail.split_at_checked(usize::from(length)) else {
            break;
        };
        names.push(name.to_vec());
        rest = tail;
    }
    names
}

/// `AcquireCredentialsHandle` for this package.
pub(super) fn acquire(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let usage = arg(&mut *ctx.engine, 2)?;
    let auth_data = arg(&mut *ctx.engine, 4)?;
    let handle_out = arg(&mut *ctx.engine, 7)?;
    let expiry = arg(&mut *ctx.engine, 8)?;
    if usage & 3 == SECPKG_CRED_INBOUND {
        return ctx.finish(SEC_E_UNSUPPORTED_FUNCTION);
    }
    let mut credential = TlsCredential::default();
    if auth_data != 0 {
        // `dwFlags` of a `SCHANNEL_CRED`, and of a `SCH_CREDENTIALS` (version 5).
        let version = read_u32(ctx.engine, auth_data).context("SCHANNEL_CRED::dwVersion")?;
        let flags = if version == 5 { 52 } else { 72 };
        credential.flags = read_u32(ctx.engine, auth_data.wrapping_add(flags))
            .context("SCHANNEL_CRED::dwFlags")?;
    }
    let handle = ctx.state.secur32().alloc_tls_credential(credential);
    write_u64(ctx.engine, handle_out, handle)?;
    write_u64(ctx.engine, handle_out.wrapping_add(8), handle)?;
    if expiry != 0 {
        write_u64(ctx.engine, expiry, i64::MAX.cast_unsigned())?;
    }
    ctx.finish(SEC_E_OK)
}

/// `InitializeSecurityContext`, when its credential or context is one of ours.
pub(super) fn initialize(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
) -> Result<Option<WinApiHandlerResult>> {
    let handle_at = |ctx: &mut HandlerContext<'_>, index| -> Result<Option<u64>> {
        let at = arg(&mut *ctx.engine, index)?;
        Ok(if at == 0 {
            None
        } else {
            Some(read_u64(ctx.engine, at)?)
        })
    };
    let credential = handle_at(ctx, 0)?;
    let context = handle_at(ctx, 1)?;
    let credential = credential.and_then(|handle| ctx.state.secur32().tls_credential(handle));
    let known = context.filter(|&handle| ctx.state.secur32().tls_context(handle).is_some());
    if credential.is_none() && known.is_none() {
        return Ok(None);
    }
    if context.is_some() && known.is_none() {
        return ctx.finish(SEC_E_INVALID_HANDLE).map(Some);
    }

    let target = arg(&mut *ctx.engine, 2)?;
    let asked = arg(&mut *ctx.engine, 3)? as u32;
    let input = arg(&mut *ctx.engine, 6)?;
    let context_out = arg(&mut *ctx.engine, 8)?;
    let output = arg(&mut *ctx.engine, 9)?;
    let attributes = arg(&mut *ctx.engine, 10)?;
    let expiry = arg(&mut *ctx.engine, 11)?;
    let input = SecBuffer::read_all(ctx, input)?;

    let handle = match known {
        Some(handle) => handle,
        None => {
            let target = if target == 0 {
                String::new()
            } else {
                let read = if wide {
                    crate::kernel32::read_wide_string_from_cpu
                } else {
                    crate::kernel32::read_ansi_string_from_cpu
                };
                read(ctx.engine, target, 1024).unwrap_or_default()
            };
            let alpn = match find(&input, SECBUFFER_APPLICATION_PROTOCOLS) {
                Some(buffer) => application_protocols(&buffer.bytes(ctx)?),
                None => Vec::new(),
            };
            let manual = asked & ISC_REQ_MANUAL_CRED_VALIDATION != 0;
            let made = TlsContext::new(credential.unwrap_or_default(), &target, manual, alpn);
            match made {
                Ok(context) => ctx.state.secur32().alloc_tls_context(context),
                Err(error) => {
                    tracing::warn!(target, %error, "no TLS connection");
                    return ctx.finish(SEC_E_INTERNAL_ERROR).map(Some);
                }
            }
        }
    };
    let token = find(&input, SECBUFFER_TOKEN);
    let bytes = match token {
        Some(buffer) => buffer.bytes(ctx)?,
        None => Vec::new(),
    };
    let Some(context) = ctx.state.secur32().tls_context(handle) else {
        return ctx.finish(SEC_E_INVALID_HANDLE).map(Some);
    };
    let (status, reply, used) = if context.closing {
        context.connection.send_close_notify();
        (SEC_E_OK, context.outgoing(), 0)
    } else {
        context.handshake(&bytes)
    };

    if context_out != 0 {
        write_u64(ctx.engine, context_out, handle)?;
        write_u64(ctx.engine, context_out.wrapping_add(8), handle)?;
    }
    if attributes != 0 {
        write_u32(ctx.engine, attributes, asked & ISC_MET)?;
    }
    if expiry != 0 {
        write_u64(ctx.engine, expiry, i64::MAX.cast_unsigned())?;
    }
    if status == SEC_E_INCOMPLETE_MESSAGE {
        return ctx.finish(status).map(Some);
    }
    let left = bytes.len().saturating_sub(used);
    if let (Some(token), Some(spare), true) = (token, find(&input, SECBUFFER_EMPTY), left > 0) {
        let at = token.data.wrapping_add(used as u64);
        spare.write(ctx, SECBUFFER_EXTRA, at, left)?;
    }
    if output != 0 {
        let written = sspi::write_token(ctx, output, &reply)?;
        if written != SEC_E_OK {
            return ctx.finish(written).map(Some);
        }
    }
    ctx.finish(status).map(Some)
}

/// `EncryptMessage`: the data where it is, the rest of the record around it.
pub(crate) fn handle_encrypt_message(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let context = arg(&mut *ctx.engine, 0)?;
    let message = arg(&mut *ctx.engine, 2)?;
    let handle = read_u64(ctx.engine, context).context("EncryptMessage context")?;
    if ctx.state.secur32().tls_context(handle).is_none() {
        return ctx.finish(SEC_E_UNSUPPORTED_FUNCTION);
    }
    let buffers = SecBuffer::read_all(ctx, message)?;
    let (Some(header), Some(data), Some(trailer)) = (
        find(&buffers, SECBUFFER_STREAM_HEADER),
        find(&buffers, SECBUFFER_DATA),
        find(&buffers, SECBUFFER_STREAM_TRAILER),
    ) else {
        return ctx.finish(SEC_E_INVALID_TOKEN);
    };
    let plain = data.bytes(ctx)?;
    let Some(context) = ctx.state.secur32().tls_context(handle) else {
        return ctx.finish(SEC_E_INVALID_HANDLE);
    };
    let (before, after) = context.overhead();
    if plain.is_empty()
        || plain.len() > MAX_PLAINTEXT
        || (header.length as usize) < before
        || (trailer.length as usize) < after
    {
        return ctx.finish(SEC_E_ENCRYPT_FAILURE);
    }
    let record = context.seal(&plain).unwrap_or_default();
    let parts = record
        .split_at_checked(before)
        .and_then(|(head, rest)| Some((head, rest.split_at_checked(plain.len())?)));
    let Some((head, (body, tail))) = parts.filter(|(_, (_, tail))| tail.len() == after) else {
        return ctx.finish(SEC_E_ENCRYPT_FAILURE);
    };
    for (buffer, kind, part) in [
        (header, SECBUFFER_STREAM_HEADER, head),
        (data, SECBUFFER_DATA, body),
        (trailer, SECBUFFER_STREAM_TRAILER, tail),
    ] {
        ctx.engine
            .mem_write(buffer.data, part)
            .context("write a TLS record")?;
        buffer.write(ctx, kind, buffer.data, part.len())?;
    }
    ctx.finish(SEC_E_OK)
}

/// `DecryptMessage`: the first record of the data, in place; what follows it is
/// left in a `SECBUFFER_EXTRA`.
pub(crate) fn handle_decrypt_message(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let context = arg(&mut *ctx.engine, 0)?;
    let message = arg(&mut *ctx.engine, 1)?;
    let handle = read_u64(ctx.engine, context).context("DecryptMessage context")?;
    if ctx.state.secur32().tls_context(handle).is_none() {
        return ctx.finish(SEC_E_UNSUPPORTED_FUNCTION);
    }
    let buffers = SecBuffer::read_all(ctx, message)?;
    let Some(input) = find(&buffers, SECBUFFER_DATA) else {
        return ctx.finish(SEC_E_INVALID_TOKEN);
    };
    let first = SecBuffer {
        length: input.length.min(MAX_RECORD as u32),
        ..input
    };
    let bytes = first.bytes(ctx)?;
    let Some(length) = record_length(&bytes) else {
        let oversized = bytes.len() == MAX_RECORD;
        return ctx.finish(if oversized {
            SEC_E_ILLEGAL_MESSAGE
        } else {
            SEC_E_INCOMPLETE_MESSAGE
        });
    };
    let Some(context) = ctx.state.secur32().tls_context(handle) else {
        return ctx.finish(SEC_E_INVALID_HANDLE);
    };
    let before = context.overhead().0.min(length);
    let opened = context.open(bytes.get(..length).unwrap_or(&[]));
    let (status, plain) = match opened {
        Ok(Some(plain)) => (SEC_E_OK, plain),
        Ok(None) => (SEC_I_CONTEXT_EXPIRED, Vec::new()),
        Err(error) => {
            tracing::warn!(%error, "a TLS record was refused");
            return ctx.finish(status_of(&error));
        }
    };
    let at = input.data.wrapping_add(before as u64);
    ctx.engine
        .mem_write(at, &plain)
        .context("write decrypted data")?;
    let end = before + plain.len();
    let left = (input.length as usize).saturating_sub(length);
    let extra = if left > 0 {
        SECBUFFER_EXTRA
    } else {
        SECBUFFER_EMPTY
    };
    let parts = [
        (SECBUFFER_STREAM_HEADER, 0, before),
        (SECBUFFER_DATA, before, plain.len()),
        (SECBUFFER_STREAM_TRAILER, end, length.saturating_sub(end)),
        (extra, length, left),
    ];
    for (buffer, (kind, offset, size)) in buffers.iter().zip(parts) {
        let at = input.data.wrapping_add(offset as u64);
        buffer.write(ctx, kind, at, size)?;
    }
    ctx.finish(status)
}

/// `ApplyControlToken`: `SCHANNEL_SHUTDOWN` is the one that matters.
pub(crate) fn handle_apply_control_token(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const SCHANNEL_SHUTDOWN: u32 = 1;
    let context = arg(&mut *ctx.engine, 0)?;
    let input = arg(&mut *ctx.engine, 1)?;
    let handle = read_u64(ctx.engine, context).context("ApplyControlToken context")?;
    let token = find(&SecBuffer::read_all(ctx, input)?, SECBUFFER_TOKEN);
    let shutdown = match token.filter(|token| token.length >= 4 && token.data != 0) {
        Some(token) => read_u32(ctx.engine, token.data)? == SCHANNEL_SHUTDOWN,
        None => false,
    };
    if let Some(context) = ctx.state.secur32().tls_context(handle) {
        context.closing |= shutdown;
    }
    ctx.finish(SEC_E_OK)
}

/// `QueryContextAttributes`, when the context is one of ours.
pub(super) fn query(ctx: &mut HandlerContext<'_>) -> Result<Option<WinApiHandlerResult>> {
    if let Some(frame) = guest_call::in_flight(ctx)? {
        return remote_certificate(ctx, &frame).map(Some);
    }
    let context = arg(&mut *ctx.engine, 0)?;
    let attribute = arg(&mut *ctx.engine, 1)? as u32;
    let buffer = arg(&mut *ctx.engine, 2)?;
    if context == 0 || buffer == 0 {
        return Ok(None);
    }
    let handle = read_u64(ctx.engine, context).context("QueryContextAttributes context")?;
    let Some(context) = ctx.state.secur32().tls_context(handle) else {
        return Ok(None);
    };
    let words = |values: &[u32]| -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect()
    };
    let (before, after) = context.overhead();
    let answer = match (attribute, context.suite()) {
        (SECPKG_ATTR_SIZES, _) => words(&[24_576, 0, 0, 0]),
        (SECPKG_ATTR_STREAM_SIZES, Some(_)) => words(&[
            u32::try_from(before)?,
            u32::try_from(after)?,
            u32::try_from(MAX_PLAINTEXT)?,
            4,
            16,
        ]),
        (SECPKG_ATTR_CONNECTION_INFO, Some(suite)) => connection_info(suite),
        (SECPKG_ATTR_CIPHER_INFO, Some(suite)) => cipher_info(suite),
        (SECPKG_ATTR_APPLICATION_PROTOCOL, _) => {
            let name = context.connection.alpn_protocol().unwrap_or(&[]);
            // SecPkgContext_ApplicationProtocol: success, ALPN.
            let mut out = words(&if name.is_empty() { [0, 0] } else { [1, 2] });
            out.push(u8::try_from(name.len()).unwrap_or(0));
            out.extend_from_slice(name);
            out.resize(8 + 256, 0);
            out
        }
        (SECPKG_ATTR_REMOTE_CERT_CONTEXT, _) => {
            let certificates = context.connection.peer_certificates().unwrap_or(&[]);
            // Each length and its bytes, the server's own certificate last.
            let mut blob = Vec::new();
            for certificate in certificates.iter().rev() {
                blob.extend_from_slice(&u32::try_from(certificate.len())?.to_le_bytes());
                blob.extend_from_slice(certificate);
            }
            if blob.is_empty() {
                return ctx.finish(SEC_E_INVALID_HANDLE).map(Some);
            }
            let size = blob.len() as u64;
            let copy = ctx
                .heap
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .alloc_coherent(&mut *ctx.engine, size);
            if copy == 0 {
                return ctx.finish(SEC_E_INTERNAL_ERROR).map(Some);
            }
            ctx.engine
                .mem_write(copy, &blob)
                .context("copy the peer's certificates")?;
            let frame = guest_call::open(ctx, [buffer, copy, size, 0])?;
            return remote_certificate(ctx, &frame).map(Some);
        }
        _ => {
            tracing::debug!(attribute, "TLS context attribute not served");
            return ctx.finish(SEC_E_UNSUPPORTED_FUNCTION).map(Some);
        }
    };
    ctx.engine
        .mem_write(buffer, &answer)
        .context("write a context attribute")?;
    ctx.finish(SEC_E_OK).map(Some)
}

/// Where `crypt32.dll` has the functions a certificate context is made with.
fn crypt32(state: &WinApiState) -> Option<[u64; 3]> {
    let module = state.module_state.loaded_modules.get("crypt32.dll")?;
    Some([
        module.get_export_va("CertOpenStore")?,
        module.get_export_va("CertAddEncodedCertificateToStore")?,
        module.get_export_va("CertCloseStore")?,
    ])
}

// The scratch block of `remote_certificate`. A callee's fifth and sixth argument
// are its first two words.
const FIFTH_ARG: u64 = 0;
const SIXTH_ARG: u64 = 8;
const STORE: u64 = 16;
const LEAF: u64 = 24;
const CURSOR: u64 = 32;
const LENGTH: u64 = 40;
const ENCODED: u64 = 48;
const LIBRARY: u64 = 56;

/// Put the peer's certificates in a memory store and answer the context of the
/// first one. The others stay with it: that is where a caller that builds the
/// chain looks for them. `crypt32.dll` is loaded for a program that has not done
/// so yet: .NET loads it for the first certificate it gets. The seeds are the caller's buffer, the copy of the
/// certificates and its size.
fn remote_certificate(
    ctx: &mut HandlerContext<'_>,
    frame: &CallFrame,
) -> Result<WinApiHandlerResult> {
    const CERT_STORE_PROV_MEMORY: u64 = 2;
    const CERT_STORE_CREATE_NEW_FLAG: u64 = 0x2000;
    const X509_ASN_ENCODING: u64 = 1;
    const OPEN: usize = 3;
    const NEXT: usize = 4;
    const CLOSE: usize = 7;

    fn begin(
        engine: &mut dyn wie_cpu::CpuEngine,
        state: &mut WinApiState,
        frame: &CallFrame,
    ) -> Result<Verdict> {
        for (word, value) in [(FIFTH_ARG, 0), (LEAF, 0), (CURSOR, frame.seeds[1])] {
            write_u64(engine, frame.scratch.wrapping_add(word), value)?;
        }
        if crypt32(state).is_some() {
            return Ok(Verdict::Jump(OPEN));
        }
        engine
            .mem_write(frame.scratch.wrapping_add(LIBRARY), b"crypt32.dll\0")
            .context("name crypt32.dll")?;
        Ok(Verdict::Continue)
    }

    fn loaded(
        _engine: &mut dyn wie_cpu::CpuEngine,
        state: &mut WinApiState,
        _frame: &CallFrame,
    ) -> Result<Verdict> {
        Ok(if crypt32(state).is_some() {
            Verdict::Continue
        } else {
            Verdict::Stop(SEC_E_INTERNAL_ERROR)
        })
    }

    fn next(
        engine: &mut dyn wie_cpu::CpuEngine,
        _state: &mut WinApiState,
        frame: &CallFrame,
    ) -> Result<Verdict> {
        const CERT_STORE_ADD_ALWAYS: u64 = 4;
        let end = frame.seeds[1].wrapping_add(frame.seeds[2]);
        let cursor = read_u64(engine, frame.scratch.wrapping_add(CURSOR))?;
        if cursor >= end {
            return Ok(Verdict::Jump(CLOSE));
        }
        let length = u64::from(read_u32(engine, cursor)?);
        let encoded = cursor.wrapping_add(4);
        let after = encoded.wrapping_add(length);
        // Only the last one is answered, so only its context is asked for.
        let context = if after >= end {
            frame.scratch.wrapping_add(LEAF)
        } else {
            0
        };
        for (word, value) in [
            (FIFTH_ARG, CERT_STORE_ADD_ALWAYS),
            (SIXTH_ARG, context),
            (CURSOR, after),
            (LENGTH, length),
            (ENCODED, encoded),
        ] {
            write_u64(engine, frame.scratch.wrapping_add(word), value)?;
        }
        Ok(Verdict::Continue)
    }

    // Zero only until `loaded` has run: the script is made anew on each entry.
    let [open, add, close] = crypt32(ctx.state).unwrap_or_default();
    let load = crate::dll_lifecycle::host_api(ctx.state, "LoadLibraryA")?;
    let library = frame.scratch.wrapping_add(LIBRARY);
    let zero = Arg::Value(0);
    let script = [
        Step::Host(begin),
        Step::Function {
            address: load,
            args: [Arg::Value(library), zero, zero, zero],
            result: None,
        },
        Step::Host(loaded),
        Step::Function {
            address: open,
            args: [
                Arg::Value(CERT_STORE_PROV_MEMORY),
                zero,
                zero,
                Arg::Value(CERT_STORE_CREATE_NEW_FLAG),
            ],
            result: Some(STORE),
        },
        Step::Host(next),
        Step::Function {
            address: add,
            args: [
                Arg::Scratch(STORE),
                Arg::Value(X509_ASN_ENCODING),
                Arg::Scratch(ENCODED),
                Arg::Scratch(LENGTH),
            ],
            result: None,
        },
        Step::Host(|_, _, _| Ok(Verdict::Jump(NEXT))),
        // The context keeps the store alive.
        Step::Function {
            address: close,
            args: [Arg::Scratch(STORE), zero, zero, zero],
            result: None,
        },
    ];
    if let Outcome::Pending(pending) = guest_call::drive(ctx, &script)? {
        return Ok(pending);
    }
    let certificate = read_u64(ctx.engine, frame.scratch.wrapping_add(LEAF))?;
    ctx.heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .free_coherent(&mut *ctx.engine, frame.seeds[1]);
    write_u64(ctx.engine, frame.seeds[0], certificate)?;
    ctx.finish(if certificate == 0 {
        SEC_E_INTERNAL_ERROR
    } else {
        SEC_E_OK
    })
}
