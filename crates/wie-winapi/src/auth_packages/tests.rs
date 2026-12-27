//! Unit tests for the authentication primitives and the two protocol exchanges.
//!
//! The hash tests are known-answer tests against the RFCs (1320, 1321, 2202): a
//! hash implementation that agrees with the published vectors on empty input and
//! on multi-block input is not going to disagree on a password. The protocol
//! tests drive the same messages a client and a server exchange, including the
//! failure paths, because "the response verified" is only meaningful if a wrong
//! password and a tampered proof do *not*.

use super::kerberos::{self, KerberosContext};
use super::md::{hmac_md5, md4, md5};
use super::ntlm;

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

// ── MD4 (RFC 1320) ───────────────────────────────────────────────────────

#[test]
fn md4_matches_the_rfc_1320_vectors() {
    assert_eq!(hex(&md4(b"")), "31d6cfe0d16ae931b73c59d7e0c089c0", "empty");
    assert_eq!(hex(&md4(b"a")), "bde52cb31de33e46245e05fbdbd6fb24", "\"a\"");
    assert_eq!(
        hex(&md4(b"abc")),
        "a448017aaf21d8525fc10ae87aa6729d",
        "\"abc\""
    );
    assert_eq!(
        hex(&md4(b"message digest")),
        "d9130a8164549fe818874806e1c7014b",
        "\"message digest\""
    );
    // 56 bytes: the padding boundary, where a wrong length encoding shows up.
    assert_eq!(
        hex(&md4(
            b"12345678901234567890123456789012345678901234567890123456789012345678901234567890"
        )),
        "e33b4ddc9c38f2199c3e7b164fcc0536",
        "the 80-digit RFC vector"
    );
}

// ── MD5 (RFC 1321) ───────────────────────────────────────────────────────

#[test]
fn md5_matches_the_rfc_1321_vectors() {
    assert_eq!(hex(&md5(b"")), "d41d8cd98f00b204e9800998ecf8427e", "empty");
    assert_eq!(
        hex(&md5(b"abc")),
        "900150983cd24fb0d6963f7d28e17f72",
        "\"abc\""
    );
    assert_eq!(
        hex(&md5(b"message digest")),
        "f96b697d7cb7938d525a2f31aaf161d0",
        "\"message digest\""
    );
    // 62 bytes: exercises the two-block path.
    assert_eq!(
        hex(&md5(
            b"12345678901234567890123456789012345678901234567890123456789012345678901234567890"
        )),
        "57edf4a22be3c955ac49da2e2107b67a",
        "the 80-digit RFC vector"
    );
}

// ── HMAC-MD5 (RFC 2202) ──────────────────────────────────────────────────

#[test]
fn hmac_md5_matches_the_rfc_2202_vectors() {
    let key = [0x0b_u8; 16];
    assert_eq!(
        hex(&hmac_md5(&key, b"Hi There")),
        "9294727a3638bb1c13f48ef8158bfc9d",
        "RFC 2202 case 1"
    );
    assert_eq!(
        hex(&hmac_md5(b"Jefe", b"what do ya want for nothing?")),
        "750c783e6ab0b503eaa86e310a5db738",
        "RFC 2202 case 2"
    );
    let long_key = [0xaa_u8; 80];
    assert_eq!(
        hex(&hmac_md5(
            &long_key,
            b"Test Using Larger Than Block-Size Key - Hash Key First"
        )),
        "6b1ab7fe4bd7bf8f0b62e6ce61b9d0cd",
        "RFC 2202 case 6: a key longer than the block is hashed first"
    );
}

// ── NTLM messages ────────────────────────────────────────────────────────

#[test]
fn ntlm_negotiate_round_trips() {
    let message = ntlm::NegotiateMessage::client().encode();
    assert_eq!(&message[..8], b"NTLMSSP\0", "the signature");
    assert_eq!(
        u32::from_le_bytes([message[8], message[9], message[10], message[11]]),
        ntlm::NEGOTIATE,
        "message type 1"
    );
    let parsed = ntlm::NegotiateMessage::parse(&message).expect("parse a Type 1");
    assert_eq!(parsed.flags, ntlm::NEGOTIATED_FLAGS);
    assert!(
        parsed.flags & ntlm::NEGOTIATE_UNICODE != 0,
        "strings are Unicode"
    );
    assert!(
        parsed.flags & ntlm::NEGOTIATE_EXTENDED_SESSION_SECURITY != 0,
        "NTLMv2 requires extended session security"
    );
    // The version field is 8 bytes at 32, and the message is exactly 40.
    assert_eq!(message.len(), 40, "no domain or workstation payload");
    assert_eq!(
        ntlm::NegotiateMessage::parse(&[0_u8; 12]).unwrap_err(),
        ntlm::NtlmError::NotNtlm,
        "a message without the signature is rejected"
    );
    assert_eq!(
        ntlm::NegotiateMessage::parse(&[0_u8; 4]).unwrap_err(),
        ntlm::NtlmError::Truncated
    );
}

#[test]
fn ntlm_challenge_carries_the_server_challenge_and_target_info() {
    let challenge = ntlm::ChallengeMessage::server(
        [1, 2, 3, 4, 5, 6, 7, 8],
        "WORKGROUP",
        "WIE-HOST",
        0x01d9_0000_0000_0000,
    );
    let wire = challenge.encode();
    assert_eq!(&wire[..8], b"NTLMSSP\0");
    assert_eq!(
        u32::from_le_bytes([wire[8], wire[9], wire[10], wire[11]]),
        ntlm::CHALLENGE,
        "message type 2"
    );
    let parsed = ntlm::ChallengeMessage::parse(&wire).expect("parse a Type 2");
    assert_eq!(parsed.server_challenge, [1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(parsed.target_name, "WORKGROUP");
    assert_eq!(parsed.target_info, challenge.target_info);
    assert!(!parsed.target_info.is_empty(), "target info is present");

    let pairs = ntlm::parse_av_pairs(&parsed.target_info);
    let domain = pairs
        .iter()
        .find(|(id, _)| *id == ntlm::AV_NB_DOMAIN_NAME)
        .map(|(_, value)| value.clone())
        .expect("MsvAvNbDomainName");
    let units: Vec<u16> = domain
        .chunks(2)
        .filter_map(|pair| <[u8; 2]>::try_from(pair).ok())
        .map(u16::from_le_bytes)
        .collect();
    assert_eq!(String::from_utf16_lossy(&units), "WORKGROUP");
    assert!(
        pairs.iter().any(|(id, _)| *id == ntlm::AV_TIMESTAMP),
        "the server's clock is published so the client can echo it"
    );
}

/// The full client/server exchange: a Type 3 built from the Type 2 verifies when
/// both sides hold the same password, and a wrong password fails.
#[test]
fn ntlmv2_response_verifies_only_with_the_right_password() {
    let challenge = ntlm::ChallengeMessage::server(
        [9, 8, 7, 6, 5, 4, 3, 2],
        "WORKGROUP",
        "WIE-HOST",
        133_000_000_000_000_000,
    );
    let response_key = ntlm::ntowf_v2("CorrectHorse", "alice", "WORKGROUP");
    let client_challenge = [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x11, 0x22];
    let blob = ntlm::v2_blob(
        &challenge.target_info,
        client_challenge,
        133_000_000_000_000_000,
    );
    let proof = ntlm::nt_proof(&response_key, &challenge.server_challenge, &blob);
    let mut nt_response = proof.to_vec();
    nt_response.extend_from_slice(&blob);

    let mut lm_input = Vec::new();
    lm_input.extend_from_slice(&challenge.server_challenge);
    lm_input.extend_from_slice(&client_challenge);
    let mut lm_response = hmac_md5(&response_key, &lm_input).to_vec();
    lm_response.extend_from_slice(&client_challenge);

    let authenticate = ntlm::AuthenticateMessage {
        flags: ntlm::NEGOTIATED_FLAGS,
        lm_response,
        nt_response: nt_response.clone(),
        domain: "WORKGROUP".to_string(),
        user: "alice".to_string(),
        workstation: "WIE-HOST".to_string(),
        session_key: Vec::new(),
    };
    let wire = authenticate.encode();
    let parsed = ntlm::AuthenticateMessage::parse(&wire).expect("parse a Type 3");
    assert_eq!(parsed.user, "alice");
    assert_eq!(parsed.domain, "WORKGROUP");
    assert_eq!(parsed.nt_response, nt_response);
    assert_eq!(
        ntlm::blob_timestamp_and_challenge(&parsed.nt_response[16..])
            .expect("blob header")
            .1,
        client_challenge,
        "the blob carries the client challenge"
    );

    // The server derives the same key from the same password and verifies.
    let server_key = ntlm::ntowf_v2("CorrectHorse", "alice", "WORKGROUP");
    assert_eq!(server_key, response_key, "NTOWFv2 is deterministic");
    assert_eq!(
        ntlm::verify_response(&parsed, &server_key, &challenge.server_challenge),
        Ok(()),
        "the right password verifies"
    );

    // A wrong password derives a different key and fails.
    let wrong = ntlm::ntowf_v2("wrong", "alice", "WORKGROUP");
    assert_eq!(
        ntlm::verify_response(&parsed, &wrong, &challenge.server_challenge),
        Err(ntlm::NtlmError::AuthenticationFailed),
        "a wrong password must not verify"
    );

    // So does replaying against a different challenge.
    assert_eq!(
        ntlm::verify_response(&parsed, &server_key, &[0_u8; 8]),
        Err(ntlm::NtlmError::AuthenticationFailed),
        "a replayed response must not verify against another challenge"
    );

    // And a flipped proof byte is caught.
    let mut tampered = parsed.clone();
    tampered.nt_response[3] ^= 0x01;
    assert_eq!(
        ntlm::verify_response(&tampered, &server_key, &challenge.server_challenge),
        Err(ntlm::NtlmError::AuthenticationFailed),
        "a modified NTProofStr must not verify"
    );

    // The user name is upper-cased before hashing, so case does not change the
    // key — which is what lets a server look the account up case-insensitively.
    assert_eq!(
        ntlm::ntowf_v2("CorrectHorse", "ALICE", "WORKGROUP"),
        response_key,
        "NTOWFv2 upper-cases the user name"
    );
    assert_ne!(
        ntlm::ntowf_v2("CorrectHorse", "alice", "OTHER"),
        response_key,
        "the domain is part of the key"
    );

    // The session key both sides compute is the same value.
    let client_session = ntlm::session_base_key(&response_key, &nt_response);
    let server_session = ntlm::session_base_key(&server_key, &parsed.nt_response);
    assert_eq!(client_session, server_session);
    assert_ne!(client_session, [0_u8; 16], "a real session key, not zeroes");
}

#[test]
fn ntlm_rejects_a_response_that_is_not_ntlmv2() {
    let key = ntlm::ntowf_v2("pw", "user", "domain");
    let message = ntlm::AuthenticateMessage {
        flags: ntlm::NEGOTIATED_FLAGS,
        lm_response: Vec::new(),
        // Too short to hold a proof and a blob.
        nt_response: vec![0_u8; 8],
        domain: "domain".to_string(),
        user: "user".to_string(),
        workstation: String::new(),
        session_key: Vec::new(),
    };
    assert_eq!(
        ntlm::verify_response(&message, &key, &[0_u8; 8]),
        Err(ntlm::NtlmError::BadResponse)
    );
    // A response whose blob header is not the NTLMv2 one is NTLMv1 shape, which
    // WIE does not accept.
    let mut wrong_shape = vec![0_u8; 16];
    wrong_shape.extend_from_slice(&[0_u8; 32]);
    let message = ntlm::AuthenticateMessage {
        nt_response: wrong_shape,
        ..message
    };
    assert_eq!(
        ntlm::verify_response(&message, &key, &[0_u8; 8]),
        Err(ntlm::NtlmError::BadResponse)
    );
}

// ── Kerberos ─────────────────────────────────────────────────────────────

#[test]
fn kerberos_tokens_are_der_ap_messages() {
    let key = kerberos::long_term_key("hunter2");
    let mut sequence = 7_u64;
    let request = kerberos::ap_req(
        "alice",
        "krbtgt/WIE.LOCAL",
        "WIE.LOCAL",
        1_700_000_000,
        &key,
        &mut sequence,
    );
    assert_eq!(request[0], 0x6e, "[APPLICATION 14] AP-REQ");
    assert_eq!(
        kerberos::token_tag_name(&request),
        "AP-REQ",
        "the tag reader agrees"
    );
    // The DER length octets must cover exactly the rest of the token: 0x81 0xNN
    // long form for these sizes, one length octet for the body.
    let (body_first, header_len) = match request[1] {
        first if first & 0x80 == 0 => (usize::from(first), 2),
        first => {
            assert_eq!(first & 0x7f, 1, "these tokens need one long-form octet");
            (usize::from(request[2]), 3)
        }
    };
    assert_eq!(
        header_len + body_first,
        request.len(),
        "the DER length spans exactly the rest of the token"
    );

    let reply = kerberos::ap_rep("WIE.LOCAL", 1_700_000_000, &key, &mut sequence);
    assert_eq!(reply[0], 0x6f, "[APPLICATION 15] AP-REP");
    assert_eq!(kerberos::token_tag_name(&reply), "AP-REP");
    assert_ne!(request, reply);
}

/// A client and a server with the same password complete the exchange; a server
/// with a different password fails the authenticator's integrity check.
#[test]
fn kerberos_context_establishes_between_matching_principals() {
    let mut client = KerberosContext::client("hunter2", "WIE.LOCAL", 1);
    let mut server = KerberosContext::server("hunter2", "WIE.LOCAL", 2);

    let request = client
        .advance(None, "alice", 1_700_000_000)
        .expect("build the AP-REQ");
    assert!(!client.is_established(), "one token is not enough");

    let reply = server
        .advance(Some(&request), "krbtgt/WIE.LOCAL", 1_700_000_000)
        .expect("accept the AP-REQ");
    assert!(server.is_established(), "the server is established");
    assert!(!reply.is_empty(), "the AP-REP is a token");

    let empty = client
        .advance(Some(&reply), "alice", 1_700_000_000)
        .expect("accept the AP-REP");
    assert!(empty.is_empty(), "the client has nothing left to send");
    assert!(client.is_established(), "the client is established");
    assert_eq!(
        client.session_key(),
        server.session_key(),
        "both sides derive the same session key"
    );
    assert_eq!(client.step(), 2, "the client ran two steps");

    // A different password on the server fails the checksum.
    let mut bad_server = KerberosContext::server("wrong", "WIE.LOCAL", 3);
    let error = bad_server
        .advance(Some(&request), "krbtgt/WIE.LOCAL", 1_700_000_000)
        .expect_err("a wrong password must not accept the AP-REQ");
    assert_eq!(
        error.code,
        kerberos::KRB_AP_ERR_BAD_INTEGRITY,
        "the failure is an integrity error, not a parse error"
    );
    assert!(!bad_server.is_established());

    // And a token that is not an AP-REQ at all is a protocol error.
    let mut server = KerberosContext::server("hunter2", "WIE.LOCAL", 4);
    let error = server
        .advance(Some(&reply), "krbtgt/WIE.LOCAL", 1_700_000_000)
        .expect_err("an AP-REP is not an AP-REQ");
    assert_eq!(error.code, kerberos::KRB_AP_ERR_MODIFIED);
}

#[test]
fn kerberos_encryption_detects_tampering() {
    let key = kerberos::long_term_key("hunter2");
    let mut sequence = 11_u64;
    let ciphertext = kerberos::encrypt(&key, 11, b"authenticator", &mut sequence);
    assert!(
        ciphertext.len() > 8 + 16,
        "confounder, checksum and plaintext"
    );
    let plaintext = kerberos::decrypt(&key, 11, &ciphertext).expect("decrypt");
    assert_eq!(plaintext, b"authenticator");

    // The same usage decrypts the same way; a different usage is a different key.
    assert_eq!(
        kerberos::decrypt(&key, 12, &ciphertext).unwrap_err().code,
        kerberos::KRB_AP_ERR_BAD_INTEGRITY,
        "the usage number is part of the key"
    );

    let mut tampered = ciphertext.clone();
    *tampered.last_mut().expect("non-empty") ^= 0x40;
    assert_eq!(
        kerberos::decrypt(&key, 11, &tampered).unwrap_err().code,
        kerberos::KRB_AP_ERR_BAD_INTEGRITY,
        "a flipped ciphertext byte fails the checksum"
    );

    // A different key cannot read it either.
    let other = kerberos::long_term_key("wrong");
    assert_eq!(
        kerberos::decrypt(&other, 11, &ciphertext).unwrap_err().code,
        kerberos::KRB_AP_ERR_BAD_INTEGRITY
    );

    // Two encryptions of the same plaintext differ: the confounder is fresh.
    let mut sequence_a = 1_u64;
    let mut sequence_b = 2_u64;
    assert_ne!(
        kerberos::encrypt(&key, 11, b"same", &mut sequence_a),
        kerberos::encrypt(&key, 11, b"same", &mut sequence_b)
    );
}

#[test]
fn kerberos_long_term_key_is_password_dependent() {
    assert_eq!(
        kerberos::long_term_key("hunter2"),
        kerberos::long_term_key("hunter2"),
        "the derivation is deterministic"
    );
    assert_ne!(
        kerberos::long_term_key("hunter2"),
        kerberos::long_term_key("hunter3"),
        "a one-character change is a different key"
    );
    // MD4 of UTF-16LE("") is the well-known empty-password NT hash.
    assert_eq!(
        hex(&kerberos::long_term_key("")),
        "31d6cfe0d16ae931b73c59d7e0c089c0",
        "an empty password is the empty NT hash"
    );
}
