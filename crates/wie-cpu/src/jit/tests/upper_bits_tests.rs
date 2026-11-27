//! Forms whose upper destination bits x86 clears. Both engines are checked
//! against written-out values: they once agreed with each other and not with
//! the processor.

use super::*;
use crate::IcedCpu;
use crate::regs::Rflags;
use simd_parity_tests::simd_dual;

const OLD: u64 = 0x1111_2222_3333_4444;
const SRC: u64 = 0x5555_6666_7777_8888;
const MEM: u64 = 0x9999_aaaa_bbbb_cccc;
const XMM_OLD: u128 = u128::MAX;

/// Run on both engines with `rax = OLD`, `rcx = SRC`, `rsi` at `MEM`,
/// `xmm0` all ones and `xmm1` zero.
fn run(code: &[u8], zf: bool) -> [RegFile; 2] {
    let (iced, jit) = simd_dual(code, &MEM.to_le_bytes(), |regs| {
        regs.set_gpr_public(0, OLD);
        regs.set_gpr_public(1, SRC);
        regs.set_gpr_public(6, SIMD_DATA);
        regs.set_xmm_at(0, XMM_OLD);
        regs.set_xmm_at(1, 0);
        regs.rflags = if zf {
            Rflags::DEFAULT | Rflags::ZF
        } else {
            Rflags::DEFAULT
        };
    });
    [iced, jit]
}

#[test]
fn cmov_writes_its_destination_whether_or_not_it_moves() {
    // `cmovne eax|ax|rax, ecx|cx|rcx`; ZF set means not taken.
    for (code, zf, want) in [
        (&[0x0f, 0x45, 0xc1][..], true, 0x3333_4444),
        (&[0x0f, 0x45, 0xc1], false, 0x7777_8888),
        (&[0x66, 0x0f, 0x45, 0xc1], true, OLD),
        (&[0x66, 0x0f, 0x45, 0xc1], false, 0x1111_2222_3333_8888),
        (&[0x48, 0x0f, 0x45, 0xc1], true, OLD),
        // `cmovne eax, [rsi]`
        (&[0x0f, 0x45, 0x06], true, 0x3333_4444),
        (&[0x0f, 0x45, 0x06], false, 0xbbbb_cccc),
    ] {
        for (engine, regs) in ["iced", "jit"].iter().zip(run(code, zf)) {
            assert_eq!(regs.gpr(0), want, "{engine} {code:02x?} zf={zf}");
        }
    }
}

#[test]
fn scalar_moves_clear_on_load_and_merge_between_registers() {
    for (code, want) in [
        // `movsd xmm0, [rsi]`, `movss xmm0, [rsi]`
        (&[0xf2, 0x0f, 0x10, 0x06][..], u128::from(MEM)),
        (&[0xf3, 0x0f, 0x10, 0x06], 0xbbbb_cccc),
        // `movsd xmm0, xmm1`, `movss xmm0, xmm1`
        (&[0xf2, 0x0f, 0x10, 0xc1], XMM_OLD << 64),
        (&[0xf3, 0x0f, 0x10, 0xc1], XMM_OLD << 32),
    ] {
        for (engine, regs) in ["iced", "jit"].iter().zip(run(code, false)) {
            assert_eq!(regs.xmm_at(0), want, "{engine} {code:02x?}");
        }
    }
}

#[test]
fn a_cmov_that_does_not_move_still_reads_memory() {
    // `cmovne eax, [rsi]` with ZF set and `rsi` unmapped.
    let mut cpu = IcedCpu::open_x86_64();
    let code = alloc_code_page(&mut cpu);
    cpu.mem_write(code, &[0x0f, 0x45, 0x06]).expect("code");
    cpu.regs_mut().set_gpr_public(6, 0x10);
    cpu.regs_mut().rflags = Rflags::DEFAULT | Rflags::ZF;
    cpu.write_rip(code).expect("rip");
    assert!(cpu.step_once().is_err(), "the read must fault");
}
