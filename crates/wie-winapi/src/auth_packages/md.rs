//! The three hash primitives NTLMv2 needs: MD4 (RFC 1320), MD5 (RFC 1321) and
//! HMAC-MD5 (RFC 2104/2202).
//!
//! Written out rather than pulled from a crate so the workspace keeps its
//! `cargo tree -i cc` guarantee (no C hash backend) and so the exact rounding
//! rules the NTLM spec depends on — UTF-16LE, upper-cased user names, the
//! `NTOWFv2` key derivation — stay visible next to the code that uses them.
//!
//! All three are one-shot: NTLM and Kerberos hash short, complete values
//! (a password, a challenge blob, a token), so an incremental API would only add
//! state nobody needs.

/// `MD4` of `data` (RFC 1320).
///
/// NTLM hashes a password with MD4 — the reason an NTLM password hash is
/// 16 bytes rather than a salted 64.
pub(crate) fn md4(data: &[u8]) -> [u8; 16] {
    // Padding: 0x80, then zeroes until the length is 56 mod 64, then the bit
    // length as a little-endian u64.
    let mut message = data.to_vec();
    let bit_len = u64::try_from(data.len()).unwrap_or(0).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_le_bytes());

    let mut state: [u32; 4] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    for block in message.as_chunks::<64>().0 {
        let mut words = [0u32; 16];
        for (index, slot) in words.iter_mut().enumerate() {
            let base = index * 4;
            *slot = u32::from_le_bytes([
                block[base],
                block[base + 1],
                block[base + 2],
                block[base + 3],
            ]);
        }
        let [mut a, mut b, mut c, mut d] = state;

        // Round 1: F(b,c,d) = (b & c) | (!b & d), no constant.
        for index in 0..16 {
            let (x, y, z) = (a, b, c);
            let shift = [3_u32, 7, 11, 19][index % 4];
            let next = x
                .wrapping_add((y & z) | (!y & d))
                .wrapping_add(words[index])
                .rotate_left(shift);
            a = d;
            d = c;
            c = b;
            b = next;
        }
        // Round 2: G(b,c,d) = (b & c) | (b & d) | (c & d), constant 0x5A827999.
        for index in 0..16 {
            let word_index = (index % 4) * 4 + index / 4;
            let (x, y, z) = (a, b, c);
            let shift = [3_u32, 5, 9, 13][index % 4];
            let next = x
                .wrapping_add((y & z) | (y & d) | (z & d))
                .wrapping_add(words[word_index])
                .wrapping_add(0x5a82_7999)
                .rotate_left(shift);
            a = d;
            d = c;
            c = b;
            b = next;
        }
        // Round 3: H(b,c,d) = b ^ c ^ d, constant 0x6ED9EBA1.
        for index in 0..16 {
            let word_index = [0_u32, 8, 4, 12, 2, 10, 6, 14, 1, 9, 5, 13, 3, 11, 7, 15][index];
            let (x, y, z) = (a, b, c);
            let shift = [3_u32, 9, 11, 15][index % 4];
            let next = x
                .wrapping_add(y ^ z ^ d)
                .wrapping_add(words[word_index as usize])
                .wrapping_add(0x6ed9_eba1)
                .rotate_left(shift);
            a = d;
            d = c;
            c = b;
            b = next;
        }

        for (slot, value) in state.iter_mut().zip([a, b, c, d]) {
            *slot = slot.wrapping_add(value);
        }
    }

    let mut digest = [0_u8; 16];
    for (index, word) in state.iter().enumerate() {
        digest[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    digest
}

/// Per-round left-rotation amounts for MD5 (RFC 1321 §3.4).
const MD5_SHIFTS: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
    14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
    21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

/// The `K[i] = floor(2^32 * abs(sin(i + 1)))` table (RFC 1321 §3.4).
const MD5_K: [u32; 64] = [
    0xd76a_a478,
    0xe8c7_b756,
    0x2420_70db,
    0xc1bd_ceee,
    0xf57c_0faf,
    0x4787_c62a,
    0xa830_4613,
    0xfd46_9501,
    0x6980_98d8,
    0x8b44_f7af,
    0xffff_5bb1,
    0x895c_d7be,
    0x6b90_1122,
    0xfd98_7193,
    0xa679_438e,
    0x49b4_0821,
    0xf61e_2562,
    0xc040_b340,
    0x265e_5a51,
    0xe9b6_c7aa,
    0xd62f_105d,
    0x0244_1453,
    0xd8a1_e681,
    0xe7d3_fbc8,
    0x21e1_cde6,
    0xc337_07d6,
    0xf4d5_0d87,
    0x455a_14ed,
    0xa9e3_e905,
    0xfcef_a3f8,
    0x676f_02d9,
    0x8d2a_4c8a,
    0xfffa_3942,
    0x8771_f681,
    0x6d9d_6122,
    0xfde5_380c,
    0xa4be_ea44,
    0x4bde_cfa9,
    0xf6bb_4b60,
    0xbebf_bc70,
    0x289b_7ec6,
    0xeaa1_27fa,
    0xd4ef_3085,
    0x0488_1d05,
    0xd9d4_d039,
    0xe6db_99e5,
    0x1fa2_7cf8,
    0xc4ac_5665,
    0xf429_2244,
    0x432a_ff97,
    0xab94_23a7,
    0xfc93_a039,
    0x655b_59c3,
    0x8f0c_cc92,
    0xffef_f47d,
    0x8584_5dd1,
    0x6fa8_7e4f,
    0xfe2c_e6e0,
    0xa301_4314,
    0x4e08_11a1,
    0xf753_7e82,
    0xbd3a_f235,
    0x2ad7_d2bb,
    0xeb86_d391,
];

/// MD5 (RFC 1321), the HMAC NTLM and RC4-HMAC Kerberos are both built on.
pub(crate) fn md5(data: &[u8]) -> [u8; 16] {
    let mut message = data.to_vec();
    let bit_len = u64::try_from(data.len()).unwrap_or(0).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_le_bytes());

    let mut state: [u32; 4] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    for block in message.as_chunks::<64>().0 {
        let mut words = [0u32; 16];
        for (index, slot) in words.iter_mut().enumerate() {
            let base = index * 4;
            *slot = u32::from_le_bytes([
                block[base],
                block[base + 1],
                block[base + 2],
                block[base + 3],
            ]);
        }
        let [mut a, mut b, mut c, mut d] = state;
        for index in 0..64 {
            let (f, g) = match index / 16 {
                0 => ((b & c) | (!b & d), index),
                1 => ((d & b) | (!d & c), (5 * index + 1) % 16),
                2 => (b ^ c ^ d, (3 * index + 5) % 16),
                _ => (c ^ (b | !d), (7 * index) % 16),
            };
            let rotated = a
                .wrapping_add(f)
                .wrapping_add(MD5_K[index])
                .wrapping_add(words[g])
                .rotate_left(MD5_SHIFTS[index]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(rotated);
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d]) {
            *slot = slot.wrapping_add(value);
        }
    }

    let mut digest = [0_u8; 16];
    for (index, word) in state.iter().enumerate() {
        digest[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    digest
}

/// HMAC-MD5 (RFC 2104) with a 16-byte key — the size NTLM and RC4-HMAC always
/// use, so the generic key-length handling of the RFC collapses to two 64-byte
/// blocks.
pub(crate) fn hmac_md5(key: &[u8], data: &[u8]) -> [u8; 16] {
    let mut block = [0_u8; 64];
    // RFC 2104 §2: a key longer than the hash's block size is replaced by its
    // own digest first, so the block is never truncated silently.
    if key.len() > 64 {
        block[..16].copy_from_slice(&md5(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }

    let mut inner = Vec::with_capacity(64 + data.len());
    let mut outer = Vec::with_capacity(64 + 16);
    for byte in block {
        inner.push(byte ^ 0x36);
        outer.push(byte ^ 0x5c);
    }
    inner.extend_from_slice(data);
    let inner_digest = md5(&inner);
    outer.extend_from_slice(&inner_digest);
    md5(&outer)
}
