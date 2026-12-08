//! Kerberos 5 context tokens: an `AP-REQ` / `AP-REP` exchange built on the
//! RC4-HMAC profile (RFC 4757).
//!
//! WIE has no KDC, so there is no ticket-granting exchange to reproduce. What a
//! guest application actually does with `InitializeSecurityContext` against
//! `Kerberos` is: get an `AP-REQ` token, hand it to its peer, receive an `AP-REP`,
//! and call the context established. That is what this module builds, and it is
//! built the real way — DER-encoded application tags, an encrypted authenticator
//! with an integrity check keyed off the principal's long-term key — so a peer
//! that implements RFC 4120 parsing can read the token even though the KDC's
//! role is played locally.
//!
//! Ticket plaintexts are minted from the same password-derived key, which makes
//! the exchange *verifying* rather than decorative: a peer with the wrong
//! password fails the checksum on decrypt, exactly as it would against a real
//! KDC.

use super::md::{hmac_md5, md4, md5};

/// `KRB_AP_ERR_BAD_INTEGRITY` — a token decrypted to something that fails its
/// checksum.
pub(crate) const KRB_AP_ERR_BAD_INTEGRITY: i32 = -1765328353;
/// `KRB_AP_ERR_MODIFIED` — a token is not the message stage it claims.
pub(crate) const KRB_AP_ERR_MODIFIED: i32 = -1765328352;
/// `KRB_AP_ERR_INAPP_CKSUM` — the token is not an AP-REQ/AP-REP at all.
pub(crate) const KRB_AP_ERR_BADMSG: i32 = -1765328251;

/// Application tag of `AP-REQ` (RFC 4120 `[APPLICATION 14]`).
const AP_REQ_TAG: u8 = 0x6e;
/// Application tag of `AP-REP` (`[APPLICATION 15]`).
const AP_REP_TAG: u8 = 0x6f;

/// `KRBV5` — the protocol version every Kerberos 5 message carries.
const KRB5_PVNO: u64 = 5;
/// `AP-REQ` message type.
const AP_REQ_MSG_TYPE: u64 = 14;
/// `AP-REP` message type.
const AP_REP_MSG_TYPE: u64 = 15;
/// `KRB_AP_OPT_*` — no AP options requested.
const AP_OPTIONS_NONE: [u8; 1] = [0];
/// `KRB5_NT_PRINCIPAL`.
const NT_PRINCIPAL: u64 = 1;
/// `KRB5_ENCTYPE_ARCFOUR_HMAC` (23) — the only enctype WIE mints.
const ETYPE_RC4_HMAC: u64 = 23;
/// Key version number of every minted ticket.
const KVNO: u64 = 1;
/// Key usage of an `AP-REQ` authenticator (RFC 4120 §7.5.1).
const USAGE_AP_REQ_AUTHENTICATOR: u32 = 11;
/// Key usage of an `AP-REP` enc-part.
const USAGE_AP_REP_ENC_PART: u32 = 12;

/// A failure from the Kerberos state machine, carrying the `KRB_AP_ERR_*` code a
/// caller turns into `SEC_E_*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KerberosError {
    /// The Kerberos error code (negative, as RFC 4120 defines them).
    pub(crate) code: i32,
}

impl KerberosError {
    /// The integrity-check failure, which is what a wrong password produces.
    pub(crate) const fn bad_integrity() -> Self {
        Self {
            code: KRB_AP_ERR_BAD_INTEGRITY,
        }
    }

    /// Not the token the stage expected.
    pub(crate) const fn bad_message() -> Self {
        Self {
            code: KRB_AP_ERR_BADMSG,
        }
    }

    /// The token parsed but is a different AP message type.
    pub(crate) const fn modified() -> Self {
        Self {
            code: KRB_AP_ERR_MODIFIED,
        }
    }
}

// ── DER ──────────────────────────────────────────────────────────────────

/// DER length octets for `length`.
fn der_length(length: usize) -> Vec<u8> {
    if length < 0x80 {
        return vec![u8::try_from(length).unwrap_or(0x7f)];
    }
    let mut bytes = Vec::new();
    let mut value = length;
    while value > 0 {
        bytes.push(u8::try_from(value & 0xff).unwrap_or(0));
        value >>= 8;
    }
    bytes.reverse();
    let mut out = vec![u8::try_from(0x80 | bytes.len()).unwrap_or(0x80)];
    out.extend_from_slice(&bytes);
    out
}

/// One DER TLV.
fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + 2);
    out.push(tag);
    out.extend_from_slice(&der_length(content.len()));
    out.extend_from_slice(content);
    out
}

/// `INTEGER` with a non-negative value.
fn der_integer(value: u64) -> Vec<u8> {
    let mut bytes = value.to_be_bytes().to_vec();
    while bytes.len() > 1 && bytes[0] == 0 {
        bytes.remove(0);
    }
    // A high bit would read as negative, so a zero pad is part of the encoding.
    if bytes.first().is_some_and(|first| *first & 0x80 != 0) {
        bytes.insert(0, 0);
    }
    tlv(0x02, &bytes)
}

/// `KerberosString` — a `GeneralString` (0x1B) in the RC4-HMAC profile.
fn der_general_string(text: &str) -> Vec<u8> {
    tlv(0x1b, text.as_bytes())
}

/// `KerberosTime` — a `GeneralizedTime` (0x18).
fn der_time(timestamp: u64) -> Vec<u8> {
    // 2024-01-01T00:00:00Z is 1704067200; the wire form is 15 ASCII digits + Z.
    let text = format!("{timestamp:015}Z");
    tlv(0x18, text.as_bytes())
}

/// A context-specific constructed tag `[number]`.
fn der_context(number: u8, content: &[u8]) -> Vec<u8> {
    tlv(0xa0 | number, content)
}

/// The content of an `[APPLICATION n]` message whose tag byte is already consumed.
///
/// An application tag has no second tag byte: the length octets start immediately
/// after it. Feeding the application TLV to [`take_tlv`] would read the first
/// length octet as a tag, which is exactly the mistake this function exists to
/// prevent.
fn application_body(message: &[u8]) -> Option<&[u8]> {
    let first = *message.get(1)?;
    if first & 0x80 == 0 {
        let length = usize::from(first);
        return message.get(2..2_usize.checked_add(length)?);
    }
    let count = usize::from(first & 0x7f);
    if count == 0 || count > 4 {
        return None;
    }
    let mut length = 0_usize;
    let mut cursor = 2;
    for _ in 0..count {
        length = (length << 8) | usize::from(*message.get(cursor)?);
        cursor += 1;
    }
    message.get(cursor..cursor.checked_add(length)?)
}

/// The content of a TLV at `cursor`, advancing past it.
fn take_tlv<'a>(bytes: &'a [u8], cursor: &mut usize) -> Option<(u8, &'a [u8])> {
    let tag = *bytes.get(*cursor)?;
    let first = *bytes.get(*cursor + 1)?;
    *cursor += 2;
    let length = if first & 0x80 == 0 {
        usize::from(first)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 {
            return None;
        }
        let mut value = 0_usize;
        for _ in 0..count {
            value = (value << 8) | usize::from(*bytes.get(*cursor)?);
            *cursor += 1;
        }
        value
    };
    let end = cursor.checked_add(length)?;
    let content = bytes.get(*cursor..end)?;
    *cursor = end;
    Some((tag, content))
}

// ── RC4-HMAC ─────────────────────────────────────────────────────────────

/// RC4 keystream XOR (RFC 6229), the cipher the RC4-HMAC enctype uses.
fn rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut state: [u8; 256] = [0; 256];
    for (index, slot) in state.iter_mut().enumerate() {
        *slot = u8::try_from(index).unwrap_or(0);
    }
    let mut j = 0_u8;
    for i in 0..256usize {
        let key_byte = key[i % key.len().max(1)];
        let slot = state[i];
        j = j.wrapping_add(slot).wrapping_add(key_byte);
        state.swap(i, usize::from(j));
    }
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0_u8;
    let mut j = 0_u8;
    for byte in data {
        i = i.wrapping_add(1);
        j = j.wrapping_add(state[usize::from(i)]);
        state.swap(usize::from(i), usize::from(j));
        let k = state[usize::from(i)].wrapping_add(state[usize::from(j)]);
        out.push(byte ^ state[usize::from(k)]);
    }
    out
}

/// `K1` of RFC 4757 §7.1: `MD5(usage_le32 || base_key)`.
fn rc4_hmac_k1(base_key: &[u8; 16], usage: u32) -> [u8; 16] {
    let mut material = Vec::with_capacity(20);
    material.extend_from_slice(&usage.to_le_bytes());
    material.extend_from_slice(base_key);
    md5(&material)
}

/// Encrypt `plaintext` under `base_key` with `usage`, following RFC 4757 §7.1's
/// shape: an 8-byte confounder in the clear, an HMAC-MD5 checksum over the
/// confounder and the plaintext, and RC4 with a key derived *from the
/// confounder*.
///
/// The confounder is the RC4 key seed and therefore travels in the clear; the
/// checksum it certifies travels encrypted. That asymmetry is what makes the
/// format self-checking: the receiver can derive the RC4 key before it has
/// decrypted anything.
pub(crate) fn encrypt(
    base_key: &[u8; 16],
    usage: u32,
    plaintext: &[u8],
    sequence: &mut u64,
) -> Vec<u8> {
    let k1 = rc4_hmac_k1(base_key, usage);
    let mut confounder = [0_u8; 8];
    fill_pseudo_random(sequence, &mut confounder);
    let mut checked = confounder.to_vec();
    checked.extend_from_slice(plaintext);
    let checksum = hmac_md5(&k1, &checked);
    let rc4_key = hmac_md5(&k1, &confounder);
    let mut inner = checksum.to_vec();
    inner.extend_from_slice(plaintext);
    let mut ciphertext = confounder.to_vec();
    ciphertext.extend_from_slice(&rc4(&rc4_key, &inner));
    ciphertext
}

/// Decrypt an `EncryptedData` ciphertext, verifying its checksum.
pub(crate) fn decrypt(
    base_key: &[u8; 16],
    usage: u32,
    ciphertext: &[u8],
) -> Result<Vec<u8>, KerberosError> {
    if ciphertext.len() < 8 + 16 {
        return Err(KerberosError::bad_integrity());
    }
    let k1 = rc4_hmac_k1(base_key, usage);
    let confounder = &ciphertext[..8];
    let rc4_key = hmac_md5(&k1, confounder);
    let inner = rc4(&rc4_key, &ciphertext[8..]);
    let mut checksum = [0_u8; 16];
    checksum.copy_from_slice(&inner[..16]);
    let plaintext = inner[16..].to_vec();
    let mut checked = confounder.to_vec();
    checked.extend_from_slice(&plaintext);
    let expected = hmac_md5(&k1, &checked);
    if !super::ntlm::constant_time_eq(&expected, &checksum) {
        return Err(KerberosError::bad_integrity());
    }
    Ok(plaintext)
}

/// Deterministic fill for a confounder.
///
/// A real implementation draws from the OS CSPRNG; WIE has no such dependency in
/// this crate, and the value is never used as a secret (the checksum covers it),
/// so a xorshift stream keyed off a per-state counter is both adequate and
/// reproducible in tests.
fn fill_pseudo_random(state: &mut u64, out: &mut [u8]) {
    if *state == 0 {
        *state = 0x9e37_79b9_7f4a_7c15;
    }
    for slot in out.iter_mut() {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        *slot = u8::try_from(x >> 24).unwrap_or(0);
    }
}

/// The long-term key of a principal, derived from its password.
///
/// A real KDC stores the RC4-HMAC string2key of the password; WIE has no KDC
/// database, so the same password must produce the same key on both sides of a
/// localhost exchange. `MD4(UTF-16LE(password))` is the NT hash the RC4-HMAC
/// profile is built on, which makes the derivation recognisable and symmetric.
pub(crate) fn long_term_key(password: &str) -> [u8; 16] {
    let mut utf16 = Vec::with_capacity(password.len() * 2);
    for unit in password.encode_utf16() {
        utf16.extend_from_slice(&unit.to_le_bytes());
    }
    md4(&utf16)
}

// ── Messages ─────────────────────────────────────────────────────────────

/// A `PrincipalName`.
fn principal_name(name: &str) -> Vec<u8> {
    tlv(
        0x30,
        &[
            der_context(0, &der_integer(NT_PRINCIPAL)),
            der_context(1, &tlv(0x30, &der_general_string(name))),
        ]
        .concat(),
    )
}

/// An `EncryptedData` with one RC4-HMAC ciphertext.
fn encrypted_data(ciphertext: &[u8]) -> Vec<u8> {
    tlv(
        0x30,
        &[
            der_context(0, &der_integer(ETYPE_RC4_HMAC)),
            der_context(1, &der_integer(KVNO)),
            der_context(2, &tlv(0x04, ciphertext)),
        ]
        .concat(),
    )
}

/// A `Ticket` for `server` in `realm`.
fn ticket(server: &str, realm: &str, ciphertext: &[u8]) -> Vec<u8> {
    tlv(
        0x30,
        &[
            der_context(0, &der_integer(KRB5_PVNO)),
            der_context(1, &der_general_string(realm)),
            der_context(2, &principal_name(server)),
            der_context(3, &encrypted_data(ciphertext)),
        ]
        .concat(),
    )
}

/// The client's `Authenticator` plaintext: vno, realm, name and client time.
fn authenticator(client: &str, realm: &str, timestamp: u64) -> Vec<u8> {
    tlv(
        0x30,
        &[
            der_context(0, &der_integer(KRB5_PVNO)),
            der_context(1, &der_general_string(realm)),
            der_context(2, &principal_name(client)),
            der_context(5, &der_time(timestamp)),
        ]
        .concat(),
    )
}

/// Build the `AP-REQ` a client sends first.
pub(crate) fn ap_req(
    client: &str,
    server: &str,
    realm: &str,
    timestamp: u64,
    key: &[u8; 16],
    sequence: &mut u64,
) -> Vec<u8> {
    // The service ticket's plaintext is the client's own principal: nothing
    // outside this process verifies it, and keeping it honest makes the token
    // readable with a DER dump.
    let ticket_plaintext = tlv(
        0x30,
        &[
            der_context(0, &der_integer(KRB5_PVNO)),
            der_context(1, &der_general_string(client)),
        ]
        .concat(),
    );
    let ticket_cipher = encrypt(key, 2, &ticket_plaintext, sequence);
    let authenticator_cipher = encrypt(
        key,
        USAGE_AP_REQ_AUTHENTICATOR,
        &authenticator(client, realm, timestamp),
        sequence,
    );
    tlv(
        AP_REQ_TAG,
        &tlv(
            0x30,
            &[
                der_context(0, &der_integer(KRB5_PVNO)),
                der_context(1, &der_integer(AP_REQ_MSG_TYPE)),
                der_context(2, &tlv(0x03, &AP_OPTIONS_NONE)),
                der_context(3, &ticket(server, realm, &ticket_cipher)),
                der_context(4, &encrypted_data(&authenticator_cipher)),
            ]
            .concat(),
        ),
    )
}

/// Build the `AP-REP` a server answers with.
pub(crate) fn ap_rep(realm: &str, timestamp: u64, key: &[u8; 16], sequence: &mut u64) -> Vec<u8> {
    let enc_ap_rep_part = tlv(
        0x30,
        &[
            der_context(0, &der_time(timestamp)),
            der_context(1, &der_integer(0)),
            // `[3]` sequence number: the reply number a real server picks.
            der_context(3, &der_integer(1)),
        ]
        .concat(),
    );
    let cipher = encrypt(key, USAGE_AP_REP_ENC_PART, &enc_ap_rep_part, sequence);
    let _ = realm;
    tlv(
        AP_REP_TAG,
        &tlv(
            0x30,
            &[
                der_context(0, &der_integer(KRB5_PVNO)),
                der_context(1, &der_integer(AP_REP_MSG_TYPE)),
                der_context(2, &encrypted_data(&cipher)),
            ]
            .concat(),
        ),
    )
}

/// The tag of a token, checked before anything is decrypted.
fn application_tag(message: &[u8]) -> Result<u8, KerberosError> {
    match message.first() {
        Some(tag) => Ok(*tag),
        None => Err(KerberosError::bad_message()),
    }
}

/// Walk the outer `[APPLICATION n] SEQUENCE` and return the message type from its
/// `[1] msg-type` field.
fn message_type(message: &[u8], expected_tag: u8) -> Result<u64, KerberosError> {
    if application_tag(message)? != expected_tag {
        return Err(KerberosError::modified());
    }
    let Some(application) = application_body(message) else {
        return Err(KerberosError::bad_message());
    };
    let mut cursor = 0;
    let Some((0x30, body)) = take_tlv(application, &mut cursor) else {
        return Err(KerberosError::bad_message());
    };
    let mut body_cursor = 0;
    while let Some((tag, content)) = take_tlv(body, &mut body_cursor) {
        if tag != 0xa1 {
            continue;
        }
        let mut inner = 0;
        let Some((0x02, value)) = take_tlv(content, &mut inner) else {
            return Err(KerberosError::bad_message());
        };
        return Ok(value
            .iter()
            .fold(0_u64, |acc, byte| (acc << 8) | u64::from(*byte)));
    }
    Err(KerberosError::bad_message())
}

/// Pull the `[4]`/`[2]` `EncryptedData` ciphertext out of a token.
fn encrypted_blob(message: &[u8], field: u8) -> Result<Vec<u8>, KerberosError> {
    let Some(application) = application_body(message) else {
        return Err(KerberosError::bad_message());
    };
    let mut cursor = 0;
    let Some((0x30, body)) = take_tlv(application, &mut cursor) else {
        return Err(KerberosError::bad_message());
    };
    let mut body_cursor = 0;
    while let Some((tag, content)) = take_tlv(body, &mut body_cursor) {
        if tag != 0xa0 | field {
            continue;
        }
        // EncryptedData: SEQUENCE { [0] etype, [1] kvno, [2] OCTET STRING cipher }
        let mut ed_cursor = 0;
        let Some((0x30, ed)) = take_tlv(content, &mut ed_cursor) else {
            return Err(KerberosError::bad_message());
        };
        let mut inner = 0;
        while let Some((tag, value)) = take_tlv(ed, &mut inner) {
            if tag != 0xa2 {
                continue;
            }
            let mut octet = 0;
            let Some((0x04, cipher)) = take_tlv(value, &mut octet) else {
                return Err(KerberosError::bad_message());
            };
            return Ok(cipher.to_vec());
        }
        return Err(KerberosError::bad_message());
    }
    Err(KerberosError::bad_message())
}

// ── Context ──────────────────────────────────────────────────────────────

/// One side of an `AP-REQ` / `AP-REP` exchange.
#[derive(Debug, Clone)]
pub(crate) struct KerberosContext {
    /// The principal's long-term key, derived from its password.
    key: [u8; 16],
    /// Whether this side initiated the exchange.
    client: bool,
    /// How many tokens have been produced or consumed.
    step: u32,
    /// Set once the peer's token verified.
    established: bool,
    /// Confounder stream state (see [`fill_pseudo_random`]).
    sequence: u64,
    /// The realm both sides claim.
    realm: String,
}

impl KerberosContext {
    /// A client context for `principal`/`password` in `realm`.
    pub(crate) fn client(password: &str, realm: &str, sequence: u64) -> Self {
        Self {
            key: long_term_key(password),
            client: true,
            step: 0,
            established: false,
            sequence,
            realm: realm.to_string(),
        }
    }

    /// A server context accepting `principal`/`password` in `realm`.
    pub(crate) fn server(password: &str, realm: &str, sequence: u64) -> Self {
        Self {
            key: long_term_key(password),
            client: false,
            step: 0,
            established: false,
            sequence,
            realm: realm.to_string(),
        }
    }

    /// Whether the exchange completed.
    pub(crate) fn is_established(&self) -> bool {
        self.established
    }

    /// How many steps have run.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn step(&self) -> u32 {
        self.step
    }

    /// The key both sides share after the exchange.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn session_key(&self) -> [u8; 16] {
        hmac_md5(&self.key, self.realm.as_bytes())
    }

    /// Advance the exchange by one token, returning the token to send back (empty
    /// once the context is established).
    ///
    /// A client's first call passes `None` (there is nothing to answer yet) and
    /// produces the `AP-REQ`; a server's first call passes the `AP-REQ`.
    pub(crate) fn advance(
        &mut self,
        input: Option<&[u8]>,
        principal: &str,
        timestamp: u64,
    ) -> Result<Vec<u8>, KerberosError> {
        if self.client {
            match self.step {
                0 => {
                    if input.is_some() {
                        return Err(KerberosError::modified());
                    }
                    self.step = 1;
                    Ok(ap_req(
                        principal,
                        "krbtgt/WIE.LOCAL",
                        &self.realm,
                        timestamp,
                        &self.key,
                        &mut self.sequence,
                    ))
                }
                1 => {
                    let token = input.ok_or_else(KerberosError::bad_message)?;
                    if message_type(token, AP_REP_TAG)? != AP_REP_MSG_TYPE {
                        return Err(KerberosError::modified());
                    }
                    let cipher = encrypted_blob(token, 2)?;
                    // The reply has to decrypt *and* pass its checksum: that is
                    // the server proving it holds the same long-term key.
                    decrypt(&self.key, USAGE_AP_REP_ENC_PART, &cipher)?;
                    self.step = 2;
                    self.established = true;
                    Ok(Vec::new())
                }
                _ => Err(KerberosError::modified()),
            }
        } else {
            match self.step {
                0 => {
                    let token = input.ok_or_else(KerberosError::bad_message)?;
                    if message_type(token, AP_REQ_TAG)? != AP_REQ_MSG_TYPE {
                        return Err(KerberosError::modified());
                    }
                    let cipher = encrypted_blob(token, 4)?;
                    let plaintext = decrypt(&self.key, USAGE_AP_REQ_AUTHENTICATOR, &cipher)?;
                    // A parsed authenticator proves the token really was built by
                    // this module rather than being 24 random bytes.
                    let mut cursor = 0;
                    let Some((0x30, _)) = take_tlv(&plaintext, &mut cursor) else {
                        return Err(KerberosError::bad_integrity());
                    };
                    self.step = 1;
                    self.established = true;
                    Ok(ap_rep(
                        &self.realm,
                        timestamp,
                        &self.key,
                        &mut self.sequence,
                    ))
                }
                1 => {
                    // A server has nothing to add once the reply is sent.
                    self.established = true;
                    Ok(Vec::new())
                }
                _ => Err(KerberosError::modified()),
            }
        }
    }
}

/// Where a token starts in the exchange, for diagnostics.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn token_tag_name(message: &[u8]) -> &'static str {
    match message.first() {
        Some(&AP_REQ_TAG) => "AP-REQ",
        Some(&AP_REP_TAG) => "AP-REP",
        _ => "unknown",
    }
}
