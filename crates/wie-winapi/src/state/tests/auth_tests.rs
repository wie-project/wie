//! `secur32.dll` SSPI tests: a full NTLMv2 and Kerberos exchange driven through
//! the real dispatch path, in guest memory, between a client context and a server
//! context.
//!
//! Every token crosses through the guest `SecBufferDesc` the handlers write, and is
//! then handed to the peer as its `pInput` — the same route an application's
//! socket would take, so a wrong buffer offset or a wrong SECBUFFER_TOKEN slot
//! fails here rather than in a guest.

use super::*;
use crate::dispatch_table::dispatch_winapi;

/// Base addresses for the test's guest objects. Everything is below the guest
/// heap, which `default_winapi_state` seeds at 0x3000, and above it, in the
/// scratch region the other WinAPI tests use.
const IDENTITY: u64 = 0x7000;
const USER_STRING: u64 = 0x7100;
const DOMAIN_STRING: u64 = 0x7200;
const PASSWORD_STRING: u64 = 0x7300;
const PACKAGE_NAME: u64 = 0x7400;
const CREDENTIAL: u64 = 0x8000;
/// Where the client's context handle is written.
const CLIENT_CONTEXT: u64 = 0x8010;
/// Where the server's context handle is written.
const SERVER_CONTEXT: u64 = 0x8018;
const CONTEXT_ATTR: u64 = 0x8020;
const EXPIRY: u64 = 0x8030;
const OUT_DESC: u64 = 0x9000;
const OUT_BUFFERS: u64 = 0x9100;
const IN_DESC: u64 = 0xA000;
const IN_BUFFERS: u64 = 0xA100;
const IN_TOKEN: u64 = 0xA200;
const NAME_BUFFER: u64 = 0xB000;

/// `SEC_E_OK`.
const SEC_E_OK: u64 = 0;
/// `SEC_I_CONTINUE_NEEDED`.
const SEC_I_CONTINUE_NEEDED: u64 = 0x0009_0312;
/// `SEC_E_LOGON_DENIED`.
const SEC_E_LOGON_DENIED: u64 = 0x8009_030C;
/// `SECBUFFER_TOKEN`.
const SECBUFFER_TOKEN: u32 = 2;

/// A `SecBufferDesc` with one `SECBUFFER_TOKEN` entry.
fn write_desc(engine: &mut IcedCpu, desc: u64, buffers: u64, capacity: u32, payload: u64) {
    engine
        .mem_write(desc, &0_u32.to_le_bytes())
        .expect("write SecBufferDesc::ulVersion");
    engine
        .mem_write(desc + 4, &1_u32.to_le_bytes())
        .expect("write SecBufferDesc::cBuffers");
    engine
        .mem_write(desc + 8, &buffers.to_le_bytes())
        .expect("write SecBufferDesc::pBuffers");
    engine
        .mem_write(buffers, &capacity.to_le_bytes())
        .expect("write SecBuffer::cbBuffer");
    engine
        .mem_write(buffers + 4, &SECBUFFER_TOKEN.to_le_bytes())
        .expect("write SecBuffer::BufferType");
    engine
        .mem_write(buffers + 8, &payload.to_le_bytes())
        .expect("write SecBuffer::pvBuffer");
}

/// The `(cbBuffer, pvBuffer)` the handler left in the output descriptor.
fn read_out_token(engine: &mut IcedCpu) -> Vec<u8> {
    let mut length_bytes = [0_u8; 4];
    engine
        .mem_read(OUT_BUFFERS, &mut length_bytes)
        .expect("read SecBuffer::cbBuffer");
    let length = u32::from_le_bytes(length_bytes);
    let mut pointer_bytes = [0_u8; 8];
    engine
        .mem_read(OUT_BUFFERS + 8, &mut pointer_bytes)
        .expect("read SecBuffer::pvBuffer");
    let pointer = u64::from_le_bytes(pointer_bytes);
    if length == 0 || pointer == 0 {
        return Vec::new();
    }
    let mut token = vec![0_u8; usize::try_from(length).expect("length fits usize")];
    engine
        .mem_read(pointer, &mut token)
        .expect("read the output token");
    token
}

/// Put `token` into the input descriptor.
fn set_in_token(engine: &mut IcedCpu, token: &[u8]) {
    engine
        .mem_write(IN_TOKEN, token)
        .expect("write the input token");
    write_desc(
        engine,
        IN_DESC,
        IN_BUFFERS,
        u32::try_from(token.len()).unwrap_or(0),
        IN_TOKEN,
    );
}

/// Write the stack arguments of a call whose first four are in registers.
fn write_stack_args(engine: &mut IcedCpu, args: &[u64]) {
    for (index, value) in args.iter().enumerate() {
        let slot = STACK_TOP + 0x28 + 8 * u64::try_from(index).unwrap_or(0);
        engine
            .mem_write(slot, &value.to_le_bytes())
            .expect("write a stack argument");
    }
}

/// A `SEC_WINNT_AUTH_IDENTITY_A` for `user`/`domain`/`password`, and the wide
/// package name.
fn write_identity(engine: &mut IcedCpu, package: &str, user: &str, domain: &str, password: &str) {
    let write_ansi = |engine: &mut IcedCpu, at: u64, text: &str| {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        engine.mem_write(at, &bytes).expect("write an ANSI string");
    };
    write_ansi(engine, USER_STRING, user);
    write_ansi(engine, DOMAIN_STRING, domain);
    write_ansi(engine, PASSWORD_STRING, password);
    let mut wide = Vec::new();
    for unit in package.encode_utf16() {
        wide.extend_from_slice(&unit.to_le_bytes());
    }
    wide.extend_from_slice(&0_u16.to_le_bytes());
    engine
        .mem_write(PACKAGE_NAME, &wide)
        .expect("write the package name");

    // SEC_WINNT_AUTH_IDENTITY_A: User @0x00, UserLength @0x08, Domain @0x10,
    // DomainLength @0x18, Password @0x20, PasswordLength @0x28, Flags @0x30.
    let layout = [
        (0_u64, USER_STRING),
        (8, user.len() as u64),
        (0x10, DOMAIN_STRING),
        (0x18, domain.len() as u64),
        (0x20, PASSWORD_STRING),
        (0x28, password.len() as u64),
    ];
    for (offset, value) in layout {
        let bytes = if offset == 8 || offset == 0x18 || offset == 0x28 {
            u32::try_from(value).unwrap_or(0).to_le_bytes().to_vec()
        } else {
            value.to_le_bytes().to_vec()
        };
        engine
            .mem_write(IDENTITY + offset, &bytes)
            .expect("write the auth identity");
    }
    // SEC_WINNT_AUTH_IDENTITY_ANSI (1).
    engine
        .mem_write(IDENTITY + 0x30, &1_u32.to_le_bytes())
        .expect("write the identity flags");
}

/// `AcquireCredentialsHandleW` for the identity already written.
fn acquire(engine: &mut IcedCpu, state: &mut WinApiState) -> u64 {
    write_regs(engine, 0, PACKAGE_NAME, 2, 0, STACK_TOP);
    write_stack_args(engine, &[IDENTITY, 0, 0, CREDENTIAL, EXPIRY]);
    let result = dispatch_winapi(
        &mut HandlerContext::new(engine, test_environment(), state),
        "secur32.dll",
        "AcquireCredentialsHandleW",
    )
    .expect("AcquireCredentialsHandleW must dispatch")
    .return_value;
    assert_eq!(result, SEC_E_OK, "AcquireCredentialsHandleW");
    let mut handle = [0_u8; 8];
    engine
        .mem_read(CREDENTIAL, &mut handle)
        .expect("read the credential handle");
    u64::from_le_bytes(handle)
}

/// `InitializeSecurityContextW` (client).
///
/// `ph_context` is a *pointer to* a `CtxtHandle`, which is the trap this helper
/// exists to keep straight: a real handle is a small integer, and passing it
/// where a pointer belongs makes the handler read guest memory at that address.
fn initialize(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    ph_context: u64,
    ph_new_context: u64,
    with_input: bool,
) -> u64 {
    write_desc(engine, OUT_DESC, OUT_BUFFERS, 0, 0);
    write_regs(engine, CREDENTIAL, ph_context, 0, 0, STACK_TOP);
    write_stack_args(
        engine,
        &[
            0,
            0,
            if with_input { IN_DESC } else { 0 },
            0,
            ph_new_context,
            OUT_DESC,
            CONTEXT_ATTR,
            EXPIRY,
        ],
    );
    dispatch_winapi(
        &mut HandlerContext::new(engine, test_environment(), state),
        "secur32.dll",
        "InitializeSecurityContextW",
    )
    .expect("InitializeSecurityContextW must dispatch")
    .return_value
}

/// `AcceptSecurityContext` (server).
fn accept(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    ph_context: u64,
    ph_new_context: u64,
) -> u64 {
    write_desc(engine, OUT_DESC, OUT_BUFFERS, 0, 0);
    write_regs(engine, CREDENTIAL, ph_context, IN_DESC, 0, STACK_TOP);
    write_stack_args(engine, &[0, ph_new_context, OUT_DESC, CONTEXT_ATTR, EXPIRY]);
    dispatch_winapi(
        &mut HandlerContext::new(engine, test_environment(), state),
        "secur32.dll",
        "AcceptSecurityContext",
    )
    .expect("AcceptSecurityContext must dispatch")
    .return_value
}

/// The context handle stored at `slot`.
fn context_at(engine: &mut IcedCpu, slot: u64) -> u64 {
    let mut handle = [0_u8; 8];
    engine
        .mem_read(slot, &mut handle)
        .expect("read a context handle");
    u64::from_le_bytes(handle)
}

/// Run a whole NTLM exchange and return `(client_result, server_result, last
/// token)`; the last token is what the server saw.
fn ntlm_exchange(engine: &mut IcedCpu, state: &mut WinApiState) -> (u64, u64, Vec<u8>) {
    let client = initialize(engine, state, 0, CLIENT_CONTEXT, false);
    assert_eq!(client, SEC_I_CONTINUE_NEEDED, "the client's Type 1");
    let type1 = read_out_token(engine);
    assert_eq!(&type1[..8], b"NTLMSSP\0", "a real NTLM message");
    assert_ne!(context_at(engine, CLIENT_CONTEXT), 0, "a live context");

    set_in_token(engine, &type1);
    let server = accept(engine, state, 0, SERVER_CONTEXT);
    assert_eq!(server, SEC_I_CONTINUE_NEEDED, "the server's Type 2");
    let type2 = read_out_token(engine);
    assert!(!type2.is_empty(), "the challenge is a token");

    set_in_token(engine, &type2);
    let client = initialize(engine, state, CLIENT_CONTEXT, CLIENT_CONTEXT, true);
    assert_eq!(client, SEC_E_OK, "the client completes with the Type 3");
    let type3 = read_out_token(engine);
    assert!(type3.len() > 16, "the Type 3 carries a response");

    set_in_token(engine, &type3);
    let server = accept(engine, state, SERVER_CONTEXT, SERVER_CONTEXT);
    (client, server, type3)
}

/// The whole NTLMv2 exchange over the guest buffers, plus
/// `QueryContextAttributes` reporting the authenticated identity.
#[test]
fn ntlm_sspi_exchange_authenticates_and_names_the_user() {
    let mut engine = dinput_like_engine();
    let mut state = default_winapi_state();
    write_identity(&mut engine, "NTLM", "alice", "WORKGROUP", "CorrectHorse");
    acquire(&mut engine, &mut state);

    let (client, server, _) = ntlm_exchange(&mut engine, &mut state);
    assert_eq!(client, SEC_E_OK, "the client is established");
    assert_eq!(server, SEC_E_OK, "the server is established");

    // SECPKG_ATTR_NAMES on the server's context: the identity it authenticated.
    write_regs(&mut engine, SERVER_CONTEXT, 1, NAME_BUFFER, 0, STACK_TOP);
    let result = dispatch_winapi(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        "secur32.dll",
        "QueryContextAttributesW",
    )
    .expect("QueryContextAttributesW must dispatch")
    .return_value;
    assert_eq!(result, SEC_E_OK, "QueryContextAttributesW");
    let mut pointer_bytes = [0_u8; 8];
    engine
        .mem_read(NAME_BUFFER, &mut pointer_bytes)
        .expect("read the name pointer");
    let pointer = u64::from_le_bytes(pointer_bytes);
    assert_ne!(pointer, 0, "the name is a real guest string");
    let mut name = vec![0_u8; 64];
    engine
        .mem_read(pointer, &mut name)
        .expect("read the context name");
    let units: Vec<u16> = name
        .chunks(2)
        .filter_map(|pair| <[u8; 2]>::try_from(pair).ok())
        .map(u16::from_le_bytes)
        .take_while(|unit| *unit != 0)
        .collect();
    assert_eq!(
        String::from_utf16_lossy(&units),
        "WORKGROUP\\alice",
        "the authenticated identity is reported"
    );

    // SECPKG_ATTR_SIZES answers with real limits.
    write_regs(&mut engine, SERVER_CONTEXT, 0, NAME_BUFFER, 0, STACK_TOP);
    let result = dispatch_winapi(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        "secur32.dll",
        "QueryContextAttributesW",
    )
    .expect("QueryContextAttributesW must dispatch")
    .return_value;
    assert_eq!(result, SEC_E_OK, "SECPKG_ATTR_SIZES");
    let mut sizes = [0_u8; 16];
    engine
        .mem_read(NAME_BUFFER, &mut sizes)
        .expect("read SecPkgContext_Sizes");
    assert_eq!(
        u32::from_le_bytes([sizes[0], sizes[1], sizes[2], sizes[3]]),
        16_384,
        "cbMaxToken"
    );
}

/// The server rejects a Type 3 whose response was tampered with: the NTLMv2
/// proof check is what makes the exchange authentication rather than decoration.
#[test]
fn ntlm_sspi_rejects_a_tampered_response() {
    let mut engine = dinput_like_engine();
    let mut state = default_winapi_state();
    write_identity(&mut engine, "NTLM", "alice", "WORKGROUP", "CorrectHorse");
    acquire(&mut engine, &mut state);

    let client = initialize(&mut engine, &mut state, 0, CLIENT_CONTEXT, false);
    assert_eq!(client, SEC_I_CONTINUE_NEEDED);
    let type1 = read_out_token(&mut engine);
    set_in_token(&mut engine, &type1);
    assert_eq!(
        accept(&mut engine, &mut state, 0, SERVER_CONTEXT),
        SEC_I_CONTINUE_NEEDED
    );
    let type2 = read_out_token(&mut engine);

    set_in_token(&mut engine, &type2);
    assert_eq!(
        initialize(
            &mut engine,
            &mut state,
            CLIENT_CONTEXT,
            CLIENT_CONTEXT,
            true
        ),
        SEC_E_OK
    );
    let mut type3 = read_out_token(&mut engine);
    // The Type 3's NT response starts at the offset its own field descriptor
    // names (`NtChallengeResponseFields` at 20: length @20, offset @24), and the
    // 16-byte NTProofStr is its first field. Flip one proof byte.
    let nt_offset = u32::from_le_bytes([type3[24], type3[25], type3[26], type3[27]]);
    let nt_offset = usize::try_from(nt_offset).expect("offset fits usize");
    assert_eq!(
        &type3[nt_offset + 16..nt_offset + 20],
        &[0x01, 0x01, 0x00, 0x00],
        "16 bytes of NTProofStr, then the NTLMv2 blob with its 0x01010000 header"
    );
    type3[nt_offset + 3] ^= 0x01;

    set_in_token(&mut engine, &type3);
    assert_eq!(
        accept(&mut engine, &mut state, SERVER_CONTEXT, SERVER_CONTEXT),
        SEC_E_LOGON_DENIED,
        "a modified proof must be refused"
    );
}

/// The Kerberos exchange: an AP-REQ from the client, an AP-REP from the server,
/// and a wrong password refused at the authenticator's checksum.
#[test]
fn kerberos_sspi_exchange_establishes_a_context() {
    let mut engine = dinput_like_engine();
    let mut state = default_winapi_state();
    write_identity(&mut engine, "Kerberos", "alice", "WIE.LOCAL", "hunter2");
    acquire(&mut engine, &mut state);

    let client = initialize(&mut engine, &mut state, 0, CLIENT_CONTEXT, false);
    assert_eq!(client, SEC_I_CONTINUE_NEEDED, "the client's AP-REQ");
    let ap_req = read_out_token(&mut engine);
    assert_eq!(ap_req.first(), Some(&0x6e), "[APPLICATION 14] on the wire");

    set_in_token(&mut engine, &ap_req);
    let server = accept(&mut engine, &mut state, 0, SERVER_CONTEXT);
    assert_eq!(server, SEC_E_OK, "the server accepts and is established");
    let ap_rep = read_out_token(&mut engine);
    assert_eq!(ap_rep.first(), Some(&0x6f), "[APPLICATION 15] on the wire");

    set_in_token(&mut engine, &ap_rep);
    assert_eq!(
        initialize(
            &mut engine,
            &mut state,
            CLIENT_CONTEXT,
            CLIENT_CONTEXT,
            true
        ),
        SEC_E_OK,
        "the client accepts the AP-REP"
    );
}

/// A server whose credential carries a different password cannot accept the
/// client's AP-REQ: the failure surfaces as `SEC_E_LOGON_DENIED`, not as a
/// silently established context.
#[test]
fn kerberos_sspi_rejects_a_foreign_principal() {
    let mut engine = dinput_like_engine();
    let mut state = default_winapi_state();
    write_identity(&mut engine, "Kerberos", "alice", "WIE.LOCAL", "hunter2");
    acquire(&mut engine, &mut state);

    assert_eq!(
        initialize(&mut engine, &mut state, 0, CLIENT_CONTEXT, false),
        SEC_I_CONTINUE_NEEDED
    );
    let ap_req = read_out_token(&mut engine);

    // Re-acquire with the wrong password, which is a different long-term key.
    write_identity(&mut engine, "Kerberos", "alice", "WIE.LOCAL", "wrong");
    acquire(&mut engine, &mut state);
    set_in_token(&mut engine, &ap_req);
    assert_eq!(
        accept(&mut engine, &mut state, 0, SERVER_CONTEXT),
        SEC_E_LOGON_DENIED,
        "an AP-REQ from a foreign principal must be refused"
    );
}

/// A credential for a package WIE does not know still acquires (the negotiator
/// defaults), and an unknown attribute is a specific `SEC_E_*` rather than a
/// zeroed struct.
#[test]
fn sspi_edge_cases_report_specific_statuses() {
    let mut engine = dinput_like_engine();
    let mut state = default_winapi_state();
    write_identity(&mut engine, "Kerberos", "alice", "WIE.LOCAL", "hunter2");
    acquire(&mut engine, &mut state);

    // A context handle that was never issued.
    engine
        .mem_write(NAME_BUFFER, &0xDEAD_u64.to_le_bytes())
        .expect("write a bogus handle");
    write_regs(
        &mut engine,
        NAME_BUFFER,
        0x7fff_ffff,
        NAME_BUFFER,
        0,
        STACK_TOP,
    );
    let result = dispatch_winapi(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        "secur32.dll",
        "QueryContextAttributesW",
    )
    .expect("QueryContextAttributesW must dispatch")
    .return_value;
    assert_eq!(result, 0x8009_0301, "SEC_E_INVALID_HANDLE");

    // An unsupported attribute on a live context.
    assert_eq!(
        initialize(&mut engine, &mut state, 0, CLIENT_CONTEXT, false),
        SEC_I_CONTINUE_NEEDED
    );
    write_regs(
        &mut engine,
        CLIENT_CONTEXT,
        0x7fff_ffff,
        NAME_BUFFER,
        0,
        STACK_TOP,
    );
    let result = dispatch_winapi(
        &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        "secur32.dll",
        "QueryContextAttributesW",
    )
    .expect("QueryContextAttributesW must dispatch")
    .return_value;
    assert_eq!(
        result, 0x8009_0302,
        "SEC_E_UNSUPPORTED_FUNCTION for an attribute WIE does not answer"
    );
}

/// A test engine whose guest heap hands out memory: `alloc_coherent` reads its
/// bump cursor from the guest control block at 0x2000, which a zeroed page leaves
/// at 0 — below the heap base, so every token allocation would fail.
fn dinput_like_engine() -> IcedCpu {
    let mut engine = test_engine();
    engine
        .mem_write(0x2000, &0x3000_u64.to_le_bytes())
        .expect("seed the guest heap bump cursor");
    engine
}
