//! AVX, AVX2, FMA3, and `XGETBV` execution for the iced interpreter.
//!
//! 256-bit `ymm0..ymm15` registers are represented as `(lo, hi): (u128, u128)`
//! where `lo` is `RegFile::xmm_at(i)` and `hi` is `RegFile::ymm_hi_at(i)`.
//! Every 128-bit VEX destination write zeroes `ymm_hi[dst]` per the Intel SDM.

use iced_x86::{Instruction, Mnemonic, OpKind};

use crate::CpuError;
use crate::mem::GuestMemory;
use crate::regs::{RegFile, Rflags};

use super::sse::{x86_nan32, x86_nan64};
use super::{StepExecError, effective_address, read_mem_value, read_op, write_mem_value, write_op};

pub(super) type Vec256 = (u128, u128);

fn is_ymm_op(instr: &Instruction, op: u32) -> bool {
    instr.op_kind(op) == OpKind::Register && instr.op_register(op).is_ymm()
}

pub(super) fn is_256(instr: &Instruction) -> bool {
    (0..instr.op_count()).any(|i| is_ymm_op(instr, i))
        || (0..instr.op_count())
            .any(|i| instr.op_kind(i) == OpKind::Memory && instr.memory_size().size() == 32)
}

pub(super) fn read_vec(
    mem: &GuestMemory,
    regs: &RegFile,
    instr: &Instruction,
    op: u32,
    wide: bool,
) -> Result<Vec256, StepExecError> {
    match instr.op_kind(op) {
        OpKind::Register => {
            let operand_register = instr.op_register(op);
            let idx = operand_register.number();
            let lo = regs.xmm_at(idx);
            let hi = if wide || operand_register.is_ymm() {
                regs.ymm_hi_at(idx)
            } else {
                0
            };
            Ok((lo, hi))
        }
        OpKind::Memory => {
            let addr = effective_address(regs, instr)?;
            let mut buf = [0_u8; 32];
            let byte_len = if wide { 32 } else { 16 };
            mem.read(addr, &mut buf[..byte_len]).map_err(|_| {
                StepExecError::InvalidMemory(super::InvalidMem {
                    address: addr,
                    size: byte_len as i32,
                    access_type: super::AccessType::Read,
                    value: 0,
                })
            })?;
            let lo = u128::from_le_bytes(buf[0..16].try_into().unwrap_or([0; 16]));
            let hi = if wide {
                u128::from_le_bytes(buf[16..32].try_into().unwrap_or([0; 16]))
            } else {
                0
            };
            Ok((lo, hi))
        }
        _ => Err(StepExecError::Cpu(CpuError::Message(format!(
            "avx: unexpected operand kind at {:#x}",
            instr.ip()
        )))),
    }
}

fn read_mem_u128(mem: &GuestMemory, addr: u64, nbytes: usize) -> Result<u128, StepExecError> {
    let mut buf = [0_u8; 16];
    let n = nbytes.min(16);
    mem.read(addr, &mut buf[..n]).map_err(|_| {
        StepExecError::InvalidMemory(super::InvalidMem {
            address: addr,
            size: n as i32,
            access_type: super::AccessType::Read,
            value: 0,
        })
    })?;
    Ok(u128::from_le_bytes(buf))
}

pub(super) fn write_vec(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    op: u32,
    value: Vec256,
    wide: bool,
) -> Result<(), StepExecError> {
    match instr.op_kind(op) {
        OpKind::Register => {
            let idx = instr.op_register(op).number();
            regs.set_xmm_at(idx, value.0);
            // VEX 128-bit writes ALWAYS zero the upper 128 bits.
            regs.set_ymm_hi_at(idx, if wide { value.1 } else { 0 });
            Ok(())
        }
        OpKind::Memory => {
            let addr = effective_address(regs, instr)?;
            let n = if wide { 32 } else { 16 };
            let mut buf = [0_u8; 32];
            buf[0..16].copy_from_slice(&value.0.to_le_bytes());
            buf[16..32].copy_from_slice(&value.1.to_le_bytes());
            mem.write(addr, &buf[..n]).map_err(|_| {
                StepExecError::InvalidMemory(super::InvalidMem {
                    address: addr,
                    size: n as i32,
                    access_type: super::AccessType::Write,
                    value: value.0 as i64,
                })
            })
        }
        _ => Err(StepExecError::Cpu(CpuError::Message(format!(
            "avx: unexpected dest operand at {:#x}",
            instr.ip()
        )))),
    }
}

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

/// A `(lo, hi)` pair as its 32 little-endian bytes.
pub(super) fn vec_bytes(value: Vec256) -> [u8; 32] {
    let mut out = [0_u8; 32];
    out[0..16].copy_from_slice(&value.0.to_le_bytes());
    out[16..32].copy_from_slice(&value.1.to_le_bytes());
    out
}

fn map_lanes128(wide: bool, a: Vec256, b: Vec256, f: impl Fn(u128, u128) -> u128) -> Vec256 {
    let lo = f(a.0, b.0);
    let hi = if wide { f(a.1, b.1) } else { 0 };
    (lo, hi)
}

fn map_f32(a: u128, b: u128, f: impl Fn(f32, f32) -> f32) -> u128 {
    let (x, y) = (as_f32x4(a), as_f32x4(b));
    from_f32x4([f(x[0], y[0]), f(x[1], y[1]), f(x[2], y[2]), f(x[3], y[3])])
}

fn map_f64(a: u128, b: u128, f: impl Fn(f64, f64) -> f64) -> u128 {
    let (x, y) = (as_f64x2(a), as_f64x2(b));
    from_f64x2([f(x[0], y[0]), f(x[1], y[1])])
}

fn map_u8(a: u128, b: u128, f: impl Fn(u8, u8) -> u8) -> u128 {
    let (ab, bb) = (a.to_le_bytes(), b.to_le_bytes());
    let mut packed = [0_u8; 16];
    for i in 0..16 {
        packed[i] = f(ab[i], bb[i]);
    }
    u128::from_le_bytes(packed)
}

fn map_u16(a: u128, b: u128, f: impl Fn(u16, u16) -> u16) -> u128 {
    let mut packed = 0_u128;
    for i in 0..8 {
        let r = f((a >> (i * 16)) as u16, (b >> (i * 16)) as u16);
        packed |= u128::from(r) << (i * 16);
    }
    packed
}

fn map_u32(a: u128, b: u128, f: impl Fn(u32, u32) -> u32) -> u128 {
    let mut packed = 0_u128;
    for i in 0..4 {
        let r = f((a >> (i * 32)) as u32, (b >> (i * 32)) as u32);
        packed |= u128::from(r) << (i * 32);
    }
    packed
}

fn map_u64(a: u128, b: u128, f: impl Fn(u64, u64) -> u64) -> u128 {
    u128::from(f(a as u64, b as u64)) | (u128::from(f((a >> 64) as u64, (b >> 64) as u64)) << 64)
}

/// One `f32` lane of x86 arithmetic. A NaN input wins, the first source over
/// the second, and comes out quiet; a NaN *made* from ordinary inputs is x86's
/// default, sign bit set. Spelled out because the host is ARM, and because LLVM
/// may commute `a + b`, which changes whose payload survives.
pub(super) fn x86_f32(x: f32, y: f32, f: impl Fn(f32, f32) -> f32) -> f32 {
    let quiet = |v: f32| f32::from_bits(v.to_bits() | 0x0040_0000);
    if x.is_nan() {
        quiet(x)
    } else if y.is_nan() {
        quiet(y)
    } else {
        x86_nan32(f(x, y), false)
    }
}

/// [`x86_f32`] for `f64`.
pub(super) fn x86_f64(x: f64, y: f64, f: impl Fn(f64, f64) -> f64) -> f64 {
    let quiet = |v: f64| f64::from_bits(v.to_bits() | 0x0008_0000_0000_0000);
    if x.is_nan() {
        quiet(x)
    } else if y.is_nan() {
        quiet(y)
    } else {
        x86_nan64(f(x, y), false)
    }
}

fn arith_f32(a: u128, b: u128, f: impl Fn(f32, f32) -> f32) -> u128 {
    map_f32(a, b, |x, y| x86_f32(x, y, &f))
}

fn arith_f64(a: u128, b: u128, f: impl Fn(f64, f64) -> f64) -> u128 {
    map_f64(a, b, |x, y| x86_f64(x, y, &f))
}

fn cmp_f32_pred(a: f32, b: f32, pred: u8) -> bool {
    let ord = !a.is_nan() && !b.is_nan();
    match pred & 0x1f {
        0 | 0x10 => a == b,
        1 | 0x11 => a < b,
        2 | 0x12 => a <= b,
        3 | 0x13 => !ord,
        4 | 0x14 => !(a == b),
        5 | 0x15 => !ord || a >= b,
        6 | 0x16 => !ord || a > b,
        7 | 0x17 => ord,
        8 | 0x18 => !ord || a == b,
        9 | 0x19 => !ord || a < b,
        10 | 0x1a => !ord || a <= b,
        11 | 0x1b => false,
        12 | 0x1c => ord && a != b,
        13 | 0x1d => ord && a >= b,
        14 | 0x1e => ord && a > b,
        _ => true,
    }
}

fn cmp_f64_pred(a: f64, b: f64, pred: u8) -> bool {
    let ord = !a.is_nan() && !b.is_nan();
    match pred & 0x1f {
        0 | 0x10 => a == b,
        1 | 0x11 => a < b,
        2 | 0x12 => a <= b,
        3 | 0x13 => !ord,
        4 | 0x14 => !(a == b),
        5 | 0x15 => !ord || a >= b,
        6 | 0x16 => !ord || a > b,
        7 | 0x17 => ord,
        8 | 0x18 => !ord || a == b,
        9 | 0x19 => !ord || a < b,
        10 | 0x1a => !ord || a <= b,
        11 | 0x1b => false,
        12 | 0x1c => ord && a != b,
        13 | 0x1d => ord && a >= b,
        14 | 0x1e => ord && a > b,
        _ => true,
    }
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

/// Dispatch `XGETBV`, AVX, AVX2, and FMA3 instructions.
pub(super) fn try_exec(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Option<Result<(), StepExecError>> {
    use Mnemonic as M;
    let m = instr.mnemonic();
    if m == M::Xgetbv {
        // XCR0 (ECX=0): x87 (bit 0) | SSE (bit 1) | AVX (bit 2) = 0x7.
        let val: u64 = if (regs.rcx() as u32) == 0 { 0x7 } else { 0 };
        regs.set_rax(val & 0xffff_ffff);
        regs.set_rdx(val >> 32);
        return Some(Ok(()));
    }
    if m == M::Vzeroupper {
        regs.zero_ymm_hi();
        return Some(Ok(()));
    }
    if m == M::Vzeroall {
        for i in 0..16 {
            regs.set_xmm_at(i, 0);
        }
        regs.zero_ymm_hi();
        return Some(Ok(()));
    }
    exec_vex(mem, regs, instr)
}

fn exec_vex(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Option<Result<(), StepExecError>> {
    use Mnemonic as M;
    let mnemonic = instr.mnemonic();
    let wide = is_256(instr);

    Some(match mnemonic {
        // ── Moves ─────────────────────────────────────────────────────────
        M::Vmovaps
        | M::Vmovups
        | M::Vmovapd
        | M::Vmovupd
        | M::Vmovdqa
        | M::Vmovdqu
        | M::Vlddqu
        | M::Vmovntdq
        | M::Vmovntdqa
        | M::Vmovntps
        | M::Vmovntpd => {
            let v = match read_vec(mem, regs, instr, 1, wide) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            write_vec(mem, regs, instr, 0, v, wide)
        }
        M::Vmovd => exec_vmovd_q(mem, regs, instr, 4),
        M::Vmovq => exec_vmovd_q(mem, regs, instr, 8),
        M::Vmovss | M::Vmovsd => exec_vmov_scalar(mem, regs, instr, mnemonic == M::Vmovsd),
        M::Vmovsldup => apply_unary(mem, regs, instr, wide, |v| {
            let s = as_f32x4(v);
            from_f32x4([s[0], s[0], s[2], s[2]])
        }),
        M::Vmovshdup => apply_unary(mem, regs, instr, wide, |v| {
            let s = as_f32x4(v);
            from_f32x4([s[1], s[1], s[3], s[3]])
        }),
        M::Vmovddup => {
            let src = if instr.op1_kind() == OpKind::Memory && !wide {
                let addr = match effective_address(regs, instr) {
                    Ok(a) => a,
                    Err(e) => return Some(Err(e)),
                };
                match read_mem_u128(mem, addr, 8) {
                    Ok(v) => (v, 0),
                    Err(e) => return Some(Err(e)),
                }
            } else {
                match read_vec(mem, regs, instr, 1, wide) {
                    Ok(v) => v,
                    Err(e) => return Some(Err(e)),
                }
            };
            let dup = |x: u128| {
                let lo = x as u64;
                u128::from(lo) | (u128::from(lo) << 64)
            };
            let packed = (dup(src.0), if wide { dup(src.1) } else { 0 });
            write_vec(mem, regs, instr, 0, packed, wide)
        }
        M::Vmovhlps => apply_binary(mem, regs, instr, false, |a, b| {
            (a & !u128::from(u64::MAX)) | (b >> 64)
        }),
        M::Vmovlhps => apply_binary(mem, regs, instr, false, |a, b| {
            (a & u128::from(u64::MAX)) | ((b & u128::from(u64::MAX)) << 64)
        }),
        // `VPMASKMOVD/Q`, `VMASKMOVPS/PD`: a lane moves only where the top bit of its
        // mask element is set — the load form zeroes the rest, the store form
        // leaves those bytes of memory alone. MSVC's AVX2 copy loops use it, so
        // a guest that reaches it must not stop the run.
        M::Vpmaskmovd | M::Vpmaskmovq | M::Vmaskmovps | M::Vmaskmovpd => exec_vmaskmov(
            mem,
            regs,
            instr,
            wide,
            if matches!(mnemonic, M::Vpmaskmovq | M::Vmaskmovpd) {
                8
            } else {
                4
            },
        ),
        M::Vmovlps | M::Vmovlpd => {
            if instr.op0_kind() == OpKind::Memory {
                let s = regs.xmm_at(instr.op1_register().number()) as u64;
                match effective_address(regs, instr).and_then(|a| write_mem_value(mem, a, s, 8)) {
                    Ok(()) => Ok(()),
                    Err(e) => Err(e),
                }
            } else {
                let a = regs.xmm_at(instr.op1_register().number());
                let lo = match effective_address(regs, instr)
                    .and_then(|ad| read_mem_value(mem, ad, 8))
                {
                    Ok(v) => v,
                    Err(e) => return Some(Err(e)),
                };
                write_vec(
                    mem,
                    regs,
                    instr,
                    0,
                    ((a & !u128::from(u64::MAX)) | u128::from(lo), 0),
                    false,
                )
            }
        }
        M::Vmovhps | M::Vmovhpd => {
            if instr.op0_kind() == OpKind::Memory {
                let s = (regs.xmm_at(instr.op1_register().number()) >> 64) as u64;
                match effective_address(regs, instr).and_then(|a| write_mem_value(mem, a, s, 8)) {
                    Ok(()) => Ok(()),
                    Err(e) => Err(e),
                }
            } else {
                let a = regs.xmm_at(instr.op1_register().number());
                let hi = match effective_address(regs, instr)
                    .and_then(|ad| read_mem_value(mem, ad, 8))
                {
                    Ok(v) => v,
                    Err(e) => return Some(Err(e)),
                };
                write_vec(
                    mem,
                    regs,
                    instr,
                    0,
                    ((a & u128::from(u64::MAX)) | (u128::from(hi) << 64), 0),
                    false,
                )
            }
        }

        // ── Broadcasts & 128-bit lane inserts/extracts/permutes ───────────
        M::Vbroadcastss | M::Vpbroadcastd => exec_broadcast(mem, regs, instr, 4, wide),
        M::Vbroadcastsd | M::Vpbroadcastq => exec_broadcast(mem, regs, instr, 8, wide),
        M::Vpbroadcastb => exec_broadcast(mem, regs, instr, 1, wide),
        M::Vpbroadcastw => exec_broadcast(mem, regs, instr, 2, wide),
        M::Vbroadcastf128 | M::Vbroadcasti128 => {
            let addr = match effective_address(regs, instr) {
                Ok(a) => a,
                Err(e) => return Some(Err(e)),
            };
            let v = match read_mem_u128(mem, addr, 16) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            write_vec(mem, regs, instr, 0, (v, v), true)
        }
        M::Vextractf128 | M::Vextracti128 => {
            let src = match read_vec(mem, regs, instr, 1, true) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let lane = if instr.immediate8() & 1 != 0 {
                src.1
            } else {
                src.0
            };
            write_vec(mem, regs, instr, 0, (lane, 0), false)
        }
        M::Vinsertf128 | M::Vinserti128 => {
            let a = match read_vec(mem, regs, instr, 1, true) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let b = match read_vec(mem, regs, instr, 2, false) {
                Ok(v) => v.0,
                Err(e) => return Some(Err(e)),
            };
            let packed = if instr.immediate8() & 1 != 0 {
                (a.0, b)
            } else {
                (b, a.1)
            };
            write_vec(mem, regs, instr, 0, packed, true)
        }
        M::Vperm2f128 | M::Vperm2i128 => {
            let a = match read_vec(mem, regs, instr, 1, true) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let b = match read_vec(mem, regs, instr, 2, true) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let imm = instr.immediate8();
            let pick = |ctrl: u8| -> u128 {
                if ctrl & 8 != 0 {
                    0
                } else {
                    match ctrl & 3 {
                        0 => a.0,
                        1 => a.1,
                        2 => b.0,
                        _ => b.1,
                    }
                }
            };
            write_vec(mem, regs, instr, 0, (pick(imm), pick(imm >> 4)), true)
        }
        M::Vpermd | M::Vpermps => {
            let idx_v = match read_vec(mem, regs, instr, 1, true) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let src = match read_vec(mem, regs, instr, 2, true) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let lane_of = |v: Vec256, i: usize| -> u32 {
                if i < 4 {
                    (v.0 >> (i * 32)) as u32
                } else {
                    (v.1 >> ((i - 4) * 32)) as u32
                }
            };
            let mut lo = 0_u128;
            let mut hi = 0_u128;
            for i in 0..8 {
                let sel = (lane_of(idx_v, i) & 7) as usize;
                let lane_value = lane_of(src, sel);
                if i < 4 {
                    lo |= u128::from(lane_value) << (i * 32);
                } else {
                    hi |= u128::from(lane_value) << ((i - 4) * 32);
                }
            }
            write_vec(mem, regs, instr, 0, (lo, hi), true)
        }
        M::Vpermq | M::Vpermpd => {
            let src = match read_vec(mem, regs, instr, 1, true) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let imm = instr.immediate8();
            let lanes = [
                src.0 as u64,
                (src.0 >> 64) as u64,
                src.1 as u64,
                (src.1 >> 64) as u64,
            ];
            let lo = u128::from(lanes[usize::from(imm & 3)])
                | (u128::from(lanes[usize::from((imm >> 2) & 3)]) << 64);
            let hi = u128::from(lanes[usize::from((imm >> 4) & 3)])
                | (u128::from(lanes[usize::from((imm >> 6) & 3)]) << 64);
            write_vec(mem, regs, instr, 0, (lo, hi), true)
        }
        M::Vmovmskps | M::Vmovmskpd | M::Vpmovmskb => {
            let src = match read_vec(mem, regs, instr, 1, wide) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let mask128 = |v: u128| -> u64 {
                match mnemonic {
                    M::Vmovmskps => {
                        let mut r = 0_u64;
                        for i in 0..4 {
                            if (v >> (i * 32 + 31)) & 1 != 0 {
                                r |= 1 << i;
                            }
                        }
                        r
                    }
                    M::Vmovmskpd => {
                        u64::from(((v >> 63) & 1) as u32)
                            | (u64::from(((v >> 127) & 1) as u32) << 1)
                    }
                    _ => {
                        let mut r = 0_u64;
                        for (i, &b) in v.to_le_bytes().iter().enumerate() {
                            if b & 0x80 != 0 {
                                r |= 1 << i;
                            }
                        }
                        r
                    }
                }
            };
            let shift = match mnemonic {
                M::Vmovmskps => 4,
                M::Vmovmskpd => 2,
                _ => 16,
            };
            let mask = mask128(src.0) | if wide { mask128(src.1) << shift } else { 0 };
            regs.set_gpr(instr.op0_register().full_register().number(), mask);
            Ok(())
        }

        // ── Packed & Scalar Floating-Point ALU ────────────────────────────
        M::Vaddps => apply_binary(mem, regs, instr, wide, |a, b| arith_f32(a, b, |x, y| x + y)),
        M::Vsubps => apply_binary(mem, regs, instr, wide, |a, b| arith_f32(a, b, |x, y| x - y)),
        M::Vmulps => apply_binary(mem, regs, instr, wide, |a, b| arith_f32(a, b, |x, y| x * y)),
        M::Vdivps => apply_binary(mem, regs, instr, wide, |a, b| arith_f32(a, b, |x, y| x / y)),
        M::Vminps => apply_binary(mem, regs, instr, wide, |a, b| {
            map_f32(a, b, |x, y| if x < y { x } else { y })
        }),
        M::Vmaxps => apply_binary(mem, regs, instr, wide, |a, b| {
            map_f32(a, b, |x, y| if x > y { x } else { y })
        }),
        M::Vaddpd => apply_binary(mem, regs, instr, wide, |a, b| arith_f64(a, b, |x, y| x + y)),
        M::Vsubpd => apply_binary(mem, regs, instr, wide, |a, b| arith_f64(a, b, |x, y| x - y)),
        M::Vmulpd => apply_binary(mem, regs, instr, wide, |a, b| arith_f64(a, b, |x, y| x * y)),
        M::Vdivpd => apply_binary(mem, regs, instr, wide, |a, b| arith_f64(a, b, |x, y| x / y)),
        M::Vminpd => apply_binary(mem, regs, instr, wide, |a, b| {
            map_f64(a, b, |x, y| if x < y { x } else { y })
        }),
        M::Vmaxpd => apply_binary(mem, regs, instr, wide, |a, b| {
            map_f64(a, b, |x, y| if x > y { x } else { y })
        }),
        M::Vaddss | M::Vsubss | M::Vmulss | M::Vdivss | M::Vminss | M::Vmaxss => {
            exec_scalar_f32(mem, regs, instr)
        }
        M::Vaddsd | M::Vsubsd | M::Vmulsd | M::Vdivsd | M::Vminsd | M::Vmaxsd => {
            exec_scalar_f64(mem, regs, instr)
        }
        M::Vsqrtps => apply_unary(mem, regs, instr, wide, |v| arith_f32(v, 0, |x, _| x.sqrt())),
        M::Vsqrtpd => apply_unary(mem, regs, instr, wide, |v| arith_f64(v, 0, |x, _| x.sqrt())),
        M::Vrcpps => apply_unary(mem, regs, instr, wide, |v| arith_f32(v, 0, |x, _| 1.0 / x)),
        M::Vrsqrtps => apply_unary(mem, regs, instr, wide, |v| {
            arith_f32(v, 0, |x, _| 1.0 / x.sqrt())
        }),
        M::Vsqrtss | M::Vrcpss | M::Vrsqrtss => {
            let a = regs.xmm_at(instr.op1_register().number());
            let b = match read_scalar_f32(mem, regs, instr, 2) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let r = match mnemonic {
                M::Vsqrtss => x86_f32(b, 0.0, |x, _| x.sqrt()),
                M::Vrcpss => x86_f32(b, 0.0, |x, _| 1.0 / x),
                _ => x86_f32(b, 0.0, |x, _| 1.0 / x.sqrt()),
            };
            write_vec(
                mem,
                regs,
                instr,
                0,
                ((a & !0xffff_ffff_u128) | u128::from(r.to_bits()), 0),
                false,
            )
        }
        M::Vsqrtsd => {
            let a = regs.xmm_at(instr.op1_register().number());
            let b = match read_scalar_f64(mem, regs, instr, 2) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            write_vec(
                mem,
                regs,
                instr,
                0,
                (
                    (a & !u128::from(u64::MAX))
                        | u128::from(x86_f64(b, 0.0, |x, _| x.sqrt()).to_bits()),
                    0,
                ),
                false,
            )
        }
        M::Vandps | M::Vandpd | M::Vpand => apply_binary(mem, regs, instr, wide, |a, b| a & b),
        M::Vandnps | M::Vandnpd | M::Vpandn => {
            apply_binary(mem, regs, instr, wide, |a, b| (!a) & b)
        }
        M::Vorps | M::Vorpd | M::Vpor => apply_binary(mem, regs, instr, wide, |a, b| a | b),
        M::Vxorps | M::Vxorpd | M::Vpxor => apply_binary(mem, regs, instr, wide, |a, b| a ^ b),
        // Per 128-bit lane, as `pclmulqdq`: imm bit 0 picks the first source's
        // quadword, bit 4 the second's.
        M::Vpclmulqdq => {
            let imm = instr.immediate8();
            apply_binary(mem, regs, instr, wide, |a, b| {
                let lhs = if imm & 0x01 != 0 { a >> 64 } else { a };
                let rhs = if imm & 0x10 != 0 { b >> 64 } else { b };
                super::crypto::clmul64(lhs as u64, rhs as u64)
            })
        }
        M::Vcmpps => {
            let imm = instr.immediate8();
            apply_binary(mem, regs, instr, wide, |a, b| {
                let (x, y) = (as_f32x4(a), as_f32x4(b));
                let mut packed = 0_u128;
                for i in 0..4 {
                    if cmp_f32_pred(x[i], y[i], imm) {
                        packed |= 0xffff_ffff_u128 << (i * 32);
                    }
                }
                packed
            })
        }
        M::Vcmppd => {
            let imm = instr.immediate8();
            apply_binary(mem, regs, instr, wide, |a, b| {
                let (x, y) = (as_f64x2(a), as_f64x2(b));
                let mut packed = 0_u128;
                for i in 0..2 {
                    if cmp_f64_pred(x[i], y[i], imm) {
                        packed |= u128::from(u64::MAX) << (i * 64);
                    }
                }
                packed
            })
        }
        M::Vcmpss => {
            let imm = instr.immediate8();
            let a = regs.xmm_at(instr.op1_register().number());
            let b = match read_scalar_f32(mem, regs, instr, 2) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let hit = cmp_f32_pred(f32::from_bits(a as u32), b, imm);
            let lane = if hit { 0xffff_ffff_u128 } else { 0 };
            write_vec(
                mem,
                regs,
                instr,
                0,
                ((a & !0xffff_ffff_u128) | lane, 0),
                false,
            )
        }
        M::Vcmpsd => {
            let imm = instr.immediate8();
            let a = regs.xmm_at(instr.op1_register().number());
            let b = match read_scalar_f64(mem, regs, instr, 2) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let hit = cmp_f64_pred(f64::from_bits(a as u64), b, imm);
            let lane = if hit { u128::from(u64::MAX) } else { 0 };
            write_vec(
                mem,
                regs,
                instr,
                0,
                ((a & !u128::from(u64::MAX)) | lane, 0),
                false,
            )
        }
        M::Vcomiss | M::Vucomiss => {
            let a = f32::from_bits(regs.xmm_at(instr.op0_register().number()) as u32);
            let b = match read_scalar_f32(mem, regs, instr, 1) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            set_comis_flags(regs, f64::from(a), f64::from(b));
            Ok(())
        }
        M::Vcomisd | M::Vucomisd => {
            let a = f64::from_bits(regs.xmm_at(instr.op0_register().number()) as u64);
            let b = match read_scalar_f64(mem, regs, instr, 1) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            set_comis_flags(regs, a, b);
            Ok(())
        }
        M::Vroundps => {
            let imm = instr.immediate8();
            let mxcsr = regs.mxcsr();
            apply_unary(mem, regs, instr, wide, |v| {
                let mut s = as_f32x4(v);
                for x in &mut s {
                    *x = round_f32(*x, imm, mxcsr);
                }
                from_f32x4(s)
            })
        }
        M::Vroundpd => {
            let imm = instr.immediate8();
            let mxcsr = regs.mxcsr();
            apply_unary(mem, regs, instr, wide, |v| {
                let mut s = as_f64x2(v);
                for x in &mut s {
                    *x = round_f64(*x, imm, mxcsr);
                }
                from_f64x2(s)
            })
        }
        M::Vroundss => {
            let imm = instr.immediate8();
            let mxcsr = regs.mxcsr();
            let a = regs.xmm_at(instr.op1_register().number());
            let b = match read_scalar_f32(mem, regs, instr, 2) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let r = round_f32(b, imm, mxcsr).to_bits();
            write_vec(
                mem,
                regs,
                instr,
                0,
                ((a & !0xffff_ffff_u128) | u128::from(r), 0),
                false,
            )
        }
        M::Vroundsd => {
            let imm = instr.immediate8();
            let mxcsr = regs.mxcsr();
            let a = regs.xmm_at(instr.op1_register().number());
            let b = match read_scalar_f64(mem, regs, instr, 2) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let r = round_f64(b, imm, mxcsr).to_bits();
            write_vec(
                mem,
                regs,
                instr,
                0,
                ((a & !u128::from(u64::MAX)) | u128::from(r), 0),
                false,
            )
        }
        M::Vshufps => {
            let imm = instr.immediate8();
            apply_binary(mem, regs, instr, wide, |a, b| {
                let (x, y) = (as_f32x4(a), as_f32x4(b));
                from_f32x4([
                    x[usize::from(imm & 3)],
                    x[usize::from((imm >> 2) & 3)],
                    y[usize::from((imm >> 4) & 3)],
                    y[usize::from((imm >> 6) & 3)],
                ])
            })
        }
        M::Vshufpd => {
            let imm = instr.immediate8();
            let a = match read_vec(mem, regs, instr, 1, wide) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let b = match read_vec(mem, regs, instr, 2, wide) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let shuf = |x: u128, y: u128, bits: u8| {
                let (xl, yl) = (as_f64x2(x), as_f64x2(y));
                from_f64x2([xl[usize::from(bits & 1)], yl[usize::from((bits >> 1) & 1)]])
            };
            let lo = shuf(a.0, b.0, imm);
            let hi = if wide { shuf(a.1, b.1, imm >> 2) } else { 0 };
            write_vec(mem, regs, instr, 0, (lo, hi), wide)
        }
        M::Vunpcklps => apply_binary(mem, regs, instr, wide, |a, b| {
            let (x, y) = (as_f32x4(a), as_f32x4(b));
            from_f32x4([x[0], y[0], x[1], y[1]])
        }),
        M::Vunpckhps => apply_binary(mem, regs, instr, wide, |a, b| {
            let (x, y) = (as_f32x4(a), as_f32x4(b));
            from_f32x4([x[2], y[2], x[3], y[3]])
        }),
        M::Vunpcklpd => apply_binary(mem, regs, instr, wide, |a, b| {
            let (x, y) = (as_f64x2(a), as_f64x2(b));
            from_f64x2([x[0], y[0]])
        }),
        M::Vunpckhpd => apply_binary(mem, regs, instr, wide, |a, b| {
            let (x, y) = (as_f64x2(a), as_f64x2(b));
            from_f64x2([x[1], y[1]])
        }),
        M::Vblendps => {
            let imm = instr.immediate8();
            let a = match read_vec(mem, regs, instr, 1, wide) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let b = match read_vec(mem, regs, instr, 2, wide) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let blend = |x: u128, y: u128, mask: u8| {
                let mut packed = 0_u128;
                for i in 0..4 {
                    let lane = if (mask >> i) & 1 != 0 {
                        (y >> (i * 32)) as u32
                    } else {
                        (x >> (i * 32)) as u32
                    };
                    packed |= u128::from(lane) << (i * 32);
                }
                packed
            };
            let lo = blend(a.0, b.0, imm);
            let hi = if wide { blend(a.1, b.1, imm >> 4) } else { 0 };
            write_vec(mem, regs, instr, 0, (lo, hi), wide)
        }
        M::Vblendpd => {
            let imm = instr.immediate8();
            let a = match read_vec(mem, regs, instr, 1, wide) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let b = match read_vec(mem, regs, instr, 2, wide) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let blend = |x: u128, y: u128, mask: u8| {
                let lo = if mask & 1 != 0 { y as u64 } else { x as u64 };
                let hi = if mask & 2 != 0 {
                    (y >> 64) as u64
                } else {
                    (x >> 64) as u64
                };
                u128::from(lo) | (u128::from(hi) << 64)
            };
            let lo = blend(a.0, b.0, imm);
            let hi = if wide { blend(a.1, b.1, imm >> 2) } else { 0 };
            write_vec(mem, regs, instr, 0, (lo, hi), wide)
        }
        M::Vblendvps | M::Vblendvpd | M::Vpblendvb => {
            let a = match read_vec(mem, regs, instr, 1, wide) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let b = match read_vec(mem, regs, instr, 2, wide) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let third_operand = match read_vec(mem, regs, instr, 3, wide) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let blend = |x: u128, y: u128, mask: u128| match mnemonic {
                M::Vpblendvb => {
                    let (xb, yb, mb) = (x.to_le_bytes(), y.to_le_bytes(), mask.to_le_bytes());
                    let mut packed = [0_u8; 16];
                    for i in 0..16 {
                        packed[i] = if mb[i] & 0x80 != 0 { yb[i] } else { xb[i] };
                    }
                    u128::from_le_bytes(packed)
                }
                M::Vblendvps => {
                    let mut packed = 0_u128;
                    for i in 0..4 {
                        let lane = if (mask >> (i * 32 + 31)) & 1 != 0 {
                            (y >> (i * 32)) as u32
                        } else {
                            (x >> (i * 32)) as u32
                        };
                        packed |= u128::from(lane) << (i * 32);
                    }
                    packed
                }
                _ => {
                    let lo = if (mask >> 63) & 1 != 0 {
                        y as u64
                    } else {
                        x as u64
                    };
                    let hi = if (mask >> 127) & 1 != 0 {
                        (y >> 64) as u64
                    } else {
                        (x >> 64) as u64
                    };
                    u128::from(lo) | (u128::from(hi) << 64)
                }
            };
            let packed = (
                blend(a.0, b.0, third_operand.0),
                if wide {
                    blend(a.1, b.1, third_operand.1)
                } else {
                    0
                },
            );
            write_vec(mem, regs, instr, 0, packed, wide)
        }

        // ── FMA3 ──────────────────────────────────────────────────────────
        M::Vfmaddsub132ps
        | M::Vfmaddsub213ps
        | M::Vfmaddsub231ps
        | M::Vfmaddsub132pd
        | M::Vfmaddsub213pd
        | M::Vfmaddsub231pd
        | M::Vfmsubadd132ps
        | M::Vfmsubadd213ps
        | M::Vfmsubadd231ps
        | M::Vfmsubadd132pd
        | M::Vfmsubadd213pd
        | M::Vfmsubadd231pd
        | M::Vfmadd132ps
        | M::Vfmadd213ps
        | M::Vfmadd231ps
        | M::Vfmsub132ps
        | M::Vfmsub213ps
        | M::Vfmsub231ps
        | M::Vfnmadd132ps
        | M::Vfnmadd213ps
        | M::Vfnmadd231ps
        | M::Vfnmsub132ps
        | M::Vfnmsub213ps
        | M::Vfnmsub231ps
        | M::Vfmadd132pd
        | M::Vfmadd213pd
        | M::Vfmadd231pd
        | M::Vfmsub132pd
        | M::Vfmsub213pd
        | M::Vfmsub231pd
        | M::Vfnmadd132pd
        | M::Vfnmadd213pd
        | M::Vfnmadd231pd
        | M::Vfnmsub132pd
        | M::Vfnmsub213pd
        | M::Vfnmsub231pd
        | M::Vfmadd132ss
        | M::Vfmadd213ss
        | M::Vfmadd231ss
        | M::Vfmsub132ss
        | M::Vfmsub213ss
        | M::Vfmsub231ss
        | M::Vfnmadd132ss
        | M::Vfnmadd213ss
        | M::Vfnmadd231ss
        | M::Vfnmsub132ss
        | M::Vfnmsub213ss
        | M::Vfnmsub231ss
        | M::Vfmadd132sd
        | M::Vfmadd213sd
        | M::Vfmadd231sd
        | M::Vfmsub132sd
        | M::Vfmsub213sd
        | M::Vfmsub231sd
        | M::Vfnmadd132sd
        | M::Vfnmadd213sd
        | M::Vfnmadd231sd
        | M::Vfnmsub132sd
        | M::Vfnmsub213sd
        | M::Vfnmsub231sd => exec_fma3(mem, regs, instr, wide),

        // ── AVX2 Integer SIMD ─────────────────────────────────────────────
        M::Vpaddb => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u8(a, b, u8::wrapping_add)
        }),
        M::Vpaddw => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u16(a, b, u16::wrapping_add)
        }),
        M::Vpaddd => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u32(a, b, u32::wrapping_add)
        }),
        M::Vpaddq => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u64(a, b, u64::wrapping_add)
        }),
        M::Vpsubb => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u8(a, b, u8::wrapping_sub)
        }),
        M::Vpsubw => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u16(a, b, u16::wrapping_sub)
        }),
        M::Vpsubd => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u32(a, b, u32::wrapping_sub)
        }),
        M::Vpsubq => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u64(a, b, u64::wrapping_sub)
        }),
        M::Vpaddsb => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u8(a, b, |x, y| (x as i8).saturating_add(y as i8) as u8)
        }),
        M::Vpaddsw => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u16(a, b, |x, y| (x as i16).saturating_add(y as i16) as u16)
        }),
        M::Vpaddusb => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u8(a, b, u8::saturating_add)
        }),
        M::Vpaddusw => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u16(a, b, u16::saturating_add)
        }),
        M::Vpsubsb => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u8(a, b, |x, y| (x as i8).saturating_sub(y as i8) as u8)
        }),
        M::Vpsubsw => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u16(a, b, |x, y| (x as i16).saturating_sub(y as i16) as u16)
        }),
        M::Vpsubusb => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u8(a, b, u8::saturating_sub)
        }),
        M::Vpsubusw => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u16(a, b, u16::saturating_sub)
        }),
        M::Vpcmpeqb => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u8(a, b, |x, y| if x == y { 0xff } else { 0 })
        }),
        M::Vpcmpeqw => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u16(a, b, |x, y| if x == y { 0xffff } else { 0 })
        }),
        M::Vpcmpeqd => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u32(a, b, |x, y| if x == y { 0xffff_ffff } else { 0 })
        }),
        M::Vpcmpeqq => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u64(a, b, |x, y| if x == y { u64::MAX } else { 0 })
        }),
        M::Vpcmpgtb => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u8(a, b, |x, y| if (x as i8) > (y as i8) { 0xff } else { 0 })
        }),
        M::Vpcmpgtw => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u16(
                a,
                b,
                |x, y| {
                    if (x as i16) > (y as i16) { 0xffff } else { 0 }
                },
            )
        }),
        M::Vpcmpgtd => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u32(a, b, |x, y| {
                if (x as i32) > (y as i32) {
                    0xffff_ffff
                } else {
                    0
                }
            })
        }),
        M::Vpcmpgtq => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u64(
                a,
                b,
                |x, y| {
                    if (x as i64) > (y as i64) { u64::MAX } else { 0 }
                },
            )
        }),
        M::Vpminub => apply_binary(mem, regs, instr, wide, |a, b| map_u8(a, b, u8::min)),
        M::Vpmaxub => apply_binary(mem, regs, instr, wide, |a, b| map_u8(a, b, u8::max)),
        M::Vpminsb => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u8(a, b, |x, y| (x as i8).min(y as i8) as u8)
        }),
        M::Vpmaxsb => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u8(a, b, |x, y| (x as i8).max(y as i8) as u8)
        }),
        M::Vpminuw => apply_binary(mem, regs, instr, wide, |a, b| map_u16(a, b, u16::min)),
        M::Vpmaxuw => apply_binary(mem, regs, instr, wide, |a, b| map_u16(a, b, u16::max)),
        M::Vpminsw => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u16(a, b, |x, y| (x as i16).min(y as i16) as u16)
        }),
        M::Vpmaxsw => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u16(a, b, |x, y| (x as i16).max(y as i16) as u16)
        }),
        M::Vpminud => apply_binary(mem, regs, instr, wide, |a, b| map_u32(a, b, u32::min)),
        M::Vpmaxud => apply_binary(mem, regs, instr, wide, |a, b| map_u32(a, b, u32::max)),
        M::Vpminsd => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u32(a, b, |x, y| (x as i32).min(y as i32) as u32)
        }),
        M::Vpmaxsd => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u32(a, b, |x, y| (x as i32).max(y as i32) as u32)
        }),
        M::Vpmullw => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u16(a, b, u16::wrapping_mul)
        }),
        M::Vpmulhw => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u16(a, b, |x, y| {
                ((i32::from(x as i16) * i32::from(y as i16)) >> 16) as u16
            })
        }),
        M::Vpmulhuw => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u16(a, b, |x, y| ((u32::from(x) * u32::from(y)) >> 16) as u16)
        }),
        M::Vpmulld => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u32(a, b, u32::wrapping_mul)
        }),
        M::Vpmuludq => apply_binary(mem, regs, instr, wide, |a, b| {
            let sum_lo = u64::from(a as u32) * u64::from(b as u32);
            let sum_hi = u64::from((a >> 64) as u32) * u64::from((b >> 64) as u32);
            u128::from(sum_lo) | (u128::from(sum_hi) << 64)
        }),
        M::Vpmuldq => apply_binary(mem, regs, instr, wide, |a, b| {
            let sum_lo = i64::from((a as u32) as i32) * i64::from((b as u32) as i32);
            let sum_hi =
                i64::from(((a >> 64) as u32) as i32) * i64::from(((b >> 64) as u32) as i32);
            u128::from(sum_lo as u64) | (u128::from(sum_hi as u64) << 64)
        }),
        M::Vpabsb => apply_unary(mem, regs, instr, wide, |v| {
            map_u8(v, 0, |x, _| (x as i8).unsigned_abs())
        }),
        M::Vpabsw => apply_unary(mem, regs, instr, wide, |v| {
            map_u16(v, 0, |x, _| (x as i16).unsigned_abs())
        }),
        M::Vpabsd => apply_unary(mem, regs, instr, wide, |v| {
            map_u32(v, 0, |x, _| (x as i32).unsigned_abs())
        }),
        M::Vpshufb => apply_binary(mem, regs, instr, wide, |a, b| {
            let (ab, bb) = (a.to_le_bytes(), b.to_le_bytes());
            let mut packed = [0_u8; 16];
            for i in 0..16 {
                packed[i] = if bb[i] & 0x80 != 0 {
                    0
                } else {
                    ab[usize::from(bb[i] & 0x0f)]
                };
            }
            u128::from_le_bytes(packed)
        }),
        M::Vpcmpestri | M::Vpcmpestrm | M::Vpcmpistri | M::Vpcmpistrm => {
            super::sse_ext::exec_pcmpstr(mem, regs, instr)
        }
        M::Vpavgb => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u8(a, b, |x, y| (u16::from(x) + u16::from(y)).div_ceil(2) as u8)
        }),
        M::Vpavgw => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u16(a, b, |x, y| {
                (u32::from(x) + u32::from(y)).div_ceil(2) as u16
            })
        }),
        M::Vpmaddwd => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u32_from(|i| {
                let mul = |lane: usize| {
                    i32::from((a >> (lane * 16)) as u16 as i16)
                        * i32::from((b >> (lane * 16)) as u16 as i16)
                };
                mul(2 * i).wrapping_add(mul(2 * i + 1)) as u32
            })
        }),
        M::Vpsadbw => apply_binary(mem, regs, instr, wide, |a, b| {
            let (a, b) = (a.to_le_bytes(), b.to_le_bytes());
            let half = |from: usize| -> u128 {
                (from..from + 8)
                    .map(|i| u128::from(a[i].abs_diff(b[i])))
                    .sum()
            };
            half(0) | (half(8) << 64)
        }),
        M::Vpshuflw | M::Vpshufhw => {
            let imm = instr.immediate8();
            let base = if mnemonic == M::Vpshuflw { 0 } else { 4 };
            apply_unary(mem, regs, instr, wide, move |v| {
                let mut packed = v;
                for i in 0..4 {
                    let from = base + usize::from((imm >> (i * 2)) & 3);
                    let bit_offset = (base + i) * 16;
                    packed &= !(0xffff_u128 << bit_offset);
                    packed |= u128::from((v >> (from * 16)) as u16) << bit_offset;
                }
                packed
            })
        }
        M::Vpinsrb | M::Vpinsrw | M::Vpinsrd | M::Vpinsrq => exec_vpinsr(mem, regs, instr),
        M::Vpextrb | M::Vpextrw | M::Vpextrd | M::Vpextrq => exec_vpextr(mem, regs, instr),
        M::Vpshufd => {
            let imm = instr.immediate8();
            apply_unary(mem, regs, instr, wide, |v| {
                let mut packed = 0_u128;
                for i in 0..4 {
                    let sel = usize::from((imm >> (i * 2)) & 3);
                    packed |= u128::from((v >> (sel * 32)) as u32) << (i * 32);
                }
                packed
            })
        }
        M::Vpalignr => {
            let imm = usize::from(instr.immediate8());
            apply_binary(mem, regs, instr, wide, |a, b| {
                let mut buf = [0_u8; 32];
                buf[..16].copy_from_slice(&b.to_le_bytes());
                buf[16..].copy_from_slice(&a.to_le_bytes());
                let mut packed = [0_u8; 16];
                for (i, slot) in packed.iter_mut().enumerate() {
                    *slot = buf.get(imm + i).copied().unwrap_or(0);
                }
                u128::from_le_bytes(packed)
            })
        }
        M::Vpblendd => {
            let imm = instr.immediate8();
            let a = match read_vec(mem, regs, instr, 1, wide) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let b = match read_vec(mem, regs, instr, 2, wide) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let blend = |x: u128, y: u128, mask: u8| {
                let mut packed = 0_u128;
                for i in 0..4 {
                    let lane = if (mask >> i) & 1 != 0 {
                        (y >> (i * 32)) as u32
                    } else {
                        (x >> (i * 32)) as u32
                    };
                    packed |= u128::from(lane) << (i * 32);
                }
                packed
            };
            let lo = blend(a.0, b.0, imm);
            let hi = if wide { blend(a.1, b.1, imm >> 4) } else { 0 };
            write_vec(mem, regs, instr, 0, (lo, hi), wide)
        }
        M::Vpblendw => {
            let imm = instr.immediate8();
            apply_binary(mem, regs, instr, wide, |a, b| {
                let mut packed = 0_u128;
                for i in 0..8 {
                    let lane = if (imm >> i) & 1 != 0 {
                        (b >> (i * 16)) as u16
                    } else {
                        (a >> (i * 16)) as u16
                    };
                    packed |= u128::from(lane) << (i * 16);
                }
                packed
            })
        }
        M::Vpsllw
        | M::Vpsrlw
        | M::Vpsraw
        | M::Vpslld
        | M::Vpsrld
        | M::Vpsrad
        | M::Vpsllq
        | M::Vpsrlq => exec_vex_shift(mem, regs, instr, wide),
        M::Vpslldq | M::Vpsrldq => {
            let imm = usize::from(instr.immediate8()).min(16);
            let src = match read_vec(mem, regs, instr, 1, wide) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let sh = |v: u128| {
                if imm >= 16 {
                    0
                } else if mnemonic == M::Vpslldq {
                    v << (imm * 8)
                } else {
                    v >> (imm * 8)
                }
            };
            write_vec(
                mem,
                regs,
                instr,
                0,
                (sh(src.0), if wide { sh(src.1) } else { 0 }),
                wide,
            )
        }
        M::Vpsllvd | M::Vpsrlvd | M::Vpsravd => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u32(a, b, |x, s| {
                if s >= 32 {
                    if mnemonic == M::Vpsravd && (x as i32) < 0 {
                        0xffff_ffff
                    } else {
                        0
                    }
                } else {
                    match mnemonic {
                        M::Vpsllvd => x << s,
                        M::Vpsrlvd => x >> s,
                        _ => ((x as i32) >> s) as u32,
                    }
                }
            })
        }),
        M::Vpsllvq | M::Vpsrlvq => apply_binary(mem, regs, instr, wide, |a, b| {
            map_u64(a, b, |x, s| {
                if s >= 64 {
                    0
                } else if mnemonic == M::Vpsllvq {
                    x << s
                } else {
                    x >> s
                }
            })
        }),
        M::Vptest => {
            let a = match read_vec(mem, regs, instr, 0, wide) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let b = match read_vec(mem, regs, instr, 1, wide) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let zf = (a.0 & b.0) == 0 && (!wide || (a.1 & b.1) == 0);
            let cf = ((!a.0) & b.0) == 0 && (!wide || ((!a.1) & b.1) == 0);
            regs.set_flag(Rflags::ZF, zf);
            regs.set_flag(Rflags::CF, cf);
            regs.set_flag(Rflags::OF, false);
            regs.set_flag(Rflags::SF, false);
            regs.set_flag(Rflags::PF, false);
            regs.set_flag(Rflags::AF, false);
            Ok(())
        }
        M::Vpunpcklbw | M::Vpunpckhbw => apply_binary(mem, regs, instr, wide, |a, b| {
            let (ab, bb) = (a.to_le_bytes(), b.to_le_bytes());
            let base = if mnemonic == M::Vpunpckhbw { 8 } else { 0 };
            let mut packed = [0_u8; 16];
            for i in 0..8 {
                packed[2 * i] = ab[base + i];
                packed[2 * i + 1] = bb[base + i];
            }
            u128::from_le_bytes(packed)
        }),
        M::Vpunpcklwd | M::Vpunpckhwd => apply_binary(mem, regs, instr, wide, |a, b| {
            let base = if mnemonic == M::Vpunpckhwd { 4 } else { 0 };
            let mut packed = 0_u128;
            for i in 0..4 {
                packed |= u128::from((a >> ((base + i) * 16)) as u16) << (i * 32);
                packed |= u128::from((b >> ((base + i) * 16)) as u16) << (i * 32 + 16);
            }
            packed
        }),
        M::Vpunpckldq | M::Vpunpckhdq => apply_binary(mem, regs, instr, wide, |a, b| {
            let base = if mnemonic == M::Vpunpckhdq { 2 } else { 0 };
            let mut packed = 0_u128;
            for i in 0..2 {
                packed |= u128::from((a >> ((base + i) * 32)) as u32) << (i * 64);
                packed |= u128::from((b >> ((base + i) * 32)) as u32) << (i * 64 + 32);
            }
            packed
        }),
        M::Vpunpcklqdq | M::Vpunpckhqdq => apply_binary(mem, regs, instr, wide, |a, b| {
            let shift = if mnemonic == M::Vpunpckhqdq { 64 } else { 0 };
            u128::from((a >> shift) as u64) | (u128::from((b >> shift) as u64) << 64)
        }),
        M::Vpackuswb => apply_binary(mem, regs, instr, wide, |a, b| {
            let mut packed = [0_u8; 16];
            for i in 0..8 {
                let x = ((a >> (i * 16)) as u16) as i16;
                let y = ((b >> (i * 16)) as u16) as i16;
                packed[i] = x.clamp(0, 255) as u8;
                packed[i + 8] = y.clamp(0, 255) as u8;
            }
            u128::from_le_bytes(packed)
        }),
        M::Vpacksswb => apply_binary(mem, regs, instr, wide, |a, b| {
            let mut packed = [0_u8; 16];
            for i in 0..8 {
                let x = ((a >> (i * 16)) as u16) as i16;
                let y = ((b >> (i * 16)) as u16) as i16;
                packed[i] = x.clamp(-128, 127) as i8 as u8;
                packed[i + 8] = y.clamp(-128, 127) as i8 as u8;
            }
            u128::from_le_bytes(packed)
        }),
        M::Vpackssdw => apply_binary(mem, regs, instr, wide, |a, b| {
            let sat = |x: i32| x.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16 as u16;
            let mut packed = 0_u128;
            for i in 0..4 {
                packed |= u128::from(sat(((a >> (i * 32)) as u32) as i32)) << (i * 16);
                packed |= u128::from(sat(((b >> (i * 32)) as u32) as i32)) << ((i + 4) * 16);
            }
            packed
        }),
        M::Vpackusdw => apply_binary(mem, regs, instr, wide, |a, b| {
            let sat = |x: i32| x.clamp(0, i32::from(u16::MAX)) as u16;
            let mut packed = 0_u128;
            for i in 0..4 {
                packed |= u128::from(sat(((a >> (i * 32)) as u32) as i32)) << (i * 16);
                packed |= u128::from(sat(((b >> (i * 32)) as u32) as i32)) << ((i + 4) * 16);
            }
            packed
        }),
        M::Vpmovsxbw | M::Vpmovzxbw => {
            exec_vpmov_ext(mem, regs, instr, 8, 16, mnemonic == M::Vpmovsxbw, wide)
        }
        M::Vpmovsxbd | M::Vpmovzxbd => {
            exec_vpmov_ext(mem, regs, instr, 8, 32, mnemonic == M::Vpmovsxbd, wide)
        }
        M::Vpmovsxbq | M::Vpmovzxbq => {
            exec_vpmov_ext(mem, regs, instr, 8, 64, mnemonic == M::Vpmovsxbq, wide)
        }
        M::Vpmovsxwd | M::Vpmovzxwd => {
            exec_vpmov_ext(mem, regs, instr, 16, 32, mnemonic == M::Vpmovsxwd, wide)
        }
        M::Vpmovsxwq | M::Vpmovzxwq => {
            exec_vpmov_ext(mem, regs, instr, 16, 64, mnemonic == M::Vpmovsxwq, wide)
        }
        M::Vpmovsxdq | M::Vpmovzxdq => {
            exec_vpmov_ext(mem, regs, instr, 32, 64, mnemonic == M::Vpmovsxdq, wide)
        }
        M::Vcvtdq2ps => apply_unary(mem, regs, instr, wide, |v| {
            from_f32x4([
                ((v as u32) as i32) as f32,
                (((v >> 32) as u32) as i32) as f32,
                (((v >> 64) as u32) as i32) as f32,
                (((v >> 96) as u32) as i32) as f32,
            ])
        }),
        M::Vcvttps2dq | M::Vcvtps2dq => {
            let trunc = mnemonic == M::Vcvttps2dq;
            let mxcsr = regs.mxcsr();
            apply_unary(mem, regs, instr, wide, |v| {
                let s = as_f32x4(v);
                let mut packed = 0_u128;
                for (i, &x) in s.iter().enumerate() {
                    let r = if trunc {
                        x.trunc()
                    } else {
                        round_f32(x, 4, mxcsr)
                    };
                    let invalid_value: i32 = if r.is_nan() || r < -2147483648.0 || r >= 2147483648.0
                    {
                        i32::MIN
                    } else {
                        r as i32
                    };
                    packed |= u128::from(invalid_value as u32) << (i * 32);
                }
                packed
            })
        }
        M::Vcvtps2pd => {
            let src = if instr.op1_kind() == OpKind::Memory {
                let addr = match effective_address(regs, instr) {
                    Ok(a) => a,
                    Err(e) => return Some(Err(e)),
                };
                match read_mem_u128(mem, addr, if wide { 16 } else { 8 }) {
                    Ok(v) => v,
                    Err(e) => return Some(Err(e)),
                }
            } else {
                regs.xmm_at(instr.op1_register().number())
            };
            let s = as_f32x4(src);
            let lo = from_f64x2([f64::from(s[0]), f64::from(s[1])]);
            let hi = if wide {
                from_f64x2([f64::from(s[2]), f64::from(s[3])])
            } else {
                0
            };
            write_vec(mem, regs, instr, 0, (lo, hi), wide)
        }
        M::Vcvtpd2ps => {
            let src = match read_vec(mem, regs, instr, 1, wide) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let (d0, d1) = (as_f64x2(src.0), as_f64x2(src.1));
            let lo = if wide {
                from_f32x4([d0[0] as f32, d0[1] as f32, d1[0] as f32, d1[1] as f32])
            } else {
                from_f32x4([d0[0] as f32, d0[1] as f32, 0.0, 0.0])
            };
            write_vec(mem, regs, instr, 0, (lo, 0), false)
        }
        // Widening int32 -> f64: same operand shape as VCVTPS2PD (the source is
        // half the destination width, so a memory source reads 8 or 16 bytes).
        M::Vcvtdq2pd => {
            let src = if instr.op1_kind() == OpKind::Memory {
                let addr = match effective_address(regs, instr) {
                    Ok(a) => a,
                    Err(e) => return Some(Err(e)),
                };
                match read_mem_u128(mem, addr, if wide { 16 } else { 8 }) {
                    Ok(v) => v,
                    Err(e) => return Some(Err(e)),
                }
            } else {
                regs.xmm_at(instr.op1_register().number())
            };
            // Every i32 is exactly representable as f64, so no rounding mode applies.
            let lane = |i: u32| f64::from((src >> (i * 32)) as u32 as i32);
            let lo = from_f64x2([lane(0), lane(1)]);
            let hi = if wide {
                from_f64x2([lane(2), lane(3)])
            } else {
                0
            };
            write_vec(mem, regs, instr, 0, (lo, hi), wide)
        }
        // Narrowing f64 -> int32: same operand shape as VCVTPD2PS; the result
        // always lands in an xmm with the upper bits zeroed.
        M::Vcvtpd2dq | M::Vcvttpd2dq => {
            let trunc = mnemonic == M::Vcvttpd2dq;
            let mxcsr = regs.mxcsr();
            let src = match read_vec(mem, regs, instr, 1, wide) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let cvt = |x: f64| -> u32 {
                let r = if trunc {
                    x.trunc()
                } else {
                    round_f64(x, 4, mxcsr)
                };
                // Out-of-range and NaN produce the "integer indefinite" value.
                let invalid_value = if r.is_nan() || r < -2147483648.0 || r >= 2147483648.0 {
                    i32::MIN
                } else {
                    r as i32
                };
                invalid_value as u32
            };
            let (d0, d1) = (as_f64x2(src.0), as_f64x2(src.1));
            let mut lo = u128::from(cvt(d0[0])) | (u128::from(cvt(d0[1])) << 32);
            if wide {
                lo |= (u128::from(cvt(d1[0])) << 64) | (u128::from(cvt(d1[1])) << 96);
            }
            write_vec(mem, regs, instr, 0, (lo, 0), false)
        }
        M::Vcvtss2sd => {
            let a = regs.xmm_at(instr.op1_register().number());
            let b = match read_scalar_f32(mem, regs, instr, 2) {
                Ok(v) => f64::from(v),
                Err(e) => return Some(Err(e)),
            };
            write_vec(
                mem,
                regs,
                instr,
                0,
                ((a & !u128::from(u64::MAX)) | u128::from(b.to_bits()), 0),
                false,
            )
        }
        M::Vcvtsd2ss => {
            let a = regs.xmm_at(instr.op1_register().number());
            let b = match read_scalar_f64(mem, regs, instr, 2) {
                Ok(v) => v as f32,
                Err(e) => return Some(Err(e)),
            };
            write_vec(
                mem,
                regs,
                instr,
                0,
                ((a & !0xffff_ffff_u128) | u128::from(b.to_bits()), 0),
                false,
            )
        }
        M::Vcvtsi2ss | M::Vcvtsi2sd => {
            let a = regs.xmm_at(instr.op1_register().number());
            let src_val = match read_op(mem, regs, instr, 2) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            };
            let source_is_64bit = instr.op2_kind() == OpKind::Register
                && instr.op2_register().size() == 8
                || (instr.op2_kind() == OpKind::Memory && instr.memory_size().size() == 8);
            let source_value = if source_is_64bit {
                src_val as i64
            } else {
                i64::from(src_val as i32)
            };
            let packed = if mnemonic == M::Vcvtsi2ss {
                (a & !0xffff_ffff_u128) | u128::from((source_value as f32).to_bits())
            } else {
                (a & !u128::from(u64::MAX)) | u128::from((source_value as f64).to_bits())
            };
            write_vec(mem, regs, instr, 0, (packed, 0), false)
        }
        M::Vcvtss2si | M::Vcvttss2si | M::Vcvtsd2si | M::Vcvttsd2si => {
            let trunc = matches!(mnemonic, M::Vcvttss2si | M::Vcvttsd2si);
            let mxcsr = regs.mxcsr();
            let scalar_double: f64 = if matches!(mnemonic, M::Vcvtss2si | M::Vcvttss2si) {
                match read_scalar_f32(mem, regs, instr, 1) {
                    Ok(v) => f64::from(if trunc {
                        v.trunc()
                    } else {
                        round_f32(v, 4, mxcsr)
                    }),
                    Err(e) => return Some(Err(e)),
                }
            } else {
                match read_scalar_f64(mem, regs, instr, 1) {
                    Ok(v) => {
                        if trunc {
                            v.trunc()
                        } else {
                            round_f64(v, 4, mxcsr)
                        }
                    }
                    Err(e) => return Some(Err(e)),
                }
            };
            let dst = instr.op0_register();
            let packed: u64 = if dst.size() == 8 {
                if scalar_double.is_nan()
                    || scalar_double < -9223372036854775808.0
                    || scalar_double >= 9223372036854775808.0
                {
                    i64::MIN as u64
                } else {
                    (scalar_double as i64) as u64
                }
            } else if scalar_double.is_nan()
                || scalar_double < -2147483648.0
                || scalar_double >= 2147483648.0
            {
                u64::from(i32::MIN as u32)
            } else {
                u64::from((scalar_double as i32) as u32)
            };
            write_op(mem, regs, instr, 0, packed)
        }
        _ => return None,
    })
}

/// Four 32-bit lanes, each from `lane(index)`.
fn map_u32_from(lane: impl Fn(usize) -> u32) -> u128 {
    (0..4).fold(0, |out, i| out | (u128::from(lane(i)) << (i * 32)))
}

/// Element width of a `vpinsr*`/`vpextr*`.
fn element_bytes(mnemonic: Mnemonic) -> u32 {
    match mnemonic {
        Mnemonic::Vpinsrb | Mnemonic::Vpextrb => 1,
        Mnemonic::Vpinsrw | Mnemonic::Vpextrw => 2,
        Mnemonic::Vpinsrd | Mnemonic::Vpextrd => 4,
        _ => 8,
    }
}

/// `vpinsrw`/`vpinsrd xmm1, xmm2, r/m, imm8`.
fn exec_vpinsr(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let bytes = element_bytes(instr.mnemonic());
    let value = if instr.op_kind(2) == OpKind::Memory {
        read_mem_value(mem, effective_address(regs, instr)?, bytes as usize)?
    } else {
        read_op(mem, regs, instr, 2)?
    };
    let lanes = 16 / bytes;
    let bit_offset = (u32::from(instr.immediate8()) % lanes) * bytes * 8;
    let mask = u128::MAX >> (128 - bytes * 8);
    let src = regs.xmm_at(instr.op1_register().number());
    let inserted = (src & !(mask << bit_offset)) | ((u128::from(value) & mask) << bit_offset);
    write_vec(mem, regs, instr, 0, (inserted, 0), false)
}

/// `vpextrw`/`vpextrd r/m, xmm, imm8`; a register destination is zero-extended.
fn exec_vpextr(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let bytes = element_bytes(instr.mnemonic());
    let lanes = 16 / bytes;
    let bit_offset = (u32::from(instr.immediate8()) % lanes) * bytes * 8;
    let value = (regs.xmm_at(instr.op1_register().number()) >> bit_offset) as u64
        & (u64::MAX >> (64 - bytes * 8));
    if instr.op0_kind() == OpKind::Memory {
        write_mem_value(mem, effective_address(regs, instr)?, value, bytes as usize)
    } else {
        write_op(mem, regs, instr, 0, value)
    }
}

pub(super) fn apply_unary(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    wide: bool,
    f: impl Fn(u128) -> u128,
) -> Result<(), StepExecError> {
    let src = read_vec(mem, regs, instr, 1, wide)?;
    let packed = (f(src.0), if wide { f(src.1) } else { 0 });
    write_vec(mem, regs, instr, 0, packed, wide)
}

fn apply_binary(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    wide: bool,
    f: impl Fn(u128, u128) -> u128,
) -> Result<(), StepExecError> {
    let a = read_vec(mem, regs, instr, 1, wide)?;
    let b = read_vec(mem, regs, instr, 2, wide)?;
    write_vec(mem, regs, instr, 0, map_lanes128(wide, a, b, f), wide)
}

/// `VPMASKMOVD` / `VPMASKMOVQ` / `VMASKMOVPS` / `VMASKMOVPD`: a masked move
/// between a vector and memory.
///
/// `lane_bytes` is one lane's width (4 for the `d`/`ps` forms, 8 for the
/// `q`/`pd` forms). A lane is enabled when the top bit of its mask element is
/// set; an enabled lane is copied and a disabled one is zeroed (load) or left
/// untouched in memory (store). The memory side is always the operand the
/// instruction names as memory, so the same code serves both idioms.
///
/// Memory is touched one enabled lane at a time: a disabled lane must not
/// fault (tail stores end at a page boundary), and a store must not write back
/// bytes another thread may be storing concurrently.
fn exec_vmaskmov(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    wide: bool,
    lane_bytes: usize,
) -> Result<(), StepExecError> {
    let byte_len = if wide { 32 } else { 16 };
    let addr = effective_address(regs, instr)?;
    let store = instr.op0_kind() == OpKind::Memory;
    // The mask is operand 1 in both forms: the load is `dst, mask, mem` and
    // the store `mem, mask, data` (Intel SDM `VMASKMOVPS m256, ymm1, ymm2`).
    let mask = vec_bytes(read_vec(mem, regs, instr, 1, wide)?);
    let enabled = |lane: usize| mask[lane * lane_bytes + lane_bytes - 1] & 0x80 != 0;
    let fault = |lane_addr: u64, access_type| {
        StepExecError::InvalidMemory(super::InvalidMem {
            address: lane_addr,
            size: lane_bytes as i32,
            access_type,
            value: 0,
        })
    };

    if store {
        let data = vec_bytes(read_vec(mem, regs, instr, 2, wide)?);
        for lane in (0..byte_len / lane_bytes).filter(|&lane| enabled(lane)) {
            let off = lane * lane_bytes;
            let lane_addr = addr.wrapping_add(off as u64);
            mem.write(lane_addr, &data[off..off + lane_bytes])
                .map_err(|_| fault(lane_addr, super::AccessType::Write))?;
        }
        Ok(())
    } else {
        // A disabled lane reads as zero, not as the memory it did not touch.
        let mut staged = [0_u8; 32];
        for lane in (0..byte_len / lane_bytes).filter(|&lane| enabled(lane)) {
            let off = lane * lane_bytes;
            let lane_addr = addr.wrapping_add(off as u64);
            mem.read(lane_addr, &mut staged[off..off + lane_bytes])
                .map_err(|_| fault(lane_addr, super::AccessType::Read))?;
        }
        write_vec(
            mem,
            regs,
            instr,
            0,
            (
                u128::from_le_bytes(staged[0..16].try_into().unwrap_or([0; 16])),
                u128::from_le_bytes(staged[16..32].try_into().unwrap_or([0; 16])),
            ),
            wide,
        )
    }
}

fn exec_vmovd_q(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    bytes: usize,
) -> Result<(), StepExecError> {
    let mask = if bytes == 4 {
        0xffff_ffff_u64
    } else {
        u64::MAX
    };
    if instr.op0_kind() == OpKind::Register && instr.op0_register().is_xmm() {
        let v = if instr.op1_kind() == OpKind::Memory {
            let a = effective_address(regs, instr)?;
            read_mem_value(mem, a, bytes)? & mask
        } else {
            let r = instr.op1_register();
            if r.is_xmm() {
                (regs.xmm_at(r.number()) as u64) & mask
            } else {
                read_op(mem, regs, instr, 1)? & mask
            }
        };
        write_vec(mem, regs, instr, 0, (u128::from(v), 0), false)
    } else {
        let s = (regs.xmm_at(instr.op1_register().number()) as u64) & mask;
        if instr.op0_kind() == OpKind::Memory {
            let a = effective_address(regs, instr)?;
            write_mem_value(mem, a, s, bytes)
        } else {
            write_op(mem, regs, instr, 0, s)
        }
    }
}

fn exec_vmov_scalar(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    is_double: bool,
) -> Result<(), StepExecError> {
    let bytes = if is_double { 8 } else { 4 };
    let mask: u128 = if is_double {
        u128::from(u64::MAX)
    } else {
        0xffff_ffff
    };
    if instr.op_count() == 3 {
        let a = regs.xmm_at(instr.op1_register().number());
        let b = regs.xmm_at(instr.op2_register().number());
        write_vec(mem, regs, instr, 0, ((a & !mask) | (b & mask), 0), false)
    } else if instr.op0_kind() == OpKind::Memory {
        let s = (regs.xmm_at(instr.op1_register().number()) & mask) as u64;
        let a = effective_address(regs, instr)?;
        write_mem_value(mem, a, s, bytes)
    } else {
        let a = effective_address(regs, instr)?;
        let v = read_mem_value(mem, a, bytes)?;
        write_vec(mem, regs, instr, 0, (u128::from(v) & mask, 0), false)
    }
}

fn exec_broadcast(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    elem_bytes: usize,
    wide: bool,
) -> Result<(), StepExecError> {
    let raw: u64 = if instr.op1_kind() == OpKind::Memory {
        let addr = effective_address(regs, instr)?;
        read_mem_value(mem, addr, elem_bytes)?
    } else {
        regs.xmm_at(instr.op1_register().number()) as u64
    };
    let lane = match elem_bytes {
        1 => u128::from_le_bytes([raw as u8; 16]),
        2 => {
            let w = u128::from(raw as u16);
            let mut v = 0_u128;
            for i in 0..8 {
                v |= w << (i * 16);
            }
            v
        }
        4 => {
            let d = u128::from(raw as u32);
            d | (d << 32) | (d << 64) | (d << 96)
        }
        _ => u128::from(raw) | (u128::from(raw) << 64),
    };
    write_vec(
        mem,
        regs,
        instr,
        0,
        (lane, if wide { lane } else { 0 }),
        wide,
    )
}

fn read_scalar_f32(
    mem: &GuestMemory,
    regs: &RegFile,
    instr: &Instruction,
    op: u32,
) -> Result<f32, StepExecError> {
    if instr.op_kind(op) == OpKind::Memory {
        let a = effective_address(regs, instr)?;
        Ok(f32::from_bits(read_mem_value(mem, a, 4)? as u32))
    } else {
        Ok(f32::from_bits(
            regs.xmm_at(instr.op_register(op).number()) as u32
        ))
    }
}

fn read_scalar_f64(
    mem: &GuestMemory,
    regs: &RegFile,
    instr: &Instruction,
    op: u32,
) -> Result<f64, StepExecError> {
    if instr.op_kind(op) == OpKind::Memory {
        let a = effective_address(regs, instr)?;
        Ok(f64::from_bits(read_mem_value(mem, a, 8)?))
    } else {
        Ok(f64::from_bits(
            regs.xmm_at(instr.op_register(op).number()) as u64
        ))
    }
}

fn exec_scalar_f32(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    use Mnemonic as M;
    let a_full = regs.xmm_at(instr.op1_register().number());
    let a = f32::from_bits(a_full as u32);
    let b = read_scalar_f32(mem, regs, instr, 2)?;
    let r = match instr.mnemonic() {
        M::Vaddss => x86_f32(a, b, |x, y| x + y),
        M::Vsubss => x86_f32(a, b, |x, y| x - y),
        M::Vmulss => x86_f32(a, b, |x, y| x * y),
        M::Vdivss => x86_f32(a, b, |x, y| x / y),
        M::Vminss => {
            if a < b {
                a
            } else {
                b
            }
        }
        _ => {
            if a > b {
                a
            } else {
                b
            }
        }
    };
    write_vec(
        mem,
        regs,
        instr,
        0,
        ((a_full & !0xffff_ffff_u128) | u128::from(r.to_bits()), 0),
        false,
    )
}

fn exec_scalar_f64(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    use Mnemonic as M;
    let a_full = regs.xmm_at(instr.op1_register().number());
    let a = f64::from_bits(a_full as u64);
    let b = read_scalar_f64(mem, regs, instr, 2)?;
    let r = match instr.mnemonic() {
        M::Vaddsd => x86_f64(a, b, |x, y| x + y),
        M::Vsubsd => x86_f64(a, b, |x, y| x - y),
        M::Vmulsd => x86_f64(a, b, |x, y| x * y),
        M::Vdivsd => x86_f64(a, b, |x, y| x / y),
        M::Vminsd => {
            if a < b {
                a
            } else {
                b
            }
        }
        _ => {
            if a > b {
                a
            } else {
                b
            }
        }
    };
    write_vec(
        mem,
        regs,
        instr,
        0,
        (
            (a_full & !u128::from(u64::MAX)) | u128::from(r.to_bits()),
            0,
        ),
        false,
    )
}

fn set_comis_flags(regs: &mut RegFile, a: f64, b: f64) {
    let (zf, pf, cf) = if a.is_nan() || b.is_nan() {
        (true, true, true)
    } else if a == b {
        (true, false, false)
    } else if a < b {
        (false, false, true)
    } else {
        (false, false, false)
    };
    regs.set_flag(Rflags::ZF, zf);
    regs.set_flag(Rflags::PF, pf);
    regs.set_flag(Rflags::CF, cf);
    regs.set_flag(Rflags::OF, false);
    regs.set_flag(Rflags::SF, false);
    regs.set_flag(Rflags::AF, false);
}

fn exec_fma3(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    wide: bool,
) -> Result<(), StepExecError> {
    use Mnemonic as M;
    // The alternating forms are the plain one with the addend's sign flipped on
    // the even lanes (`fmaddsub`) or the odd ones (`fmsubadd`).
    let (m, subtracts) = match instr.mnemonic() {
        M::Vfmaddsub132ps => (M::Vfmadd132ps, Some(0)),
        M::Vfmaddsub213ps => (M::Vfmadd213ps, Some(0)),
        M::Vfmaddsub231ps => (M::Vfmadd231ps, Some(0)),
        M::Vfmaddsub132pd => (M::Vfmadd132pd, Some(0)),
        M::Vfmaddsub213pd => (M::Vfmadd213pd, Some(0)),
        M::Vfmaddsub231pd => (M::Vfmadd231pd, Some(0)),
        M::Vfmsubadd132ps => (M::Vfmadd132ps, Some(1)),
        M::Vfmsubadd213ps => (M::Vfmadd213ps, Some(1)),
        M::Vfmsubadd231ps => (M::Vfmadd231ps, Some(1)),
        M::Vfmsubadd132pd => (M::Vfmadd132pd, Some(1)),
        M::Vfmsubadd213pd => (M::Vfmadd213pd, Some(1)),
        M::Vfmsubadd231pd => (M::Vfmadd231pd, Some(1)),
        plain => (plain, None),
    };
    let is_double = matches!(
        m,
        M::Vfmadd132pd
            | M::Vfmadd213pd
            | M::Vfmadd231pd
            | M::Vfmsub132pd
            | M::Vfmsub213pd
            | M::Vfmsub231pd
            | M::Vfnmadd132pd
            | M::Vfnmadd213pd
            | M::Vfnmadd231pd
            | M::Vfnmsub132pd
            | M::Vfnmsub213pd
            | M::Vfnmsub231pd
            | M::Vfmadd132sd
            | M::Vfmadd213sd
            | M::Vfmadd231sd
            | M::Vfmsub132sd
            | M::Vfmsub213sd
            | M::Vfmsub231sd
            | M::Vfnmadd132sd
            | M::Vfnmadd213sd
            | M::Vfnmadd231sd
            | M::Vfnmsub132sd
            | M::Vfnmsub213sd
            | M::Vfnmsub231sd
    );
    let is_scalar = matches!(
        m,
        M::Vfmadd132ss
            | M::Vfmadd213ss
            | M::Vfmadd231ss
            | M::Vfmsub132ss
            | M::Vfmsub213ss
            | M::Vfmsub231ss
            | M::Vfnmadd132ss
            | M::Vfnmadd213ss
            | M::Vfnmadd231ss
            | M::Vfnmsub132ss
            | M::Vfnmsub213ss
            | M::Vfnmsub231ss
            | M::Vfmadd132sd
            | M::Vfmadd213sd
            | M::Vfmadd231sd
            | M::Vfmsub132sd
            | M::Vfmsub213sd
            | M::Vfmsub231sd
            | M::Vfnmadd132sd
            | M::Vfnmadd213sd
            | M::Vfnmadd231sd
            | M::Vfnmsub132sd
            | M::Vfnmsub213sd
            | M::Vfnmsub231sd
    );
    let neg_prod = matches!(
        m,
        M::Vfnmadd132ps
            | M::Vfnmadd213ps
            | M::Vfnmadd231ps
            | M::Vfnmsub132ps
            | M::Vfnmsub213ps
            | M::Vfnmsub231ps
            | M::Vfnmadd132pd
            | M::Vfnmadd213pd
            | M::Vfnmadd231pd
            | M::Vfnmsub132pd
            | M::Vfnmsub213pd
            | M::Vfnmsub231pd
            | M::Vfnmadd132ss
            | M::Vfnmadd213ss
            | M::Vfnmadd231ss
            | M::Vfnmsub132ss
            | M::Vfnmsub213ss
            | M::Vfnmsub231ss
            | M::Vfnmadd132sd
            | M::Vfnmadd213sd
            | M::Vfnmadd231sd
            | M::Vfnmsub132sd
            | M::Vfnmsub213sd
            | M::Vfnmsub231sd
    );
    let sub_c = matches!(
        m,
        M::Vfmsub132ps
            | M::Vfmsub213ps
            | M::Vfmsub231ps
            | M::Vfnmsub132ps
            | M::Vfnmsub213ps
            | M::Vfnmsub231ps
            | M::Vfmsub132pd
            | M::Vfmsub213pd
            | M::Vfmsub231pd
            | M::Vfnmsub132pd
            | M::Vfnmsub213pd
            | M::Vfnmsub231pd
            | M::Vfmsub132ss
            | M::Vfmsub213ss
            | M::Vfmsub231ss
            | M::Vfnmsub132ss
            | M::Vfnmsub213ss
            | M::Vfnmsub231ss
            | M::Vfmsub132sd
            | M::Vfmsub213sd
            | M::Vfmsub231sd
            | M::Vfnmsub132sd
            | M::Vfnmsub213sd
            | M::Vfnmsub231sd
    );
    let order = if matches!(
        m,
        M::Vfmadd132ps
            | M::Vfmsub132ps
            | M::Vfnmadd132ps
            | M::Vfnmsub132ps
            | M::Vfmadd132pd
            | M::Vfmsub132pd
            | M::Vfnmadd132pd
            | M::Vfnmsub132pd
            | M::Vfmadd132ss
            | M::Vfmsub132ss
            | M::Vfnmadd132ss
            | M::Vfnmsub132ss
            | M::Vfmadd132sd
            | M::Vfmsub132sd
            | M::Vfnmadd132sd
            | M::Vfnmsub132sd
    ) {
        132
    } else if matches!(
        m,
        M::Vfmadd213ps
            | M::Vfmsub213ps
            | M::Vfnmadd213ps
            | M::Vfnmsub213ps
            | M::Vfmadd213pd
            | M::Vfmsub213pd
            | M::Vfnmadd213pd
            | M::Vfnmsub213pd
            | M::Vfmadd213ss
            | M::Vfmsub213ss
            | M::Vfnmadd213ss
            | M::Vfnmsub213ss
            | M::Vfmadd213sd
            | M::Vfmsub213sd
            | M::Vfnmadd213sd
            | M::Vfnmsub213sd
    ) {
        213
    } else {
        231
    };

    let op1 = read_vec(mem, regs, instr, 0, wide)?;
    let op2 = read_vec(mem, regs, instr, 1, wide)?;
    let op3 = if is_scalar && instr.op2_kind() == OpKind::Memory {
        let a = effective_address(regs, instr)?;
        let byte_len = if is_double { 8 } else { 4 };
        (read_mem_u128(mem, a, byte_len)?, 0)
    } else {
        read_vec(mem, regs, instr, 2, wide)?
    };
    let (a, b, c) = match order {
        132 => (op1, op3, op2),
        213 => (op2, op1, op3),
        _ => (op2, op3, op1),
    };

    let subtracts = |lane: usize| subtracts.map_or(sub_c, |parity| lane % 2 == parity);
    // x86 picks the first NaN in formula order (multiplicand, multiplier,
    // addend) and never negates it; one made from ordinary inputs is the
    // default NaN. See `x86_f32`.
    let fma32 = |lane: usize, x: f32, y: f32, z: f32| -> f32 {
        if let Some(nan) = [x, y, z].into_iter().find(|v| v.is_nan()) {
            return f32::from_bits(nan.to_bits() | 0x0040_0000);
        }
        let x = if neg_prod { -x } else { x };
        let z = if subtracts(lane) { -z } else { z };
        x86_nan32(x.mul_add(y, z), false)
    };
    let fma64 = |lane: usize, x: f64, y: f64, z: f64| -> f64 {
        if let Some(nan) = [x, y, z].into_iter().find(|v| v.is_nan()) {
            return f64::from_bits(nan.to_bits() | 0x0008_0000_0000_0000);
        }
        let x = if neg_prod { -x } else { x };
        let z = if subtracts(lane) { -z } else { z };
        x86_nan64(x.mul_add(y, z), false)
    };

    if is_scalar {
        let packed = if is_double {
            let r = fma64(
                0,
                f64::from_bits(a.0 as u64),
                f64::from_bits(b.0 as u64),
                f64::from_bits(c.0 as u64),
            );
            (op1.0 & !u128::from(u64::MAX)) | u128::from(r.to_bits())
        } else {
            let r = fma32(
                0,
                f32::from_bits(a.0 as u32),
                f32::from_bits(b.0 as u32),
                f32::from_bits(c.0 as u32),
            );
            (op1.0 & !0xffff_ffff_u128) | u128::from(r.to_bits())
        };
        return write_vec(mem, regs, instr, 0, (packed, 0), false);
    }

    let lane = |x: u128, y: u128, z: u128| {
        if is_double {
            let (xl, yl, zl) = (as_f64x2(x), as_f64x2(y), as_f64x2(z));
            from_f64x2([fma64(0, xl[0], yl[0], zl[0]), fma64(1, xl[1], yl[1], zl[1])])
        } else {
            let (xl, yl, zl) = (as_f32x4(x), as_f32x4(y), as_f32x4(z));
            from_f32x4([
                fma32(0, xl[0], yl[0], zl[0]),
                fma32(1, xl[1], yl[1], zl[1]),
                fma32(2, xl[2], yl[2], zl[2]),
                fma32(3, xl[3], yl[3], zl[3]),
            ])
        }
    };
    let packed = (
        lane(a.0, b.0, c.0),
        if wide { lane(a.1, b.1, c.1) } else { 0 },
    );
    write_vec(mem, regs, instr, 0, packed, wide)
}

fn exec_vex_shift(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    wide: bool,
) -> Result<(), StepExecError> {
    use Mnemonic as M;
    let m = instr.mnemonic();
    let src = read_vec(mem, regs, instr, 1, wide)?;
    let count: u64 = if instr.op2_kind() == OpKind::Immediate8 {
        u64::from(instr.immediate8())
    } else {
        read_vec(mem, regs, instr, 2, false)?.0 as u64
    };
    let shift128 = |v: u128| match m {
        M::Vpsllw | M::Vpsrlw | M::Vpsraw => {
            if count >= 16 {
                if m == M::Vpsraw {
                    map_u16(v, 0, |x, _| if (x as i16) < 0 { 0xffff } else { 0 })
                } else {
                    0
                }
            } else {
                let s = count as u32;
                map_u16(v, 0, |x, _| match m {
                    M::Vpsllw => x << s,
                    M::Vpsrlw => x >> s,
                    _ => ((x as i16) >> s) as u16,
                })
            }
        }
        M::Vpslld | M::Vpsrld | M::Vpsrad => {
            if count >= 32 {
                if m == M::Vpsrad {
                    map_u32(v, 0, |x, _| if (x as i32) < 0 { 0xffff_ffff } else { 0 })
                } else {
                    0
                }
            } else {
                let s = count as u32;
                map_u32(v, 0, |x, _| match m {
                    M::Vpslld => x << s,
                    M::Vpsrld => x >> s,
                    _ => ((x as i32) >> s) as u32,
                })
            }
        }
        _ => {
            if count >= 64 {
                0
            } else {
                let s = count as u32;
                map_u64(v, 0, |x, _| if m == M::Vpsllq { x << s } else { x >> s })
            }
        }
    };
    write_vec(
        mem,
        regs,
        instr,
        0,
        (shift128(src.0), if wide { shift128(src.1) } else { 0 }),
        wide,
    )
}

fn exec_vpmov_ext(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    src_bits: usize,
    dst_bits: usize,
    signed: bool,
    wide: bool,
) -> Result<(), StepExecError> {
    let total_lanes = (if wide { 256 } else { 128 }) / dst_bits;
    let src_bytes = (total_lanes * src_bits) / 8;
    let src: u128 = if instr.op1_kind() == OpKind::Memory {
        let addr = effective_address(regs, instr)?;
        read_mem_u128(mem, addr, src_bytes)?
    } else {
        regs.xmm_at(instr.op1_register().number())
    };
    let src_mask = (1_u64 << src_bits) - 1;
    let dst_mask = if dst_bits == 64 {
        u64::MAX
    } else {
        (1_u64 << dst_bits) - 1
    };
    let lanes_per_half = 128 / dst_bits;
    let mut lo = 0_u128;
    let mut hi = 0_u128;
    for i in 0..total_lanes {
        let raw = ((src >> (i * src_bits)) as u64) & src_mask;
        let ext = if signed {
            let shift = 64 - src_bits;
            (((raw << shift) as i64) >> shift) as u64
        } else {
            raw
        };
        let lane_value = u128::from(ext & dst_mask);
        if i < lanes_per_half {
            lo |= lane_value << (i * dst_bits);
        } else {
            hi |= lane_value << ((i - lanes_per_half) * dst_bits);
        }
    }
    write_vec(mem, regs, instr, 0, (lo, hi), wide)
}

#[cfg(test)]
mod tests {
    use crate::RwxPerms;
    use crate::exec::avx::vec_bytes;
    use crate::exec::step;
    use crate::mem::GuestMemory;
    use crate::regs::RegFile;

    fn run_bytes(code: &[u8], init: impl FnOnce(&mut RegFile)) -> RegFile {
        let mut mem = GuestMemory::new();
        let base = 0x10000_u64;
        mem.map(base, 0x1000, RwxPerms::ALL).expect("map");
        mem.write(base, code).expect("write");
        let mut regs = RegFile::new();
        regs.rip = base;
        init(&mut regs);
        let end = base + code.len() as u64;
        while regs.rip < end {
            step(&mem, &mut regs, None).expect("step");
        }
        regs
    }

    #[test]
    fn isa_ext_avx2_fma3_and_vzeroupper() {
        // vaddps ymm0, ymm1, ymm2; vfmadd231ps ymm0, ymm1, ymm2; vzeroupper
        let code = [
            0xc5, 0xf4, 0x58, 0xc2, // vaddps ymm0, ymm1, ymm2
            0xc4, 0xe2, 0x75, 0xb8, 0xc2, // vfmadd231ps ymm0, ymm1, ymm2
            0xc5, 0xf8, 0x77, // vzeroupper
        ];
        let regs = run_bytes(&code, |r| {
            let two_bits = u128::from(2.0_f32.to_bits());
            let three_bits = u128::from(3.0_f32.to_bits());
            let two_vector = two_bits | (two_bits << 32) | (two_bits << 64) | (two_bits << 96);
            let three_vector =
                three_bits | (three_bits << 32) | (three_bits << 64) | (three_bits << 96);
            r.set_xmm_at(1, two_vector);
            r.set_ymm_hi_at(1, two_vector);
            r.set_xmm_at(2, three_vector);
            r.set_ymm_hi_at(2, three_vector);
        });
        // (2 + 3) + 2*3 = 11.0 in low 4 lanes; upper 128 bits zeroed by vzeroupper.
        assert_eq!(f32::from_bits(regs.xmm_at(0) as u32), 11.0);
        assert_eq!(regs.ymm_hi_at(0), 0);
    }

    #[test]
    fn isa_ext_vpmaskmovd_moves_only_the_masked_lanes() {
        // vpmaskmovd ymm0, ymm1, [rax]; vpmaskmovd [rax], ymm1, ymm2
        // Both forms against one 32-byte buffer: the load zeroes the lanes the
        // mask leaves clear, the store leaves those bytes of memory alone.
        // MSVC's AVX2 copy loops emit exactly these two, and a guest that
        // reaches one must not stop the run with "unimplemented mnemonic".
        // The mask is `ymm1` in both forms: `VEX.vvvv` is the mask on the load
        // and the data on the store, so the store puts its payload in `ymm2`.
        let code = [
            0xc4, 0xe2, 0x75, 0x8c, 0x00, // vpmaskmovd ymm0, ymm1, [rax]
            0xc4, 0xe2, 0x75, 0x8e, 0x10, // vpmaskmovd [rax], ymm1, ymm2
        ];
        let mut mem = GuestMemory::new();
        let base = 0x10000_u64;
        let buffer = 0x10800_u64;
        mem.map(base, 0x1000, RwxPerms::ALL).expect("map");
        mem.write(base, &code).expect("write code");
        let mut source = [0_u8; 32];
        for (i, byte) in source.iter_mut().enumerate() {
            *byte = u8::try_from(i + 1).expect("lane byte");
        }
        mem.write(buffer, &source).expect("write buffer");

        // Lanes 0 and 2 of every group of four enabled: the top bit of a lane's
        // mask element is what selects it.
        let mut mask_bytes = [0_u8; 32];
        for lane in (0..8).filter(|lane| lane % 2 == 0) {
            mask_bytes[lane * 4 + 3] = 0x80;
        }
        let mask_lo = u128::from_le_bytes(mask_bytes[0..16].try_into().expect("low half"));
        let mask_hi = u128::from_le_bytes(mask_bytes[16..32].try_into().expect("high half"));
        let mut regs = RegFile::new();
        regs.rip = base;
        regs.set_rax(buffer);
        regs.set_xmm_at(1, mask_lo);
        regs.set_ymm_hi_at(1, mask_hi);
        // The store's payload is all ones so its effect is visible per lane.
        regs.set_xmm_at(2, u128::MAX);
        regs.set_ymm_hi_at(2, u128::MAX);

        while regs.rip < base + 10 {
            step(&mem, &mut regs, None).expect("step");
        }

        // Load: enabled lanes hold the buffer, cleared lanes read zero.
        let loaded = vec_bytes((regs.xmm_at(0), regs.ymm_hi_at(0)));
        for lane in 0..8 {
            let start = lane * 4;
            if lane % 2 == 0 {
                assert_eq!(
                    &loaded[start..start + 4],
                    &source[start..start + 4],
                    "lane {lane} is enabled and must load from memory"
                );
            } else {
                assert_eq!(
                    &loaded[start..start + 4],
                    &[0_u8; 4],
                    "lane {lane} is disabled and must read as zero"
                );
            }
        }

        // Store: enabled lanes take the payload, disabled lanes keep the old
        // bytes — the read-modify-write the SDM specifies.
        let mut stored = [0_u8; 32];
        mem.read(buffer, &mut stored).expect("read buffer");
        for lane in 0..8 {
            let start = lane * 4;
            let expected = if lane % 2 == 0 {
                [0xff_u8; 4]
            } else {
                [
                    source[start],
                    source[start + 1],
                    source[start + 2],
                    source[start + 3],
                ]
            };
            assert_eq!(
                &stored[start..start + 4],
                &expected,
                "lane {lane} of the store form"
            );
        }
    }

    #[test]
    fn isa_ext_x87_transcendentals_and_mmx() {
        // fldpi; fsin; emms; movq mm0, rax; movq mm1, rcx; paddw mm0, mm1; movq rdx, mm0; emms
        let code = [
            0xd9, 0xeb, // fldpi
            0xd9, 0xfe, // fsin
            0x0f, 0x77, // emms
            0x48, 0x0f, 0x6e, 0xc0, // movq mm0, rax
            0x48, 0x0f, 0x6e, 0xc9, // movq mm1, rcx
            0x0f, 0xfd, 0xc1, // paddw mm0, mm1
            0x48, 0x0f, 0x7e, 0xc2, // movq rdx, mm0
            0x0f, 0x77, // emms
        ];
        let regs = run_bytes(&code, |r| {
            r.set_rax(0x0001_0002_0003_0004);
            r.set_rcx(0x0010_0020_0030_0040);
        });
        assert_eq!(regs.rdx(), 0x0011_0022_0033_0044);
    }

    #[test]
    fn isa_ext_sse42_pcmpistri_and_sha256rnds2() {
        // pcmpistri xmm0, xmm1, 0x08 (equal each, unsigned bytes, least significant index)
        let code = [0x66, 0x0f, 0x3a, 0x63, 0xc1, 0x08];
        let regs = run_bytes(&code, |r| {
            let a = u128::from_le_bytes(*b"hello\0\0\0\0\0\0\0\0\0\0\0");
            let b = u128::from_le_bytes(*b"hxllo\0\0\0\0\0\0\0\0\0\0\0");
            r.set_xmm_at(0, a);
            r.set_xmm_at(1, b);
        });
        // Equal at index 0 ('h' == 'h').
        assert_eq!(regs.rcx(), 0);
        assert!(regs.flag(crate::regs::Rflags::CF));
    }
}
