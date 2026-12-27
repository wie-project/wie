//! MMX 64-bit integer SIMD execution for the iced interpreter.
//!
//! `mm0..mm7` alias the low 64 bits of physical x87 registers `0..7`
//! (`RegFile::mm_at` / `RegFile::set_mm_at`), and `emms`/`femms` reset the
//! x87 stack state.

use iced_x86::{Instruction, Mnemonic, OpKind, Register};

use crate::a64::vex::legacy_code;
use crate::mem::GuestMemory;
use crate::regs::RegFile;

use super::avx_ext::exec_masked_bytes;
use super::sse::{read_sse_op, sse_cvt};
use super::sse_types::SseCvtOp;
use super::{
    StepExecError, effective_address, read_mem_value, read_op, sse_ext, write_mem_value, write_op,
};

fn has_mm_operand(instr: &Instruction) -> bool {
    (0..instr.op_count())
        .any(|i| instr.op_kind(i) == OpKind::Register && instr.op_register(i).is_mm())
}

fn read_mm_op(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    operand: u32,
    bytes: usize,
) -> Result<u64, StepExecError> {
    match instr.op_kind(operand) {
        OpKind::Register => {
            let reg = instr.op_register(operand);
            if reg.is_mm() {
                Ok(regs.mm_at(reg.number()))
            } else {
                read_op(mem, regs, instr, operand)
            }
        }
        OpKind::Memory => {
            let addr = effective_address(regs, instr)?;
            read_mem_value(mem, addr, bytes)
        }
        _ => read_op(mem, regs, instr, operand),
    }
}

fn write_mm_op(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    operand: u32,
    value: u64,
    bytes: usize,
) -> Result<(), StepExecError> {
    match instr.op_kind(operand) {
        OpKind::Register => {
            let reg = instr.op_register(operand);
            if reg.is_mm() {
                regs.set_mm_at(reg.number(), value);
                Ok(())
            } else {
                write_op(mem, regs, instr, operand, value)
            }
        }
        OpKind::Memory => {
            let addr = effective_address(regs, instr)?;
            write_mem_value(mem, addr, value, bytes)
        }
        _ => write_op(mem, regs, instr, operand, value),
    }
}

/// Dispatch MMX instructions. Returns `None` if `instr` does not touch MMX state.
pub(super) fn try_exec(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Option<Result<(), StepExecError>> {
    use Mnemonic as M;
    let m = instr.mnemonic();
    if matches!(m, M::Emms | M::Femms) {
        regs.x87_top = 0;
        regs.x87_sw = 0;
        return Some(Ok(()));
    }
    // The two conversions from memory name no `mm` register.
    if !has_mm_operand(instr) && !matches!(m, M::Cvtpi2ps | M::Cvtpi2pd) {
        return None;
    }

    Some(exec_mmx(mem, regs, instr))
}

fn exec_mmx(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    use Mnemonic as M;
    let m = instr.mnemonic();
    match m {
        M::Movd => {
            let value = read_mm_op(mem, regs, instr, 1, 4)? & 0xffff_ffff;
            write_mm_op(mem, regs, instr, 0, value, 4)
        }
        M::Movq | M::Movntq => {
            let value = read_mm_op(mem, regs, instr, 1, 8)?;
            write_mm_op(mem, regs, instr, 0, value, 8)
        }
        M::Pand => binary_mm(mem, regs, instr, |a, b| a & b),
        M::Pandn => binary_mm(mem, regs, instr, |a, b| (!a) & b),
        M::Por => binary_mm(mem, regs, instr, |a, b| a | b),
        M::Pxor => binary_mm(mem, regs, instr, |a, b| a ^ b),
        M::Paddb => binary_mm(mem, regs, instr, |a, b| {
            lanes8(a, b, |x, y| x.wrapping_add(y))
        }),
        M::Paddw => binary_mm(mem, regs, instr, |a, b| {
            lanes16(a, b, |x, y| x.wrapping_add(y))
        }),
        M::Paddd => binary_mm(mem, regs, instr, |a, b| {
            lanes32(a, b, |x, y| x.wrapping_add(y))
        }),
        M::Paddq => binary_mm(mem, regs, instr, u64::wrapping_add),
        M::Psubb => binary_mm(mem, regs, instr, |a, b| {
            lanes8(a, b, |x, y| x.wrapping_sub(y))
        }),
        M::Psubw => binary_mm(mem, regs, instr, |a, b| {
            lanes16(a, b, |x, y| x.wrapping_sub(y))
        }),
        M::Psubd => binary_mm(mem, regs, instr, |a, b| {
            lanes32(a, b, |x, y| x.wrapping_sub(y))
        }),
        M::Psubq => binary_mm(mem, regs, instr, u64::wrapping_sub),
        M::Paddsb => binary_mm(mem, regs, instr, |a, b| {
            lanes8(a, b, |x, y| (x as i8).saturating_add(y as i8) as u8)
        }),
        M::Paddsw => binary_mm(mem, regs, instr, |a, b| {
            lanes16(a, b, |x, y| (x as i16).saturating_add(y as i16) as u16)
        }),
        M::Paddusb => binary_mm(mem, regs, instr, |a, b| lanes8(a, b, u8::saturating_add)),
        M::Paddusw => binary_mm(mem, regs, instr, |a, b| lanes16(a, b, u16::saturating_add)),
        M::Psubsb => binary_mm(mem, regs, instr, |a, b| {
            lanes8(a, b, |x, y| (x as i8).saturating_sub(y as i8) as u8)
        }),
        M::Psubsw => binary_mm(mem, regs, instr, |a, b| {
            lanes16(a, b, |x, y| (x as i16).saturating_sub(y as i16) as u16)
        }),
        M::Psubusb => binary_mm(mem, regs, instr, |a, b| lanes8(a, b, u8::saturating_sub)),
        M::Psubusw => binary_mm(mem, regs, instr, |a, b| lanes16(a, b, u16::saturating_sub)),
        M::Pcmpeqb => binary_mm(mem, regs, instr, |a, b| {
            lanes8(a, b, |x, y| if x == y { 0xff } else { 0 })
        }),
        M::Pcmpeqw => binary_mm(mem, regs, instr, |a, b| {
            lanes16(a, b, |x, y| if x == y { 0xffff } else { 0 })
        }),
        M::Pcmpeqd => binary_mm(mem, regs, instr, |a, b| {
            lanes32(a, b, |x, y| if x == y { 0xffff_ffff } else { 0 })
        }),
        M::Pcmpgtb => binary_mm(mem, regs, instr, |a, b| {
            lanes8(a, b, |x, y| if (x as i8) > (y as i8) { 0xff } else { 0 })
        }),
        M::Pcmpgtw => binary_mm(mem, regs, instr, |a, b| {
            lanes16(
                a,
                b,
                |x, y| {
                    if (x as i16) > (y as i16) { 0xffff } else { 0 }
                },
            )
        }),
        M::Pcmpgtd => binary_mm(mem, regs, instr, |a, b| {
            lanes32(a, b, |x, y| {
                if (x as i32) > (y as i32) {
                    0xffff_ffff
                } else {
                    0
                }
            })
        }),
        M::Pmullw => binary_mm(mem, regs, instr, |a, b| {
            lanes16(a, b, |x, y| x.wrapping_mul(y))
        }),
        M::Pmulhw => binary_mm(mem, regs, instr, |a, b| {
            lanes16(a, b, |x, y| {
                ((i32::from(x as i16) * i32::from(y as i16)) >> 16) as u16
            })
        }),
        M::Pmulhuw => binary_mm(mem, regs, instr, |a, b| {
            lanes16(a, b, |x, y| ((u32::from(x) * u32::from(y)) >> 16) as u16)
        }),
        M::Pmuludq => binary_mm(mem, regs, instr, |a, b| {
            u64::from(a as u32) * u64::from(b as u32)
        }),
        M::Pmaddwd => binary_mm(mem, regs, instr, |a, b| {
            let sum_lo = i32::from(a as i16) * i32::from(b as i16)
                + i32::from((a >> 16) as i16) * i32::from((b >> 16) as i16);
            let sum_hi = i32::from((a >> 32) as i16) * i32::from((b >> 32) as i16)
                + i32::from((a >> 48) as i16) * i32::from((b >> 48) as i16);
            u64::from(sum_lo as u32) | (u64::from(sum_hi as u32) << 32)
        }),
        M::Pavgb => binary_mm(mem, regs, instr, |a, b| {
            lanes8(a, b, |x, y| ((u16::from(x) + u16::from(y) + 1) >> 1) as u8)
        }),
        M::Pavgw => binary_mm(mem, regs, instr, |a, b| {
            lanes16(a, b, |x, y| ((u32::from(x) + u32::from(y) + 1) >> 1) as u16)
        }),
        M::Pminub => binary_mm(mem, regs, instr, |a, b| lanes8(a, b, u8::min)),
        M::Pmaxub => binary_mm(mem, regs, instr, |a, b| lanes8(a, b, u8::max)),
        M::Pminsw => binary_mm(mem, regs, instr, |a, b| {
            lanes16(a, b, |x, y| (x as i16).min(y as i16) as u16)
        }),
        M::Pmaxsw => binary_mm(mem, regs, instr, |a, b| {
            lanes16(a, b, |x, y| (x as i16).max(y as i16) as u16)
        }),
        M::Psllw | M::Psrlw | M::Psraw => {
            let a = read_mm_op(mem, regs, instr, 0, 8)?;
            let count = if instr.op1_kind() == OpKind::Immediate8 {
                u64::from(instr.immediate8())
            } else {
                read_mm_op(mem, regs, instr, 1, 8)?
            };
            let packed = if count >= 16 {
                if m == M::Psraw {
                    lanes16(a, 0, |x, _| if (x as i16) < 0 { 0xffff } else { 0 })
                } else {
                    0
                }
            } else {
                let shift_amount = count as u32;
                lanes16(a, 0, |x, _| match m {
                    M::Psllw => x << shift_amount,
                    M::Psrlw => x >> shift_amount,
                    _ => ((x as i16) >> shift_amount) as u16,
                })
            };
            write_mm_op(mem, regs, instr, 0, packed, 8)
        }
        M::Pslld | M::Psrld | M::Psrad => {
            let a = read_mm_op(mem, regs, instr, 0, 8)?;
            let count = if instr.op1_kind() == OpKind::Immediate8 {
                u64::from(instr.immediate8())
            } else {
                read_mm_op(mem, regs, instr, 1, 8)?
            };
            let packed = if count >= 32 {
                if m == M::Psrad {
                    lanes32(a, 0, |x, _| if (x as i32) < 0 { 0xffff_ffff } else { 0 })
                } else {
                    0
                }
            } else {
                let shift_amount = count as u32;
                lanes32(a, 0, |x, _| match m {
                    M::Pslld => x << shift_amount,
                    M::Psrld => x >> shift_amount,
                    _ => ((x as i32) >> shift_amount) as u32,
                })
            };
            write_mm_op(mem, regs, instr, 0, packed, 8)
        }
        M::Psllq | M::Psrlq => {
            let a = read_mm_op(mem, regs, instr, 0, 8)?;
            let count = if instr.op1_kind() == OpKind::Immediate8 {
                u64::from(instr.immediate8())
            } else {
                read_mm_op(mem, regs, instr, 1, 8)?
            };
            let packed = if count >= 64 {
                0
            } else if m == M::Psllq {
                a << (count as u32)
            } else {
                a >> (count as u32)
            };
            write_mm_op(mem, regs, instr, 0, packed, 8)
        }
        M::Punpcklbw | M::Punpckhbw => binary_mm(mem, regs, instr, |a, b| {
            let (ab, bb) = (a.to_le_bytes(), b.to_le_bytes());
            let base = if m == M::Punpckhbw { 4 } else { 0 };
            let mut packed = [0_u8; 8];
            for i in 0..4 {
                packed[2 * i] = ab[base + i];
                packed[2 * i + 1] = bb[base + i];
            }
            u64::from_le_bytes(packed)
        }),
        M::Punpcklwd | M::Punpckhwd => binary_mm(mem, regs, instr, |a, b| {
            let base = if m == M::Punpckhwd { 2 } else { 0 };
            let mut packed = 0_u64;
            for i in 0..2 {
                let x = (a >> ((base + i) * 16)) as u16;
                let y = (b >> ((base + i) * 16)) as u16;
                packed |= u64::from(x) << (i * 32);
                packed |= u64::from(y) << (i * 32 + 16);
            }
            packed
        }),
        M::Punpckldq | M::Punpckhdq => binary_mm(mem, regs, instr, |a, b| {
            let shift = if m == M::Punpckhdq { 32 } else { 0 };
            let x = (a >> shift) as u32;
            let y = (b >> shift) as u32;
            u64::from(x) | (u64::from(y) << 32)
        }),
        M::Packsswb | M::Packuswb => binary_mm(mem, regs, instr, |a, b| {
            let mut packed = [0_u8; 8];
            for i in 0..4 {
                let x = ((a >> (i * 16)) as u16) as i16;
                let y = ((b >> (i * 16)) as u16) as i16;
                if m == M::Packsswb {
                    packed[i] = x.clamp(i16::from(i8::MIN), i16::from(i8::MAX)) as i8 as u8;
                    packed[i + 4] = y.clamp(i16::from(i8::MIN), i16::from(i8::MAX)) as i8 as u8;
                } else {
                    packed[i] = x.clamp(0, i16::from(u8::MAX)) as u8;
                    packed[i + 4] = y.clamp(0, i16::from(u8::MAX)) as u8;
                }
            }
            u64::from_le_bytes(packed)
        }),
        M::Packssdw => binary_mm(mem, regs, instr, |a, b| {
            let sat =
                |value: i32| value.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16 as u16;
            let word0 = sat(a as i32);
            let word1 = sat((a >> 32) as i32);
            let word2 = sat(b as i32);
            let word3 = sat((b >> 32) as i32);
            u64::from(word0)
                | (u64::from(word1) << 16)
                | (u64::from(word2) << 32)
                | (u64::from(word3) << 48)
        }),
        M::Pshufw => {
            let src = read_mm_op(mem, regs, instr, 1, 8)?;
            let imm = instr.immediate8();
            let mut packed = 0_u64;
            for i in 0..4 {
                let sel = usize::from((imm >> (i * 2)) & 3);
                let w = (src >> (sel * 16)) as u16;
                packed |= u64::from(w) << (i * 16);
            }
            write_mm_op(mem, regs, instr, 0, packed, 8)
        }
        M::Pmovmskb => {
            let src = read_mm_op(mem, regs, instr, 1, 8)?;
            let bytes = src.to_le_bytes();
            let mut mask = 0_u64;
            for (i, &b) in bytes.iter().enumerate() {
                if b & 0x80 != 0 {
                    mask |= 1 << i;
                }
            }
            let reg = instr.op0_register();
            regs.set_gpr(reg.full_register().number(), mask);
            Ok(())
        }
        M::Psadbw => binary_mm(mem, regs, instr, |a, b| {
            let (ab, bb) = (a.to_le_bytes(), b.to_le_bytes());
            let sum: u64 = ab
                .iter()
                .zip(bb.iter())
                .map(|(&x, &y)| u64::from(x.abs_diff(y)))
                .sum();
            sum
        }),
        M::Pextrw => {
            let src = read_mm_op(mem, regs, instr, 1, 8)?;
            let idx = usize::from(instr.immediate8() & 3);
            let w = u64::from((src >> (idx * 16)) as u16);
            let reg = instr.op0_register();
            regs.set_gpr(reg.full_register().number(), w);
            Ok(())
        }
        M::Pinsrw => {
            let dst = read_mm_op(mem, regs, instr, 0, 8)?;
            let word = read_mm_op(mem, regs, instr, 1, 2)? & 0xffff;
            let idx = usize::from(instr.immediate8() & 3) * 16;
            let packed = (dst & !(0xffff_u64 << idx)) | (word << idx);
            write_mm_op(mem, regs, instr, 0, packed, 8)
        }
        M::Pshufb => binary_mm(mem, regs, instr, |a, b| {
            let (ab, bb) = (a.to_le_bytes(), b.to_le_bytes());
            let mut packed = [0_u8; 8];
            for i in 0..8 {
                packed[i] = if bb[i] & 0x80 != 0 {
                    0
                } else {
                    ab[usize::from(bb[i] & 7)]
                };
            }
            u64::from_le_bytes(packed)
        }),
        M::Palignr => {
            let imm = usize::from(instr.immediate8());
            binary_mm(mem, regs, instr, |dst, src| {
                let mut buf = [0_u8; 16];
                buf[..8].copy_from_slice(&src.to_le_bytes());
                buf[8..].copy_from_slice(&dst.to_le_bytes());
                let mut packed = [0_u8; 8];
                for (i, slot) in packed.iter_mut().enumerate() {
                    *slot = buf.get(imm + i).copied().unwrap_or(0);
                }
                u64::from_le_bytes(packed)
            })
        }
        M::Pabsb => {
            let value = read_mm_op(mem, regs, instr, 1, 8)?;
            let packed = lanes8(value, 0, |x, _| (x as i8).unsigned_abs());
            write_mm_op(mem, regs, instr, 0, packed, 8)
        }
        M::Pabsw => {
            let value = read_mm_op(mem, regs, instr, 1, 8)?;
            let packed = lanes16(value, 0, |x, _| (x as i16).unsigned_abs());
            write_mm_op(mem, regs, instr, 0, packed, 8)
        }
        M::Pabsd => {
            let value = read_mm_op(mem, regs, instr, 1, 8)?;
            let packed = lanes32(value, 0, |x, _| (x as i32).unsigned_abs());
            write_mm_op(mem, regs, instr, 0, packed, 8)
        }
        // One lane-wise result per word or byte, so the `xmm` form of the
        // instruction gives it in the low half.
        M::Pmaddubsw | M::Pmulhrsw | M::Psignb | M::Psignw | M::Psignd => {
            by_twin(mem, regs, instr, |a, b| (u128::from(a), u128::from(b)))
        }
        // The horizontal ones read the destination, then the source, as one
        // row: the low half of what the `xmm` form makes of its first operand.
        M::Phaddw | M::Phaddd | M::Phaddsw | M::Phsubw | M::Phsubd | M::Phsubsw => {
            by_twin(mem, regs, instr, |a, b| {
                (u128::from(a) | (u128::from(b) << 64), 0)
            })
        }
        M::Movq2dq => {
            let value = read_mm_op(mem, regs, instr, 1, 8)?;
            regs.set_xmm_at(instr.op0_register().number(), u128::from(value));
            Ok(())
        }
        M::Movdq2q => {
            let value = regs.xmm_at(instr.op1_register().number()) as u64;
            write_mm_op(mem, regs, instr, 0, value, 8)
        }
        M::Cvtpi2ps => {
            let value = read_mm_op(mem, regs, instr, 1, 8)?;
            let to = instr.op0_register().number();
            let upper = regs.xmm_at(to) & !u128::from(u64::MAX);
            regs.set_xmm_at(to, upper | u128::from(sse_cvt(SseCvtOp::Cvtdq2ps, value)));
            Ok(())
        }
        M::Cvtpi2pd => {
            let value = read_mm_op(mem, regs, instr, 1, 8)?;
            let lane = |v: u64| u128::from(f64::from(v as u32 as i32).to_bits());
            let packed = lane(value) | (lane(value >> 32) << 64);
            regs.set_xmm_at(instr.op0_register().number(), packed);
            Ok(())
        }
        M::Cvtps2pi | M::Cvttps2pi => {
            let value = read_sse_op(mem, regs, instr, 1, 8)? as u64;
            let op = if m == M::Cvtps2pi {
                SseCvtOp::Cvtps2dq
            } else {
                SseCvtOp::Cvttps2dq
            };
            write_mm_op(mem, regs, instr, 0, sse_cvt(op, value), 8)
        }
        M::Cvtpd2pi | M::Cvttpd2pi => {
            let value = read_sse_op(mem, regs, instr, 1, 16)?;
            let op = if m == M::Cvtpd2pi {
                SseCvtOp::Cvtpd2dq
            } else {
                SseCvtOp::Cvttpd2dq
            };
            let packed = sse_cvt(op, value as u64) | (sse_cvt(op, (value >> 64) as u64) << 32);
            write_mm_op(mem, regs, instr, 0, packed, 8)
        }
        M::Maskmovq => {
            let data = read_mm_op(mem, regs, instr, 1, 8)?.to_le_bytes();
            let mask = read_mm_op(mem, regs, instr, 2, 8)?.to_le_bytes();
            exec_masked_bytes(mem, regs, instr, &data, &mask)
        }
        _ => Err(unsupported(instr)),
    }
}

fn unsupported(instr: &Instruction) -> StepExecError {
    StepExecError::Cpu(crate::CpuError::Message(format!(
        "unsupported MMX instruction {:?} at {:#x}",
        instr.mnemonic(),
        instr.ip()
    )))
}

/// The low half of what the `xmm` form of `instr` makes of the two operands
/// `widen` builds from the 64-bit ones.
fn by_twin(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    widen: impl FnOnce(u64, u64) -> (u128, u128),
) -> Result<(), StepExecError> {
    let name = format!("{:?}_xmm_xmmm128", instr.mnemonic());
    let code = legacy_code(&name).ok_or_else(|| unsupported(instr))?;
    let mut twin = *instr;
    twin.set_code(code);
    twin.set_op0_register(Register::XMM0);
    twin.set_op1_kind(OpKind::Register);
    twin.set_op1_register(Register::XMM1);
    let a = read_mm_op(mem, regs, instr, 0, 8)?;
    let b = read_mm_op(mem, regs, instr, 1, 8)?;
    let (first, second) = widen(a, b);
    let mut file = RegFile::new();
    file.set_xmm_at(0, first);
    file.set_xmm_at(1, second);
    sse_ext::try_exec(mem, &mut file, &twin).unwrap_or_else(|| Err(unsupported(instr)))?;
    write_mm_op(mem, regs, instr, 0, file.xmm_at(0) as u64, 8)
}

fn binary_mm(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    f: impl FnOnce(u64, u64) -> u64,
) -> Result<(), StepExecError> {
    // The low unpacks read only four bytes of memory.
    let bytes = match instr.op1_kind() {
        OpKind::Memory => instr.memory_size().size().min(8),
        _ => 8,
    };
    let a = read_mm_op(mem, regs, instr, 0, 8)?;
    let b = read_mm_op(mem, regs, instr, 1, bytes)?;
    write_mm_op(mem, regs, instr, 0, f(a, b), 8)
}

fn lanes8(a: u64, b: u64, f: impl Fn(u8, u8) -> u8) -> u64 {
    let (ab, bb) = (a.to_le_bytes(), b.to_le_bytes());
    let mut packed = [0_u8; 8];
    for i in 0..8 {
        packed[i] = f(ab[i], bb[i]);
    }
    u64::from_le_bytes(packed)
}

fn lanes16(a: u64, b: u64, f: impl Fn(u16, u16) -> u16) -> u64 {
    let mut packed = 0_u64;
    for i in 0..4 {
        let r = f((a >> (i * 16)) as u16, (b >> (i * 16)) as u16);
        packed |= u64::from(r) << (i * 16);
    }
    packed
}

fn lanes32(a: u64, b: u64, f: impl Fn(u32, u32) -> u32) -> u64 {
    let lo = f(a as u32, b as u32);
    let hi = f((a >> 32) as u32, (b >> 32) as u32);
    u64::from(lo) | (u64::from(hi) << 32)
}
