//! Compiled blocks against the interpreter, for shapes where one of them was
//! once wrong: a block runs interpreted until it is hot, so a difference is the
//! same instruction giving two answers in one run.

use super::harness::{BACKENDS, Engine, alloc_code, open};
use crate::{CpuEngine, ThreadContext};

/// Run `body` a thousand times with `r15` counting, compiled on the JIT, and
/// return the registers, the flags and 64 bytes of scratch memory.
fn run(body: &[u8]) -> [(Vec<u64>, u64, Vec<u8>); 2] {
    BACKENDS.map(|backend| {
        let mut engine = open(backend);
        // `body; dec r15; jnz body; ud2`
        let mut code = body.to_vec();
        code.extend_from_slice(&[0x49, 0xff, 0xcf, 0x0f, 0x85]);
        let back = -(i32::try_from(code.len() + 4).expect("small"));
        code.extend_from_slice(&back.to_le_bytes());
        let end = code.len() as u64;
        code.extend_from_slice(&[0x0f, 0x0b]);
        let at = alloc_code(engine.cpu(), &code);
        let data = at + 0x800;
        let stack = at + 0xf00;
        let bytes: Vec<u8> = (0_u8..64).map(|i| i.wrapping_mul(37) ^ 0x5a).collect();
        engine.cpu().mem_write(data, &bytes).expect("data");
        let mut context = ThreadContext::new();
        context.rip = at;
        context.gpr[0] = 0x1234_5678_9abc_def1;
        context.gpr[1] = 0xfedc_ba98_7654_3219;
        context.gpr[2] = 100; // a bit offset past a dword
        context.gpr[4] = stack;
        context.gpr[6] = data;
        context.gpr[15] = 1000;
        engine.set_state(&context);
        if let Engine::Jit(cpu) = &mut engine {
            cpu.precompile_at(at);
        }
        engine
            .cpu()
            .run_until_stop(at, at + end, 0, 0, 0, 0)
            .expect("run");
        let after = engine.cpu().snapshot_thread_context();
        let mut memory = vec![0; 64];
        engine.cpu().mem_read(data, &mut memory).expect("read");
        let mut gpr = after.gpr.to_vec();
        // The addresses differ between the two engines' code pages.
        gpr[4] = gpr[4].wrapping_sub(stack);
        gpr[6] = gpr[6].wrapping_sub(data);
        // `dec` leaves `CF`, which is what the body last made it.
        (gpr, u64::from(after.rflags) & 1, memory)
    })
}

fn agree(name: &str, body: &[u8]) {
    let [iced, jit] = run(body);
    assert_eq!(iced, jit, "{name}");
}

#[test]
fn bit_string_addressing() {
    agree("bts [rsi],edx", &[0x0f, 0xab, 0x16]);
    agree("btc qword [rsi],rdx", &[0x48, 0x0f, 0xbb, 0x16]);
    agree("bt dword [rsi],edx", &[0x0f, 0xa3, 0x16]);
}

#[test]
fn rotates() {
    agree("rcl eax,1", &[0xd1, 0xd0]);
    agree("rcr rax,3", &[0x48, 0xc1, 0xd8, 0x03]);
    agree("rcl cx,5", &[0x66, 0xc1, 0xd1, 0x05]);
    agree("rol al,8", &[0xc0, 0xc0, 0x08]);
    agree("ror ax,16", &[0x66, 0xc1, 0xc8, 0x10]);
}

#[test]
fn narrow_stack_operands() {
    // `push ax; pop cx`
    agree("push ax; pop cx", &[0x66, 0x50, 0x66, 0x59]);
    // `pushw 0x1234; popw [rsi]`
    agree("pushw; popw", &[0x66, 0x68, 0x34, 0x12, 0x66, 0x8f, 0x06]);
}

#[test]
fn exchange_add() {
    agree("xadd eax,eax", &[0x0f, 0xc1, 0xc0]);
    agree("xadd eax,ecx", &[0x0f, 0xc1, 0xc8]);
    agree("xadd rax,rcx", &[0x48, 0x0f, 0xc1, 0xc8]);
    agree("xadd [rsi],rcx", &[0x48, 0x0f, 0xc1, 0x0e]);
}
