//! `mul`/`imul`/`div`/`idiv` with their results checked against the interpreter
//! over many operand vectors.
//!
//! Why this file exists: the JIT's 64-bit `div`/`idiv` helper once returned
//! `remainder | quotient` in both RAX and RDX (a `(r << 64) | q` packed into a
//! `u64`). Nothing noticed, because the existing agreement tests use a handful
//! of fixed operands and every operand pair they tried had a zero remainder.
//! DOOM Retro's clock (`SDL_GetTicks64`: `cqo; idiv qword [freq]`) has a
//! non-zero remainder on almost every call, so the game's timer returned
//! garbage and its splash never ended — on the JIT only.
//!
//! So these tests do three things the old ones did not:
//! 1. they sweep operands, with remainders that are zero and non-zero, values
//!    near every width boundary, and a seeded pseudo-random spread;
//! 2. they check **both** halves of the result (RAX and RDX), never just one;
//! 3. they compare against the interpreter on the *compiled* block
//!    (`precompile_at`), so a difference is the JIT lowering and nothing else.
//!
//! `#DE` cases (zero divisor, quotient overflow) are skipped on purpose: the
//! interpreter faults and the JIT forces a benign zero, a documented
//! difference (`lower_div`).

use super::harness::{BACKENDS, Engine, alloc_code, open};
use crate::{CpuEngine, ThreadContext};

/// RAX, RCX, RDX, the 8 bytes at `[rsi]`.
#[derive(Clone, Copy, Debug)]
struct Operands {
    rax: u64,
    rcx: u64,
    rdx: u64,
    mem: u64,
}

/// What an instruction left behind that is architecturally defined.
#[derive(PartialEq, Eq, Debug)]
struct Outcome {
    rax: u64,
    rdx: u64,
    rcx: u64,
    mem: u64,
    /// `CF` for `mul`/`imul`; `None` for `div`/`idiv`, whose flags are undefined.
    cf: Option<bool>,
}

/// How the JIT ran the block: whether it was compiled, and how many
/// instructions still went through the interpreter.
#[derive(Debug, Clone, Copy)]
struct JitRun {
    compiled: bool,
    iced_insns: u64,
}

/// Run `body` once on each backend, the JIT block compiled ahead of the run
/// (`precompile_at`). Returns the outcomes and how the JIT ran its block.
fn run_traced(body: &[u8], ops: Operands, flags_defined: bool) -> ([Outcome; 2], JitRun) {
    let mut traced = JitRun {
        compiled: false,
        iced_insns: 0,
    };
    let outcomes = BACKENDS.map(|backend| {
        let mut engine = open(backend);
        // `body; dec r15; jnz body; ud2`. The conditional branch ends the block,
        // which is what lets the JIT compile it: a block that runs into `ud2`
        // is rejected whole and falls back to the interpreter. `r15` is 1, so
        // the body runs exactly once.
        let mut code = body.to_vec();
        code.extend_from_slice(&[0x49, 0xff, 0xcf, 0x0f, 0x85]);
        let back = -(i32::try_from(code.len() + 4).expect("small"));
        code.extend_from_slice(&back.to_le_bytes());
        let end = code.len() as u64;
        code.extend_from_slice(&[0x0f, 0x0b]);
        let at = alloc_code(engine.cpu(), &code);
        let data = at + 0x800;
        let stack = at + 0xf00;
        engine
            .cpu()
            .mem_write(data, &ops.mem.to_le_bytes())
            .expect("data");
        let mut context = ThreadContext::new();
        context.rip = at;
        context.gpr[0] = ops.rax;
        context.gpr[1] = ops.rcx;
        context.gpr[2] = ops.rdx;
        context.gpr[4] = stack;
        context.gpr[6] = data;
        context.gpr[15] = 1;
        engine.set_state(&context);
        if let Engine::Jit(cpu) = &mut engine {
            cpu.precompile_at(at);
        }
        engine
            .cpu()
            .run_until_stop(at, at + end, 0, 0, 0, 0)
            .expect("run");
        if let Engine::Jit(cpu) = &engine {
            traced = JitRun {
                compiled: cpu.has_ready_at(at),
                iced_insns: cpu.stats().exec.iced_insns,
            };
        }
        let after = engine.cpu().snapshot_thread_context();
        let mut mem = [0_u8; 8];
        engine.cpu().mem_read(data, &mut mem).expect("read");
        Outcome {
            rax: after.gpr[0],
            rdx: after.gpr[2],
            rcx: after.gpr[1],
            mem: u64::from_le_bytes(mem),
            cf: flags_defined.then_some(u64::from(after.rflags) & 1 == 1),
        }
    });
    (outcomes, traced)
}

fn run(body: &[u8], ops: Operands, flags_defined: bool) -> [Outcome; 2] {
    run_traced(body, ops, flags_defined).0
}

/// Compare the engines on `body`. `compiled` is whether the JIT is expected to
/// lower this form: when it is, the block must really be compiled and run
/// natively, because an agreement test that quietly ran both sides on the
/// interpreter would pass while proving nothing (it did, the first time).
fn agree_lowered(name: &str, body: &[u8], ops: Operands, flags_defined: bool, compiled: bool) {
    let ([iced, jit], traced) = run_traced(body, ops, flags_defined);
    assert_eq!(iced, jit, "{name} with {ops:x?}");
    if compiled {
        assert!(traced.compiled, "{name}: the JIT block must be compiled");
        assert_eq!(
            traced.iced_insns, 0,
            "{name}: the instruction must be lowered, not interpreted"
        );
    }
}

fn agree(name: &str, body: &[u8], ops: Operands, flags_defined: bool) {
    agree_lowered(name, body, ops, flags_defined, false);
}

/// Deterministic xorshift64*, so a failure names a reproducible operand.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    /// A value of a random magnitude, so small, medium and full-width cases mix.
    fn any(&mut self) -> u64 {
        let v = self.next();
        v >> (self.next() % 64)
    }
}

/// Boundary values every width cares about.
const EDGES: [u64; 14] = [
    0,
    1,
    2,
    3,
    7,
    0xff,
    0x1_0000,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_ffff,
    0x7fff_ffff_ffff_ffff,
    0x8000_0000_0000_0000,
    0xffff_ffff_ffff_ffff,
    10_000_000, // SDL's QueryPerformanceFrequency
];

fn vectors() -> Vec<Operands> {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut all = Vec::new();
    for &a in &EDGES {
        for &c in &EDGES {
            all.push(Operands {
                rax: a,
                rcx: c,
                rdx: 0,
                mem: c,
            });
            all.push(Operands {
                rax: a,
                rcx: c,
                rdx: u64::MAX,
                mem: c,
            });
        }
    }
    for _ in 0..120 {
        let (a, c, d) = (rng.any(), rng.any(), rng.any());
        all.push(Operands {
            rax: a,
            rcx: c,
            rdx: d,
            mem: c,
        });
    }
    all
}

/// The exact shape `SDL_GetTicks64` runs: `(now - start) * 1000 / freq`.
#[test]
fn idiv_of_a_clock_delta_by_the_counter_frequency() {
    // `imul rax,rax,1000; cqo; idiv qword [rsi]`
    let body = [
        0x48, 0x69, 0xc0, 0xe8, 0x03, 0x00, 0x00, 0x48, 0x99, 0x48, 0xf7, 0x3e,
    ];
    for delta in [
        1_u64,
        999,
        1_234_567,
        268_435_456,
        26_803_000,
        3_829_810_228_33,
    ] {
        agree(
            "clock delta",
            &body,
            Operands {
                rax: delta,
                rcx: 0,
                rdx: 0,
                mem: 10_000_000,
            },
            false,
        );
    }
}

#[test]
fn div_and_idiv_64_bit_register_operand() {
    for ops in vectors() {
        if ops.rcx == 0 {
            continue;
        }
        // `div rcx`: needs rdx < rcx or the quotient overflows (#DE).
        let unsigned = Operands {
            rdx: ops.rdx % ops.rcx,
            ..ops
        };
        agree("div rcx", &[0x48, 0xf7, 0xf1], unsigned, false);
        // `idiv rcx` on a sign-extended rax (the `cqo; idiv` shape): always fits
        // except INT_MIN / -1.
        if ops.rcx == u64::MAX {
            continue;
        }
        let signed = Operands {
            rdx: ((ops.rax as i64) >> 63) as u64,
            ..ops
        };
        agree("idiv rcx", &[0x48, 0xf7, 0xf9], signed, false);
    }
}

#[test]
fn div_and_idiv_64_bit_memory_operand() {
    for ops in vectors() {
        if ops.mem == 0 {
            continue;
        }
        let unsigned = Operands {
            rdx: ops.rdx % ops.mem,
            ..ops
        };
        agree("div qword [rsi]", &[0x48, 0xf7, 0x36], unsigned, false);
        if ops.mem == u64::MAX {
            continue;
        }
        let signed = Operands {
            rdx: ((ops.rax as i64) >> 63) as u64,
            ..ops
        };
        agree("idiv qword [rsi]", &[0x48, 0xf7, 0x3e], signed, false);
    }
}

#[test]
fn div_and_idiv_32_bit() {
    for ops in vectors() {
        let divisor = ops.rcx & 0xffff_ffff;
        if divisor == 0 {
            continue;
        }
        // `div ecx`: edx < ecx.
        let unsigned = Operands {
            rdx: (ops.rdx & 0xffff_ffff) % divisor,
            ..ops
        };
        agree("div ecx", &[0xf7, 0xf1], unsigned, false);
        if divisor == 0xffff_ffff {
            continue;
        }
        let signed = Operands {
            rdx: u64::from(((ops.rax as u32 as i32) >> 31) as u32),
            ..ops
        };
        agree("idiv ecx", &[0xf7, 0xf9], signed, false);
    }
}

#[test]
fn mul_and_imul_one_operand() {
    for ops in vectors() {
        agree("mul rcx", &[0x48, 0xf7, 0xe1], ops, true);
        agree("imul rcx", &[0x48, 0xf7, 0xe9], ops, true);
        agree("mul ecx", &[0xf7, 0xe1], ops, true);
        agree("imul ecx", &[0xf7, 0xe9], ops, true);
        agree("imul dword [rsi]", &[0xf7, 0x2e], ops, true);
        agree("mul qword [rsi]", &[0x48, 0xf7, 0x26], ops, true);
    }
}

/// The result of a division must satisfy `q * d + r == n` and `|r| < |d|`
/// regardless of what the interpreter says, so the test cannot pass merely
/// because two engines share a mistake.
#[test]
fn jit_division_satisfies_the_division_identity() {
    let mut rng = Rng(0x1234_5678_9abc_def1);
    for _ in 0..200 {
        let n = rng.any();
        let d = rng.any() | 1;
        let ops = Operands {
            rax: n,
            rcx: d,
            rdx: 0,
            mem: d,
        };
        let [_, jit] = run(&[0x48, 0xf7, 0xf1], ops, false); // div rcx
        assert_eq!(jit.rax, n / d, "quotient of {n:#x} / {d:#x}");
        assert_eq!(jit.rdx, n % d, "remainder of {n:#x} / {d:#x}");
        let sn = n as i64;
        let sd = (d as i64).max(2);
        let ops = Operands {
            rax: n,
            rcx: sd as u64,
            rdx: ((sn) >> 63) as u64,
            mem: 0,
        };
        let [_, jit] = run(&[0x48, 0xf7, 0xf9], ops, false); // idiv rcx
        assert_eq!(jit.rax as i64, sn / sd, "signed quotient of {sn} / {sd}");
        assert_eq!(jit.rdx as i64, sn % sd, "signed remainder of {sn} / {sd}");
    }
}

/// Which forms the JIT lowers today. Printed by `--nocapture`; the assertion
/// below keeps the forms this file relies on from silently dropping out.
#[test]
fn the_forms_under_test_are_actually_compiled() {
    let ops = Operands {
        rax: 123_456_789,
        rcx: 1000,
        rdx: 0,
        mem: 1000,
    };
    for (name, body) in [
        ("div ecx", &[0xf7_u8, 0xf1][..]),
        ("idiv ecx", &[0xf7, 0xf9][..]),
        ("div qword [rsi]", &[0x48, 0xf7, 0x36][..]),
        ("idiv qword [rsi]", &[0x48, 0xf7, 0x3e][..]),
        ("imul ecx", &[0xf7, 0xe9][..]),
        ("imul dword [rsi]", &[0xf7, 0x2e][..]),
    ] {
        let (_, traced) = run_traced(body, ops, false);
        assert!(traced.compiled, "{name}: not compiled ({traced:?})");
        assert_eq!(traced.iced_insns, 0, "{name}: interpreted ({traced:?})");
    }
}
