//! Differential test: each case runs translated in the VM and interpreted by
//! iced from the same random state. Registers, XMM registers, the flags the
//! instruction defines and the data buffer must match. Cases where iced is not
//! an authority, and control flow across units, have written-out results.

use wie_cpu::{CpuEngine, IcedCpu, Rflags, RwxPerms};

use crate::cases::{ALL, CASES, PF_AF};
use crate::engine::{EXIT_ADDRESS, Engine};
use crate::hv::{DATA, GUEST_STACK_TOP, Registers, Vm};

mod faults;
mod scenarios;

const X86_BASE: u64 = 0x40_0000;
const X86_LEN: usize = 0x10_0000;
/// Space for one case.
const SLOT: u64 = 0x80;
// 8 KiB, not 4: a case with a displacement too large for one addressing mode
// reaches past a 4 KiB buffer (`rsi` sits 0x100 in).
const BUF_LEN: usize = 0x2000;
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

    /// A single-precision value, with the cases that tell the comparisons and
    /// `min`/`max` apart: NaN, both zeroes, and values that repeat.
    fn single(&mut self) -> u32 {
        let pick = self.next();
        let sign = (pick as u32) & 0x8000_0000;
        match pick >> 8 & 7 {
            0 => sign | 0x7fc0_0000 | (pick >> 32) as u32 & 0xff,
            1 => sign,
            2 => sign | 1.5_f32.to_bits(),
            _ => {
                sign | ((107 + (pick >> 16) as u32 % 40) << 23) | (pick >> 40) as u32 & 0x007f_ffff
            }
        }
    }

    /// Sixteen bytes of `a`, `b` and the occasional terminator.
    fn text(&mut self) -> u128 {
        (0..16).fold(0, |v, i| {
            let byte = match self.next() % 12 {
                0 => 0,
                n if n < 8 => b'a',
                _ => b'b',
            };
            v | u128::from(byte) << (8 * i)
        })
    }

    /// [`Random::text`] in 16-bit elements, with the occasional `0xffff`.
    fn wide_text(&mut self) -> u128 {
        (0..8).fold(0, |v, i| {
            let unit: u16 = match self.next() % 12 {
                0 => 0,
                1 => 0xffff,
                n if n < 8 => 0x61,
                n if n < 10 => 0x62,
                _ => 0x161,
            };
            v | u128::from(unit) << (16 * i)
        })
    }

    /// A double for what tells the orderings apart: NaN, both zeroes, a value
    /// that repeats, and ordinary ones.
    fn double_or_special(&mut self) -> u64 {
        let pick = self.next();
        let sign = pick & (1 << 63);
        match pick >> 8 & 7 {
            0 => sign | 0x7ff8_0000_0000_0000 | (pick >> 32 & 0xff),
            1 => sign,
            2 => sign | 1.5_f64.to_bits(),
            _ => self.double(),
        }
    }

    /// A finite, non-zero double: no NaN can arise from one operation on two.
    fn double(&mut self) -> u64 {
        let pick = self.next();
        let exponent = 1023 - 40 + pick % 120;
        (pick & (1 << 63)) | (exponent << 52) | (self.next() >> 12)
    }
}

struct Case {
    name: String,
    code: Vec<u8>,
    /// The `NZCV` bits to compare.
    defined: u64,
}

/// `<producer> rax,rcx; jcc +5; mov edx,1` for every producer and every
/// condition except parity.
fn conditional_cases() -> Vec<Case> {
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
            out.push(Case {
                name: format!("{name}; j{cc:x}"),
                code,
                defined: ALL,
            });
        }
    }
    out
}

fn err(e: wie_cpu::CpuError) -> String {
    e.to_string()
}

fn differential(engine: &mut Engine, cases: &[Case]) -> Result<u32, String> {
    let mut iced = IcedCpu::open_x86_64();
    // `fs:`/`gs:` operands are relative to the guest's segment base; point it at
    // the case buffer, which both engines have mapped, so a prefixed case has
    // somewhere real to read and write.
    iced.regs_mut().set_gs_base(DATA);
    iced.mem_map(X86_BASE, X86_LEN, RwxPerms::ALL)
        .map_err(err)?;
    iced.mem_map(DATA, BUF_LEN, RwxPerms::READ_WRITE)
        .map_err(err)?;
    iced.mem_map(GUEST_STACK_TOP - 0x1000, 0x2000, RwxPerms::READ_WRITE)
        .map_err(err)?;

    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let mut failures = 0_u32;
    // A fresh address per case: both sides cache by address.
    for (at, case) in (X86_BASE..).step_by(SLOT as usize).zip(cases) {
        let name = &case.name;
        let mut code = case.code.clone();
        // The `call` case ends in its own `ret`.
        code.push(0xc3);
        assert!(code.len() <= SLOT as usize, "{name} is too long");
        engine.vm.bytes(at, code.len()).copy_from_slice(&code);
        iced.mem_write(at, &code).map_err(err)?;
        // Packed-integer ops name `xmm` too, but their lanes are integers: a
        // double's bit pattern would leave most of the state untested.
        // x87 cases read doubles and integers out of the buffer.
        // A VEX name classifies like its legacy twin: drop the `v`.
        let base = name.strip_prefix('v').unwrap_or(name);
        let floating = (name.contains("xmm") || name.contains("ymm")) && !base.starts_with('p')
            || name.starts_with("fld ");
        // Single-precision inputs: the `ss`/`ps` forms and what converts from
        // them.
        let mnemonic = base.split(' ').next().unwrap_or_default();
        let single = mnemonic.ends_with("ss")
            || mnemonic.ends_with("ps") && mnemonic != "cvtdq2ps"
            || mnemonic.starts_with("cvtps")
            || mnemonic.starts_with("cvttps")
            || mnemonic.starts_with("cvtss");

        for round in 0..ROUNDS {
            let mut gpr = [0_u64; 16];
            gpr.iter_mut().for_each(|r| *r = random.value());
            // Small values make equal operands and carries common.
            if round % 4 == 0 {
                gpr[0] %= 4;
                gpr[1] %= 4;
                gpr[2] %= 4;
            }
            gpr[3] = random.next() % 16;
            gpr[4] = GUEST_STACK_TOP - 8;
            gpr[6] = RSI;
            // The string ops write through `rdi`, and a random one would fault.
            gpr[7] = DATA + 0x800;
            if name.contains("rep") {
                // A random `rcx` would be billions of iterations; `% 9` still
                // covers the empty count.
                gpr[1] = random.next() % 9;
            }
            if name.starts_with("div ") || name.starts_with("idiv ") {
                // `rdx:rax` is the dividend and `rcx` the divisor, and random
                // values make almost every round overflow. One round in eight
                // asks for each fault on purpose; the rest stay in range, which
                // is the shape compiled code actually uses (a sign-extended
                // dividend).
                let signed = name.contains("idiv");
                // 64-bit forms say so in the operand; the 32-bit ones name a
                // 32-bit register or `dword`.
                let wide = name.contains("rcx") || name.contains("qword");
                if wide {
                    let divisor = 1 + random.next() % 1000;
                    gpr[0] = random.next();
                    gpr[1] = match round % 8 {
                        0 => 0,
                        1 => 3,
                        _ => divisor,
                    };
                    gpr[2] = match round % 8 {
                        // A high half at least as large as the divisor: the
                        // quotient cannot fit. `div` only — a signed dividend
                        // of that shape is a genuine 128-bit one, which is the
                        // case the translator leaves to the fallback.
                        1 if !signed => 0x1000,
                        // `INT64_MIN / -1` for `idiv`; `rdx` zero otherwise, or
                        // the sign extension `cqo` produces.
                        2 if signed => {
                            gpr[0] = 0x8000_0000_0000_0000;
                            gpr[1] = u64::MAX;
                            u64::MAX
                        }
                        _ if signed && gpr[0] & 0x8000_0000_0000_0000 != 0 => u64::MAX,
                        _ => 0,
                    };
                } else {
                    gpr[0] = random.next() % 1_000_000;
                    match round % 8 {
                        0 => gpr[1] = 0,
                        1 => {
                            // A high half at least as large as the divisor: the
                            // quotient cannot fit, signed or not.
                            gpr[1] = 3;
                            gpr[2] = 0x1000;
                        }
                        2 if signed => {
                            // `INT32_MIN / -1`: the quotient does not fit.
                            gpr[0] = 0x8000_0000;
                            gpr[2] = 0xffff_ffff;
                            gpr[1] = 0xffff_ffff;
                        }
                        _ => {
                            gpr[1] = 1 + random.next() % 1000;
                            gpr[2] = if signed && gpr[0] & 0x8000_0000 != 0 {
                                u64::from(u32::MAX)
                            } else {
                                0
                            };
                        }
                    }
                }
            }
            // The comparisons and `min`/`max` have to see NaN and zeroes.
            let ordering = [
                "cmpsd", "cmppd", "min", "max", "comisd", "ucomisd", "fm", "fnm", "fld x87",
            ]
            .iter()
            .any(|prefix| base.starts_with(prefix))
                && !single;
            let mut xmm = [0_u128; 16];
            for value in &mut xmm {
                *value = if single {
                    (0..4).fold(0, |v, lane| v | u128::from(random.single()) << (32 * lane))
                } else if ordering {
                    u128::from(random.double_or_special())
                        | u128::from(random.double_or_special()) << 64
                } else {
                    u128::from(random.double()) | u128::from(random.double()) << 64
                };
            }
            // The upper halves of the `ymm`s, which a VEX form reads, preserves
            // or clears: random data, so a form that forgets either shows.
            let mut ymm_hi = [0_u128; 16];
            for value in &mut ymm_hi {
                *value = if single {
                    (0..4).fold(0, |v, lane| v | u128::from(random.single()) << (32 * lane))
                } else if ordering {
                    u128::from(random.double_or_special())
                        | u128::from(random.double_or_special()) << 64
                } else {
                    u128::from(random.double()) | u128::from(random.double()) << 64
                };
            }
            if round % 4 == 0 {
                xmm[1] = xmm[0];
                ymm_hi[1] = ymm_hi[0];
            }
            // The string compares need terminators and repeats to say anything:
            // a three-symbol alphabet makes both common.
            let strings = base.starts_with("pcmpistr");
            // The immediate's low bit picks 16-bit elements.
            let words = [",65", ",67", ",21"].iter().any(|imm| name.ends_with(imm));
            let text = |random: &mut Random| {
                if words {
                    random.wide_text()
                } else {
                    random.text()
                }
            };
            if strings {
                for value in &mut xmm {
                    *value = text(&mut random);
                }
            }
            // A register-count shift takes the low 64 bits of its source as the
            // count for every lane, and a random word is almost always past the
            // lane width; a small span straddles it, so the shift itself and
            // its saturation are both exercised.
            let shift_by_xmm = matches!(
                base.split(' ').next(),
                Some("psllw" | "pslld" | "psllq" | "psrlw" | "psrld" | "psrlq" | "psraw" | "psrad")
            ) && name.ends_with(",xmm1");
            if shift_by_xmm {
                xmm[1] = u128::from(random.next() % 80);
            }
            let mut buffer = vec![0_u8; BUF_LEN];
            for chunk in buffer.as_chunks_mut::<8>().0 {
                let value = if single {
                    u64::from(random.single()) | u64::from(random.single()) << 32
                } else if ordering {
                    random.double_or_special()
                } else if floating {
                    random.double()
                } else {
                    random.value()
                };
                *chunk = value.to_le_bytes();
            }
            if strings {
                for chunk in buffer.as_chunks_mut::<16>().0 {
                    *chunk = text(&mut random).to_le_bytes();
                }
            }
            // A per-lane shift count past the lane width says nothing, so the
            // counts straddle it.
            if ["psllv", "psrlv", "psrav"]
                .iter()
                .any(|p| base.starts_with(p))
            {
                let wide = base.split(' ').next().is_some_and(|m| m.ends_with('q'));
                let count = |random: &mut Random| {
                    (0..4).fold(0_u128, |v, i| {
                        let lane = match (wide, i % 2) {
                            (true, 1) => 0,
                            (true, _) => random.next() % 80,
                            _ => random.next() % 40,
                        };
                        v | u128::from(lane) << (32 * i)
                    })
                };
                for i in 0..3 {
                    xmm[i] = count(&mut random);
                    ymm_hi[i] = count(&mut random);
                }
                for chunk in buffer.as_chunks_mut::<16>().0 {
                    *chunk = count(&mut random).to_le_bytes();
                }
            }
            let flags = random.next();
            let (cf, zf, sf, of) = (flags & 1, flags >> 1 & 1, flags >> 2 & 1, flags >> 3 & 1);
            // Carry is stored inverted.
            let nzcv = sf << 31 | zf << 30 | (cf ^ 1) << 29 | of << 28;

            engine.vm.bytes(DATA, BUF_LEN).copy_from_slice(&buffer);
            engine.vm.write_u64(GUEST_STACK_TOP - 8, EXIT_ADDRESS);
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
            let got_hi = engine.vm.ymm_hi();

            iced.mem_write(DATA, &buffer).map_err(err)?;
            iced.mem_write(GUEST_STACK_TOP - 8, &EXIT_ADDRESS.to_le_bytes())
                .map_err(err)?;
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
            // An earlier `ldmxcsr` case leaves its rounding mode here.
            regs.set_mxcsr(0x1F80);
            regs.rip = at;
            regs.rflags =
                Rflags::from(u64::from(Rflags::DEFAULT) | cf | zf << 6 | sf << 7 | of << 11);
            // iced is the authority on the cases that fault (`div`/`idiv`), so
            // its error is the expectation rather than a failure.
            let mut iced_error = None;
            while iced.regs().rip != EXIT_ADDRESS {
                if let Err(e) = iced.step_once() {
                    iced_error = Some(e.to_string());
                    break;
                }
            }
            if let Some(want) = &iced_error {
                // Only a fault the case set up on purpose may match: any other
                // error from the oracle means the case tests nothing.
                let same = match &out {
                    Err(got) => fault_kind(want) != 0 && fault_kind(got) == fault_kind(want),
                    Ok(_) => false,
                };
                if !same {
                    failures += 1;
                    let got = match &out {
                        Ok(_) => "no fault".to_string(),
                        Err(e) => e.clone(),
                    };
                    println!("FAIL {name} (round {round}): iced {want}, vm {got}");
                    break;
                }
                continue;
            }
            let out = match out {
                Ok(out) => out,
                // One untranslated form must not hide the verdict on the rest.
                Err(e) => {
                    failures += 1;
                    println!("FAIL {name} (round {round}): {e}");
                    break;
                }
            };

            let want = iced.regs();
            let want_gpr: [u64; 16] = std::array::from_fn(|i| want.gpr(i));
            let want_xmm: [u128; 16] = std::array::from_fn(|i| want.xmm_at(i));
            let want_hi: [u128; 16] = std::array::from_fn(|i| want.ymm_hi_at(i));
            let want_nzcv = u64::from(want.flag(Rflags::SF)) << 31
                | u64::from(want.flag(Rflags::ZF)) << 30
                | u64::from(!want.flag(Rflags::CF)) << 29
                | u64::from(want.flag(Rflags::OF)) << 28;
            // `PF`/`AF`/`DF` are not in `NZCV`: they live in the shadow-flags
            // register (bit 0 odd parity, bit 1 `AF`, bit 2 `DF`). Read them out
            // of iced before `mem_read` takes `iced` mutably again.
            let want_shadow = u64::from(!want.flag(Rflags::PF))
                | u64::from(want.flag(Rflags::AF)) << 1
                | u64::from(want.flag(Rflags::DF)) << 2;
            let mut want_buf = vec![0_u8; BUF_LEN];
            iced.mem_read(DATA, &mut want_buf).map_err(err)?;
            let memory_same = engine.vm.bytes(DATA, BUF_LEN) == want_buf.as_slice();
            // A case has to ask for those two flags; only arithmetic forms do,
            // since logic leaves `AF` undefined.
            let got_shadow = if case.defined & PF_AF != 0 {
                engine.shadow_flags()?
            } else {
                want_shadow
            };
            let shadow_same = (got_shadow ^ want_shadow) & 0b111 == 0;
            let flags_same = (out.nzcv ^ want_nzcv) & case.defined == 0 && shadow_same;

            if out.gpr != want_gpr
                || out.xmm != want_xmm
                || got_hi != want_hi
                || !flags_same
                || !memory_same
            {
                failures += 1;
                println!("FAIL {name} (round {round}), flags in {nzcv:#010x}");
                for i in 0..16 {
                    if out.gpr[i] != want_gpr[i] {
                        println!(
                            "  r{i}: vm {:#x} iced {:#x} (in {:#x})",
                            out.gpr[i], want_gpr[i], gpr[i]
                        );
                    }
                    if got_hi[i] != want_hi[i] {
                        println!(
                            "  ymm{i} high: vm {:#x} iced {:#x} (in {:#x})",
                            got_hi[i], want_hi[i], ymm_hi[i]
                        );
                    }
                    if out.xmm[i] != want_xmm[i] {
                        println!(
                            "  xmm{i}: vm {:#x} iced {:#x} (in {:#x})",
                            out.xmm[i], want_xmm[i], xmm[i]
                        );
                    }
                }
                println!(
                    "  nzcv vm {:#010x} iced {want_nzcv:#010x}, shadow vm {got_shadow:#05x} iced {want_shadow:#05x}, memory same: {memory_same}",
                    out.nzcv
                );
                break;
            }
        }
    }
    Ok(failures)
}

/// Which fault a message names, so the two engines can be compared without
/// depending on wording: the three cases `div`/`idiv` can fail on, or `other`.
fn fault_kind(message: &str) -> u8 {
    if message.contains("divide by zero") {
        1
    } else if message.contains("idiv overflow") {
        2
    } else if message.contains("div overflow") {
        3
    } else {
        0
    }
}

/// The XMM hand-off, end to end: load the vector file into the vCPU, read it
/// back through the framework.
///
/// Every round trip runs two stubs (load, then save), so a stub that is missing
/// or lands on another one's slot shows up here instead of as a wrong answer in
/// a case that happens to use the same register.
fn roundtrip_vectors(vm: &mut Vm) -> Result<(), String> {
    let mut xmm = [0_u128; 16];
    for (i, slot) in xmm.iter_mut().enumerate() {
        *slot = ((i as u128) << 96) | 0x0123_4567_89ab_cdef;
    }
    vm.set_xmm(&xmm)?;
    for (i, want) in xmm.iter().enumerate() {
        let index = u32::try_from(i).unwrap_or(0);
        let got = vm.xmm(index)?;
        if got != *want {
            return Err(format!(
                "vector {i}: loaded {want:#034x}, read back {got:#034x}"
            ));
        }
    }
    Ok(())
}

pub(crate) fn run(vm: Vm) -> Result<(), String> {
    let mut cases: Vec<Case> = CASES
        .iter()
        .map(|&(name, code, defined)| Case {
            name: name.to_owned(),
            code: code.to_vec(),
            defined,
        })
        .collect();
    cases.extend(conditional_cases());
    // After the conditional cases, so that the addresses before them are the
    // ones they have always had.
    cases.extend(
        crate::cases_sse::SSE_CASES
            .iter()
            .chain(crate::cases_int::INT_CASES)
            .chain(crate::cases_state::STATE_CASES)
            .chain(crate::cases_vex::VEX_CASES)
            .chain(crate::cases_rare::RARE_CASES)
            .map(|&(name, code, defined)| Case {
                name: name.to_owned(),
                code: code.to_vec(),
                defined,
            }),
    );

    let mut engine = Engine::new(vm, X86_BASE, X86_LEN);
    roundtrip_vectors(&mut engine.vm)?;
    let mut failures = differential(&mut engine, &cases)?;
    println!(
        "{} cases x {ROUNDS} rounds, {failures} failing",
        cases.len()
    );

    failures += faults::run(&mut engine, &cases)?;

    // Behind the differential cases.
    let free = X86_BASE + cases.len() as u64 * SLOT;
    failures += scenarios::run(&mut engine, free)?;
    if failures == 0 {
        Ok(())
    } else {
        Err("differences found".into())
    }
}
