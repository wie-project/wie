//! Which instructions of real binaries the translator would hand to the
//! interpreter: every instruction of every `.text` section, asked one at a
//! time. A static count, so it weighs a form by how often it was compiled, not
//! by how often it runs; `WIE_VM_STATS=1` is the dynamic one.

use std::collections::HashMap;

use iced_x86::{Decoder, DecoderOptions, FlowControl, Instruction, Mnemonic};
use wie_cpu::a64::{EXIT_UNSUPPORTED, translate, trap};
use wie_cpu::{CpuEngine, IcedCpu, RwxPerms};

use crate::pe::Pe;

/// Whether the translator takes `instr`, whose bytes are `bytes`.
fn takes(instr: &Instruction, bytes: &[u8]) -> bool {
    let mut code = bytes.to_vec();
    code.push(0xc3);
    // The shadow-stack top never matters here: nothing runs, and a `ret` takes
    // the lookup either way.
    translate(&code, instr.ip(), instr.ip(), 0, 0, 0, &|_| None)
        .is_ok_and(|unit| !unit.code.contains(&trap(EXIT_UNSUPPORTED)))
}

/// Whether the interpreter executes `instr` at all. One it does not is not a
/// fallback: the guest cannot run it on any backend.
fn interpreted(instr: &Instruction, bytes: &[u8]) -> Result<bool, String> {
    // Every register points at the middle of mapped scratch memory, so that a
    // memory operand works and the error, if any, is about the instruction.
    const DATA: u64 = 0x2000_0000;
    let mut cpu = IcedCpu::open_x86_64();
    let page = instr.ip() & !0xfff;
    cpu.mem_map(page, 0x2000, RwxPerms::ALL)
        .map_err(|e| e.to_string())?;
    cpu.mem_map(DATA, 0x2_0000, RwxPerms::READ_WRITE)
        .map_err(|e| e.to_string())?;
    cpu.mem_write(instr.ip(), bytes)
        .map_err(|e| e.to_string())?;
    let regs = cpu.regs_mut();
    for i in 0..16 {
        regs.set_gpr_public(i, DATA + 0x1_0000);
    }
    // A count and a divisor that neither loop for long nor fault.
    regs.set_gpr_public(1, 3);
    regs.set_gpr_public(2, 0);
    regs.rip = instr.ip();
    Ok(match cpu.step_once() {
        Ok(()) => true,
        Err(e) => {
            let e = e.to_string();
            ["invalid memory", "mem_", "divide", "overflow"]
                .iter()
                .any(|fault| e.contains(fault))
        }
    })
}

pub(crate) fn run(paths: &[String]) -> Result<(), String> {
    let mut refused: HashMap<String, (u64, String)> = HashMap::new();
    // Per form: whether the interpreter runs it. Asked once.
    let mut known: HashMap<String, bool> = HashMap::new();
    let mut absent: HashMap<String, u64> = HashMap::new();
    let (mut total, mut missed) = (0_u64, 0_u64);
    for path in paths {
        let file = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
        let pe = Pe::parse(&file).map_err(|e| format!("{path}: {e}"))?;
        for section in pe.sections.iter().filter(|s| s.name.starts_with(".text")) {
            let (from, len) = section.raw;
            let Some(data) = file.get(from..from + len) else {
                continue;
            };
            let mut decoder = Decoder::with_ip(64, data, section.va, DecoderOptions::NONE);
            while decoder.can_decode() {
                let at = decoder.position();
                let instr = decoder.decode();
                // Padding, data in the code section, and what cannot run in
                // user mode.
                if instr.is_invalid()
                    || matches!(
                        instr.mnemonic(),
                        Mnemonic::Int3 | Mnemonic::In | Mnemonic::Out | Mnemonic::Hlt
                    )
                    || matches!(instr.flow_control(), FlowControl::Interrupt)
                    || instr.is_privileged()
                {
                    continue;
                }
                total += 1;
                let bytes = &data[at..decoder.position()];
                if takes(&instr, bytes) {
                    continue;
                }
                let code = format!("{:?}", instr.code());
                let runs = match known.get(&code) {
                    Some(&runs) => runs,
                    None => {
                        let runs = interpreted(&instr, bytes)?;
                        known.insert(code.clone(), runs);
                        runs
                    }
                };
                if runs {
                    missed += 1;
                    let entry = refused.entry(code).or_insert_with(|| {
                        (
                            0,
                            bytes
                                .iter()
                                .map(|b| format!("{b:02x}"))
                                .collect::<Vec<_>>()
                                .join(" "),
                        )
                    });
                    entry.0 += 1;
                } else {
                    *absent.entry(code).or_insert(0) += 1;
                }
            }
        }
    }
    let mut list: Vec<_> = refused.into_iter().collect();
    list.sort_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| a.0.cmp(&b.0)));
    println!(
        "{missed} of {total} instructions fall back ({:.3} %), {} forms; {} more in {} forms run on no backend",
        100.0 * missed as f64 / total.max(1) as f64,
        list.len(),
        absent.values().sum::<u64>(),
        absent.len()
    );
    for (code, (count, example)) in &list {
        println!("{count:7}  {code:28} {example}");
    }
    // x87 forms nothing runs: not fallbacks, but the next guests to crash.
    let mut x87: Vec<_> = absent.iter().filter(|(c, _)| c.starts_with('F')).collect();
    x87.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    if !x87.is_empty() {
        let list: Vec<String> = x87.iter().map(|(c, n)| format!("{c}={n}")).collect();
        println!("x87 on no backend: {}", list.join(" "));
    }
    Ok(())
}
