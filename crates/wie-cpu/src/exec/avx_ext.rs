//! The VEX forms `avx.rs` does not spell out.
//!
//! Most are an SSE instruction per 128-bit lane, so [`exec_by_twin`] runs the
//! SSE handler on each lane rather than restating its arithmetic. The rest have
//! no legacy form: gathers, `vpermilps`/`vpermilpd` and `vtestps`/`vtestpd`.

use iced_x86::{Instruction, Mnemonic, OpKind, Register};

use super::avx::{Vec256, apply_unary, is_256, read_vec, vec_bytes, write_vec};
use super::{StepExecError, crypto, effective_address, read_mem_value, sse_ext, write_mem_value};
use crate::CpuError;
use crate::a64::vex::legacy_form;
use crate::consts::DWORD_BYTES;
use crate::mem::GuestMemory;
use crate::regs::{RegFile, Rflags};

/// Execute `instr` if it is one of this module's, `None` otherwise.
pub(super) fn try_exec(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Option<Result<(), StepExecError>> {
    use Mnemonic as M;
    let mnemonic = instr.mnemonic();
    let wide = is_256(instr);
    Some(match mnemonic {
        M::Vaddsubps
        | M::Vaddsubpd
        | M::Vhaddps
        | M::Vhaddpd
        | M::Vhsubps
        | M::Vhsubpd
        | M::Vphaddw
        | M::Vphaddd
        | M::Vphaddsw
        | M::Vphsubw
        | M::Vphsubd
        | M::Vphsubsw
        | M::Vpsignb
        | M::Vpsignw
        | M::Vpsignd
        | M::Vpmaddubsw
        | M::Vpmulhrsw
        | M::Vphminposuw
        | M::Vdpps
        | M::Vdppd
        | M::Vmpsadbw
        | M::Vinsertps
        | M::Vaesenc
        | M::Vaesenclast
        | M::Vaesdec
        | M::Vaesdeclast
        | M::Vaesimc
        | M::Vaeskeygenassist => exec_by_twin(mem, regs, instr, wide),
        M::Vpermilps | M::Vpermilpd => exec_vpermil(mem, regs, instr, wide),
        M::Vtestps | M::Vtestpd => exec_vtest(mem, regs, instr, wide),
        M::Vgatherdps
        | M::Vgatherdpd
        | M::Vgatherqps
        | M::Vgatherqpd
        | M::Vpgatherdd
        | M::Vpgatherdq
        | M::Vpgatherqd
        | M::Vpgatherqq => exec_gather(mem, regs, instr),
        M::Vextractps => {
            let lane = u32::from(instr.immediate8() & 3);
            let value =
                u64::from((regs.xmm_at(instr.op1_register().number()) >> (lane * 32)) as u32);
            if instr.op0_kind() == OpKind::Memory {
                effective_address(regs, instr)
                    .and_then(|address| write_mem_value(mem, address, value, DWORD_BYTES))
            } else {
                regs.set_gpr(instr.op0_register().full_register().number(), value);
                Ok(())
            }
        }
        M::Vstmxcsr => effective_address(regs, instr).and_then(|address| {
            write_mem_value(mem, address, u64::from(regs.mxcsr()), DWORD_BYTES)
        }),
        M::Vldmxcsr => effective_address(regs, instr).and_then(|address| {
            let value = read_mem_value(mem, address, DWORD_BYTES)?;
            regs.set_mxcsr(value as u32);
            Ok(())
        }),
        M::Vmaskmovdqu | M::Maskmovdqu => exec_maskmovdqu(mem, regs, instr),
        _ => return None,
    })
}

/// Run the legacy twin of `instr` on each 128-bit lane.
///
/// The twin works on a register file of its own, where `xmm0` is the lane's
/// destination (holding the first source) and `xmm1` its second source, and it
/// never touches memory: the operands are read, and the result written, here.
fn exec_by_twin(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    wide: bool,
) -> Result<(), StepExecError> {
    let missing = || {
        StepExecError::Cpu(CpuError::Message(format!(
            "no SSE form of {:?} at {:#x}",
            instr.mnemonic(),
            instr.ip()
        )))
    };
    let (code, has_first_source) = legacy_form(instr).ok_or_else(missing)?;
    let source = 1 + u32::from(has_first_source);
    let mut twin = *instr;
    twin.set_code(code);
    twin.set_op0_kind(OpKind::Register);
    twin.set_op0_register(Register::XMM0);
    twin.set_op1_kind(OpKind::Register);
    twin.set_op1_register(Register::XMM1);
    if twin.op_count() > 2 {
        twin.set_op_kind(2, OpKind::Immediate8);
    }

    let first = if has_first_source {
        read_vec(mem, regs, instr, 1, wide)?
    } else {
        (0, 0)
    };
    let mnemonic = instr.mnemonic();
    let second = if mnemonic == Mnemonic::Vinsertps && instr.op_kind(source) == OpKind::Memory {
        // The memory form reads one dword and ignores the source-lane field.
        twin.set_immediate8(instr.immediate8() & 0x3f);
        let value = read_mem_value(mem, effective_address(regs, instr)?, DWORD_BYTES)?;
        (u128::from(value), 0)
    } else {
        read_vec(mem, regs, instr, source, wide)?
    };

    let lane = |twin: &Instruction, a: u128, b: u128| {
        let mut file = RegFile::new();
        file.set_xmm_at(0, a);
        file.set_xmm_at(1, b);
        sse_ext::try_exec(mem, &mut file, twin)
            .or_else(|| crypto::try_exec(mem, &mut file, twin))
            .ok_or_else(missing)??;
        Ok::<u128, StepExecError>(file.xmm_at(0))
    };
    let low = lane(&twin, first.0, second.0)?;
    let high = if wide {
        if mnemonic == Mnemonic::Vmpsadbw {
            // The high lane's offsets are the immediate's next three bits.
            twin.set_immediate8(instr.immediate8() >> 3);
        }
        lane(&twin, first.1, second.1)?
    } else {
        0
    };
    write_vec(mem, regs, instr, 0, (low, high), wide)
}

/// `vpermilps`/`vpermilpd`: pick each element from its own 128-bit lane, by the
/// immediate or by a vector of selectors.
fn exec_vpermil(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    wide: bool,
) -> Result<(), StepExecError> {
    let doubles = instr.mnemonic() == Mnemonic::Vpermilpd;
    let permute = |value: u128, select: &dyn Fn(u32) -> u32| {
        let (count, bits) = if doubles { (2, 64) } else { (4, 32) };
        let mask = u128::MAX >> (128 - bits);
        (0..count).fold(0_u128, |out, i| {
            out | (((value >> (select(i) * bits)) & mask) << (i * bits))
        })
    };
    if instr.op2_kind() == OpKind::Immediate8 {
        let imm = u32::from(instr.immediate8());
        if doubles {
            // One bit per element, across both lanes.
            let src = read_vec(mem, regs, instr, 1, wide)?;
            let out = (
                permute(src.0, &|i| (imm >> i) & 1),
                if wide {
                    permute(src.1, &|i| (imm >> (i + 2)) & 1)
                } else {
                    0
                },
            );
            return write_vec(mem, regs, instr, 0, out, wide);
        }
        return apply_unary(mem, regs, instr, wide, |value| {
            permute(value, &|i| (imm >> (i * 2)) & 3)
        });
    }
    let src = read_vec(mem, regs, instr, 1, wide)?;
    let control = read_vec(mem, regs, instr, 2, wide)?;
    let lane = |value: u128, control: u128| {
        permute(value, &|i| {
            if doubles {
                // The selector is bit 1 of each quadword, not bit 0.
                ((control >> (i * 64 + 1)) & 1) as u32
            } else {
                ((control >> (i * 32)) & 3) as u32
            }
        })
    };
    let out = (
        lane(src.0, control.0),
        if wide { lane(src.1, control.1) } else { 0 },
    );
    write_vec(mem, regs, instr, 0, out, wide)
}

/// `vtestps`/`vtestpd`: `ptest` on the sign bits alone.
fn exec_vtest(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    wide: bool,
) -> Result<(), StepExecError> {
    let first = read_vec(mem, regs, instr, 0, wide)?;
    let second = read_vec(mem, regs, instr, 1, wide)?;
    let signs = if instr.mnemonic() == Mnemonic::Vtestpd {
        0x8000_0000_0000_0000_8000_0000_0000_0000_u128
    } else {
        0x8000_0000_8000_0000_8000_0000_8000_0000_u128
    };
    let high = if wide { signs } else { 0 };
    let any = |f: &dyn Fn(u128, u128) -> u128| {
        (f(first.0, second.0) & signs) | (f(first.1, second.1) & high) != 0
    };
    regs.set_flag(Rflags::ZF, !any(&|a, b| a & b));
    regs.set_flag(Rflags::CF, !any(&|a, b| !a & b));
    for flag in [Rflags::OF, Rflags::SF, Rflags::PF, Rflags::AF] {
        regs.set_flag(flag, false);
    }
    Ok(())
}

/// The gathers: load the elements the mask enables from `base + index * scale`.
///
/// Registers change only once every element has loaded, so a fault restarts the
/// instruction from the beginning; the SDM allows any amount of progress.
fn exec_gather(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    use Mnemonic as M;
    let mnemonic = instr.mnemonic();
    let index_bytes = match mnemonic {
        M::Vgatherdps | M::Vgatherdpd | M::Vpgatherdd | M::Vpgatherdq => 4,
        _ => 8,
    };
    let data_bytes = match mnemonic {
        M::Vgatherdps | M::Vgatherqps | M::Vpgatherdd | M::Vpgatherqd => 4,
        _ => 8,
    };
    let index_register = instr.memory_index();
    let vector_bytes = |register: Register| if register.is_ymm() { 32_usize } else { 16 };
    let lanes = (vector_bytes(index_register) / index_bytes)
        .min(vector_bytes(instr.op0_register()) / data_bytes);

    let mut base = *instr;
    base.set_memory_index(Register::None);
    let base = effective_address(regs, &base)?;
    let scale = u64::from(instr.memory_index_scale());
    let read = |register: Register| -> Vec256 {
        let number = register.number();
        (regs.xmm_at(number), regs.ymm_hi_at(number))
    };
    let indices = vec_bytes(read(index_register));
    let mask = vec_bytes(read(instr.op2_register()));
    let old = vec_bytes(read(instr.op0_register()));

    let mut out = [0_u8; 32];
    for lane in 0..lanes {
        let data = lane * data_bytes..(lane + 1) * data_bytes;
        if mask[data.end - 1] & 0x80 == 0 {
            out[data.clone()].copy_from_slice(&old[data]);
            continue;
        }
        let mut index = [0_u8; 8];
        index[..index_bytes]
            .copy_from_slice(&indices[lane * index_bytes..(lane + 1) * index_bytes]);
        let index = u64::from_le_bytes(index);
        let index = if index_bytes == 4 {
            i64::from(index as u32 as i32) as u64
        } else {
            index
        };
        let address = base.wrapping_add(index.wrapping_mul(scale));
        let value = read_mem_value(mem, address, data_bytes)?;
        out[data].copy_from_slice(&value.to_le_bytes()[..data_bytes]);
    }
    let half = |bytes: &[u8]| {
        bytes
            .iter()
            .rev()
            .fold(0_u128, |value, byte| (value << 8) | u128::from(*byte))
    };
    let wide = instr.op0_register().is_ymm();
    write_vec(
        mem,
        regs,
        instr,
        0,
        (half(&out[..16]), half(&out[16..])),
        wide,
    )?;
    write_vec(mem, regs, instr, 2, (0, 0), wide)
}

/// `maskmovdqu`/`vmaskmovdqu`: store the bytes the mask enables at `[rdi]`.
fn exec_maskmovdqu(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let address = if instr.op0_kind() == OpKind::MemorySegEDI {
        regs.rdi() & u64::from(u32::MAX)
    } else {
        regs.rdi()
    };
    let data = regs.xmm_at(instr.op1_register().number()).to_le_bytes();
    let mask = regs.xmm_at(instr.op2_register().number()).to_le_bytes();
    for (at, (byte, enabled)) in (0_u64..).zip(data.into_iter().zip(mask)) {
        if enabled & 0x80 != 0 {
            write_mem_value(mem, address.wrapping_add(at), u64::from(byte), 1)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::step;
    use super::*;
    use crate::RwxPerms;

    const CODE: u64 = 0x10000;
    const DATA: u64 = 0x10800;

    /// Run one instruction with `xmm1`/`xmm2` (and their high halves) loaded,
    /// `rax` and `rdi` on `DATA`, and `memory` stored there.
    fn run(code: &[u8], one: Vec256, two: Vec256, memory: &[u8]) -> (RegFile, GuestMemory) {
        let mut mem = GuestMemory::new();
        mem.map(CODE, 0x1000, RwxPerms::ALL).expect("map");
        mem.write(CODE, code).expect("write code");
        mem.write(DATA, memory).expect("write data");
        let mut regs = RegFile::new();
        regs.rip = CODE;
        regs.set_gpr(0, DATA);
        regs.set_gpr(7, DATA);
        regs.set_xmm_at(0, u128::MAX);
        regs.set_ymm_hi_at(0, u128::MAX);
        for (at, value) in [(1, one), (2, two)] {
            regs.set_xmm_at(at, value.0);
            regs.set_ymm_hi_at(at, value.1);
        }
        step(&mem, &mut regs, None).expect("step");
        (regs, mem)
    }

    fn dwords(values: [u32; 4]) -> u128 {
        values
            .iter()
            .rev()
            .fold(0, |out, value| (out << 32) | u128::from(*value))
    }

    fn floats(values: [f32; 4]) -> u128 {
        dwords(values.map(f32::to_bits))
    }

    fn qwords(low: u64, high: u64) -> u128 {
        u128::from(low) | (u128::from(high) << 64)
    }

    #[test]
    fn vpermil_selects_within_each_lane() {
        let low = dwords([10, 11, 12, 13]);
        let high = dwords([20, 21, 22, 23]);
        // vpermilps ymm0, ymm1, 0x1b
        let (regs, _) = run(
            &[0xc4, 0xe3, 0x7d, 0x04, 0xc1, 0x1b],
            (low, high),
            (0, 0),
            &[],
        );
        assert_eq!(regs.xmm_at(0), dwords([13, 12, 11, 10]));
        assert_eq!(regs.ymm_hi_at(0), dwords([23, 22, 21, 20]));

        // vpermilpd ymm0, ymm1, 6: elements 0,1 of the low lane, 1,0 of the high.
        let (regs, _) = run(
            &[0xc4, 0xe3, 0x7d, 0x05, 0xc1, 0x06],
            (qwords(1, 2), qwords(3, 4)),
            (0, 0),
            &[],
        );
        assert_eq!(regs.xmm_at(0), qwords(1, 2));
        assert_eq!(regs.ymm_hi_at(0), qwords(4, 3));
    }

    #[test]
    fn vpermil_reads_its_selectors_from_a_vector() {
        // vpermilps xmm0, xmm1, xmm2
        let (regs, _) = run(
            &[0xc4, 0xe2, 0x71, 0x0c, 0xc2],
            (dwords([10, 11, 12, 13]), 0),
            (dwords([3, 3, 0, 0xffff_fffd]), 0),
            &[],
        );
        assert_eq!(regs.xmm_at(0), dwords([13, 13, 10, 11]));
        assert_eq!(regs.ymm_hi_at(0), 0);

        // vpermilpd xmm0, xmm1, xmm2: bit 1 selects, bit 0 is ignored.
        let (regs, _) = run(
            &[0xc4, 0xe2, 0x71, 0x0d, 0xc2],
            (qwords(1, 2), 0),
            (qwords(2, 1), 0),
            &[],
        );
        assert_eq!(regs.xmm_at(0), qwords(2, 1));
    }

    #[test]
    fn vtestps_looks_at_sign_bits_only() {
        // vtestps xmm0, xmm1, with xmm0 all ones.
        let code = [0xc4, 0xe2, 0x79, 0x0e, 0xc1];
        let (regs, _) = run(&code, (dwords([0x7fff_ffff; 4]), 0), (0, 0), &[]);
        assert!(regs.flag(Rflags::ZF) && regs.flag(Rflags::CF));
        let (regs, _) = run(&code, (dwords([0, 0, 0x8000_0000, 0]), 0), (0, 0), &[]);
        assert!(!regs.flag(Rflags::ZF) && regs.flag(Rflags::CF));
    }

    #[test]
    fn gathers_load_the_enabled_elements_and_clear_the_mask() {
        let table: Vec<u8> = (100_u32..116).flat_map(u32::to_le_bytes).collect();
        // vpgatherdd ymm0, [rax+ymm1*4], ymm2
        let on = 0x8000_0000;
        let (regs, _) = run(
            &[0xc4, 0xe2, 0x6d, 0x90, 0x04, 0x88],
            (dwords([5, 0, 1, 2]), dwords([15, 14, 13, 12])),
            (dwords([on, 0, on, on]), dwords([on, on, 0, on])),
            &table,
        );
        assert_eq!(regs.xmm_at(0), dwords([105, u32::MAX, 101, 102]));
        assert_eq!(regs.ymm_hi_at(0), dwords([115, 114, u32::MAX, 112]));
        assert_eq!((regs.xmm_at(2), regs.ymm_hi_at(2)), (0, 0));

        // vpgatherqd xmm0, [rax+xmm1*2+4], xmm2: two elements, the rest zero.
        let (regs, _) = run(
            &[0xc4, 0xe2, 0x69, 0x91, 0x44, 0x48, 0x04],
            (qwords(2, (-2_i64).cast_unsigned()), 0),
            (dwords([on; 4]), 0),
            &table,
        );
        assert_eq!(regs.xmm_at(0), dwords([102, 100, 0, 0]));
    }

    #[test]
    fn fmaddsub_alternates_the_sign_of_the_addend() {
        // vfmaddsub213ps xmm0, xmm1, xmm2 with xmm0 = 1.0: even lanes subtract.
        let mut mem = GuestMemory::new();
        mem.map(CODE, 0x1000, RwxPerms::ALL).expect("map");
        mem.write(CODE, &[0xc4, 0xe2, 0x71, 0xa6, 0xc2])
            .expect("write");
        let mut regs = RegFile::new();
        regs.rip = CODE;
        regs.set_xmm_at(0, floats([1.0; 4]));
        regs.set_xmm_at(1, floats([5.0; 4]));
        regs.set_xmm_at(2, floats([2.0; 4]));
        step(&mem, &mut regs, None).expect("step");
        assert_eq!(regs.xmm_at(0), floats([3.0, 7.0, 3.0, 7.0]));
    }

    #[test]
    fn vmpsadbw_takes_the_high_lane_offsets_from_the_next_immediate_bits() {
        let ramp = u128::from_le_bytes(core::array::from_fn(|i| i as u8));
        // vmpsadbw ymm0, ymm1, ymm2, 0x0c: low lane offsets a=4 b=0, high lane
        // imm>>3 = 1, so a=0 b=4.
        let (regs, _) = run(
            &[0xc4, 0xe3, 0x75, 0x42, 0xc2, 0x0c],
            (ramp, ramp),
            (ramp, ramp),
            &[],
        );
        let words =
            |value: u128| -> [u16; 8] { core::array::from_fn(|i| (value >> (i * 16)) as u16) };
        assert_eq!(words(regs.xmm_at(0)), [16, 20, 24, 28, 32, 36, 40, 44]);
        assert_eq!(words(regs.ymm_hi_at(0)), [16, 12, 8, 4, 0, 4, 8, 12]);
    }

    #[test]
    fn maskmovdqu_stores_only_the_enabled_bytes() {
        // maskmovdqu xmm1, xmm2
        let (_, mem) = run(
            &[0x66, 0x0f, 0xf7, 0xca],
            (u128::from_le_bytes([7; 16]), 0),
            (0x80 | (0x7f << 8) | (0xff << 120), 0),
            &[1; 16],
        );
        let mut stored = [0_u8; 16];
        mem.read(DATA, &mut stored).expect("read");
        let mut expected = [1_u8; 16];
        expected[0] = 7;
        expected[15] = 7;
        assert_eq!(stored, expected);
    }
}
