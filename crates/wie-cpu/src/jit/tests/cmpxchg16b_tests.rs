//! `CMPXCHG16B` on both backends: the interpreter is the oracle for the JIT's
//! `wie_cas128` helper, and each case also pins the architectural answer.
//!
//! The operand lives on three kinds of page because each takes a different arm
//! of `exec::guest_cas128`: a plain RW page is the host `CASPAL` path, an RWX
//! page is refused by `host_span` and takes the locked fallback, and a read-only
//! page must fault on *both* outcomes of the compare (the hardware always
//! performs the write cycle).

use super::*;
use crate::IcedCpu;
use crate::ThreadContext;
use crate::exec::StepResult as StepResultAlias;
use crate::regs::Rflags;

/// `cmpxchg16b [rdi]` with the REX.W prefix that selects the 16-byte form.
const CAS16B: [u8; 4] = [0x48, 0x0F, 0xC7, 0x0F];
/// The same with a `lock` prefix, which is how guests actually emit it.
const LOCK_CAS16B: [u8; 5] = [0xF0, 0x48, 0x0F, 0xC7, 0x0F];

const RAX: usize = 0;
const RCX: usize = 1;
const RDX: usize = 2;
const RBX: usize = 3;
const RDI: usize = 7;

/// Every arithmetic flag plus DF/IF set: `CMPXCHG16B` must change only ZF.
const FLAGS_IN: u64 = 0x1 | 0x2 | 0x4 | 0x10 | 0x80 | 0x200 | 0x400 | 0x800;
const ZF: u64 = 0x40;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Page {
    Rw,
    Rwx,
    ReadOnly,
}

struct Outcome {
    ctx: ThreadContext,
    data: [u8; 16],
    result: StepResultAlias,
}

fn operand(lo: u64, hi: u64) -> [u8; 16] {
    let mut out = [0_u8; 16];
    out[..8].copy_from_slice(&lo.to_le_bytes());
    out[8..].copy_from_slice(&hi.to_le_bytes());
    out
}

fn regs(rax: u64, rdx: u64, rbx: u64, rcx: u64, data_va: u64) -> [u64; 16] {
    let mut gpr = [0_u64; 16];
    gpr[RAX] = rax;
    gpr[RDX] = rdx;
    gpr[RBX] = rbx;
    gpr[RCX] = rcx;
    gpr[RDI] = data_va;
    gpr
}

fn prepare<E: crate::CpuEngine>(
    cpu: &mut E,
    code: &[u8],
    code_base: u64,
    data_va: u64,
    page: Page,
    data: [u8; 16],
    ctx: &ThreadContext,
) {
    // The trailing `nop` reaches the 2-insn block minimum; `ud2` stops linear decode.
    let mut full = code.to_vec();
    full.extend_from_slice(&[0x90, 0x0F, 0x0B]);
    cpu.mem_map(code_base, 0x1000, RwxPerms::ALL).expect("code");
    cpu.mem_write(code_base, &full).expect("code bytes");
    let perms = match page {
        Page::Rwx => RwxPerms::ALL,
        Page::Rw => RwxPerms::READ_WRITE,
        Page::ReadOnly => RwxPerms::READ,
    };
    cpu.mem_map(data_va & !0xFFF, 0x1000, perms).expect("data");
    // `mem_write` honours page permissions, so a read-only page cannot be seeded:
    // those cases rely on freshly mapped memory reading as zero.
    if page != Page::ReadOnly {
        cpu.mem_write(data_va, &data).expect("data bytes");
    }
    cpu.restore_thread_context(ctx);
}

/// Run one `CMPXCHG16B` on both engines from identical state: `(iced, jit)`.
fn dual(
    code: &[u8],
    code_base: u64,
    page: Page,
    data: [u8; 16],
    gpr: [u64; 16],
) -> (Outcome, Outcome) {
    let data_va = gpr[RDI];
    let ctx = ThreadContext {
        rip: code_base,
        gpr,
        rflags: Rflags::from(FLAGS_IN),
        ..ThreadContext::default()
    };

    let mut iced = IcedCpu::open_x86_64();
    prepare(&mut iced, code, code_base, data_va, page, data, &ctx);
    let iced_result = iced.step_once_result().expect("iced step");
    let mut iced_data = [0_u8; 16];
    iced.mem_read(data_va, &mut iced_data).expect("iced read");

    let mut jit = JitCpu::open_x86_64();
    prepare(&mut jit, code, code_base, data_va, page, data, &ctx);
    jit.on_thread_switch();
    let (jit_result, _retired) = jit.step_one().expect("jit step");
    assert!(
        jit.has_ready_at(code_base),
        "block must compile, not fall back to iced"
    );
    assert_eq!(
        jit.stats().exec.iced_insns,
        0,
        "cmpxchg16b ran on iced instead of the JIT"
    );
    let mut jit_data = [0_u8; 16];
    jit.mem_read(data_va, &mut jit_data).expect("jit read");

    (
        Outcome {
            ctx: iced.snapshot_thread_context(),
            data: iced_data,
            result: iced_result,
        },
        Outcome {
            ctx: jit.snapshot_thread_context(),
            data: jit_data,
            result: jit_result,
        },
    )
}

fn assert_agree(iced: &Outcome, jit: &Outcome, what: &str) {
    for (i, (a, b)) in iced.ctx.gpr.iter().zip(jit.ctx.gpr.iter()).enumerate() {
        assert_eq!(*a, *b, "{what}: gpr[{i}] — iced {a:#x} vs jit {b:#x}");
    }
    assert_eq!(
        u64::from(iced.ctx.rflags),
        u64::from(jit.ctx.rflags),
        "{what}: rflags"
    );
    assert_eq!(iced.data, jit.data, "{what}: operand bytes");
}

/// A match stores `RCX:RBX`, sets ZF and leaves `RAX:RDX` alone; nothing but ZF moves.
fn check_match(code: &[u8], base: u64, page: Page, label: &str) {
    let data_va = base + 0x4000;
    let (iced, jit) = dual(
        code,
        base,
        page,
        operand(0x1111, 0x2222),
        regs(0x1111, 0x2222, 0xAAAA, 0xBBBB, data_va),
    );
    assert!(matches!(jit.result, StepResultAlias::Continue), "{label}");
    assert_agree(&iced, &jit, label);
    assert_eq!(jit.data, operand(0xAAAA, 0xBBBB), "{label}: stored RCX:RBX");
    assert_eq!(jit.ctx.gpr[RAX], 0x1111, "{label}: RAX untouched");
    assert_eq!(jit.ctx.gpr[RDX], 0x2222, "{label}: RDX untouched");
    assert_eq!(
        u64::from(jit.ctx.rflags),
        FLAGS_IN | ZF,
        "{label}: only ZF may change"
    );
}

/// A mismatch in either half loads the operand into `RDX:RAX` and clears ZF.
fn check_mismatch(code: &[u8], base: u64, page: Page, label: &str) {
    let data_va = base + 0x4000;
    for (case, rax, rdx) in [
        ("low half differs", 0x1112_u64, 0x2222_u64),
        ("high half differs", 0x1111, 0x2223),
        ("both differ", 0x9, 0x8),
    ] {
        let (iced, jit) = dual(
            code,
            base,
            page,
            operand(0x1111, 0x2222),
            // ZF starts set so a lowering that forgets to clear it is caught.
            regs(rax, rdx, 0xAAAA, 0xBBBB, data_va),
        );
        let what = format!("{label}: {case}");
        assert!(matches!(jit.result, StepResultAlias::Continue), "{what}");
        assert_agree(&iced, &jit, &what);
        assert_eq!(
            jit.data,
            operand(0x1111, 0x2222),
            "{what}: operand unchanged"
        );
        assert_eq!(jit.ctx.gpr[RAX], 0x1111, "{what}: RAX loaded");
        assert_eq!(jit.ctx.gpr[RDX], 0x2222, "{what}: RDX loaded");
        assert_eq!(jit.ctx.gpr[RBX], 0xAAAA, "{what}: RBX untouched");
        assert_eq!(jit.ctx.gpr[RCX], 0xBBBB, "{what}: RCX untouched");
        assert_eq!(
            u64::from(jit.ctx.rflags),
            FLAGS_IN & !ZF,
            "{what}: ZF cleared, nothing else changed"
        );
    }
}

#[test]
fn cmpxchg16b_match_on_a_plain_page_uses_the_host_atomic() {
    check_match(&CAS16B, 0x4030_0000, Page::Rw, "rw page");
    check_match(&LOCK_CAS16B, 0x4031_0000, Page::Rw, "rw page, lock prefix");
}

#[test]
fn cmpxchg16b_mismatch_on_a_plain_page_loads_the_operand() {
    check_mismatch(&CAS16B, 0x4032_0000, Page::Rw, "rw page");
    check_mismatch(&LOCK_CAS16B, 0x4033_0000, Page::Rw, "rw page, lock prefix");
}

#[test]
fn cmpxchg16b_on_an_executable_page_takes_the_locked_fallback() {
    check_match(&LOCK_CAS16B, 0x4034_0000, Page::Rwx, "rwx page");
    check_mismatch(&LOCK_CAS16B, 0x4035_0000, Page::Rwx, "rwx page");
}

/// The hardware performs the write cycle on both outcomes, so a read-only page
/// faults even when the compare fails, and a fault retires nothing.
#[test]
fn cmpxchg16b_on_a_read_only_page_faults_on_both_outcomes() {
    for (base, rax, label) in [
        (0x4036_0000_u64, 0_u64, "match"),
        (0x4037_0000, 0x7, "mismatch"),
    ] {
        let data_va = base + 0x4000;
        let (iced, jit) = dual(
            &LOCK_CAS16B,
            base,
            Page::ReadOnly,
            operand(0, 0),
            regs(rax, 0, 0xAAAA, 0xBBBB, data_va),
        );
        for (who, out) in [("iced", &iced), ("jit", &jit)] {
            assert!(
                matches!(out.result, StepResultAlias::InvalidMemory(_)),
                "{label}: {who} must fault, got {:?}",
                out.result
            );
            assert_eq!(out.data, operand(0, 0), "{label}: {who} wrote");
            assert_eq!(out.ctx.gpr[RAX], rax, "{label}: {who} retired RAX");
            assert_eq!(out.ctx.gpr[RDX], 0, "{label}: {who} retired RDX");
            assert_eq!(
                u64::from(out.ctx.rflags),
                FLAGS_IN,
                "{label}: {who} retired flags"
            );
        }
    }
}

/// A misaligned operand is `#GP` on hardware, reported to the guest as a write
/// fault; a host `CASP` on it would fault the host process instead.
#[test]
fn cmpxchg16b_misaligned_operand_faults_instead_of_reaching_the_host_atomic() {
    let base = 0x4038_0000_u64;
    let data_va = base + 0x4008; // 8-byte aligned, not 16; the page is mapped by `prepare`
    let (iced, jit) = dual(
        &LOCK_CAS16B,
        base,
        Page::Rw,
        operand(0x1111, 0x2222),
        regs(0x1111, 0x2222, 0xAAAA, 0xBBBB, data_va),
    );
    for (who, out) in [("iced", &iced), ("jit", &jit)] {
        assert!(
            matches!(out.result, StepResultAlias::InvalidMemory(_)),
            "{who} must fault on a misaligned operand, got {:?}",
            out.result
        );
        assert_eq!(out.data, operand(0x1111, 0x2222), "{who} wrote");
    }
}

/// The four implicit registers must be live-in even when nothing else in the
/// block names them, or the block compares against the `iconst 0` placeholder.
#[test]
fn cmpxchg16b_reads_all_four_implicit_registers() {
    let base = 0x4039_0000_u64;
    let data_va = base + 0x4000;
    // Non-zero everywhere so a zero placeholder in any slot changes the answer.
    let (iced, jit) = dual(
        &LOCK_CAS16B,
        base,
        Page::Rw,
        operand(u64::MAX, 0x8000_0000_0000_0001),
        regs(u64::MAX, 0x8000_0000_0000_0001, 0x5555, 0x6666, data_va),
    );
    assert_agree(&iced, &jit, "high-bit operand");
    assert_eq!(jit.data, operand(0x5555, 0x6666));
    assert_eq!(jit.ctx.gpr[RCX], 0x6666);
}
