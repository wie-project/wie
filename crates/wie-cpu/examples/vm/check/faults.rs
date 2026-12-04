//! Every case with a memory operand again, with its memory refusing the access:
//! both engines must fault, and at the fault the registers, the flags and the
//! memory must be what they were before the instruction. A handler that fixes
//! the page and resumes runs the instruction a second time.

use wie_cpu::{CpuEngine, IcedCpu, Rflags, RwxPerms};

use super::{BUF_LEN, Case, RSI, Random, SLOT, X86_BASE, X86_LEN, err};
use crate::engine::{EXIT_ADDRESS, Engine};
use crate::hv::{DATA, GUEST_STACK_TOP, Registers};

const ROUNDS: u32 = 20;
const STACK: u64 = GUEST_STACK_TOP - 0x1000;

#[derive(Clone, Copy, Debug)]
enum Refuse {
    DataStores,
    DataAccesses,
    StackStores,
}

/// Apply `refuse`, or lift it, on both engines.
fn protect(
    engine: &mut Engine,
    iced: &mut IcedCpu,
    refuse: Refuse,
    on: bool,
) -> Result<(), String> {
    let (from, len) = match refuse {
        Refuse::StackStores => (STACK, 0x2000),
        _ => (DATA, BUF_LEN),
    };
    let perms = match (on, refuse) {
        (false, _) => RwxPerms::READ_WRITE,
        (true, Refuse::DataAccesses) => RwxPerms::NONE,
        (true, _) => RwxPerms::READ,
    };
    iced.mem_map(from, len, perms).map_err(err)?;
    for page in (from..from + len as u64).step_by(0x1000) {
        // The harness's flat window is identity mapped.
        let pa = (!on || !matches!(refuse, Refuse::DataAccesses)).then_some(page);
        let read_only = on;
        engine.vm.set_page_pa(page, pa, read_only);
    }
    engine.vm.invalidate_stage1()
}

pub(super) fn run(engine: &mut Engine, cases: &[Case]) -> Result<u32, String> {
    let mut iced = IcedCpu::open_x86_64();
    iced.regs_mut().set_gs_base(DATA);
    iced.mem_map(X86_BASE, X86_LEN, RwxPerms::ALL)
        .map_err(err)?;
    iced.mem_map(DATA, BUF_LEN, RwxPerms::READ_WRITE)
        .map_err(err)?;
    iced.mem_map(STACK, 0x2000, RwxPerms::READ_WRITE)
        .map_err(err)?;
    let (mut failures, mut faulted) = (0_u32, 0_u32);
    for refuse in [
        Refuse::DataStores,
        Refuse::DataAccesses,
        Refuse::StackStores,
    ] {
        protect(engine, &mut iced, refuse, true)?;
        let mut random = Random(0x1234_5678_9abc_def1);
        // The addresses `differential` placed and translated these at.
        for (at, case) in (X86_BASE..).step_by(SLOT as usize).zip(cases) {
            let name = &case.name;
            // A divide faults for reasons of its own.
            if name.starts_with("div ") || name.starts_with("idiv ") {
                continue;
            }
            let mut code = case.code.clone();
            code.push(0xc3);
            iced.mem_write(at, &code).map_err(err)?;
            for round in 0..ROUNDS {
                let mut gpr = [0_u64; 16];
                gpr.iter_mut().for_each(|r| *r = random.value());
                gpr[3] = random.next() % 16;
                gpr[4] = GUEST_STACK_TOP - 8;
                gpr[6] = RSI;
                gpr[7] = DATA + 0x800;
                if name.contains("rep") {
                    gpr[1] = 1 + random.next() % 8;
                }
                let mut xmm = [0_u128; 16];
                for value in &mut xmm {
                    *value = u128::from(random.double()) | u128::from(random.double()) << 64;
                }
                let mut ymm_hi = [0_u128; 16];
                for value in &mut ymm_hi {
                    *value = u128::from(random.double()) | u128::from(random.double()) << 64;
                }
                let flags = random.next();
                let (cf, zf, sf, of) = (flags & 1, flags >> 1 & 1, flags >> 2 & 1, flags >> 3 & 1);
                let nzcv = sf << 31 | zf << 30 | (cf ^ 1) << 29 | of << 28;
                let buffer = vec![0x5a_u8; BUF_LEN];
                engine.vm.bytes(DATA, BUF_LEN).copy_from_slice(&buffer);
                // The return address, for the cases that only reach their `ret`.
                engine.vm.write_u64(GUEST_STACK_TOP - 8, EXIT_ADDRESS);

                // iced says whether this case faults at all. Its registers at
                // the fault are the pre-instruction ones: those given here.
                let regs = iced.regs_mut();
                for (i, &value) in gpr.iter().enumerate() {
                    regs.set_gpr_public(i, value);
                }
                for (i, &value) in xmm.iter().enumerate() {
                    regs.set_xmm_at(i, value);
                }
                for (i, &value) in ymm_hi.iter().enumerate() {
                    regs.set_ymm_hi_at(i, value);
                }
                regs.rip = at;
                regs.rflags =
                    Rflags::from(u64::from(Rflags::DEFAULT) | cf | zf << 6 | sf << 7 | of << 11);
                let Err(error) = iced.step_once() else {
                    // No refused access in this one.
                    break;
                };
                let error = error.to_string();
                if !error.contains("memory") && !error.contains("mem_") {
                    failures += 1;
                    println!("FAIL fault {refuse:?} {name}: iced: {error}");
                    break;
                }
                // Only the first instruction of a case is compared.
                if iced.regs().rip != at {
                    break;
                }
                faulted += 1;
                engine.at_fault = None;
                engine.vm.set_ymm_hi(&ymm_hi);
                let out = engine.run(
                    at,
                    &Registers {
                        gpr,
                        xmm,
                        nzcv,
                        ..Registers::default()
                    },
                );
                let Some((got, shadow)) = engine.at_fault.take() else {
                    failures += 1;
                    println!(
                        "FAIL fault {refuse:?} {name} (round {round}): iced faults, vm {:?}",
                        out.err()
                    );
                    break;
                };
                let memory_same = matches!(refuse, Refuse::StackStores)
                    || engine.vm.bytes(DATA, BUF_LEN) == buffer.as_slice();
                // `Engine::run` starts with the shadow flags clear.
                let got_hi = engine.vm.ymm_hi();
                let same = got.gpr == gpr
                    && got_hi == ymm_hi
                    && got.xmm == xmm
                    && got.nzcv == nzcv
                    && shadow & 0b111 == 1
                    && memory_same;
                if !same {
                    failures += 1;
                    println!("FAIL fault {refuse:?} {name} (round {round})");
                    for i in 0..16 {
                        if got_hi[i] != ymm_hi[i] {
                            println!("  ymm{i} high: {:#x}, was {:#x}", got_hi[i], ymm_hi[i]);
                        }
                        if got.gpr[i] != gpr[i] {
                            println!("  r{i}: {:#x}, was {:#x}", got.gpr[i], gpr[i]);
                        }
                        if got.xmm[i] != xmm[i] {
                            println!("  xmm{i}: {:#x}, was {:#x}", got.xmm[i], xmm[i]);
                        }
                    }
                    println!(
                        "  nzcv {:#010x} was {nzcv:#010x}, shadow {shadow:#x}, memory same: {memory_same}",
                        got.nzcv
                    );
                    break;
                }
            }
        }
        protect(engine, &mut iced, refuse, false)?;
    }
    println!("{faulted} faulting rounds, {failures} cases left state behind");
    Ok(failures)
}
