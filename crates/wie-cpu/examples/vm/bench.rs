//! Time one `micro-exes/rosetta_bench` kernel, with the data setup of its
//! `main.c` and the same two passes, so the results must match Rosetta's.

use std::time::Instant;

use wie_cpu::a64::{EXIT_DONE, translate};

use crate::hv::{DATA, GUEST_STACK_TOP, Registers, Vm};

const X86_BASE: u64 = 0x40_0000;
const SIB_A: u64 = DATA;
const SIB_B: u64 = DATA + 4096 * 8;

pub(crate) fn run(vm: &mut Vm, text: &str, kernel: &str, offset: &str) -> Result<(), String> {
    let code = std::fs::read(text).map_err(|e| format!("{text}: {e}"))?;
    let offset = u64::from_str_radix(offset, 16).map_err(|e| format!("{offset}: {e}"))?;
    // Windows x64 argument registers: rcx, rdx, r8.
    let args: [u64; 3] = match kernel {
        "alu" => [50_000_000, 0, 0],
        "sib" => [SIB_A, SIB_B, 6000],
        "fib" => [36, 0, 0],
        _ => return Err(format!("no setup for kernel {kernel}")),
    };
    for i in 0..4096_u64 {
        vm.write_u64(SIB_A + i * 8, i);
        vm.write_u64(SIB_B + i * 8, i ^ 0x5a5a);
    }

    let started = Instant::now();
    let translation = translate(&code, X86_BASE, X86_BASE + offset).map_err(|e| e.to_string())?;
    let translate_us = started.elapsed().as_secs_f64() * 1e6;
    vm.load_code(&translation.code)?;
    eprintln!(
        "{kernel}: {} guest instructions -> {} host, translated in {translate_us:.0} us",
        translation.instructions,
        translation.code.len()
    );

    for pass in 0..2 {
        let mut gpr = [0_u64; 16];
        (gpr[1], gpr[2], gpr[8]) = (args[0], args[1], args[2]);
        gpr[4] = GUEST_STACK_TOP - 40;
        vm.write_u64(gpr[4], 0);
        let started = Instant::now();
        let (exit, out) = vm.run(&Registers { gpr, nzcv: 0 })?;
        let ms = started.elapsed().as_secs_f64() * 1e3;
        if exit != EXIT_DONE {
            return Err(format!("exit {exit}"));
        }
        println!("{kernel} pass{pass} {ms:.2} {}", out.gpr[0]);
    }
    Ok(())
}
