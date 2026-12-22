//! SSE3, SSSE3, SSE4.1, and SSE4.2 execution for the iced interpreter.
//!
//! Covers all standard 128-bit integer/FP extensions, `crc32`, and the
//! SSE4.2 string-compare instructions (`pcmpestri`/`pcmpestrm`/`pcmpistri`/`pcmpistrm`).

use iced_x86::{Instruction, Mnemonic, OpKind};

use crate::consts::XMM_BYTES;
use crate::mem::GuestMemory;
use crate::regs::{self, RegFile, Rflags};

use super::avx::{x86_f32, x86_f64};
use super::sse::{read_sse_op, write_sse_op};
use super::{
    StepExecError, effective_address, op_size_bytes, read_mem_value, read_op, write_mem_value,
    write_op,
};

fn as_f32x4(v: u128) -> [f32; 4] {
    [
        f32::from_bits(v as u32),
        f32::from_bits((v >> 32) as u32),
        f32::from_bits((v >> 64) as u32),
        f32::from_bits((v >> 96) as u32),
    ]
}

fn from_f32x4(lanes: [f32; 4]) -> u128 {
    u128::from(lanes[0].to_bits())
        | (u128::from(lanes[1].to_bits()) << 32)
        | (u128::from(lanes[2].to_bits()) << 64)
        | (u128::from(lanes[3].to_bits()) << 96)
}

fn as_f64x2(v: u128) -> [f64; 2] {
    [f64::from_bits(v as u64), f64::from_bits((v >> 64) as u64)]
}

fn from_f64x2(lanes: [f64; 2]) -> u128 {
    u128::from(lanes[0].to_bits()) | (u128::from(lanes[1].to_bits()) << 64)
}

fn round_f32(x: f32, mode: u8, mxcsr: u32) -> f32 {
    let rounding = if mode & 4 != 0 {
        ((mxcsr >> 13) & 3) as u8
    } else {
        mode & 3
    };
    match rounding {
        0 => x.round_ties_even(),
        1 => x.floor(),
        2 => x.ceil(),
        _ => x.trunc(),
    }
}

fn round_f64(x: f64, mode: u8, mxcsr: u32) -> f64 {
    let rounding = if mode & 4 != 0 {
        ((mxcsr >> 13) & 3) as u8
    } else {
        mode & 3
    };
    match rounding {
        0 => x.round_ties_even(),
        1 => x.floor(),
        2 => x.ceil(),
        _ => x.trunc(),
    }
}

fn crc32c_step(mut crc: u32, data: u64, bytes: usize) -> u32 {
    const POLY: u32 = 0x82F6_3B78; // bit-reversed 0x1EDC6F41
    for i in 0..bytes {
        crc ^= ((data >> (i * 8)) & 0xff) as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ POLY
            } else {
                crc >> 1
            };
        }
    }
    crc
}

/// Dispatch SSE3/SSSE3/SSE4.1/SSE4.2 instructions. Returns `None` if `instr`
/// is not handled by this module.
pub(super) fn try_exec(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Option<Result<(), StepExecError>> {
    use Mnemonic as M;
    let m = instr.mnemonic();
    // Skip MMX forms for shared mnemonics; MMX is handled separately.
    if instr.op_count() > 0 && instr.op0_kind() == OpKind::Register && instr.op0_register().is_mm()
    {
        return None;
    }
    if instr.op_count() > 1 && instr.op1_kind() == OpKind::Register && instr.op1_register().is_mm()
    {
        return None;
    }

    Some(match m {
        // ── SSE3 ──────────────────────────────────────────────────────────
        M::Lddqu | M::Movntdqa => {
            let v = match read_sse_op(mem, regs, instr, 1, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            write_sse_op(mem, regs, instr, 0, v, XMM_BYTES, false)
        }
        M::Movsldup => unary_xmm(mem, regs, instr, |v| {
            let s = as_f32x4(v);
            from_f32x4([s[0], s[0], s[2], s[2]])
        }),
        M::Movshdup => unary_xmm(mem, regs, instr, |v| {
            let s = as_f32x4(v);
            from_f32x4([s[1], s[1], s[3], s[3]])
        }),
        M::Movddup => {
            let src = match read_sse_op(mem, regs, instr, 1, 8) {
                Ok(v) => v as u64,
                Err(e) => return Some(Err(e)),
            };
            let out = u128::from(src) | (u128::from(src) << 64);
            write_sse_op(mem, regs, instr, 0, out, XMM_BYTES, false)
        }
        M::Addsubps => binary_xmm(mem, regs, instr, |a, b| {
            let (a, b) = (as_f32x4(a), as_f32x4(b));
            from_f32x4([a[0] - b[0], a[1] + b[1], a[2] - b[2], a[3] + b[3]])
        }),
        M::Addsubpd => binary_xmm(mem, regs, instr, |a, b| {
            let (a, b) = (as_f64x2(a), as_f64x2(b));
            from_f64x2([a[0] - b[0], a[1] + b[1]])
        }),
        M::Haddps => binary_xmm(mem, regs, instr, |a, b| {
            let (a, b) = (as_f32x4(a), as_f32x4(b));
            from_f32x4([a[0] + a[1], a[2] + a[3], b[0] + b[1], b[2] + b[3]])
        }),
        M::Haddpd => binary_xmm(mem, regs, instr, |a, b| {
            let (a, b) = (as_f64x2(a), as_f64x2(b));
            from_f64x2([a[0] + a[1], b[0] + b[1]])
        }),
        M::Hsubps => binary_xmm(mem, regs, instr, |a, b| {
            let (a, b) = (as_f32x4(a), as_f32x4(b));
            from_f32x4([a[0] - a[1], a[2] - a[3], b[0] - b[1], b[2] - b[3]])
        }),
        M::Hsubpd => binary_xmm(mem, regs, instr, |a, b| {
            let (a, b) = (as_f64x2(a), as_f64x2(b));
            from_f64x2([a[0] - a[1], b[0] - b[1]])
        }),

        // ── SSSE3 ─────────────────────────────────────────────────────────
        M::Pabsb => unary_xmm(mem, regs, instr, |v| {
            let mut b = v.to_le_bytes();
            for x in &mut b {
                *x = (*x as i8).unsigned_abs();
            }
            u128::from_le_bytes(b)
        }),
        M::Pabsw => unary_xmm(mem, regs, instr, |v| {
            let mut out = 0_u128;
            for i in 0..8 {
                let w = ((v >> (i * 16)) as u16 as i16).unsigned_abs();
                out |= u128::from(w) << (i * 16);
            }
            out
        }),
        M::Pabsd => unary_xmm(mem, regs, instr, |v| {
            let mut out = 0_u128;
            for i in 0..4 {
                let d = ((v >> (i * 32)) as u32 as i32).unsigned_abs();
                out |= u128::from(d) << (i * 32);
            }
            out
        }),
        M::Palignr => {
            let imm = usize::from(instr.immediate8());
            binary_xmm(mem, regs, instr, |dst, src| {
                let mut buf = [0_u8; 32];
                buf[..16].copy_from_slice(&src.to_le_bytes());
                buf[16..].copy_from_slice(&dst.to_le_bytes());
                let mut out = [0_u8; 16];
                for (i, slot) in out.iter_mut().enumerate() {
                    *slot = buf.get(imm + i).copied().unwrap_or(0);
                }
                u128::from_le_bytes(out)
            })
        }
        M::Phaddw | M::Phaddsw | M::Phsubw | M::Phsubsw => binary_xmm(mem, regs, instr, |a, b| {
            let get = |x: u128, i: usize| ((x >> (i * 16)) as u16) as i16;
            let mut out = 0_u128;
            for i in 0..8 {
                let (src, idx) = if i < 4 { (a, i * 2) } else { (b, (i - 4) * 2) };
                let (x, y) = (get(src, idx), get(src, idx + 1));
                let r: i16 = match m {
                    M::Phaddw => x.wrapping_add(y),
                    M::Phaddsw => x.saturating_add(y),
                    M::Phsubw => x.wrapping_sub(y),
                    _ => x.saturating_sub(y),
                };
                out |= u128::from(r as u16) << (i * 16);
            }
            out
        }),
        M::Phaddd | M::Phsubd => binary_xmm(mem, regs, instr, |a, b| {
            let get = |x: u128, i: usize| ((x >> (i * 32)) as u32) as i32;
            let mut out = 0_u128;
            for i in 0..4 {
                let (src, idx) = if i < 2 { (a, i * 2) } else { (b, (i - 2) * 2) };
                let (x, y) = (get(src, idx), get(src, idx + 1));
                let r: i32 = if m == M::Phaddd {
                    x.wrapping_add(y)
                } else {
                    x.wrapping_sub(y)
                };
                out |= u128::from(r as u32) << (i * 32);
            }
            out
        }),
        M::Psignb => binary_xmm(mem, regs, instr, |a, b| {
            let ab = a.to_le_bytes();
            let bb = b.to_le_bytes();
            let mut out = [0_u8; 16];
            for i in 0..16 {
                let s = bb[i] as i8;
                out[i] = match s.cmp(&0) {
                    std::cmp::Ordering::Less => (ab[i] as i8).wrapping_neg() as u8,
                    std::cmp::Ordering::Equal => 0,
                    std::cmp::Ordering::Greater => ab[i],
                };
            }
            u128::from_le_bytes(out)
        }),
        M::Psignw => binary_xmm(mem, regs, instr, |a, b| {
            let mut out = 0_u128;
            for i in 0..8 {
                let av = ((a >> (i * 16)) as u16) as i16;
                let bv = ((b >> (i * 16)) as u16) as i16;
                let r = match bv.cmp(&0) {
                    std::cmp::Ordering::Less => av.wrapping_neg(),
                    std::cmp::Ordering::Equal => 0,
                    std::cmp::Ordering::Greater => av,
                };
                out |= u128::from(r as u16) << (i * 16);
            }
            out
        }),
        M::Psignd => binary_xmm(mem, regs, instr, |a, b| {
            let mut out = 0_u128;
            for i in 0..4 {
                let av = ((a >> (i * 32)) as u32) as i32;
                let bv = ((b >> (i * 32)) as u32) as i32;
                let r = match bv.cmp(&0) {
                    std::cmp::Ordering::Less => av.wrapping_neg(),
                    std::cmp::Ordering::Equal => 0,
                    std::cmp::Ordering::Greater => av,
                };
                out |= u128::from(r as u32) << (i * 32);
            }
            out
        }),
        M::Pmaddubsw => binary_xmm(mem, regs, instr, |a, b| {
            let ab = a.to_le_bytes();
            let bb = b.to_le_bytes();
            let mut out = 0_u128;
            for i in 0..8 {
                let p0 = i32::from(ab[2 * i]) * i32::from(bb[2 * i] as i8);
                let p1 = i32::from(ab[2 * i + 1]) * i32::from(bb[2 * i + 1] as i8);
                let sum = (p0 + p1).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
                out |= u128::from(sum as u16) << (i * 16);
            }
            out
        }),
        M::Pmulhrsw => binary_xmm(mem, regs, instr, |a, b| {
            let mut out = 0_u128;
            for i in 0..8 {
                let x = i32::from(((a >> (i * 16)) as u16) as i16);
                let y = i32::from(((b >> (i * 16)) as u16) as i16);
                let r = (((x * y) >> 14) + 1) >> 1;
                out |= u128::from(r as u16) << (i * 16);
            }
            out
        }),

        // ── SSE4.1 ────────────────────────────────────────────────────────
        M::Pmaxsb | M::Pminsb => binary_xmm(mem, regs, instr, |a, b| {
            let (ab, bb) = (a.to_le_bytes(), b.to_le_bytes());
            let mut out = [0_u8; 16];
            for i in 0..16 {
                let (x, y) = (ab[i] as i8, bb[i] as i8);
                out[i] = if m == M::Pmaxsb { x.max(y) } else { x.min(y) } as u8;
            }
            u128::from_le_bytes(out)
        }),
        M::Pmaxsd | M::Pminsd => binary_xmm(mem, regs, instr, |a, b| {
            let mut out = 0_u128;
            for i in 0..4 {
                let x = ((a >> (i * 32)) as u32) as i32;
                let y = ((b >> (i * 32)) as u32) as i32;
                let r = if m == M::Pmaxsd { x.max(y) } else { x.min(y) };
                out |= u128::from(r as u32) << (i * 32);
            }
            out
        }),
        M::Pmaxuw | M::Pminuw => binary_xmm(mem, regs, instr, |a, b| {
            let mut out = 0_u128;
            for i in 0..8 {
                let x = (a >> (i * 16)) as u16;
                let y = (b >> (i * 16)) as u16;
                let r = if m == M::Pmaxuw { x.max(y) } else { x.min(y) };
                out |= u128::from(r) << (i * 16);
            }
            out
        }),
        M::Pmaxud | M::Pminud => binary_xmm(mem, regs, instr, |a, b| {
            let mut out = 0_u128;
            for i in 0..4 {
                let x = (a >> (i * 32)) as u32;
                let y = (b >> (i * 32)) as u32;
                let r = if m == M::Pmaxud { x.max(y) } else { x.min(y) };
                out |= u128::from(r) << (i * 32);
            }
            out
        }),
        M::Pmulld => binary_xmm(mem, regs, instr, |a, b| {
            let mut out = 0_u128;
            for i in 0..4 {
                let x = (a >> (i * 32)) as u32;
                let y = (b >> (i * 32)) as u32;
                out |= u128::from(x.wrapping_mul(y)) << (i * 32);
            }
            out
        }),
        M::Pmuldq => binary_xmm(mem, regs, instr, |a, b| {
            let p0 = i64::from((a as u32) as i32) * i64::from((b as u32) as i32);
            let p1 = i64::from(((a >> 64) as u32) as i32) * i64::from(((b >> 64) as u32) as i32);
            u128::from(p0 as u64) | (u128::from(p1 as u64) << 64)
        }),
        M::Pcmpeqq | M::Pcmpgtq => binary_xmm(mem, regs, instr, |a, b| {
            let cmp = |x: u64, y: u64| -> u64 {
                let hit = if m == M::Pcmpeqq {
                    x == y
                } else {
                    (x as i64) > (y as i64)
                };
                if hit { u64::MAX } else { 0 }
            };
            u128::from(cmp(a as u64, b as u64))
                | (u128::from(cmp((a >> 64) as u64, (b >> 64) as u64)) << 64)
        }),
        M::Packusdw => binary_xmm(mem, regs, instr, |a, b| {
            let sat = |x: i32| x.clamp(0, i32::from(u16::MAX)) as u16;
            let mut out = 0_u128;
            for i in 0..4 {
                let v = sat(((a >> (i * 32)) as u32) as i32);
                out |= u128::from(v) << (i * 16);
            }
            for i in 0..4 {
                let v = sat(((b >> (i * 32)) as u32) as i32);
                out |= u128::from(v) << ((i + 4) * 16);
            }
            out
        }),
        M::Pmovsxbw | M::Pmovzxbw => exec_pmov_ext(mem, regs, instr, 8, 16, m == M::Pmovsxbw),
        M::Pmovsxbd | M::Pmovzxbd => exec_pmov_ext(mem, regs, instr, 8, 32, m == M::Pmovsxbd),
        M::Pmovsxbq | M::Pmovzxbq => exec_pmov_ext(mem, regs, instr, 8, 64, m == M::Pmovsxbq),
        M::Pmovsxwd | M::Pmovzxwd => exec_pmov_ext(mem, regs, instr, 16, 32, m == M::Pmovsxwd),
        M::Pmovsxwq | M::Pmovzxwq => exec_pmov_ext(mem, regs, instr, 16, 64, m == M::Pmovsxwq),
        M::Pmovsxdq | M::Pmovzxdq => exec_pmov_ext(mem, regs, instr, 32, 64, m == M::Pmovsxdq),
        M::Ptest => {
            let dst = match read_sse_op(mem, regs, instr, 0, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let src = match read_sse_op(mem, regs, instr, 1, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            regs.set_flag(Rflags::ZF, (src & dst) == 0);
            regs.set_flag(Rflags::CF, (src & !dst) == 0);
            regs.set_flag(Rflags::OF, false);
            regs.set_flag(Rflags::SF, false);
            regs.set_flag(Rflags::PF, false);
            regs.set_flag(Rflags::AF, false);
            Ok(())
        }
        M::Pblendw => {
            let imm = instr.immediate8();
            binary_xmm(mem, regs, instr, |a, b| {
                let mut out = 0_u128;
                for i in 0..8 {
                    let lane = if (imm >> i) & 1 != 0 {
                        (b >> (i * 16)) as u16
                    } else {
                        (a >> (i * 16)) as u16
                    };
                    out |= u128::from(lane) << (i * 16);
                }
                out
            })
        }
        M::Blendps => {
            let imm = instr.immediate8();
            binary_xmm(mem, regs, instr, |a, b| {
                let mut out = 0_u128;
                for i in 0..4 {
                    let lane = if (imm >> i) & 1 != 0 {
                        (b >> (i * 32)) as u32
                    } else {
                        (a >> (i * 32)) as u32
                    };
                    out |= u128::from(lane) << (i * 32);
                }
                out
            })
        }
        M::Blendpd => {
            let imm = instr.immediate8();
            binary_xmm(mem, regs, instr, |a, b| {
                let lo = if imm & 1 != 0 { b as u64 } else { a as u64 };
                let hi = if imm & 2 != 0 {
                    (b >> 64) as u64
                } else {
                    (a >> 64) as u64
                };
                u128::from(lo) | (u128::from(hi) << 64)
            })
        }
        M::Pblendvb => {
            let mask = regs.xmm_at(0);
            binary_xmm(mem, regs, instr, |a, b| {
                let (ab, bb, mb) = (a.to_le_bytes(), b.to_le_bytes(), mask.to_le_bytes());
                let mut out = [0_u8; 16];
                for i in 0..16 {
                    out[i] = if mb[i] & 0x80 != 0 { bb[i] } else { ab[i] };
                }
                u128::from_le_bytes(out)
            })
        }
        M::Blendvps => {
            let mask = regs.xmm_at(0);
            binary_xmm(mem, regs, instr, |a, b| {
                let mut out = 0_u128;
                for i in 0..4 {
                    let take_b = ((mask >> (i * 32 + 31)) & 1) != 0;
                    let lane = if take_b {
                        (b >> (i * 32)) as u32
                    } else {
                        (a >> (i * 32)) as u32
                    };
                    out |= u128::from(lane) << (i * 32);
                }
                out
            })
        }
        M::Blendvpd => {
            let mask = regs.xmm_at(0);
            binary_xmm(mem, regs, instr, |a, b| {
                let lo = if (mask >> 63) & 1 != 0 {
                    b as u64
                } else {
                    a as u64
                };
                let hi = if (mask >> 127) & 1 != 0 {
                    (b >> 64) as u64
                } else {
                    (a >> 64) as u64
                };
                u128::from(lo) | (u128::from(hi) << 64)
            })
        }
        M::Pextrb | M::Pextrw | M::Pextrd | M::Pextrq | M::Extractps => {
            exec_pextr(mem, regs, instr)
        }
        M::Pinsrb | M::Pinsrw | M::Pinsrd | M::Pinsrq => exec_pinsr(mem, regs, instr),
        M::Insertps => {
            let imm = instr.immediate8();
            let dst = match read_sse_op(mem, regs, instr, 0, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let src_val: u32 = if instr.op1_kind() == OpKind::Memory {
                match effective_address(regs, instr).and_then(|a| read_mem_value(mem, a, 4)) {
                    Ok(v) => v as u32,
                    Err(e) => return Some(Err(e)),
                }
            } else {
                let s = match read_sse_op(mem, regs, instr, 1, XMM_BYTES) {
                    Ok(v) => v,
                    Err(e) => return Some(Err(e)),
                };
                let count_s = usize::from((imm >> 6) & 3);
                (s >> (count_s * 32)) as u32
            };
            let count_d = usize::from((imm >> 4) & 3);
            let mut lanes = [
                dst as u32,
                (dst >> 32) as u32,
                (dst >> 64) as u32,
                (dst >> 96) as u32,
            ];
            lanes[count_d] = src_val;
            for (i, slot) in lanes.iter_mut().enumerate() {
                if (imm >> i) & 1 != 0 {
                    *slot = 0;
                }
            }
            let out = u128::from(lanes[0])
                | (u128::from(lanes[1]) << 32)
                | (u128::from(lanes[2]) << 64)
                | (u128::from(lanes[3]) << 96);
            write_sse_op(mem, regs, instr, 0, out, XMM_BYTES, false)
        }
        M::Roundps => {
            let imm = instr.immediate8();
            let mxcsr = regs.mxcsr();
            unary_xmm(mem, regs, instr, |v| {
                let mut s = as_f32x4(v);
                for x in &mut s {
                    *x = round_f32(*x, imm, mxcsr);
                }
                from_f32x4(s)
            })
        }
        M::Roundpd => {
            let imm = instr.immediate8();
            let mxcsr = regs.mxcsr();
            unary_xmm(mem, regs, instr, |v| {
                let mut s = as_f64x2(v);
                for x in &mut s {
                    *x = round_f64(*x, imm, mxcsr);
                }
                from_f64x2(s)
            })
        }
        M::Roundss => {
            let imm = instr.immediate8();
            let mxcsr = regs.mxcsr();
            let dst = match read_sse_op(mem, regs, instr, 0, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let src = match read_sse_op(mem, regs, instr, 1, 4) {
                Ok(v) => f32::from_bits(v as u32),
                Err(e) => return Some(Err(e)),
            };
            let r = round_f32(src, imm, mxcsr).to_bits();
            let out = (dst & !0xffff_ffff_u128) | u128::from(r);
            write_sse_op(mem, regs, instr, 0, out, XMM_BYTES, false)
        }
        M::Roundsd => {
            let imm = instr.immediate8();
            let mxcsr = regs.mxcsr();
            let dst = match read_sse_op(mem, regs, instr, 0, XMM_BYTES) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let src = match read_sse_op(mem, regs, instr, 1, 8) {
                Ok(v) => f64::from_bits(v as u64),
                Err(e) => return Some(Err(e)),
            };
            let r = round_f64(src, imm, mxcsr).to_bits();
            let out = (dst & !u128::from(u64::MAX)) | u128::from(r);
            write_sse_op(mem, regs, instr, 0, out, XMM_BYTES, false)
        }
        M::Dpps => {
            let imm = instr.immediate8();
            binary_xmm(mem, regs, instr, |a, b| {
                let (a, b) = (as_f32x4(a), as_f32x4(b));
                let product = |i: usize| {
                    if (imm >> (4 + i)) & 1 != 0 {
                        x86_f32(a[i], b[i], |x, y| x * y)
                    } else {
                        0.0
                    }
                };
                // The hardware adds the two pairs, then the two sums.
                let add = |x, y| x86_f32(x, y, |x, y| x + y);
                let sum = add(add(product(0), product(1)), add(product(2), product(3)));
                let mut out = [0.0_f32; 4];
                for (i, slot) in out.iter_mut().enumerate() {
                    if (imm >> i) & 1 != 0 {
                        *slot = sum;
                    }
                }
                from_f32x4(out)
            })
        }
        M::Dppd => {
            let imm = instr.immediate8();
            binary_xmm(mem, regs, instr, |a, b| {
                let (a, b) = (as_f64x2(a), as_f64x2(b));
                let product = |i: usize| {
                    if (imm >> (4 + i)) & 1 != 0 {
                        x86_f64(a[i], b[i], |x, y| x * y)
                    } else {
                        0.0
                    }
                };
                let sum = x86_f64(product(0), product(1), |x, y| x + y);
                let mut out = [0.0_f64; 2];
                for (i, slot) in out.iter_mut().enumerate() {
                    if (imm >> i) & 1 != 0 {
                        *slot = sum;
                    }
                }
                from_f64x2(out)
            })
        }
        M::Mpsadbw => {
            let imm = usize::from(instr.immediate8());
            binary_xmm(mem, regs, instr, |a, b| {
                let (a, b) = (a.to_le_bytes(), b.to_le_bytes());
                let (from_a, from_b) = (((imm >> 2) & 1) * 4, (imm & 3) * 4);
                (0..8).fold(0_u128, |out, i| {
                    let sum: u16 = (0..4)
                        .map(|k| u16::from(a[from_a + i + k].abs_diff(b[from_b + k])))
                        .sum();
                    out | (u128::from(sum) << (i * 16))
                })
            })
        }
        M::Phminposuw => unary_xmm(mem, regs, instr, |v| {
            let mut min_val = u16::MAX;
            let mut min_idx = 0_u16;
            for i in 0..8_u16 {
                let lane = (v >> (usize::from(i) * 16)) as u16;
                if lane < min_val {
                    min_val = lane;
                    min_idx = i;
                }
            }
            u128::from(min_val) | (u128::from(min_idx) << 16)
        }),

        // ── SSE4.2 ────────────────────────────────────────────────────────
        M::Crc32 => {
            let dst = match read_op(mem, regs, instr, 0) {
                Ok(v) => v as u32,
                Err(e) => return Some(Err(e)),
            };
            let src_size = match op_size_bytes(instr, 1) {
                Ok(s) => s,
                Err(e) => return Some(Err(e)),
            };
            let src = match read_op(mem, regs, instr, 1) {
                Ok(v) => v & regs::size_mask(src_size),
                Err(e) => return Some(Err(e)),
            };
            let out = u64::from(crc32c_step(dst, src, src_size));
            write_op(mem, regs, instr, 0, out)
        }
        M::Pcmpestri | M::Pcmpestrm | M::Pcmpistri | M::Pcmpistrm => exec_pcmpstr(mem, regs, instr),
        _ => return None,
    })
}

fn unary_xmm(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    f: impl FnOnce(u128) -> u128,
) -> Result<(), StepExecError> {
    let src = read_sse_op(mem, regs, instr, 1, XMM_BYTES)?;
    write_sse_op(mem, regs, instr, 0, f(src), XMM_BYTES, false)
}

fn binary_xmm(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    f: impl FnOnce(u128, u128) -> u128,
) -> Result<(), StepExecError> {
    let dst = read_sse_op(mem, regs, instr, 0, XMM_BYTES)?;
    let src = read_sse_op(mem, regs, instr, 1, XMM_BYTES)?;
    write_sse_op(mem, regs, instr, 0, f(dst, src), XMM_BYTES, false)
}

fn exec_pmov_ext(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    src_bits: usize,
    dst_bits: usize,
    signed: bool,
) -> Result<(), StepExecError> {
    let lanes = 128 / dst_bits;
    let src_bytes = (lanes * src_bits) / 8;
    let src = read_sse_op(mem, regs, instr, 1, src_bytes)?;
    let src_mask = (1_u64 << src_bits) - 1;
    let mut packed = 0_u128;
    for i in 0..lanes {
        let raw = ((src >> (i * src_bits)) as u64) & src_mask;
        let ext: u64 = if signed {
            let shift = 64 - src_bits;
            (((raw << shift) as i64) >> shift) as u64
        } else {
            raw
        };
        let dst_mask = if dst_bits == 64 {
            u64::MAX
        } else {
            (1_u64 << dst_bits) - 1
        };
        packed |= u128::from(ext & dst_mask) << (i * dst_bits);
    }
    write_sse_op(mem, regs, instr, 0, packed, XMM_BYTES, false)
}

fn exec_pextr(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let src = read_sse_op(mem, regs, instr, 1, XMM_BYTES)?;
    let (bytes, lane_mask): (usize, u8) = match instr.mnemonic() {
        Mnemonic::Pextrb => (1, 15),
        Mnemonic::Pextrw => (2, 7),
        Mnemonic::Pextrd | Mnemonic::Extractps => (4, 3),
        _ => (8, 1),
    };
    let idx = usize::from(instr.immediate8() & lane_mask);
    let bits = bytes * 8;
    let mask = if bits == 64 {
        u64::MAX
    } else {
        (1_u64 << bits) - 1
    };
    let value = ((src >> (idx * bits)) as u64) & mask;
    if instr.op0_kind() == OpKind::Memory {
        let addr = effective_address(regs, instr)?;
        write_mem_value(mem, addr, value, bytes)
    } else {
        // Writing to a 32-bit/64-bit GPR zero-extends the extracted lane.
        let reg = instr.op0_register();
        regs.set_gpr(reg.full_register().number(), value);
        Ok(())
    }
}

fn exec_pinsr(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let dst = read_sse_op(mem, regs, instr, 0, XMM_BYTES)?;
    let (bytes, lane_mask): (usize, u8) = match instr.mnemonic() {
        Mnemonic::Pinsrb => (1, 15),
        Mnemonic::Pinsrw => (2, 7),
        Mnemonic::Pinsrd => (4, 3),
        _ => (8, 1),
    };
    let raw = if instr.op1_kind() == OpKind::Memory {
        let addr = effective_address(regs, instr)?;
        read_mem_value(mem, addr, bytes)?
    } else {
        read_op(mem, regs, instr, 1)?
    };
    let idx = usize::from(instr.immediate8() & lane_mask);
    let bits = bytes * 8;
    let mask = if bits == 64 {
        u128::from(u64::MAX)
    } else {
        (1_u128 << bits) - 1
    };
    let shift = idx * bits;
    let inserted = (dst & !(mask << shift)) | ((u128::from(raw) & mask) << shift);
    write_sse_op(mem, regs, instr, 0, inserted, XMM_BYTES, false)
}

/// SSE4.2 packed string compare (`pcmpestri`/`pcmpestrm`/`pcmpistri`/`pcmpistrm`).
pub(super) fn exec_pcmpstr(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let a = read_sse_op(mem, regs, instr, 0, XMM_BYTES)?;
    let b = read_sse_op(mem, regs, instr, 1, XMM_BYTES)?;
    let imm = instr.immediate8();
    let word = imm & 1 != 0;
    let signed = imm & 2 != 0;
    let agg = (imm >> 2) & 3;
    let polarity = (imm >> 4) & 3;
    let output_sel = (imm >> 6) & 1 != 0;
    let lanes: usize = if word { 8 } else { 16 };

    let elem = |v: u128, i: usize| -> i32 {
        if word {
            let w = (v >> (i * 16)) as u16;
            if signed {
                i32::from(w as i16)
            } else {
                i32::from(w)
            }
        } else {
            let byte = (v >> (i * 8)) as u8;
            if signed {
                i32::from(byte as i8)
            } else {
                i32::from(byte)
            }
        }
    };

    let explicit = matches!(
        instr.mnemonic(),
        Mnemonic::Pcmpestri | Mnemonic::Pcmpestrm | Mnemonic::Vpcmpestri | Mnemonic::Vpcmpestrm
    );
    let (len_a, len_b): (usize, usize) = if explicit {
        // Explicit lengths in EAX / EDX (or RAX / RDX with REX.W), absolute value clamped to `lanes`.
        let raw_len_a = (regs.rax() as i32).unsigned_abs() as usize;
        let raw_len_b = (regs.rdx() as i32).unsigned_abs() as usize;
        (raw_len_a.min(lanes), raw_len_b.min(lanes))
    } else {
        let mut raw_len_a = lanes;
        let mut raw_len_b = lanes;
        for i in 0..lanes {
            if raw_len_a == lanes && elem(a, i) == 0 {
                raw_len_a = i;
            }
            if raw_len_b == lanes && elem(b, i) == 0 {
                raw_len_b = i;
            }
        }
        (raw_len_a, raw_len_b)
    };

    // Compute IntRes1 according to aggregation mode.
    let mut intermediate_result: u32 = 0;
    match agg {
        // Equal any
        0 => {
            for j in 0..len_b {
                let b_elem = elem(b, j);
                for i in 0..len_a {
                    if elem(a, i) == b_elem {
                        intermediate_result |= 1 << j;
                        break;
                    }
                }
            }
        }
        // Ranges
        1 => {
            let pairs = len_a / 2;
            for j in 0..len_b {
                let b_elem = elem(b, j);
                for p in 0..pairs {
                    if b_elem >= elem(a, 2 * p) && b_elem <= elem(a, 2 * p + 1) {
                        intermediate_result |= 1 << j;
                        break;
                    }
                }
            }
        }
        // Equal each
        2 => {
            for j in 0..lanes {
                let a_in_range = j < len_a;
                let b_in_range = j < len_b;
                let lanes_equal = match (a_in_range, b_in_range) {
                    (false, false) => true,
                    (true, true) => elem(a, j) == elem(b, j),
                    _ => false,
                };
                if lanes_equal {
                    intermediate_result |= 1 << j;
                }
            }
        }
        // Equal ordered (substring match)
        _ => {
            for j in 0..lanes {
                let mut matched = true;
                for i in 0..len_a {
                    let k = i + j;
                    if k >= lanes {
                        break;
                    }
                    if k >= len_b || elem(a, i) != elem(b, k) {
                        matched = false;
                        break;
                    }
                }
                if matched && (j < len_b || len_a == 0) {
                    intermediate_result |= 1 << j;
                }
            }
        }
    }

    // Apply polarity to obtain IntRes2.
    let all_mask = (1_u32 << lanes) - 1;
    let valid_b_mask = if len_b == lanes {
        all_mask
    } else {
        (1_u32 << len_b) - 1
    };
    let final_result = match polarity {
        0 | 2 => intermediate_result & all_mask,
        1 => (!intermediate_result) & all_mask,
        _ => (intermediate_result ^ valid_b_mask) & all_mask,
    };

    let returns_index = matches!(
        instr.mnemonic(),
        Mnemonic::Pcmpestri | Mnemonic::Pcmpistri | Mnemonic::Vpcmpestri | Mnemonic::Vpcmpistri
    );
    if returns_index {
        let idx = if final_result == 0 {
            lanes as u64
        } else if output_sel {
            u64::from(31 - final_result.leading_zeros())
        } else {
            u64::from(final_result.trailing_zeros())
        };
        regs.set_rcx(idx);
    } else if output_sel {
        // Expanded byte/word mask in XMM0.
        let mut expanded_mask = 0_u128;
        let width = if word { 16 } else { 8 };
        let fill = if word { 0xffff_u128 } else { 0xff_u128 };
        for i in 0..lanes {
            if (final_result >> i) & 1 != 0 {
                expanded_mask |= fill << (i * width);
            }
        }
        regs.set_xmm_at(0, expanded_mask);
    } else {
        regs.set_xmm_at(0, u128::from(final_result));
    }

    regs.set_flag(Rflags::CF, final_result != 0);
    regs.set_flag(Rflags::ZF, len_b < lanes);
    regs.set_flag(Rflags::SF, len_a < lanes);
    regs.set_flag(Rflags::OF, final_result & 1 != 0);
    regs.set_flag(Rflags::AF, false);
    regs.set_flag(Rflags::PF, false);
    // A VEX write to `xmm0` clears the upper half of `ymm0`.
    if matches!(
        instr.mnemonic(),
        Mnemonic::Vpcmpestrm | Mnemonic::Vpcmpistrm
    ) {
        regs.set_ymm_hi_at(0, 0);
    }
    Ok(())
}
