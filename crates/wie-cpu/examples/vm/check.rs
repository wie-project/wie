//! Differential test: each case runs translated in the VM and interpreted by
//! iced from the same random state. Registers, CF ZF SF OF and the data
//! buffer must match.

use wie_cpu::a64::{EXIT_DONE, translate};
use wie_cpu::{CpuEngine, IcedCpu, Rflags, RwxPerms};

use crate::cases::CASES;
use crate::hv::{DATA, GUEST_STACK_TOP, Registers, Vm};

const X86_BASE: u64 = 0x40_0000;
const SENTINEL: u64 = 0x1234_5000;
const BUF_LEN: usize = 0x1000;
/// `rsi` points here, inside the buffer, so negative displacements stay in it.
const RSI: u64 = DATA + 0x100;
const ROUNDS: u32 = 300;
const EDGES: [u64; 8] = [
    0,
    1,
    u64::MAX,
    i64::MAX as u64,
    i64::MIN as u64,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_ffff,
];

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn value(&mut self) -> u64 {
        let pick = self.next();
        if pick.is_multiple_of(3) {
            EDGES[(pick >> 8) as usize % EDGES.len()]
        } else {
            self.next()
        }
    }
}

/// `<producer> rax,rcx; jcc +5; mov edx,1` for every producer and every
/// condition except parity.
fn conditional_cases() -> Vec<(String, Vec<u8>)> {
    let producers: [(&str, &[u8]); 6] = [
        ("cmp", &[0x48, 0x39, 0xc8]),
        ("sub", &[0x48, 0x29, 0xc8]),
        ("add", &[0x48, 0x01, 0xc8]),
        ("and", &[0x48, 0x21, 0xc8]),
        ("xor", &[0x48, 0x31, 0xc8]),
        ("add32", &[0x01, 0xc8]),
    ];
    let mut out = Vec::new();
    for (name, bytes) in producers {
        for cc in (0..16_u8).filter(|cc| !matches!(cc, 0xa | 0xb)) {
            let mut code = bytes.to_vec();
            code.extend([0x70 + cc, 0x05, 0xba, 0x01, 0x00, 0x00, 0x00]);
            out.push((format!("{name}; j{cc:x}"), code));
        }
    }
    out
}

pub(crate) fn run(vm: &mut Vm) -> Result<(), String> {
    let mut all: Vec<(String, Vec<u8>)> = CASES
        .iter()
        .map(|&(name, bytes)| (name.to_owned(), bytes.to_vec()))
        .collect();
    all.extend(conditional_cases());

    let mut iced = IcedCpu::open_x86_64();
    let err = |e: wie_cpu::CpuError| e.to_string();
    iced.mem_map(X86_BASE, 0x1_0000, RwxPerms::ALL)
        .map_err(err)?;
    iced.mem_map(DATA, BUF_LEN, RwxPerms::READ_WRITE)
        .map_err(err)?;
    iced.mem_map(GUEST_STACK_TOP - 0x1000, 0x2000, RwxPerms::READ_WRITE)
        .map_err(err)?;

    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let mut failures = 0_u32;
    // A fresh address per case: iced keeps decoded instructions by address.
    for (at, (name, bytes)) in (X86_BASE..).step_by(0x40).zip(&all) {
        let mut code = bytes.clone();
        // The `call` case ends in its own `ret`.
        code.push(0xc3);
        let translation = translate(&code, at, at).map_err(|e| format!("{name}: {e}"))?;
        vm.load_code(&translation.code)?;
        iced.mem_write(at, &code).map_err(err)?;

        for round in 0..ROUNDS {
            let mut gpr = [0_u64; 16];
            gpr.iter_mut().for_each(|r| *r = random.value());
            // Small values make equal operands and carries common.
            if round % 4 == 0 {
                gpr[0] %= 4;
                gpr[1] %= 4;
            }
            gpr[3] = random.next() % 16;
            gpr[4] = GUEST_STACK_TOP - 8;
            gpr[6] = RSI;
            let mut buffer = vec![0_u8; BUF_LEN];
            for chunk in buffer.as_chunks_mut::<8>().0 {
                *chunk = random.value().to_le_bytes();
            }
            let flags = random.next();
            let (cf, zf, sf, of) = (flags & 1, flags >> 1 & 1, flags >> 2 & 1, flags >> 3 & 1);

            vm.bytes(DATA, BUF_LEN).copy_from_slice(&buffer);
            vm.write_u64(GUEST_STACK_TOP - 8, SENTINEL);
            // Carry is stored inverted.
            let nzcv = sf << 31 | zf << 30 | (cf ^ 1) << 29 | of << 28;
            let (exit, out) = vm
                .run(&Registers { gpr, nzcv })
                .map_err(|e| format!("{name}: {e}"))?;
            if exit != EXIT_DONE {
                return Err(format!("{name}: exit {exit}"));
            }

            iced.mem_write(DATA, &buffer).map_err(err)?;
            iced.mem_write(GUEST_STACK_TOP - 8, &SENTINEL.to_le_bytes())
                .map_err(err)?;
            let regs = iced.regs_mut();
            for (i, &value) in gpr.iter().enumerate() {
                regs.set_gpr_public(i, value);
            }
            regs.rip = at;
            regs.rflags =
                Rflags::from(u64::from(Rflags::DEFAULT) | cf | zf << 6 | sf << 7 | of << 11);
            while iced.regs().rip != SENTINEL {
                iced.step_once().map_err(|e| format!("{name}: iced: {e}"))?;
            }

            let want = iced.regs();
            let want_gpr: [u64; 16] = std::array::from_fn(|i| want.gpr(i));
            let want_nzcv = u64::from(want.flag(Rflags::SF)) << 31
                | u64::from(want.flag(Rflags::ZF)) << 30
                | u64::from(!want.flag(Rflags::CF)) << 29
                | u64::from(want.flag(Rflags::OF)) << 28;
            let mut want_buf = vec![0_u8; BUF_LEN];
            iced.mem_read(DATA, &mut want_buf).map_err(err)?;
            let memory_same = vm.bytes(DATA, BUF_LEN) == want_buf.as_slice();

            if out.gpr != want_gpr || out.nzcv != want_nzcv || !memory_same {
                failures += 1;
                println!("FAIL {name} (round {round}), flags in {nzcv:#010x}");
                for i in 0..16 {
                    if out.gpr[i] != want_gpr[i] {
                        println!(
                            "  r{i}: vm {:#x} iced {:#x} (in {:#x})",
                            out.gpr[i], want_gpr[i], gpr[i]
                        );
                    }
                }
                println!(
                    "  nzcv vm {:#010x} iced {want_nzcv:#010x}, memory same: {memory_same}",
                    out.nzcv
                );
                break;
            }
        }
    }
    println!("{} cases x {ROUNDS} rounds, {failures} failing", all.len());
    if failures == 0 {
        Ok(())
    } else {
        Err("differences found".into())
    }
}
