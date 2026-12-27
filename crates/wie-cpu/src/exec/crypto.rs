//! AES-NI, PCLMULQDQ, and SHA-NI (SHA-1 & SHA-256) execution for the iced interpreter.

use iced_x86::{Instruction, Mnemonic};

use crate::consts::XMM_BYTES;
use crate::mem::GuestMemory;
use crate::regs::RegFile;

use super::StepExecError;
use super::sse::{read_sse_op, write_sse_op};

// Standard FIPS-197 AES forward S-box.
#[rustfmt::skip]
const SBOX: [u8; 256] = [
    0x63,0x7c,0x77,0x7b,0xf2,0x6b,0x6f,0xc5,0x30,0x01,0x67,0x2b,0xfe,0xd7,0xab,0x76,
    0xca,0x82,0xc9,0x7d,0xfa,0x59,0x47,0xf0,0xad,0xd4,0xa2,0xaf,0x9c,0xa4,0x72,0xc0,
    0xb7,0xfd,0x93,0x26,0x36,0x3f,0xf7,0xcc,0x34,0xa5,0xe5,0xf1,0x71,0xd8,0x31,0x15,
    0x04,0xc7,0x23,0xc3,0x18,0x96,0x05,0x9a,0x07,0x12,0x80,0xe2,0xeb,0x27,0xb2,0x75,
    0x09,0x83,0x2c,0x1a,0x1b,0x6e,0x5a,0xa0,0x52,0x3b,0xd6,0xb3,0x29,0xe3,0x2f,0x84,
    0x53,0xd1,0x00,0xed,0x20,0xfc,0xb1,0x5b,0x6a,0xcb,0xbe,0x39,0x4a,0x4c,0x58,0xcf,
    0xd0,0xef,0xaa,0xfb,0x43,0x4d,0x33,0x85,0x45,0xf9,0x02,0x7f,0x50,0x3c,0x9f,0xa8,
    0x51,0xa3,0x40,0x8f,0x92,0x9d,0x38,0xf5,0xbc,0xb6,0xda,0x21,0x10,0xff,0xf3,0xd2,
    0xcd,0x0c,0x13,0xec,0x5f,0x97,0x44,0x17,0xc4,0xa7,0x7e,0x3d,0x64,0x5d,0x19,0x73,
    0x60,0x81,0x4f,0xdc,0x22,0x2a,0x90,0x88,0x46,0xee,0xb8,0x14,0xde,0x5e,0x0b,0xdb,
    0xe0,0x32,0x3a,0x0a,0x49,0x06,0x24,0x5c,0xc2,0xd3,0xac,0x62,0x91,0x95,0xe4,0x79,
    0xe7,0xc8,0x37,0x6d,0x8d,0xd5,0x4e,0xa9,0x6c,0x56,0xf4,0xea,0x65,0x7a,0xae,0x08,
    0xba,0x78,0x25,0x2e,0x1c,0xa6,0xb4,0xc6,0xe8,0xdd,0x74,0x1f,0x4b,0xbd,0x8b,0x8a,
    0x70,0x3e,0xb5,0x66,0x48,0x03,0xf6,0x0e,0x61,0x35,0x57,0xb9,0x86,0xc1,0x1d,0x9e,
    0xe1,0xf8,0x98,0x11,0x69,0xd9,0x8e,0x94,0x9b,0x1e,0x87,0xe9,0xce,0x55,0x28,0xdf,
    0x8c,0xa1,0x89,0x0d,0xbf,0xe6,0x42,0x68,0x41,0x99,0x2d,0x0f,0xb0,0x54,0xbb,0x16,
];

// Standard FIPS-197 AES inverse S-box.
#[rustfmt::skip]
const INV_SBOX: [u8; 256] = [
    0x52,0x09,0x6a,0xd5,0x30,0x36,0xa5,0x38,0xbf,0x40,0xa3,0x9e,0x81,0xf3,0xd7,0xfb,
    0x7c,0xe3,0x39,0x82,0x9b,0x2f,0xff,0x87,0x34,0x8e,0x43,0x44,0xc4,0xde,0xe9,0xcb,
    0x54,0x7b,0x94,0x32,0xa6,0xc2,0x23,0x3d,0xee,0x4c,0x95,0x0b,0x42,0xfa,0xc3,0x4e,
    0x08,0x2e,0xa1,0x66,0x28,0xd9,0x24,0xb2,0x76,0x5b,0xa2,0x49,0x6d,0x8b,0xd1,0x25,
    0x72,0xf8,0xf6,0x64,0x86,0x68,0x98,0x16,0xd4,0xa4,0x5c,0xcc,0x5d,0x65,0xb6,0x92,
    0x6c,0x70,0x48,0x50,0xfd,0xed,0xb9,0xda,0x5e,0x15,0x46,0x57,0xa7,0x8d,0x9d,0x84,
    0x90,0xd8,0xab,0x00,0x8c,0xbc,0xd3,0x0a,0xf7,0xe4,0x58,0x05,0xb8,0xb3,0x45,0x06,
    0xd0,0x2c,0x1e,0x8f,0xca,0x3f,0x0f,0x02,0xc1,0xaf,0xbd,0x03,0x01,0x13,0x8a,0x6b,
    0x3a,0x91,0x11,0x41,0x4f,0x67,0xdc,0xea,0x97,0xf2,0xcf,0xce,0xf0,0xb4,0xe6,0x73,
    0x96,0xac,0x74,0x22,0xe7,0xad,0x35,0x85,0xe2,0xf9,0x37,0xe8,0x1c,0x75,0xdf,0x6e,
    0x47,0xf1,0x1a,0x71,0x1d,0x29,0xc5,0x89,0x6f,0xb7,0x62,0x0e,0xaa,0x18,0xbe,0x1b,
    0xfc,0x56,0x3e,0x4b,0xc6,0xd2,0x79,0x20,0x9a,0xdb,0xc0,0xfe,0x78,0xcd,0x5a,0xf4,
    0x1f,0xdd,0xa8,0x33,0x88,0x07,0xc7,0x31,0xb1,0x12,0x10,0x59,0x27,0x80,0xec,0x5f,
    0x60,0x51,0x7f,0xa9,0x19,0xb5,0x4a,0x0d,0x2d,0xe5,0x7a,0x9f,0x93,0xc9,0x9c,0xef,
    0xa0,0xe0,0x3b,0x4d,0xae,0x2a,0xf5,0xb0,0xc8,0xeb,0xbb,0x3c,0x83,0x53,0x99,0x61,
    0x17,0x2b,0x04,0x7e,0xba,0x77,0xd6,0x26,0xe1,0x69,0x14,0x63,0x55,0x21,0x0c,0x7d,
];

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0_u8;
    for _ in 0..8 {
        if b & 1 != 0 {
            product ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= 0x1b;
        }
        b >>= 1;
    }
    product
}

fn shift_rows(state: [u8; 16]) -> [u8; 16] {
    [
        state[0], state[5], state[10], state[15], state[4], state[9], state[14], state[3],
        state[8], state[13], state[2], state[7], state[12], state[1], state[6], state[11],
    ]
}

fn inv_shift_rows(state: [u8; 16]) -> [u8; 16] {
    [
        state[0], state[13], state[10], state[7], state[4], state[1], state[14], state[11],
        state[8], state[5], state[2], state[15], state[12], state[9], state[6], state[3],
    ]
}

fn mix_columns(state: [u8; 16]) -> [u8; 16] {
    let mut mixed = [0_u8; 16];
    for column in 0..4 {
        let i = column * 4;
        let (a0, a1, a2, a3) = (state[i], state[i + 1], state[i + 2], state[i + 3]);
        mixed[i] = gf_mul(a0, 2) ^ gf_mul(a1, 3) ^ a2 ^ a3;
        mixed[i + 1] = a0 ^ gf_mul(a1, 2) ^ gf_mul(a2, 3) ^ a3;
        mixed[i + 2] = a0 ^ a1 ^ gf_mul(a2, 2) ^ gf_mul(a3, 3);
        mixed[i + 3] = gf_mul(a0, 3) ^ a1 ^ a2 ^ gf_mul(a3, 2);
    }
    mixed
}

fn inv_mix_columns(state: [u8; 16]) -> [u8; 16] {
    let mut mixed = [0_u8; 16];
    for column in 0..4 {
        let i = column * 4;
        let (a0, a1, a2, a3) = (state[i], state[i + 1], state[i + 2], state[i + 3]);
        mixed[i] = gf_mul(a0, 14) ^ gf_mul(a1, 11) ^ gf_mul(a2, 13) ^ gf_mul(a3, 9);
        mixed[i + 1] = gf_mul(a0, 9) ^ gf_mul(a1, 14) ^ gf_mul(a2, 11) ^ gf_mul(a3, 13);
        mixed[i + 2] = gf_mul(a0, 13) ^ gf_mul(a1, 9) ^ gf_mul(a2, 14) ^ gf_mul(a3, 11);
        mixed[i + 3] = gf_mul(a0, 11) ^ gf_mul(a1, 13) ^ gf_mul(a2, 9) ^ gf_mul(a3, 14);
    }
    mixed
}

fn sub_word(w: u32) -> u32 {
    let b = w.to_le_bytes();
    u32::from_le_bytes([
        SBOX[usize::from(b[0])],
        SBOX[usize::from(b[1])],
        SBOX[usize::from(b[2])],
        SBOX[usize::from(b[3])],
    ])
}

pub(super) fn clmul64(a: u64, b: u64) -> u128 {
    let mut acc = 0_u128;
    let wide_a = u128::from(a);
    for i in 0..64 {
        if (b >> i) & 1 != 0 {
            acc ^= wide_a << i;
        }
    }
    acc
}

fn as_u32x4(v: u128) -> [u32; 4] {
    [
        v as u32,
        (v >> 32) as u32,
        (v >> 64) as u32,
        (v >> 96) as u32,
    ]
}

fn from_u32x4(w: [u32; 4]) -> u128 {
    u128::from(w[0])
        | (u128::from(w[1]) << 32)
        | (u128::from(w[2]) << 64)
        | (u128::from(w[3]) << 96)
}

/// Dispatch AES-NI, PCLMULQDQ, and SHA-NI instructions.
pub(super) fn try_exec(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Option<Result<(), StepExecError>> {
    use Mnemonic as M;
    Some(match instr.mnemonic() {
        M::Aesenc | M::Aesenclast => {
            let state = match read_sse_op(mem, regs, instr, 0, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let key = match read_sse_op(mem, regs, instr, 1, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let mut state_bytes = shift_rows(state.to_le_bytes());
            for x in &mut state_bytes {
                *x = SBOX[usize::from(*x)];
            }
            if instr.mnemonic() == M::Aesenc {
                state_bytes = mix_columns(state_bytes);
            }
            let packed = u128::from_le_bytes(state_bytes) ^ key;
            write_sse_op(mem, regs, instr, 0, packed, XMM_BYTES, false)
        }
        M::Aesdec | M::Aesdeclast => {
            let state = match read_sse_op(mem, regs, instr, 0, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let key = match read_sse_op(mem, regs, instr, 1, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let mut state_bytes = inv_shift_rows(state.to_le_bytes());
            for x in &mut state_bytes {
                *x = INV_SBOX[usize::from(*x)];
            }
            if instr.mnemonic() == M::Aesdec {
                state_bytes = inv_mix_columns(state_bytes);
            }
            let packed = u128::from_le_bytes(state_bytes) ^ key;
            write_sse_op(mem, regs, instr, 0, packed, XMM_BYTES, false)
        }
        M::Aesimc => {
            let src = match read_sse_op(mem, regs, instr, 1, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let out = u128::from_le_bytes(inv_mix_columns(src.to_le_bytes()));
            write_sse_op(mem, regs, instr, 0, out, XMM_BYTES, false)
        }
        M::Aeskeygenassist => {
            let src = match read_sse_op(mem, regs, instr, 1, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let rcon = u32::from(instr.immediate8());
            let words = as_u32x4(src);
            let s1 = sub_word(words[1]);
            let s3 = sub_word(words[3]);
            let packed = from_u32x4([s1, s1.rotate_right(8) ^ rcon, s3, s3.rotate_right(8) ^ rcon]);
            write_sse_op(mem, regs, instr, 0, packed, XMM_BYTES, false)
        }
        M::Pclmulqdq => {
            let a = match read_sse_op(mem, regs, instr, 0, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let b = match read_sse_op(mem, regs, instr, 1, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let imm = instr.immediate8();
            let lhs = if imm & 0x01 != 0 {
                (a >> 64) as u64
            } else {
                a as u64
            };
            let rhs = if imm & 0x10 != 0 {
                (b >> 64) as u64
            } else {
                b as u64
            };
            write_sse_op(mem, regs, instr, 0, clmul64(lhs, rhs), XMM_BYTES, false)
        }
        M::Sha256msg1 => {
            let dst = match read_sse_op(mem, regs, instr, 0, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let src = match read_sse_op(mem, regs, instr, 1, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let dst_words = as_u32x4(dst);
            let src_words = as_u32x4(src);
            let sig0 = |x: u32| x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3);
            let packed = from_u32x4([
                dst_words[0].wrapping_add(sig0(dst_words[1])),
                dst_words[1].wrapping_add(sig0(dst_words[2])),
                dst_words[2].wrapping_add(sig0(dst_words[3])),
                dst_words[3].wrapping_add(sig0(src_words[0])),
            ]);
            write_sse_op(mem, regs, instr, 0, packed, XMM_BYTES, false)
        }
        M::Sha256msg2 => {
            let dst = match read_sse_op(mem, regs, instr, 0, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let src = match read_sse_op(mem, regs, instr, 1, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let dst_words = as_u32x4(dst);
            let src_words = as_u32x4(src);
            let sig1 = |x: u32| x.rotate_right(17) ^ x.rotate_right(19) ^ (x >> 10);
            let w0 = dst_words[0].wrapping_add(sig1(src_words[2]));
            let w1 = dst_words[1].wrapping_add(sig1(src_words[3]));
            let w2 = dst_words[2].wrapping_add(sig1(w0));
            let w3 = dst_words[3].wrapping_add(sig1(w1));
            write_sse_op(
                mem,
                regs,
                instr,
                0,
                from_u32x4([w0, w1, w2, w3]),
                XMM_BYTES,
                false,
            )
        }
        M::Sha256rnds2 => {
            let dst = match read_sse_op(mem, regs, instr, 0, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let src = match read_sse_op(mem, regs, instr, 1, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let wk = as_u32x4(regs.xmm_at(0));
            let dst_words = as_u32x4(dst);
            let src_words = as_u32x4(src);
            // Intel SDM layout: src = [F, E, B, A], dst = [H, G, D, C] (lane 3..0).
            let (mut a, mut b, mut c, mut d_v) =
                (src_words[3], src_words[2], dst_words[3], dst_words[2]);
            let (mut e, mut f, mut g, mut h) =
                (src_words[1], src_words[0], dst_words[1], dst_words[0]);
            let ch = |x: u32, y: u32, z: u32| (x & y) ^ (!x & z);
            let maj = |x: u32, y: u32, z: u32| (x & y) ^ (x & z) ^ (y & z);
            let s0 = |x: u32| x.rotate_right(2) ^ x.rotate_right(13) ^ x.rotate_right(22);
            let s1 = |x: u32| x.rotate_right(6) ^ x.rotate_right(11) ^ x.rotate_right(25);
            for &wk_i in wk.iter().take(2) {
                let t1 = h
                    .wrapping_add(s1(e))
                    .wrapping_add(ch(e, f, g))
                    .wrapping_add(wk_i);
                let t2 = s0(a).wrapping_add(maj(a, b, c));
                h = g;
                g = f;
                f = e;
                e = d_v.wrapping_add(t1);
                d_v = c;
                c = b;
                b = a;
                a = t1.wrapping_add(t2);
            }
            write_sse_op(
                mem,
                regs,
                instr,
                0,
                from_u32x4([f, e, b, a]),
                XMM_BYTES,
                false,
            )
        }
        M::Sha1nexte => {
            let dst = match read_sse_op(mem, regs, instr, 0, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let src = match read_sse_op(mem, regs, instr, 1, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let dst_words = as_u32x4(dst);
            let mut src_words = as_u32x4(src);
            src_words[3] = src_words[3].wrapping_add(dst_words[3].rotate_left(30));
            write_sse_op(mem, regs, instr, 0, from_u32x4(src_words), XMM_BYTES, false)
        }
        M::Sha1msg1 => {
            let dst = match read_sse_op(mem, regs, instr, 0, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let src = match read_sse_op(mem, regs, instr, 1, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let dst_words = as_u32x4(dst);
            let src_words = as_u32x4(src);
            let packed = from_u32x4([
                dst_words[0] ^ src_words[2],
                dst_words[1] ^ src_words[3],
                dst_words[2] ^ dst_words[0],
                dst_words[3] ^ dst_words[1],
            ]);
            write_sse_op(mem, regs, instr, 0, packed, XMM_BYTES, false)
        }
        M::Sha1msg2 => {
            let dst = match read_sse_op(mem, regs, instr, 0, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let src = match read_sse_op(mem, regs, instr, 1, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let dst_words = as_u32x4(dst);
            let src_words = as_u32x4(src);
            let w13 = (dst_words[3] ^ src_words[2]).rotate_left(1);
            let w14 = (dst_words[2] ^ src_words[1]).rotate_left(1);
            let w15 = (dst_words[1] ^ src_words[0]).rotate_left(1);
            let w16 = (dst_words[0] ^ w13).rotate_left(1);
            write_sse_op(
                mem,
                regs,
                instr,
                0,
                from_u32x4([w16, w15, w14, w13]),
                XMM_BYTES,
                false,
            )
        }
        M::Sha1rnds4 => {
            let dst = match read_sse_op(mem, regs, instr, 0, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let src = match read_sse_op(mem, regs, instr, 1, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let func = instr.immediate8() & 3;
            let dst_words = as_u32x4(dst);
            let w = as_u32x4(src);
            let (mut a, mut b, mut c, mut d_v) =
                (dst_words[3], dst_words[2], dst_words[1], dst_words[0]);
            let mut e = 0_u32;
            let k: u32 = match func {
                0 => 0x5A82_7999,
                1 => 0x6ED9_EBA1,
                2 => 0x8F1B_BCDC,
                _ => 0xCA62_C1D6,
            };
            for i in 0..4 {
                let f = match func {
                    0 => (b & c) ^ (!b & d_v),
                    1 | 3 => b ^ c ^ d_v,
                    _ => (b & c) ^ (b & d_v) ^ (c & d_v),
                };
                let next_a = f
                    .wrapping_add(a.rotate_left(5))
                    .wrapping_add(e)
                    .wrapping_add(w[3 - i])
                    .wrapping_add(k);
                e = d_v;
                d_v = c;
                c = b.rotate_left(30);
                b = a;
                a = next_a;
            }
            write_sse_op(
                mem,
                regs,
                instr,
                0,
                from_u32x4([d_v, c, b, a]),
                XMM_BYTES,
                false,
            )
        }
        _ => return None,
    })
}
