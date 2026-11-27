//! Time one `micro-exes/rosetta_bench` kernel, with the data setup of its
//! `main.c` and the same two passes, so the results must match Rosetta's.

use std::time::Instant;

use crate::engine::{EXIT_ADDRESS, Engine};
use crate::hv::{DATA, GUEST_STACK_TOP, Registers, Vm};

/// Where `scripts/vm.sh` links the kernels.
const IMAGE: u64 = 0x40_0000;
const SIB_A: u64 = DATA;
const SIB_B: u64 = SIB_A + 4096 * 8;
const TABLE: u64 = SIB_B + 4096 * 8;
const SRC: u64 = TABLE + 4 * 8;
const PAL: u64 = SRC + 65536;
const DST: u64 = PAL + 256 * 4;
const NEXT: u64 = DATA + (16 << 20);
const NODES: u32 = 8 << 20;

fn setup(vm: &mut Vm, symbol: &dyn Fn(&str) -> Result<u64, String>) -> Result<(), String> {
    for i in 0..4096_u64 {
        vm.write_u64(SIB_A + i * 8, i);
        vm.write_u64(SIB_B + i * 8, i ^ 0x5a5a);
    }
    for (i, name) in (0_u64..).zip(["f0", "f1", "f2", "f3"]) {
        vm.write_u64(TABLE + i * 8, symbol(name)?);
    }
    for (i, byte) in vm.bytes(SRC, 65536).iter_mut().enumerate() {
        *byte = (i * 31) as u8;
    }
    for (i, word) in (0_u32..).zip(vm.bytes(PAL, 1024).as_chunks_mut::<4>().0) {
        *word = (i * 0x0001_0203).to_le_bytes();
    }
    let mut next: Vec<u32> = (0..NODES).collect();
    let mut x = 12345_u64;
    for i in (1..NODES).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        next.swap(i as usize, (x % u64::from(i)) as usize);
    }
    let words = vm.bytes(NEXT, NODES as usize * 4).as_chunks_mut::<4>().0;
    for (word, value) in words.iter_mut().zip(next) {
        *word = value.to_le_bytes();
    }
    Ok(())
}

pub(crate) fn run(mut vm: Vm, image: &str, symbols: &str, kernel: &str) -> Result<(), String> {
    let code = std::fs::read(image).map_err(|e| format!("{image}: {e}"))?;
    let symbols = std::fs::read_to_string(symbols).map_err(|e| format!("{symbols}: {e}"))?;
    // `nm` lines: address, kind, name.
    let symbol = |wanted: &str| -> Result<u64, String> {
        symbols
            .lines()
            .find_map(|line| {
                let mut parts = line.split_whitespace();
                let address = parts.next()?;
                (parts.nth(1)? == wanted).then(|| u64::from_str_radix(address, 16).ok())?
            })
            .ok_or_else(|| format!("no symbol {wanted}"))
    };
    // Windows x64 arguments: rcx, rdx, r8, r9; xmm1, xmm2 for doubles.
    let (args, doubles): ([u64; 4], [f64; 2]) = match kernel {
        "alu" => ([50_000_000, 0, 0, 0], [0.0; 2]),
        "sib" => ([SIB_A, SIB_B, 6000, 0], [0.0; 2]),
        "fib" => ([36, 0, 0, 0], [0.0; 2]),
        "indirect" => ([TABLE, 30_000_000, 0, 0], [0.0; 2]),
        "branch" => ([50_000_000, 0, 0, 0], [0.0; 2]),
        "fp" => ([30_000_000, 0, 0, 0], [0.999_999, 0.5]),
        "bytes" => ([SRC, PAL, DST, 1500], [0.0; 2]),
        "chase" => ([NEXT, 3_000_000, 0, 0], [0.0; 2]),
        _ => return Err(format!("no setup for kernel {kernel}")),
    };
    vm.bytes(IMAGE, code.len()).copy_from_slice(&code);
    setup(&mut vm, &symbol)?;
    let entry = symbol(&format!("k_{kernel}"))?;
    let mut engine = Engine::new(vm, IMAGE, code.len());

    for pass in 0..2 {
        let mut regs = Registers::default();
        (regs.gpr[1], regs.gpr[2], regs.gpr[8], regs.gpr[9]) = (args[0], args[1], args[2], args[3]);
        regs.xmm[1] = u128::from(doubles[0].to_bits());
        regs.xmm[2] = u128::from(doubles[1].to_bits());
        regs.gpr[4] = GUEST_STACK_TOP - 40;
        engine.vm.write_u64(regs.gpr[4], EXIT_ADDRESS);
        // The first pass includes translation, as under Rosetta.
        let started = Instant::now();
        let out = engine.run(entry, &regs)?;
        let ms = started.elapsed().as_secs_f64() * 1e3;
        println!("{kernel} pass{pass} {ms:.2} {}", out.gpr[0]);
    }
    eprintln!(
        "{kernel}: {} units, {} host instructions, {} lookup misses",
        engine.units,
        engine.host_words(),
        engine.lookups
    );
    Ok(())
}
