//! NTLMSSP messages and the NTLMv2 challenge/response, per MS-NLMP.
//!
//! Three messages, each with the same head layout: `"NTLMSSP\0"`, then the
//! message type, then a set of `(length, max length, buffer offset)` field
//! descriptors that point *forward* into the payload. The offsets are relative to
//! the start of the message, which is why every encoder here builds the payload
//! first and then writes the descriptors for the address it ended up at.
//!
//! What is implemented is the whole client/server exchange an application
//! actually performs over a local socket: Type 1 (negotiate), Type 2 (challenge
//! with target info) and Type 3 (authenticate carrying an NTLMv2 response), plus
//! the server-side verification of that response. NTLMv1, key exchange, signing
//! and sealing are out of scope and rejected rather than faked.

use super::md::{hmac_md5, md4, md5};

/// Byte 0 of every message, or the string is not NTLMSSP at all.
pub(crate) const SIGNATURE: [u8; 8] = *b"NTLMSSP\0";

/// `NEGOTIATE_MESSAGE` (MS-NLMP 2.2.1.1).
pub(crate) const NEGOTIATE: u32 = 1;
/// `CHALLENGE_MESSAGE` (MS-NLMP 2.2.1.2).
pub(crate) const CHALLENGE: u32 = 2;
/// `AUTHENTICATE_MESSAGE` (MS-NLMP 2.2.1.3).
pub(crate) const AUTHENTICATE: u32 = 3;

/// `NTLMSSP_NEGOTIATE_UNICODE` — strings are UTF-16LE.
pub(crate) const NEGOTIATE_UNICODE: u32 = 0x0000_0001;
/// `NTLMSSP_REQUEST_TARGET` — the server must answer with a target name.
pub(crate) const REQUEST_TARGET: u32 = 0x0000_0004;
/// `NTLMSSP_NEGOTIATE_NTLM` — NTLM authentication, not LM.
pub(crate) const NEGOTIATE_NTLM: u32 = 0x0000_0200;
/// `NTLMSSP_NEGOTIATE_ALWAYS_SIGN`.
pub(crate) const NEGOTIATE_ALWAYS_SIGN: u32 = 0x0000_8000;
/// `NTLMSSP_NEGOTIATE_EXTENDED_SESSIONSECURITY` — the NTLMv2 challenge shape.
pub(crate) const NEGOTIATE_EXTENDED_SESSION_SECURITY: u32 = 0x0008_0000;
/// `NTLMSSP_NEGOTIATE_TARGET_INFO` — Type 2 carries the `MsvAv*` pairs.
pub(crate) const NEGOTIATE_TARGET_INFO: u32 = 0x0080_0000;
/// `NTLMSSP_NEGOTIATE_VERSION` — the 8-byte `VERSION` field is present.
pub(crate) const NEGOTIATE_VERSION: u32 = 0x0200_0000;
/// `NTLMSSP_NEGOTIATE_128`.
pub(crate) const NEGOTIATE_128: u32 = 0x2000_0000;
/// `NTLMSSP_NEGOTIATE_56`.
pub(crate) const NEGOTIATE_56: u32 = 0x8000_0000;

/// The flags WIE's client and server agree on: Unicode strings, NTLMv2 with
/// target info, 128-bit keys, and the version field — every bit a modern Windows
/// stack sets, and no bit that would ask for functionality WIE does not have.
pub(crate) const NEGOTIATED_FLAGS: u32 = NEGOTIATE_UNICODE
    | REQUEST_TARGET
    | NEGOTIATE_NTLM
    | NEGOTIATE_ALWAYS_SIGN
    | NEGOTIATE_EXTENDED_SESSION_SECURITY
    | NEGOTIATE_TARGET_INFO
    | NEGOTIATE_VERSION
    | NEGOTIATE_128
    | NEGOTIATE_56;

/// `MsvAvEOL` (MS-NLMP 2.2.2.1) — the last `AV_PAIR`.
pub(crate) const AV_EOL: u16 = 0;
/// `MsvAvNbComputerName`.
pub(crate) const AV_NB_COMPUTER_NAME: u16 = 1;
/// `MsvAvNbDomainName`.
pub(crate) const AV_NB_DOMAIN_NAME: u16 = 2;
/// `MsvAvDnsComputerName`.
pub(crate) const AV_DNS_COMPUTER_NAME: u16 = 3;
/// `MsvAvDnsDomainName`.
pub(crate) const AV_DNS_DOMAIN_NAME: u16 = 4;
/// `MsvAvTimestamp` — the challenge's clock, in `FILETIME` form.
pub(crate) const AV_TIMESTAMP: u16 = 7;

/// `MsvAvFlags` — `0x0000_0002` says the client answered with an NTLMv2 response.
pub(crate) const AV_FLAGS: u16 = 6;

/// Why a message could not be parsed or a response did not verify.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NtlmError {
    /// The message is shorter than its own field descriptors claim.
    Truncated,
    /// No `"NTLMSSP\0"` signature.
    NotNtlm,
    /// A different message type arrived than the exchange expects.
    WrongType(u32),
    /// A field descriptor points outside the message.
    BadField,
    /// The Type 3 message did not carry a complete NTLMv2 response.
    BadResponse,
    /// The NTProofStr does not match: wrong password, wrong challenge, or a
    /// replayed response.
    AuthenticationFailed,
}

/// A UTF-16LE string, the NTLM Unicode encoding.
fn to_utf16(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len() * 2);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// A UTF-16LE string, upper-cased, as `NTOWFv2` requires for the user name.
fn user_name_upper(user: &str) -> String {
    user.to_uppercase()
}

/// `(length, max length, offset)` — the `FIELD` descriptor every NTLM message
/// uses for a variable-length field.
fn write_field(message: &mut [u8], at: usize, length: usize, offset: usize) {
    let length = u16::try_from(length).unwrap_or(u16::MAX);
    let offset = u32::try_from(offset).unwrap_or(u32::MAX);
    for (index, bytes) in [length.to_le_bytes(), length.to_le_bytes()]
        .iter()
        .enumerate()
    {
        message[at + index * 2..at + index * 2 + 2].copy_from_slice(bytes);
    }
    message[at + 4..at + 8].copy_from_slice(&offset.to_le_bytes());
}

/// Read a field descriptor: `(length, offset)`, with the offset validated
/// against the message length.
fn read_field(message: &[u8], at: usize) -> Result<(usize, usize), NtlmError> {
    let head = message.get(at..at + 8).ok_or(NtlmError::Truncated)?;
    let length = usize::from(u16::from_le_bytes([head[0], head[1]]));
    let offset = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
    let offset = usize::try_from(offset).map_err(|_| NtlmError::BadField)?;
    let end = offset.checked_add(length).ok_or(NtlmError::BadField)?;
    if end > message.len() {
        return Err(NtlmError::BadField);
    }
    Ok((offset, length))
}

/// Read a UTF-16LE field.
fn read_utf16_field(message: &[u8], at: usize) -> Result<String, NtlmError> {
    let (offset, length) = read_field(message, at)?;
    let raw = &message[offset..offset + length];
    if !raw.len().is_multiple_of(2) {
        return Err(NtlmError::BadField);
    }
    let units: Vec<u16> = raw
        .chunks(2)
        .filter_map(|pair| <[u8; 2]>::try_from(pair).ok())
        .map(u16::from_le_bytes)
        .collect();
    Ok(String::from_utf16_lossy(&units))
}

/// Read the message type at offset 8 and check the signature.
fn message_type(message: &[u8]) -> Result<u32, NtlmError> {
    if message.len() < 12 {
        return Err(NtlmError::Truncated);
    }
    if message[..8] != SIGNATURE {
        return Err(NtlmError::NotNtlm);
    }
    Ok(u32::from_le_bytes([
        message[8],
        message[9],
        message[10],
        message[11],
    ]))
}

/// The 8-byte `VERSION` field: Windows 10, build 19041, NTLMSSP revision 15.
const VERSION: [u8; 8] = [10, 0, 0x28, 0x4a, 0, 0, 0, 0x0f];

/// `NEGOTIATE_MESSAGE` (Type 1).
///
/// WIE's client sends no domain or workstation name — a guest process has no way
/// to prove either, and claiming one only makes the server's log wrong — so both
/// descriptors are zero-length and the message is exactly 40 bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NegotiateMessage {
    /// `NegotiateFlags`.
    pub(crate) flags: u32,
}

impl NegotiateMessage {
    /// The Type 1 WIE's client sends.
    pub(crate) fn client() -> Self {
        Self {
            flags: NEGOTIATED_FLAGS,
        }
    }

    /// Encode to the wire form.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut message = vec![0_u8; 40];
        message[..8].copy_from_slice(&SIGNATURE);
        message[8..12].copy_from_slice(&NEGOTIATE.to_le_bytes());
        message[12..16].copy_from_slice(&self.flags.to_le_bytes());
        // Domain (16) and workstation (24) descriptors stay empty, and the
        // payload offset they name is the end of the fixed part.
        write_field(&mut message, 16, 0, 40);
        write_field(&mut message, 24, 0, 40);
        message[32..40].copy_from_slice(&VERSION);
        message
    }

    /// Parse a Type 1 message.
    pub(crate) fn parse(message: &[u8]) -> Result<Self, NtlmError> {
        match message_type(message)? {
            NEGOTIATE => {}
            other => return Err(NtlmError::WrongType(other)),
        }
        let head = message.get(12..16).ok_or(NtlmError::Truncated)?;
        Ok(Self {
            flags: u32::from_le_bytes([head[0], head[1], head[2], head[3]]),
        })
    }
}

/// `CHALLENGE_MESSAGE` (Type 2), carrying the server's 8-byte challenge and the
/// `MsvAv*` target-info pairs the client echoes back inside its response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChallengeMessage {
    /// `NegotiateFlags`.
    pub(crate) flags: u32,
    /// `ServerChallenge` — the random 8 bytes the response must be keyed on.
    pub(crate) server_challenge: [u8; 8],
    /// `TargetName`, UTF-16LE on the wire.
    pub(crate) target_name: String,
    /// `TargetInfo` — the raw `AV_PAIR` sequence.
    pub(crate) target_info: Vec<u8>,
}

impl ChallengeMessage {
    /// The Type 2 WIE's server answers a Type 1 with.
    pub(crate) fn server(
        server_challenge: [u8; 8],
        domain: &str,
        host: &str,
        timestamp: u64,
    ) -> Self {
        let target_info = av_pairs(&[
            (AV_NB_COMPUTER_NAME, &to_utf16(host)),
            (AV_NB_DOMAIN_NAME, &to_utf16(domain)),
            (
                AV_DNS_COMPUTER_NAME,
                &to_utf16(&format!("{host}.wie.local")),
            ),
            (AV_DNS_DOMAIN_NAME, &to_utf16("wie.local")),
            (AV_FLAGS, &2_u32.to_le_bytes()),
            (AV_TIMESTAMP, &timestamp.to_le_bytes()),
        ]);
        Self {
            flags: NEGOTIATED_FLAGS,
            server_challenge,
            target_name: domain.to_string(),
            target_info,
        }
    }

    /// Encode to the wire form.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let target_name = to_utf16(&self.target_name);
        let mut message = vec![0_u8; 56];
        message[..8].copy_from_slice(&SIGNATURE);
        message[8..12].copy_from_slice(&CHALLENGE.to_le_bytes());
        // TargetName descriptor, then the fixed part: flags at 20, the challenge
        // at 24, the 8 reserved bytes at 32, TargetInfo descriptor at 40, and the
        // VERSION at 48.
        let name_offset = 56;
        write_field(&mut message, 12, target_name.len(), name_offset);
        message[20..24].copy_from_slice(&self.flags.to_le_bytes());
        message[24..32].copy_from_slice(&self.server_challenge);
        let info_offset = name_offset + target_name.len();
        write_field(&mut message, 40, self.target_info.len(), info_offset);
        message[48..56].copy_from_slice(&VERSION);
        message.extend_from_slice(&target_name);
        message.extend_from_slice(&self.target_info);
        message
    }

    /// Parse a Type 2 message.
    pub(crate) fn parse(message: &[u8]) -> Result<Self, NtlmError> {
        match message_type(message)? {
            CHALLENGE => {}
            other => return Err(NtlmError::WrongType(other)),
        }
        let flags_head = message.get(20..24).ok_or(NtlmError::Truncated)?;
        let flags =
            u32::from_le_bytes([flags_head[0], flags_head[1], flags_head[2], flags_head[3]]);
        let mut server_challenge = [0_u8; 8];
        server_challenge.copy_from_slice(message.get(24..32).ok_or(NtlmError::Truncated)?);
        let target_name = read_utf16_field(message, 12)?;
        let (info_offset, info_length) = read_field(message, 40)?;
        let target_info = message[info_offset..info_offset + info_length].to_vec();
        Ok(Self {
            flags,
            server_challenge,
            target_name,
            target_info,
        })
    }
}

/// `AUTHENTICATE_MESSAGE` (Type 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuthenticateMessage {
    /// `NegotiateFlags`.
    pub(crate) flags: u32,
    /// `LmChallengeResponse` — LMv2 here, or empty.
    pub(crate) lm_response: Vec<u8>,
    /// `NtChallengeResponse` — the 16-byte `NTProofStr` followed by the blob.
    pub(crate) nt_response: Vec<u8>,
    /// `DomainName`.
    pub(crate) domain: String,
    /// `UserName`.
    pub(crate) user: String,
    /// `Workstation`.
    pub(crate) workstation: String,
    /// `EncryptedRandomSessionKey` — empty: no key exchange is negotiated.
    pub(crate) session_key: Vec<u8>,
}

impl AuthenticateMessage {
    /// Encode to the wire form (72-byte fixed part, then the payload).
    pub(crate) fn encode(&self) -> Vec<u8> {
        let domain = to_utf16(&self.domain);
        let user = to_utf16(&self.user);
        let workstation = to_utf16(&self.workstation);
        let mut message = vec![0_u8; 72];
        message[..8].copy_from_slice(&SIGNATURE);
        message[8..12].copy_from_slice(&AUTHENTICATE.to_le_bytes());

        // The five payload fields, in descriptor order: LM response, NT response,
        // domain, user, workstation. The session key descriptor sits at 52 and
        // stays empty.
        let mut offset = 72;
        let mut payload = Vec::new();
        for (descriptor, data) in [
            (12_usize, &self.lm_response),
            (20, &self.nt_response),
            (28, &domain),
            (36, &user),
            (44, &workstation),
        ] {
            write_field(&mut message, descriptor, data.len(), offset);
            offset += data.len();
            payload.extend_from_slice(data);
        }
        write_field(&mut message, 52, 0, offset);
        message[60..64].copy_from_slice(&self.flags.to_le_bytes());
        message[64..72].copy_from_slice(&VERSION);
        message.extend_from_slice(&payload);
        message
    }

    /// Parse a Type 3 message.
    pub(crate) fn parse(message: &[u8]) -> Result<Self, NtlmError> {
        match message_type(message)? {
            AUTHENTICATE => {}
            other => return Err(NtlmError::WrongType(other)),
        }
        let copy = |at: usize| -> Result<Vec<u8>, NtlmError> {
            let (offset, length) = read_field(message, at)?;
            Ok(message[offset..offset + length].to_vec())
        };
        let flags_head = message.get(60..64).ok_or(NtlmError::Truncated)?;
        Ok(Self {
            flags: u32::from_le_bytes([flags_head[0], flags_head[1], flags_head[2], flags_head[3]]),
            lm_response: copy(12)?,
            nt_response: copy(20)?,
            domain: read_utf16_field(message, 28)?,
            user: read_utf16_field(message, 36)?,
            workstation: read_utf16_field(message, 44)?,
            session_key: copy(52)?,
        })
    }
}

/// Build an `AV_PAIR` sequence, terminated by `MsvAvEOL`.
pub(crate) fn av_pairs(pairs: &[(u16, &[u8])]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (id, value) in pairs {
        bytes.extend_from_slice(&id.to_le_bytes());
        bytes.extend_from_slice(&u16::try_from(value.len()).unwrap_or(u16::MAX).to_le_bytes());
        bytes.extend_from_slice(value);
    }
    bytes.extend_from_slice(&AV_EOL.to_le_bytes());
    bytes.extend_from_slice(&0_u16.to_le_bytes());
    bytes
}

/// Split an `AV_PAIR` sequence into its pairs, stopping at `MsvAvEOL`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parse_av_pairs(target_info: &[u8]) -> Vec<(u16, Vec<u8>)> {
    let mut pairs = Vec::new();
    let mut cursor = 0;
    while cursor + 4 <= target_info.len() {
        let id = u16::from_le_bytes([target_info[cursor], target_info[cursor + 1]]);
        let length = usize::from(u16::from_le_bytes([
            target_info[cursor + 2],
            target_info[cursor + 3],
        ]));
        cursor += 4;
        let end = cursor.saturating_add(length);
        if end > target_info.len() {
            break;
        }
        let value = target_info[cursor..end].to_vec();
        cursor = end;
        if id == AV_EOL {
            break;
        }
        pairs.push((id, value));
    }
    pairs
}

/// `NTOWFv2` (MS-NLMP 3.3.2): `HMAC_MD5(MD4(UTF-16LE(UPPER(user) + domain)),
/// UTF-16LE(password))`.
///
/// Also `LMOWFv2` — the same value, which is why an NTLMv2 LM response is not the
/// LM hash of anything.
pub(crate) fn ntowf_v2(password: &str, user: &str, domain: &str) -> [u8; 16] {
    let identity = format!("{}{}", user_name_upper(user), domain);
    let response_key = md4(&to_utf16(&identity));
    hmac_md5(&response_key, &to_utf16(password))
}

/// The NTLMv2 blob (MS-NLMP 3.1.5.1.2): a fixed `0x01010000` header, the
/// timestamp, the client challenge, and the server's target info echoed back.
pub(crate) fn v2_blob(target_info: &[u8], client_challenge: [u8; 8], timestamp: u64) -> Vec<u8> {
    let mut blob = Vec::with_capacity(28 + target_info.len() + 4);
    // The blob's header is the single DWORD 0x01010000: response version 1, and
    // the 0x0100 hi-word that marks an NTLMv2 response.
    blob.extend_from_slice(&[0x01, 0x01, 0x00, 0x00]);
    blob.extend_from_slice(&0_u32.to_le_bytes());
    blob.extend_from_slice(&timestamp.to_le_bytes());
    blob.extend_from_slice(&client_challenge);
    blob.extend_from_slice(&0_u32.to_le_bytes());
    blob.extend_from_slice(target_info);
    // The blob must end with its own `MsvAvEOL`; a server that sent no target
    // info still needs the terminator the client is expected to append.
    if !target_info.ends_with(&[0, 0, 0, 0]) {
        blob.extend_from_slice(&0_u32.to_le_bytes());
    }
    blob
}

/// `NTProofStr` = `HMAC_MD5(ResponseKeyNT, ServerChallenge + blob)`.
pub(crate) fn nt_proof(
    response_key: &[u8; 16],
    server_challenge: &[u8; 8],
    blob: &[u8],
) -> [u8; 16] {
    let mut data = Vec::with_capacity(8 + blob.len());
    data.extend_from_slice(server_challenge);
    data.extend_from_slice(blob);
    hmac_md5(response_key, &data)
}

/// The `(NTProofStr, blob)` pair a Type 3 response carries.
pub(crate) fn split_response(nt_response: &[u8]) -> Result<([u8; 16], &[u8]), NtlmError> {
    if nt_response.len() <= 16 {
        return Err(NtlmError::BadResponse);
    }
    let mut proof = [0_u8; 16];
    proof.copy_from_slice(&nt_response[..16]);
    let blob = &nt_response[16..];
    // The blob's own header: revision 1, and the 0x0100 hi-word NTLMv2 marks.
    if blob.len() < 28 || blob[0] != 1 || blob[1] != 1 || blob[2] != 0 || blob[3] != 0 {
        return Err(NtlmError::BadResponse);
    }
    Ok((proof, blob))
}

/// The blob's `(timestamp, client challenge)`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn blob_timestamp_and_challenge(blob: &[u8]) -> Result<(u64, [u8; 8]), NtlmError> {
    if blob.len() < 24 {
        return Err(NtlmError::BadResponse);
    }
    let mut timestamp = [0_u8; 8];
    timestamp.copy_from_slice(&blob[8..16]);
    let mut challenge = [0_u8; 8];
    challenge.copy_from_slice(&blob[16..24]);
    Ok((u64::from_le_bytes(timestamp), challenge))
}

/// Compare two byte strings without an early exit.
///
/// The NTLM proof is a MAC: a comparison that returns on the first differing byte
/// leaks how much of a guess was right, which is enough to forge a proof one byte
/// at a time.
pub(crate) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut different = 0_u8;
    for (a, b) in left.iter().zip(right.iter()) {
        different |= a ^ b;
    }
    different == 0
}

/// Verify a Type 3 response against the server's challenge and the password hash
/// it holds for `user`/`domain`.
///
/// The check is the NTLMv2 one: recompute `NTProofStr` from the server's own
/// `ResponseKeyNT`, its `ServerChallenge`, and the blob the client echoed. A
/// mismatch means the client does not know the password, or replayed somebody
/// else's response against a different challenge.
pub(crate) fn verify_response(
    authenticate: &AuthenticateMessage,
    response_key: &[u8; 16],
    server_challenge: &[u8; 8],
) -> Result<(), NtlmError> {
    let (proof, blob) = split_response(&authenticate.nt_response)?;
    let expected = nt_proof(response_key, server_challenge, blob);
    if !constant_time_eq(&proof, &expected) {
        return Err(NtlmError::AuthenticationFailed);
    }
    Ok(())
}

/// The session key WIE derives for a verified context: the first 16 bytes of the
/// `SessionBaseKey`, which is `HMAC_MD5(ResponseKeyNT, NTProofStr)`.
///
/// Not the encrypted random session key (no key exchange is negotiated), but a
/// value both sides can compute and neither side can guess, which is what a
/// localhost-only authentication needs.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn session_base_key(response_key: &[u8; 16], nt_response: &[u8]) -> [u8; 16] {
    let (proof, _) = match split_response(nt_response) {
        Ok(parts) => parts,
        Err(_) => return md5(nt_response),
    };
    hmac_md5(response_key, &proof)
}
