//! Cross-process memory: `VirtualAllocEx`, `WriteProcessMemory`,
//! `ReadProcessMemory`, `VirtualQueryEx`, `PrefetchVirtualMemory`.
//!
//! Three properties are pinned here, and they are the three that can be checked
//! without a runtime:
//!
//! 1. an `hProcess` that names the caller takes the LOCAL path, with the one
//!    engine the handler has;
//! 2. an `hProcess` that names another session records the write-back slot and
//!    returns [`crate::state::WinApiControlSignal::CrossProcessMemoryRequested`]
//!    instead of touching the wrong address space;
//! 3. a dead or unknown process is `ERROR_INVALID_HANDLE` rather than a silent
//!    success — a "successful" write nobody can read is worse than a failure.
//!
//! The runtime half (resolve the pid, run the op against the target's
//! `GuestMemory`, answer the slot) lives in `wie-runtime`'s `session/xproc.rs`
//! and is covered end-to-end by `micro-exes/xproc_mem`; here the runtime is
//! simulated by running the same [`crate::xproc_mem::execute`] the runtime runs,
//! against a second `IcedCpu` — which is exactly what a second process is.
use super::*;
use wie_cpu::IcedCpu;

use crate::xproc_mem::{self, RemoteMemoryOp};

/// `MEM_COMMIT | MEM_RESERVE`, `PAGE_READWRITE`.
const ALLOC_TYPE: u64 = 0x3000;
const PAGE_READWRITE: u64 = 0x04;

/// Write one Win64 stack argument (`arg(engine, index)`) above the home space.
fn set_arg(engine: &mut IcedCpu, index: usize, value: u64) {
    let address = STACK_TOP + 0x28 + 8 * (index as u64 - 4);
    engine
        .mem_write(address, &value.to_le_bytes())
        .expect("write stack argument");
}

fn read_guest_u64(engine: &mut IcedCpu, address: u64) -> u64 {
    let mut raw = [0_u8; 8];
    engine.mem_read(address, &mut raw).expect("read guest u64");
    u64::from_le_bytes(raw)
}

/// A caller engine/state and a SECOND address space: the child process whose
/// memory the caller reaches into.
fn engine_and_child_memory() -> (IcedCpu, WinApiState, IcedCpu) {
    let mut engine = test_engine();
    engine
        .mem_write(0x2000, &0x2000_u64.to_le_bytes())
        .expect("seed the guest heap bump cursor");
    let mut child = IcedCpu::open_x86_64();
    child
        .mem_map(0x2000_0000, 0x2000, wie_cpu::RwxPerms::ALL)
        .expect("map the child's pages");
    (engine, default_winapi_state(), child)
}

/// Register a child process handle in `state` and return it.
fn child_process_handle(state: &mut WinApiState, pid: u32) -> u64 {
    let (handle, _object) = state.kernel.sync.register_process(pid);
    handle
}

/// The control signal a handler returned, panicking when it returned a value
/// instead (a deferral is the whole assertion).
fn expect_cross_memory(error: anyhow::Error) -> (u32, RemoteMemoryOp) {
    let signal = error
        .downcast::<crate::state::WinApiControlSignal>()
        .expect("a control signal, not a failure");
    match signal {
        crate::state::WinApiControlSignal::CrossProcessMemoryRequested { target_pid, op } => {
            (target_pid, op)
        }
        other => panic!("unexpected signal: {other:?}"),
    }
}

/// `VirtualAllocEx(GetCurrentProcess(), …)` is `VirtualAlloc`: the caller's own
/// pages, no deferral.
#[test]
fn virtual_alloc_ex_in_the_calling_process_is_virtual_alloc() {
    let (mut engine, mut state, _child) = engine_and_child_memory();
    write_regs(&mut engine, u64::MAX, 0, 0x1000, ALLOC_TYPE, STACK_TOP);
    set_arg(&mut engine, 4, PAGE_READWRITE);

    let returned = kernel32::handle_virtual_alloc_ex(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("a same-process allocation is answered inline");
    assert_eq!(state.process.last_error, 0);
    assert_ne!(returned.return_value, 0, "VirtualAllocEx returns the base");
    engine
        .mem_write(returned.return_value, &[0xAA; 4])
        .expect("the caller can write what it allocated");
}

/// A child's handle is not the caller's address space: the handler records the
/// slot and hands the operation to the runtime, which allocates in the CHILD.
#[test]
fn virtual_alloc_ex_in_a_child_allocates_in_the_child() {
    let (mut engine, mut state, mut child) = engine_and_child_memory();
    let process = child_process_handle(&mut state, 0x2345);
    let caller_tid = state.active_tid();
    write_regs(&mut engine, process, 0, 0x1000, ALLOC_TYPE, STACK_TOP);
    set_arg(&mut engine, 4, PAGE_READWRITE);

    let error = kernel32::handle_virtual_alloc_ex(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .err()
    .expect("a child's hProcess defers to the runtime");
    let (target_pid, op) = expect_cross_memory(error);
    assert_eq!(target_pid, 0x2345);
    assert!(matches!(op, RemoteMemoryOp::Alloc { size: 0x1000, .. }));

    // What the runtime does: run the operation against the child's memory.
    let outcome = xproc_mem::execute(&mut child, &mut engine, op);
    assert!(
        state
            .window_state()
            .set_cross_memory_result(caller_tid, outcome),
        "the pending slot belongs to the calling thread"
    );

    let returned = kernel32::handle_virtual_alloc_ex(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("re-entry");
    let base = returned.return_value;
    assert_ne!(base, 0);
    assert_eq!(state.process.last_error, 0);
    // The address is the CHILD's: the caller cannot read a byte of it, and the
    // child can.
    assert!(
        engine.mem_read(base, &mut [0_u8; 1]).is_err(),
        "an allocation in the caller's space here is the bug this feature fixes"
    );
    assert!(child.mem_read(base, &mut [0_u8; 1]).is_ok());
}

/// `WriteProcessMemory` moves the caller's bytes into the child and reports the
/// count through the caller's out-pointer.
#[test]
fn write_process_memory_into_a_child_deferred_then_completed() {
    let (mut engine, mut state, mut child) = engine_and_child_memory();
    let process = child_process_handle(&mut state, 0x3456);
    let caller_tid = state.active_tid();
    let buffer = 0x8000_u64;
    let written_va = 0x8008_u64;
    engine
        .mem_write(buffer, b"interception")
        .expect("seed the caller's bytes");
    write_regs(&mut engine, process, 0x2000_0000, buffer, 12, STACK_TOP);
    set_arg(&mut engine, 4, written_va);

    let error = kernel32::handle_write_process_memory(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .err()
    .expect("a child's hProcess defers to the runtime");
    let (target_pid, op) = expect_cross_memory(error);
    assert_eq!(target_pid, 0x3456);

    let outcome = xproc_mem::execute(&mut child, &mut engine, op).expect("the write succeeds");
    assert!(
        state
            .window_state()
            .set_cross_memory_result(caller_tid, Ok(outcome)),
        "the pending slot belongs to the calling thread"
    );

    let returned = kernel32::handle_write_process_memory(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("re-entry");
    assert_eq!(returned.return_value, 1, "TRUE");
    assert_eq!(state.process.last_error, 0);
    assert_eq!(
        read_guest_u64(&mut engine, written_va),
        12,
        "lpNumberOfBytesWritten is the caller's memory"
    );
    let mut landed = [0_u8; 12];
    child
        .mem_read(0x2000_0000, &mut landed)
        .expect("the child can read the bytes");
    assert_eq!(&landed, b"interception");
}

/// `VirtualQueryEx` describes the CHILD's page into the caller's buffer and
/// answers with the struct size.
#[test]
fn virtual_query_ex_describes_the_child_into_the_caller_buffer() {
    let (mut engine, mut state, mut child) = engine_and_child_memory();
    let process = child_process_handle(&mut state, 0x4567);
    let caller_tid = state.active_tid();
    let buffer = 0x8000_u64;
    write_regs(&mut engine, process, 0x2000_0000, buffer, 48, STACK_TOP);

    let error = kernel32::handle_virtual_query_ex(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .err()
    .expect("a child's hProcess defers to the runtime");
    let (_target_pid, op) = expect_cross_memory(error);
    let outcome = xproc_mem::execute(&mut child, &mut engine, op).expect("the query succeeds");
    assert!(
        state
            .window_state()
            .set_cross_memory_result(caller_tid, Ok(outcome)),
        "the pending slot belongs to the calling thread"
    );

    let returned = kernel32::handle_virtual_query_ex(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("re-entry");
    assert_eq!(returned.return_value, 48);
    assert_eq!(
        read_guest_u64(&mut engine, buffer),
        0x2000_0000,
        "the base is the CHILD's region, not the caller's"
    );
}

/// A child that already exited cannot be written: `ERROR_INVALID_HANDLE`, not a
/// silent success into the caller's own pages.
#[test]
fn a_memory_operation_on_an_exited_child_fails() {
    let (mut engine, mut state, _child) = engine_and_child_memory();
    let (process, object) = state.kernel.sync.register_process(0x5678);
    object.finish(0);
    write_regs(&mut engine, process, 0x2000_0000, 0x8000, 4, STACK_TOP);
    set_arg(&mut engine, 4, 0);

    let returned = kernel32::handle_write_process_memory(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("a dead process is an answer, not an error");
    assert_eq!(returned.return_value, 0, "FALSE");
    assert_eq!(state.process.last_error, 6, "ERROR_INVALID_HANDLE");
}

/// An unknown non-pseudo handle is refused rather than read as "this process".
#[test]
fn a_bogus_process_handle_is_invalid() {
    let (mut engine, mut state, _child) = engine_and_child_memory();
    write_regs(&mut engine, 0x7777, 0, 0x1000, ALLOC_TYPE, STACK_TOP);
    set_arg(&mut engine, 4, PAGE_READWRITE);

    let returned = kernel32::handle_virtual_alloc_ex(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("an unknown process handle is an answer");
    assert_eq!(returned.return_value, 0);
    assert_eq!(state.process.last_error, 6, "ERROR_INVALID_HANDLE");
}

/// `PrefetchVirtualMemory` is advisory: a well-formed request is TRUE and a
/// malformed one is `ERROR_INVALID_PARAMETER`.
#[test]
fn prefetch_virtual_memory_is_advisory_but_validated() {
    let (mut engine, mut state, _child) = engine_and_child_memory();
    // `WIN32_MEMORY_RANGE_ENTRY { VirtualAddress, NumberOfBytes }` — the handler
    // does not read it, so the address only has to be a valid array pointer.
    let entries = 0x8000_u64;
    write_regs(&mut engine, u64::MAX, 1, entries, 0, STACK_TOP);
    let returned = kernel32::handle_prefetch_virtual_memory(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("a prefetch hint is answered inline");
    assert_eq!(returned.return_value, 1, "TRUE");
    assert_eq!(state.process.last_error, 0);

    // Zero entries is the documented failure.
    write_regs(&mut engine, u64::MAX, 0, entries, 0, STACK_TOP);
    let returned = kernel32::handle_prefetch_virtual_memory(&mut HandlerContext::new(
        &mut engine,
        test_environment(),
        &mut state,
    ))
    .expect("an invalid prefetch is an answer");
    assert_eq!(returned.return_value, 0, "FALSE");
    assert_eq!(state.process.last_error, 87, "ERROR_INVALID_PARAMETER");
}
