//! Pure-Rust PKCS#12 (PFX) inspection, decryption, and CryptoAPI
//! `PRIVATEKEYBLOB` encoding.

use pkcs1::der::Decode as _;

/// `PRIVATEKEYBLOB` / `CUR_BLOB_VERSION` / `CALG_RSA_KEYX` / `RSA2`.
const PRIVATEKEYBLOB: u8 = 7;
const CUR_BLOB_VERSION: u8 = 2;
const CALG_RSA_KEYX: u32 = 0xA400;
const RSA_MAGIC_KEY: u32 = 0x3241_5352;
/// Default public exponent fallback when the key's exponent does not fit `u32`.
const RSA_PUBEXP: u32 = 65_537;
/// `sizeof(BLOBHEADER) + sizeof(RSAPUBKEY)`.
const KEY_BLOB_HEADER: u32 = 8 + 12;

/// One decrypted PKCS#12 bundle.
#[derive(Debug)]
#[allow(dead_code)]
pub(crate) struct PfxStore {
    pub(crate) key: RsaKey,
    /// DER certificates, leaf first.
    pub(crate) chain: Vec<Vec<u8>>,
}

/// Two-prime RSA private key fields as big-endian magnitudes.
#[derive(Debug)]
#[allow(dead_code)]
pub(crate) struct RsaKey {
    pub(crate) bitlen: u32,
    pub(crate) public_exponent: u32,
    pub(crate) modulus: Vec<u8>,
    pub(crate) prime1: Vec<u8>,
    pub(crate) prime2: Vec<u8>,
    pub(crate) exponent1: Vec<u8>,
    pub(crate) exponent2: Vec<u8>,
    pub(crate) coefficient: Vec<u8>,
    pub(crate) private_exponent: Vec<u8>,
}

/// Checks whether `bytes` has a valid ASN.1 DER PKCS#12 PFX envelope:
/// `SEQUENCE { version INTEGER (3), authSafe ContentInfo { contentType OID, ... }, ... }`.
#[must_use]
pub(crate) fn is_pfx_blob(bytes: &[u8]) -> bool {
    let Some((tag, content, _rest)) = read_der_tlv(bytes) else {
        return false;
    };
    if tag != 0x30 {
        return false;
    }
    let Some((ver_tag, ver_bytes, after_ver)) = read_der_tlv(content) else {
        return false;
    };
    if ver_tag != 0x02 || ver_bytes != [3] {
        return false;
    }
    let Some((ci_tag, ci_content, _after_ci)) = read_der_tlv(after_ver) else {
        return false;
    };
    if ci_tag != 0x30 {
        return false;
    }
    let Some((oid_tag, oid_bytes, _)) = read_der_tlv(ci_content) else {
        return false;
    };
    // PKCS#7 data OID: 1.2.840.113549.1.7.1
    const PKCS7_DATA_OID: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01];
    oid_tag == 0x06 && oid_bytes == PKCS7_DATA_OID
}

/// Read one DER Tag-Length-Value tuple, returning `(tag, value, remainder)`.
fn read_der_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&len_byte, mut rest) = rest.split_first()?;
    let len = if len_byte & 0x80 == 0 {
        usize::from(len_byte)
    } else {
        let count = usize::from(len_byte & 0x7f);
        if count == 0 || count > 4 || rest.len() < count {
            return None;
        }
        let mut n = 0usize;
        for &b in &rest[..count] {
            n = (n << 8) | usize::from(b);
        }
        rest = &rest[count..];
        n
    };
    if rest.len() < len {
        return None;
    }
    Some((tag, &rest[..len], &rest[len..]))
}

/// What `PFXImportCertStore` can decide without a guest certificate store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImportPreflight {
    /// Not a PFX envelope at all: Windows answers `ERROR_INVALID_DATA`.
    InvalidBlob,
    /// A PFX whose MAC (or encrypted-bag padding) rejects the password:
    /// Windows answers `ERROR_INVALID_PASSWORD`.
    WrongPassword,
    /// A PFX the guest can import.
    Imports,
}

/// Classify a `PFXImportCertStore` call.
///
/// The MAC of a PFX is what makes the password check exact: `Pkcs12Archive`
/// verifies it when the file carries one and accepts the archive when it does
/// not, so a password-less PFX is never mistaken for a wrong password. Bag
/// padding failing means the same thing as a MAC mismatch — the password was
/// wrong — while any other decode failure is a malformed blob.
#[must_use]
pub(crate) fn import_preflight(pfx: &[u8], password: &str) -> ImportPreflight {
    if !is_pfx_blob(pfx) {
        return ImportPreflight::InvalidBlob;
    }
    match p12_keystore::Pkcs12Archive::from_pkcs12(pfx, password) {
        Ok(_) => ImportPreflight::Imports,
        Err(p12_keystore::error::Error::MacError(_) | p12_keystore::error::Error::UnpadError) => {
            ImportPreflight::WrongPassword
        }
        Err(_) => ImportPreflight::InvalidBlob,
    }
}

/// Verify that `password` decrypts `pfx`.
#[must_use]
pub(crate) fn verify_password(pfx: &[u8], password: &str) -> bool {
    p12_keystore::KeyStore::from_pkcs12(pfx, password, p12_keystore::Pkcs12ImportPolicy::Strict)
        .is_ok()
}

/// Decrypts `pfx` and extracts its RSA key and certificate chain.
#[allow(dead_code)]
#[must_use]
pub(crate) fn parse_pfx(pfx: &[u8], password: &str) -> Option<PfxStore> {
    let keystore = p12_keystore::KeyStore::from_pkcs12(
        pfx,
        password,
        p12_keystore::Pkcs12ImportPolicy::Strict,
    )
    .ok()?;
    let (_alias, chain) = keystore.private_key_chain()?;
    let key = rsa_key(chain.key().as_der())?;
    let chain = chain
        .certs()
        .iter()
        .map(|cert| cert.as_der().to_vec())
        .collect();
    Some(PfxStore { key, chain })
}

/// Splits a PKCS#8 `PrivateKeyInfo` holding a two-prime RSA key into fields.
#[allow(dead_code)]
fn rsa_key(pkcs8_der: &[u8]) -> Option<RsaKey> {
    let info = pkcs8::PrivateKeyInfoRef::from_der(pkcs8_der).ok()?;
    if info.algorithm.oid != pkcs1::ALGORITHM_OID {
        return None;
    }
    let key = pkcs1::RsaPrivateKeyRef::from_der(info.private_key.as_bytes()).ok()?;
    if key.other_prime_infos.is_some() {
        return None;
    }
    let modulus = key.modulus.as_bytes();
    let first = *modulus.first()?;
    let bitlen = u32::try_from(modulus.len())
        .ok()?
        .checked_mul(8)?
        .checked_sub(first.leading_zeros())?;
    let public_exponent = be_u32(key.public_exponent.as_bytes()).unwrap_or(RSA_PUBEXP);
    Some(RsaKey {
        bitlen,
        public_exponent,
        modulus: modulus.to_vec(),
        prime1: key.prime1.as_bytes().to_vec(),
        prime2: key.prime2.as_bytes().to_vec(),
        exponent1: key.exponent1.as_bytes().to_vec(),
        exponent2: key.exponent2.as_bytes().to_vec(),
        coefficient: key.coefficient.as_bytes().to_vec(),
        private_exponent: key.private_exponent.as_bytes().to_vec(),
    })
}

#[allow(dead_code)]
fn be_u32(bytes: &[u8]) -> Option<u32> {
    if bytes.len() > 4 {
        return None;
    }
    Some(
        bytes
            .iter()
            .fold(0_u32, |acc, &b| (acc << 8) | u32::from(b)),
    )
}

/// Encode `key` as a standard CryptoAPI `PRIVATEKEYBLOB` (`BLOBHEADER` +
/// `RSAPUBKEY` + little-endian n, p, q, dp, dq, qinv, d).
#[allow(dead_code)]
#[must_use]
pub(crate) fn private_key_blob(key: &RsaKey) -> Option<Vec<u8>> {
    let full = usize::try_from(key.bitlen.div_ceil(8)).ok()?;
    let half = usize::try_from(key.bitlen.div_ceil(16)).ok()?;
    let size = KEY_BLOB_HEADER.checked_add(key.bitlen.checked_mul(9)? / 16)?;
    let mut blob = Vec::with_capacity(usize::try_from(size).ok()?);
    blob.extend_from_slice(&[PRIVATEKEYBLOB, CUR_BLOB_VERSION, 0, 0]);
    blob.extend_from_slice(&CALG_RSA_KEYX.to_le_bytes());
    blob.extend_from_slice(&RSA_MAGIC_KEY.to_le_bytes());
    blob.extend_from_slice(&key.bitlen.to_le_bytes());
    blob.extend_from_slice(&key.public_exponent.to_le_bytes());
    for (value, width) in [
        (&key.modulus, full),
        (&key.prime1, half),
        (&key.prime2, half),
        (&key.exponent1, half),
        (&key.exponent2, half),
        (&key.coefficient, half),
        (&key.private_exponent, full),
    ] {
        if value.len() > width {
            return None;
        }
        blob.extend(value.iter().rev());
        blob.resize(blob.len().checked_add(width - value.len())?, 0);
    }
    Some(blob)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toy_key() -> RsaKey {
        RsaKey {
            bitlen: 32,
            public_exponent: 3,
            modulus: vec![0xC1, 0x02, 0x03, 0x04],
            prime1: vec![0xE1, 0x02],
            prime2: vec![0x05],
            exponent1: vec![0x11, 0x12],
            exponent2: vec![0x21, 0x22],
            coefficient: vec![0x31, 0x32],
            private_exponent: vec![0x41, 0x42, 0x43, 0x44],
        }
    }

    #[test]
    fn private_key_blob_matches_cryptoapi_layout() {
        let blob = private_key_blob(&toy_key()).expect("blob");
        assert_eq!(blob.len(), 38);
        assert_eq!(&blob[..8], &[7, 2, 0, 0, 0x00, 0xA4, 0, 0]);
        assert_eq!(&blob[8..12], b"RSA2");
        assert_eq!(&blob[12..16], &32_u32.to_le_bytes());
        assert_eq!(&blob[16..20], &3_u32.to_le_bytes());
        assert_eq!(&blob[20..24], &[0x04, 0x03, 0x02, 0xC1]);
        assert_eq!(&blob[24..26], &[0x02, 0xE1]);
        assert_eq!(&blob[26..28], &[0x05, 0x00]);
        assert_eq!(&blob[34..38], &[0x44, 0x43, 0x42, 0x41]);
    }

    #[test]
    fn oversized_field_is_rejected() {
        let mut key = toy_key();
        key.prime1 = vec![1, 2, 3];
        assert!(private_key_blob(&key).is_none());
    }

    #[test]
    fn garbage_pfx_is_rejected() {
        assert!(!is_pfx_blob(b"not a pfx"));
        assert!(!verify_password(b"not a pfx", ""));
        assert!(parse_pfx(b"not a pfx", "").is_none());
    }

    #[test]
    fn real_pfx_verifies_and_parses() {
        for pfx in [
            &include_bytes!("testdata/rsa1024-aes.pfx")[..],
            &include_bytes!("testdata/rsa1024-3des.pfx")[..],
        ] {
            assert!(is_pfx_blob(pfx), "recognized as PFX");
            assert!(!verify_password(pfx, "wrong"), "wrong password rejected");
            assert!(verify_password(pfx, "wie"), "correct password verified");
            let store = parse_pfx(pfx, "wie").expect("decrypts");
            assert_eq!(store.key.bitlen, 1024);
            assert_eq!(store.key.public_exponent, 65_537);
            assert_eq!(store.chain.len(), 1);
            assert_eq!(store.chain[0].first(), Some(&0x30));
            let blob = private_key_blob(&store.key).expect("blob");
            assert_eq!(blob.len(), 20 + 1024 * 9 / 16);
            assert_eq!(blob[20 + 127], 0xC9);
        }
    }

    #[test]
    fn import_preflight_classifies_blobs_and_passwords() {
        assert_eq!(
            import_preflight(b"not a pfx", ""),
            ImportPreflight::InvalidBlob
        );
        for pfx in [
            &include_bytes!("testdata/rsa1024-aes.pfx")[..],
            &include_bytes!("testdata/rsa1024-3des.pfx")[..],
        ] {
            assert_eq!(import_preflight(pfx, "wie"), ImportPreflight::Imports);
            assert_eq!(
                import_preflight(pfx, "wrong"),
                ImportPreflight::WrongPassword,
                "a MAC mismatch is a wrong password, not a malformed blob"
            );
        }
        // A truncated PFX is malformed, not a password problem.
        let pfx = &include_bytes!("testdata/rsa1024-aes.pfx")[..];
        assert_eq!(
            import_preflight(&pfx[..pfx.len() / 2], "wie"),
            ImportPreflight::InvalidBlob
        );
    }

    #[test]
    fn big_endian_exponent() {
        assert_eq!(be_u32(&[0x01, 0x00, 0x01]), Some(65_537));
        assert_eq!(be_u32(&[1, 2, 3, 4, 5]), None);
    }
}
