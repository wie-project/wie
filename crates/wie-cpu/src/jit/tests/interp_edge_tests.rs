use super::*;
use crate::IcedCpu;
use crate::exec::degrade_first_sighting;
use iced_x86::Mnemonic;

/// An unimplemented mnemonic (`enter`) stops the run, naming itself, and
/// leaves RIP-visible state alone. Skipping it would hand the guest wrong data.
#[test]
fn unimplemented_mnemonic_stops_the_run() {
    crate::exec::iced_decode_cache_flush();
    let mut iced = IcedCpu::open_x86_64();
    map_code_region(&mut iced, SIMD_BASE, 0x2000);
    // C8 10 00 00 = enter 0x10, 0.
    iced.mem_write(SIMD_BASE, &[0xC8_u8, 0x10_u8, 0x00_u8, 0x00_u8])
        .expect("iced code");
    iced.write_rip(SIMD_BASE).expect("iced rip");

    let error = format!("{:?}", iced.step_once().expect_err("must stop"));
    assert!(
        error.contains("unimplemented mnemonic Enter"),
        "the stop must name the instruction, got {error}"
    );
}

/// Wave 4 x87 subset: `fld`/`fsub`/`fstp` on m64 operands and the
/// `fcomp` → `fnstsw` condition-code idiom, executed through the iced
/// interpreter (the JIT bails x87 to the interpreter, which now implements
/// the common scalar ops instead of degrading).
#[test]
fn x87_scalar_load_store_arith_and_compare() {
    use crate::regs::X87_C0;

    const CODE: u64 = SIMD_BASE;
    const DATA: u64 = SIMD_BASE + 0x1000;

    crate::exec::iced_decode_cache_flush();
    let mut iced = IcedCpu::open_x86_64();
    map_code_region(&mut iced, SIMD_BASE, 0x2000);

    // Hand-encoded program (RIP-relative displacements filled in below):
    //   DD 05 d1   fld   qword [rip+a]    ; push 6.0
    //   DC 25 d2   fsub  qword [rip+b]    ; st0 = 6.0 - 4.0
    //   DD 1D d3   fstp  qword [rip+z]    ; z = 2.0, pop
    //   DF E0      fnstsw ax              ; sanity: TOP back at 0
    let code: Vec<u8> = {
        let mut c: Vec<u8> = Vec::new();
        c.extend_from_slice(&[0xDD, 0x05]);
        c.extend_from_slice(
            &(DATA.wrapping_sub(CODE + 6) as u32).to_le_bytes(), // a
        );
        let s2 = u64::try_from(c.len()).unwrap_or(0);
        c.extend_from_slice(&[0xDC, 0x25]);
        c.extend_from_slice(
            &(DATA.wrapping_add(8).wrapping_sub(CODE + s2 + 6) as u32).to_le_bytes(), // b
        );
        let s3 = u64::try_from(c.len()).unwrap_or(0);
        c.extend_from_slice(&[0xDD, 0x1D]);
        c.extend_from_slice(
            &(DATA.wrapping_add(16).wrapping_sub(CODE + s3 + 6) as u32).to_le_bytes(), // z
        );
        c.extend_from_slice(&[0xDF, 0xE0]);
        c
    };
    let bytes = |v: f64| v.to_bits().to_le_bytes();
    iced.mem_write(CODE, &code).expect("code");
    iced.mem_write(DATA, &bytes(6.0)).expect("a");
    iced.mem_write(DATA + 8, &bytes(4.0)).expect("b");
    iced.mem_write(DATA + 16, &bytes(0.0)).expect("z");
    iced.write_rip(CODE).expect("rip");

    for _ in 0..4 {
        iced.step_once().expect("x87 step");
    }
    let mut out = [0_u8; 8];
    iced.mem_read(DATA + 16, &mut out).expect("read z");
    assert_eq!(
        f64::from_bits(u64::from_le_bytes(out)),
        2.0,
        "fld/fsub/fstp must compute 6.0 - 4.0"
    );
    assert_eq!(
        iced.regs().x87_top,
        0,
        "the stack must be back at TOP=0 after push/sub/pop"
    );

    // fcomp → fnstsw: 4.0 < 6.0 must set C0 (the sahf/jb idiom).
    let code2: Vec<u8> = {
        let base = CODE + 0x100;
        let mut c: Vec<u8> = Vec::new();
        c.extend_from_slice(&[0xDD, 0x05]);
        c.extend_from_slice(&(DATA.wrapping_add(8).wrapping_sub(base + 6) as u32).to_le_bytes()); // fld b
        let s2 = u64::try_from(c.len()).unwrap_or(0);
        c.extend_from_slice(&[0xDC, 0x1D]);
        c.extend_from_slice(
            &(DATA.wrapping_sub(base + s2 + 6) as u32).to_le_bytes(), // fcomp a
        );
        c.extend_from_slice(&[0xDF, 0xE0]); // fnstsw ax
        c
    };
    iced.mem_write(CODE + 0x100, &code2).expect("code2");
    iced.write_rip(CODE + 0x100).expect("rip2");
    for _ in 0..3 {
        iced.step_once().expect("x87 compare step");
    }
    let ax = iced.regs().read_reg(iced_x86::Register::AX).unwrap_or(0);
    assert_ne!(
        ax & u64::from(X87_C0),
        0,
        "fcomp(4.0, 6.0) must set C0 (st0 < other)"
    );
}

/// The "trace once per mnemonic" latch must let exactly ONE caller through per
/// mnemonic, whatever the interleaving.
///
/// This is the property `degrade_fallback`'s log depends on, and it used to
/// come from `HashSet::insert`'s boolean under a mutex. It now comes from
/// `AtomicU64::fetch_or` returning the previous word — same guarantee, no lock
/// on a per-instruction path. `fdecstp`/`fincstp` are used by nothing else in
/// the tree, so the process-global bits these assertions consume cannot be
/// consumed by a parallel test.
#[test]
fn degrade_trace_latch_admits_exactly_once_per_mnemonic() {
    assert!(
        degrade_first_sighting(Mnemonic::Fdecstp),
        "first sighting must win the latch"
    );
    assert!(
        !degrade_first_sighting(Mnemonic::Fdecstp),
        "second sighting of the same mnemonic must not log again"
    );
    assert!(
        !degrade_first_sighting(Mnemonic::Fdecstp),
        "the latch stays closed"
    );
}

/// Same latch, raced: eight threads call it for one fresh mnemonic and exactly
/// one of them may observe the bit clear. `fetch_or` is what makes that hold —
/// a load-then-store would admit several winners.
#[test]
fn degrade_trace_latch_has_one_winner_under_contention() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    let winners = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let winners = Arc::clone(&winners);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            if degrade_first_sighting(Mnemonic::Fincstp) {
                winners.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }
    for h in handles {
        drop(h.join());
    }
    assert_eq!(
        winners.load(Ordering::Relaxed),
        1,
        "exactly one thread may emit the warn line for a mnemonic"
    );
}

/// A guest abort trap reaches the runtime as the hardware exception Windows
/// would raise, on both backends.
///
/// `int3`, `ud2` and `__fastfail`'s `int 0x29` are how a guest aborts (CRT
/// assert, `__debugbreak`, `/GS` report). Reporting them as hardware faults lets
/// the guest's SEH decide, and an unhandled one is diagnosed as the guest's own
/// trap instead of dying as "unimplemented mnemonic". RIP must stay on the
/// trapping instruction: a faulted insn has not retired.
#[test]
fn guest_traps_surface_as_hardware_exceptions() {
    use super::harness::{BACKENDS, alloc_code, open};
    use crate::exception_code as code;

    // (bytes, expected exception code)
    let cases: [(&[u8], u32); 3] = [
        (&[0xCC, 0x90], code::BREAKPOINT),                 // int3 ; nop
        (&[0x0F, 0x0B, 0x90], code::ILLEGAL_INSTRUCTION),  // ud2 ; nop
        (&[0xCD, 0x29, 0x90], code::STACK_BUFFER_OVERRUN), // int 0x29 ; nop
    ];
    for backend in BACKENDS {
        for (bytes, want) in cases {
            let mut cpu = open(backend);
            let at = alloc_code(cpu.cpu(), bytes);
            let hook = cpu
                .cpu()
                .run_until_stop(at, 0, 0, 4, 0, 0)
                .expect("trap must not be an internal error");
            assert!(
                hook.invalid_memory.hit,
                "{backend:?} {bytes:02x?}: the trap must stop the run"
            );
            assert_eq!(
                hook.invalid_memory.exception_code, want,
                "{backend:?} {bytes:02x?}: wrong exception code"
            );
            assert_eq!(
                hook.invalid_memory.address, at,
                "{backend:?} {bytes:02x?}: RIP must stay on the trapping insn"
            );
        }
    }
}

/// `shld`/`shrd` with an immediate and a `cl` count, 32- and 64-bit, against
/// hand-computed results: the vacated bits come from the source, CF is the last
/// bit shifted out, and a 32-bit destination zero-extends.
#[test]
fn shld_and_shrd_fill_from_the_source() {
    use crate::regs::Rflags;
    // (code, rax in, rdx in, rcx in, rax out, CF out)
    let cases: [(&[u8], u64, u64, u64, u64, bool); 6] = [
        // 0F A4 D0 04 = shld eax, edx, 4
        (
            &[0x0F, 0xA4, 0xD0, 0x04],
            0xFFFF_FFFF_8123_4567,
            0xA000_0000,
            0,
            0x1234_567A,
            false,
        ),
        // shld eax, edx, 1: top bit of eax goes to CF
        (
            &[0x0F, 0xA4, 0xD0, 0x01],
            0x8000_0001,
            0x8000_0000,
            0,
            0x0000_0003,
            true,
        ),
        // shrd eax, edx, 8 = 0F AC D0 08
        (
            &[0x0F, 0xAC, 0xD0, 0x08],
            0x1234_5680,
            0xAB,
            0,
            0xAB12_3456,
            true,
        ),
        // shld rax, rdx, cl = 48 0F A5 D0
        (
            &[0x48, 0x0F, 0xA5, 0xD0],
            0x0123_4567_89AB_CDEF,
            0xF000_0000_0000_0000,
            12,
            0x3456_789A_BCDE_FF00,
            false,
        ),
        // shrd rax, rdx, cl = 48 0F AD D0
        (
            &[0x48, 0x0F, 0xAD, 0xD0],
            0x0123_4567_89AB_CDEF,
            0xABC,
            12,
            0xABC0_1234_5678_9ABC,
            true,
        ),
        // shld eax, edx, cl with cl=0: flags untouched, upper half cleared
        (
            &[0x0F, 0xA5, 0xD0],
            0xFFFF_FFFF_0000_0001,
            0x1234,
            0,
            0x0000_0001,
            false,
        ),
    ];
    crate::exec::iced_decode_cache_flush();
    let mut iced = IcedCpu::open_x86_64();
    map_code_region(&mut iced, SIMD_BASE, 0x2000);
    for (code, rax, rdx, rcx, want, want_cf) in cases {
        iced.mem_write(SIMD_BASE, code).expect("code");
        crate::exec::iced_decode_cache_flush();
        let mut ctx = iced.snapshot_thread_context();
        ctx.gpr[0] = rax;
        ctx.gpr[1] = rcx;
        ctx.gpr[2] = rdx;
        ctx.rip = SIMD_BASE;
        ctx.rflags &= !Rflags::CF;
        iced.restore_thread_context(&ctx);
        iced.step_once().expect("shld/shrd step");
        let after = iced.snapshot_thread_context();
        assert_eq!(after.gpr[0], want, "{code:02x?}: result");
        assert_eq!(after.gpr[2], rdx, "{code:02x?}: the source is unchanged");
        assert_eq!(
            u64::from(after.rflags & Rflags::CF) != 0,
            want_cf,
            "{code:02x?}: CF"
        );
    }
}

/// `vpclmulqdq` multiplies carry-less per 128-bit lane, with imm bits 0 and 4
/// picking each source's quadword. `(x+1)(x^2+x+1) = x^3+1`, so 3 ⊗ 7 = 9.
#[test]
fn vpclmulqdq_selects_quadwords_by_imm() {
    // C4 E3 71 44 C2 ib = vpclmulqdq xmm0, xmm1, xmm2, ib
    let cases: [(u8, u128); 4] = [(0x00, 0x2D), (0x01, 0x1B), (0x10, 0x1B), (0x11, 0x9)];
    crate::exec::iced_decode_cache_flush();
    let mut iced = IcedCpu::open_x86_64();
    map_code_region(&mut iced, SIMD_BASE, 0x2000);
    for (imm, want) in cases {
        iced.mem_write(SIMD_BASE, &[0xC4, 0xE3, 0x71, 0x44, 0xC2, imm])
            .expect("code");
        crate::exec::iced_decode_cache_flush();
        let mut ctx = iced.snapshot_thread_context();
        // xmm1 = [lo 5, hi 3], xmm2 = [lo 9, hi 7]; xmm0's stale high half
        // must be cleared by the VEX.128 write.
        ctx.xmm[1] = (3 << 64) | 5;
        ctx.xmm[2] = (7 << 64) | 9;
        ctx.ymm_hi[0] = u128::MAX;
        ctx.rip = SIMD_BASE;
        iced.restore_thread_context(&ctx);
        iced.step_once().expect("vpclmulqdq step");
        let after = iced.snapshot_thread_context();
        assert_eq!(after.xmm[0], want, "imm {imm:#04x}");
        assert_eq!(
            after.ymm_hi[0], 0,
            "imm {imm:#04x}: VEX.128 zeroes the upper lane"
        );
    }
}
