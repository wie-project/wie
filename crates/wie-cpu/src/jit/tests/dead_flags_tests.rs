//! Dead-flag elimination against the interpreter, over random instruction mixes.
//!
//! The JIT drops a flag writer when a later instruction of the same block
//! overwrites every arithmetic flag before anything reads it
//! (`insn::flags_dead_after_table`). That is only sound if "nothing reads it" and
//! "overwrites every flag" are exactly right, including for the instructions that
//! *preserve* flags they call undefined (`imul`, shifts, `inc`/`dec`), which must
//! stay transparent: the interpreter keeps the previous writer's value and so
//! must the JIT.
//!
//! So this file does not hand-pick a case. It builds a few hundred random
//! straight-line blocks out of flag writers, partial writers and flag readers,
//! ends each with `pushfq; pop r10` (a reader of every flag, which makes the
//! last writer live and everything before it a candidate for elimination), runs
//! the same block on the interpreter and on the compiled JIT, and compares every
//! register — including `r10`, the architectural flags the block ended with.
//!
//! Registers only, no memory operands, so no fault can mask a disagreement.
//! The seed is fixed: a failure names the exact sequence.

use super::harness::{BACKENDS, Engine, alloc_code, open};
use crate::{CpuEngine, ThreadContext};

/// `(name, bytes)`. Operands are fixed registers so the encodings are exact.
const WRITERS: &[(&str, &[u8])] = &[
    ("add eax,ecx", &[0x01, 0xc8]),
    ("sub edx,eax", &[0x29, 0xc2]),
    ("and eax,edx", &[0x21, 0xd0]),
    ("or ecx,edx", &[0x09, 0xd1]),
    ("xor eax,ecx", &[0x31, 0xc8]),
    ("cmp eax,ecx", &[0x39, 0xc8]),
    ("test edx,ecx", &[0x85, 0xca]),
    ("add rax,rcx", &[0x48, 0x01, 0xc8]),
    ("sub rcx,rdx", &[0x48, 0x29, 0xd1]),
    ("neg eax", &[0xf7, 0xd8]),
    ("add r8d,1", &[0x41, 0x83, 0xc0, 0x01]),
    ("sub r8d,1", &[0x41, 0x83, 0xe8, 0x01]),
];

/// Writers that define only some flags, or leave the rest as they were.
const PARTIAL: &[(&str, &[u8])] = &[
    ("shr eax,3", &[0xc1, 0xe8, 0x03]),
    ("shl ecx,5", &[0xc1, 0xe1, 0x05]),
    ("sar edx,2", &[0xc1, 0xfa, 0x02]),
    ("shr rcx,16", &[0x48, 0xc1, 0xe9, 0x10]),
    ("imul eax,ecx", &[0x0f, 0xaf, 0xc1]),
    ("imul rdx,rcx", &[0x48, 0x0f, 0xaf, 0xd1]),
    ("inc edx", &[0xff, 0xc2]),
    ("dec ecx", &[0xff, 0xc9]),
    ("rol eax,1", &[0xd1, 0xc0]),
];

/// Instructions that read flags, or touch none.
const READERS: &[(&str, &[u8])] = &[
    ("adc eax,0", &[0x83, 0xd0, 0x00]),
    ("sbb edx,0", &[0x83, 0xda, 0x00]),
    ("cmovz eax,ecx", &[0x0f, 0x44, 0xc1]),
    ("cmovb edx,ecx", &[0x0f, 0x42, 0xd1]),
    ("cmovl ecx,eax", &[0x0f, 0x4c, 0xc8]),
    ("setz r9b", &[0x41, 0x0f, 0x94, 0xc1]),
    ("setp r9b", &[0x41, 0x0f, 0x9a, 0xc1]),
    ("seto r9b", &[0x41, 0x0f, 0x90, 0xc1]),
];

const NEUTRAL: &[(&str, &[u8])] = &[
    ("mov ecx,edx", &[0x89, 0xd1]),
    ("lea eax,[rax+rcx*2]", &[0x8d, 0x04, 0x48]),
    ("mov r11d,eax", &[0x41, 0x89, 0xc3]),
];

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[(self.next() % items.len() as u64) as usize]
    }
}

/// CF PF ZF SF OF — AF (0x10) is left out. After `and`/`or`/`xor`/`test`/`inc`
/// chains AF is architecturally undefined, and the two engines legitimately keep
/// different stale values there (the interpreter carries the previous writer's,
/// the JIT's lazy state may not). Comparing it would report that difference,
/// not a miscompile; the flag-consumer tests pin AF where it is defined.
const FLAGS_COMPARED: u64 = 0x8c5;

/// `pushfq; pop r10`: reads every flag.
const CAPTURE_FLAGS: [u8; 3] = [0x9c, 0x41, 0x5a];

fn run(body: &[u8], regs: [u64; 4]) -> [Vec<u64>; 2] {
    BACKENDS.map(|backend| {
        let mut engine = open(backend);
        // `body; pushfq; pop r10; dec r15; jnz body; ud2`
        let mut code = body.to_vec();
        code.extend_from_slice(&CAPTURE_FLAGS);
        code.extend_from_slice(&[0x49, 0xff, 0xcf, 0x0f, 0x85]);
        let back = -(i32::try_from(code.len() + 4).expect("small"));
        code.extend_from_slice(&back.to_le_bytes());
        let end = code.len() as u64;
        code.extend_from_slice(&[0x0f, 0x0b]);
        let at = alloc_code(engine.cpu(), &code);
        let stack = at + 0xf00;
        let mut context = ThreadContext::new();
        context.rip = at;
        context.gpr[0] = regs[0];
        context.gpr[1] = regs[1];
        context.gpr[2] = regs[2];
        context.gpr[8] = regs[3];
        context.gpr[4] = stack;
        context.gpr[15] = 1;
        engine.set_state(&context);
        if let Engine::Jit(cpu) = &mut engine {
            cpu.precompile_at(at);
        }
        engine
            .cpu()
            .run_until_stop(at, at + end, 0, 0, 0, 0)
            .expect("run");
        let after = engine.cpu().snapshot_thread_context();
        let mut gpr = after.gpr.to_vec();
        gpr[4] = gpr[4].wrapping_sub(stack);
        // Only the six arithmetic flags are architecturally compared; r10 holds
        // `pushfq`'s image, so mask it. rflags itself is overwritten by `dec r15`.
        gpr[10] &= FLAGS_COMPARED;
        gpr
    })
}

fn describe(parts: &[(&str, &[u8])]) -> String {
    parts
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join("; ")
}

#[test]
fn random_flag_mixes_agree_with_the_interpreter() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for case in 0..400 {
        let len = 3 + (rng.next() % 8) as usize;
        let mut parts: Vec<(&str, &[u8])> = Vec::new();
        for _ in 0..len {
            // Weighted toward writers so a dead writer is the common case, with
            // enough readers and partial writers to make the rule earn its keep.
            let which = rng.next() % 10;
            let item = match which {
                0..=3 => *rng.pick(WRITERS),
                4..=5 => *rng.pick(PARTIAL),
                6..=7 => *rng.pick(READERS),
                _ => *rng.pick(NEUTRAL),
            };
            parts.push(item);
        }
        let body: Vec<u8> = parts.iter().flat_map(|(_, b)| b.iter().copied()).collect();
        let regs = [
            rng.next(),
            rng.next() >> (rng.next() % 40),
            rng.next(),
            rng.next(),
        ];
        let [iced, jit] = run(&body, regs);
        assert_eq!(
            iced,
            jit,
            "case {case}: {} with regs {regs:x?}",
            describe(&parts)
        );
    }
}

/// The exact shape of DOOM Retro's scaled-blit loop body, where the elimination
/// pays: three writers whose flags are dead, one live.
#[test]
fn the_scaler_loop_shape_keeps_the_last_writers_flags() {
    // add rdx,r10 ; shr rcx,16 ; add rax,4 ; sub r8d,1
    let body = [
        0x4c, 0x01, 0xd2, // add rdx,r10
        0x48, 0xc1, 0xe9, 0x10, // shr rcx,16
        0x48, 0x83, 0xc0, 0x04, // add rax,4
        0x41, 0x83, 0xe8, 0x01, // sub r8d,1
    ];
    for (a, b, c, d) in [
        (1_u64, 2, 3, 1),
        (u64::MAX, 1, 0, 2),
        (0x7fff_ffff, 5, 9, 0x8000_0000),
    ] {
        let [iced, jit] = run(&body, [a, b, c, d]);
        assert_eq!(iced, jit, "regs {:x?}", [a, b, c, d]);
    }
}
