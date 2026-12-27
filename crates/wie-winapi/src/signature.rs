//! Public keys and the signatures they check, for `bcrypt.dll` and the CryptoAPI
//! of `advapi32.dll`. `crypt32.dll` goes through both to follow a certificate to
//! its root. On the RustCrypto crates the TLS client already uses.

use p256::ecdsa::signature::hazmat::PrehashVerifier as _;
use rsa::BoxedUint;
use rsa::pkcs1v15::Pkcs1v15Sign;

/// Larger than any key a certificate has.
const MAX_RSA_BITS: usize = 16_384;

/// The hash a signature is made over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Digest {
    Md5,
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl Digest {
    /// What PKCS #1 puts before the hash: a DER `DigestInfo` that names it.
    fn prefix(self) -> &'static [u8] {
        match self {
            Self::Md5 => &[
                0x30, 0x20, 0x30, 0x0c, 0x06, 0x08, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x05,
                0x05, 0x00, 0x04, 0x10,
            ],
            Self::Sha1 => &[
                0x30, 0x21, 0x30, 0x09, 0x06, 0x05, 0x2b, 0x0e, 0x03, 0x02, 0x1a, 0x05, 0x00, 0x04,
                0x14,
            ],
            Self::Sha256 => &[
                0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
                0x01, 0x05, 0x00, 0x04, 0x20,
            ],
            Self::Sha384 => &[
                0x30, 0x41, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
                0x02, 0x05, 0x00, 0x04, 0x30,
            ],
            Self::Sha512 => &[
                0x30, 0x51, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
                0x03, 0x05, 0x00, 0x04, 0x40,
            ],
        }
    }
}

/// A key that checks signatures.
#[derive(Debug, Clone)]
pub(crate) enum PublicKey {
    Rsa(rsa::PublicKey),
    P256(p256::ecdsa::VerifyingKey),
    P384(p384::ecdsa::VerifyingKey),
}

impl PublicKey {
    /// An RSA key from its big-endian numbers.
    pub(crate) fn rsa(modulus: &[u8], exponent: &[u8]) -> Option<Self> {
        let modulus = BoxedUint::from_be_slice_vartime(modulus);
        let exponent = BoxedUint::from_be_slice_vartime(exponent);
        rsa::PublicKey::new_with_size_limits(
            modulus,
            exponent,
            rsa::PublicKey::MIN_SIZE..=MAX_RSA_BITS,
        )
        .ok()
        .map(Self::Rsa)
    }

    /// The point `x || y` of P-256 or P-384, whichever has numbers of that size.
    pub(crate) fn ecdsa(point: &[u8]) -> Option<Self> {
        let encoded = [&[4], point].concat();
        match point.len() {
            64 => p256::ecdsa::VerifyingKey::from_sec1_bytes(&encoded)
                .ok()
                .map(Self::P256),
            96 => p384::ecdsa::VerifyingKey::from_sec1_bytes(&encoded)
                .ok()
                .map(Self::P384),
            _ => None,
        }
    }

    /// Whether `signature` is this key's over `hash`. An RSA one is big-endian,
    /// with the PKCS #1 padding that names `digest`; an ECDSA one is `r || s`.
    /// shortcut: no RSA-PSS; add it when a program checks one through CNG.
    pub(crate) fn verify(&self, digest: Option<Digest>, hash: &[u8], signature: &[u8]) -> bool {
        match (self, digest) {
            (Self::Rsa(key), Some(digest)) => {
                let scheme = Pkcs1v15Sign {
                    hash_len: Some(hash.len()),
                    prefix: digest.prefix().into(),
                };
                key.verify(scheme, hash, signature).is_ok()
            }
            (Self::Rsa(_), None) => false,
            (Self::P256(key), _) => p256::ecdsa::Signature::from_slice(signature)
                .is_ok_and(|signature| key.verify_prehash(hash, &signature).is_ok()),
            (Self::P384(key), _) => p384::ecdsa::Signature::from_slice(signature)
                .is_ok_and(|signature| key.verify_prehash(hash, &signature).is_ok()),
        }
    }
}
