//! A `67h` address wraps at 32 bits, on both engines.

use super::harness::{BACKENDS, Engine, alloc_code, open};
use crate::{CpuEngine, ThreadContext};

#[test]
fn a_32_bit_lea_wraps_into_a_64_bit_destination() {
    // `1: lea rax,[ecx+edx*4+0x20]; add rbx,rax; dec r8; jnz 1b; ud2`
    let code = [
        0x67, 0x48, 0x8d, 0x44, 0x91, 0x20, 0x48, 0x01, 0xc3, 0x49, 0xff, 0xc8, 0x75, 0xf2, 0x0f,
        0x0b,
    ];
    // Enough trips for the loop to be compiled and entered.
    const TRIPS: u64 = 10_000;
    for backend in BACKENDS {
        let mut engine = open(backend);
        let at = alloc_code(engine.cpu(), &code);
        let mut context = ThreadContext::new();
        context.rip = at;
        context.gpr[1] = 0xffff_ffff_ffff_fff0;
        context.gpr[2] = 0x4000_0001;
        context.gpr[8] = TRIPS;
        engine.set_state(&context);
        if let Engine::Jit(cpu) = &mut engine {
            cpu.precompile_at(at);
        }
        engine
            .cpu()
            .run_until_stop(at, at + 14, 0, 0, 0, 0)
            .expect("run");
        let sum = engine.cpu().snapshot_thread_context().gpr[3];
        assert_eq!(sum, 0x14 * TRIPS, "{backend:?}");
    }
}
