//! The runtime's stop request ends a running quantum on both backends.
//!
//! A cooperative stop is otherwise only observed at a quantum boundary, and one
//! quantum is the whole `instruction_budget` (20 M guest instructions): that is
//! milliseconds under the VM, whose preemption slice cuts a leg every 10 ms, but
//! seconds on the JIT and the debug iced interpreter. The process exit is the
//! caller that cannot afford that — `ExitProcess` must have the other threads out
//! of guest code before it runs the process-detach `DllMain` notifications.
//!
//! This is the regression test for the guest in `micro-exes/dll_tests/lifecycle`:
//! a worker spinning in guest code with no Win32 call in sight held
//! `guest_running` at 1 for the whole stop wait, so the detach ran with the
//! worker still counting and the guest exited 41.

use super::harness::{BACKENDS, Backend, Engine, alloc_code, open};
use super::*;
use std::sync::Arc;

/// A guest loop that retires instructions without ever calling a Win32 API,
/// shaped like the two-block ring `chain_hop_tests` runs, with a trip count far
/// past what any test waits for.
///
///   +0x00 inc rax ; jmp +0x0f
///   +0x0f inc rax ; dec rcx ; jnz +0x00
///
/// It has to be a ring and not a `jmp $` self-loop: a hot self-loop is compiled
/// into a native IR loop that does not come back to the dispatcher until the
/// guest's own condition ends it (`RuntimeMemoryLayout` records `long_loop`
/// retiring 1.1 G instructions in a single no-hook slice), so no in-flight
/// request can cut one. A ring returns at the chain-depth cap, which is where
/// the checkpoint lives — the same shape as the spinning worker above.
const RING: [u8; 25] = [
    0x48, 0xff, 0xc0, // +0x00 inc rax
    0xeb, 0x0a, // +0x03 jmp +0x0f
    0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, // +0x05 padding
    0x48, 0xff, 0xc0, // +0x0f inc rax
    0x48, 0xff, 0xc9, // +0x12 dec rcx
    0x75, 0xe9, // +0x15 jnz +0x00
    0x0f, 0x0b, // +0x17 ud2 (never reached here)
];

/// Ring instructions retired per pass: two `inc`, `jmp`, `dec`, `jnz`.
const INSNS_PER_PASS: usize = 5;

/// Guest passes the ring runs on its own — far beyond any test's patience, so a
/// run that returns has been cut short.
const TRIPS: u64 = 1 << 40;

/// The real `RuntimeMemoryLayout::instruction_budget` — the quantum length the
/// request has to cut.
const BUDGET: usize = 20_000_000;

/// The wait the process exit allows (`dll_lifecycle::STOP_TIMEOUT`) before it
/// gives up and sends the detach notifications anyway.
const STOP_BOUND: Duration = Duration::from_secs(2);

/// Start the ring on a fresh engine with a zeroed hook window (nothing in it is
/// a host stop) and the given stop signal installed.
fn ring_engine(backend: Backend, signal: crate::StopSignal) -> (Engine, u64) {
    let mut cpu = open(backend);
    let ring = alloc_code(cpu.cpu(), &RING);
    cpu.cpu()
        .install_runtime_hooks(
            0x0000_6000_0000_0000,
            0x0000_6000_0000_ffff,
            Arc::from(vec![0_u8; 8192]),
        )
        .expect("install runtime hooks");
    cpu.cpu().install_stop_signal(signal);
    cpu.cpu().write_rip(ring).expect("rip");
    cpu.cpu().write_rcx(TRIPS).expect("rcx");
    cpu.cpu().write_rax(0).expect("rax");
    (cpu, ring)
}

#[test]
fn stop_signal_ends_a_running_quantum_on_both_backends() {
    for backend in BACKENDS {
        let signal = crate::StopSignal::new();
        assert!(!signal.is_requested(), "a fresh request is not raised");
        let (mut cpu, ring) = ring_engine(backend, signal.clone());

        let requester = {
            let signal = signal.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                signal.request();
            })
        };
        let started = Instant::now();
        let run = cpu
            .cpu()
            .run_until_stop(ring, 0, 0, BUDGET, 0, 0)
            .expect("run the ring");
        let elapsed = started.elapsed();
        requester.join().expect("requester thread");

        assert!(
            !run.code.hit && !run.invalid_memory.hit,
            "{backend:?}: an interrupted run reports neither a hook nor a fault"
        );
        assert!(
            elapsed < STOP_BOUND,
            "{backend:?}: the request must end the quantum inside the exit's wait, \
             took {elapsed:?}"
        );
        let rax = cpu.cpu().read_rax().expect("read rax");
        assert!(
            rax < u64::try_from(BUDGET / 8).expect("budget fits u64"),
            "{backend:?}: the ring must stop well short of the budget \
             (rax={rax}, budget={BUDGET})"
        );
    }
}

/// The counterpart: with no request raised, the same ring runs to the budget.
///
/// Without this the test above would pass for a backend that returned after
/// every block, which would say nothing about the checkpoint.
#[test]
fn an_unrequested_stop_lets_the_quantum_run_to_its_budget() {
    // Small enough to be a fast test, large enough that the checkpoint the test
    // above exercises is crossed four times.
    let budget = crate::STOP_POLL_INSNS * 4;
    // Two `inc rax` per pass, so the budget retires this many.
    let expected = u64::try_from(budget / INSNS_PER_PASS * 2).expect("budget fits u64");
    for backend in BACKENDS {
        let (mut cpu, ring) = ring_engine(backend, crate::StopSignal::new());
        let run = cpu
            .cpu()
            .run_until_stop(ring, 0, 0, budget, 0, 0)
            .expect("run the ring");
        assert!(!run.code.hit && !run.invalid_memory.hit);
        let rax = cpu.cpu().read_rax().expect("read rax");
        // The JIT charges a whole chain at a time, so it may run past the budget
        // by up to one chain; nothing may stop it *short* of it.
        assert!(
            rax.saturating_add(128) >= expected,
            "{backend:?}: nothing asked this run to stop, so it must reach the budget \
             (rax={rax}, expected about {expected})"
        );
    }
}
