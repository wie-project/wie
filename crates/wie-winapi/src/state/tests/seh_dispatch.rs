//! SEH hardware-fault dispatch test: an unhandled fault returns the emulation error.
//!
//! Plus the DLL half of the unwind tables: a guest DLL's own `.pdata` has to
//! reach the unwinder, or the frames it owns are unwound as leaves.
use super::*;

// ── SEH hardware fault dispatch ──────────────────────────────────

#[test]
fn test_dispatch_hardware_fault_unhandled_returns_error() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // No function tables registered → no handler found → should error.
    let result = crate::seh::dispatch_hardware_fault(
        &mut engine,
        &mut state,
        wie_cpu::exception_code::ACCESS_VIOLATION,
        0x0, // fault at address 0
    );
    assert!(
        result.is_err(),
        "unhandled hardware fault should return error"
    );
}

// ── Loaded DLL unwind tables ─────────────────────────────────────

/// The RVA of `_CxxThrowException`'s `RaiseException` call site in the pinned
/// `msvcrt.dll` — the frame 7-Zip's command-line errors throw from.
const MSVCRT_THROW_SITE_RVA: u64 = 0xc115;

/// Loading a guest DLL registers its `.pdata` table.
///
/// A C++ throw raised inside the CRT (`_CxxThrowException` in `msvcrt.dll`)
/// unwinds through the DLL's own frames before it can reach the guest's
/// `catch`. Without the DLL's table, `RtlLookupFunctionEntry` finds nothing,
/// the search pass treats the frame as a leaf, pops a stack slot that is not a
/// return address, and the whole chain is lost — the session stops with
/// `RaiseException: no handler found`.
#[test]
fn test_loaded_dll_registers_unwind_table() {
    let Some(path) = std::env::var_os("WIE_GUEST_DLLS")
        .map(std::path::PathBuf::from)
        .map(|dir| dir.join("msvcrt.dll"))
        .filter(|path| path.is_file())
    else {
        eprintln!("skipping: WIE_GUEST_DLLS holds no msvcrt.dll");
        return;
    };
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let module = dll_loader::load_dll(
        &mut engine,
        &mut state,
        &path,
        "C:\\windows\\system32\\msvcrt.dll",
        &mut |_, _, _| Ok(0x1000),
    )
    .expect("the pinned msvcrt.dll loads");

    let throw_site = module.image_base + MSVCRT_THROW_SITE_RVA;
    let entry = crate::exception::lookup_function_entry(&state.kernel.sync, throw_site)
        .expect("the CRT's throw site resolves to a RUNTIME_FUNCTION");
    assert_eq!(entry.image_base, module.image_base);
    assert!(entry.entry.covers(throw_site, module.image_base));
}

// ── Wine TEB frame chain ─────────────────────────────────────────

/// Guest VAs of the fixture frames, on the test stack above the throw's `Rsp`
/// (`STACK_TOP + 8`) — where a real `__TRY` block's frame lives.
const INNER_FRAME_VA: u64 = 0x100_FF80;
const OUTER_FRAME_VA: u64 = 0x100_FFC0;
const INNER_HANDLER_VA: u64 = 0x4000;
const OUTER_HANDLER_VA: u64 = 0x4100;
/// `RPC_S_SERVER_UNAVAILABLE`, the code rpcrt4 raises out of combase's `__TRY`.
const RPC_S_SERVER_UNAVAILABLE: u32 = 0x6BA;

/// A `test_engine` whose TEB carries `frames` — `(record_va, handler)`,
/// innermost first — as the thread's `EXCEPTION_REGISTRATION_RECORD` chain.
fn teb_engine(frames: &[(u64, u64)]) -> IcedCpu {
    let mut cpu = test_engine();
    cpu.mem_map(wie_cpu::GS_BASE, 0x1000, wie_cpu::RwxPerms::ALL)
        .expect("map the fixture TEB");
    for (index, (record_va, handler)) in frames.iter().enumerate() {
        let prev = frames.get(index + 1).map_or(0, |(next, _)| *next);
        let mut raw = [0_u8; 16];
        raw[..8].copy_from_slice(&prev.to_le_bytes());
        raw[8..].copy_from_slice(&handler.to_le_bytes());
        cpu.mem_write(*record_va, &raw)
            .expect("write the fixture record");
    }
    let head = frames.first().map_or(0, |(record_va, _)| *record_va);
    cpu.mem_write(wie_cpu::GS_BASE, &head.to_le_bytes())
        .expect("write the chain head");
    cpu
}

fn read_guest_u64(engine: &mut IcedCpu, address: u64) -> u64 {
    let mut raw = [0_u8; 8];
    engine.mem_read(address, &mut raw).expect("read guest u64");
    u64::from_le_bytes(raw)
}

fn read_guest_u32(engine: &mut IcedCpu, address: u64) -> u32 {
    let mut raw = [0_u8; 4];
    engine.mem_read(address, &mut raw).expect("read guest u32");
    u32::from_le_bytes(raw)
}

/// Raise `RPC_S_SERVER_UNAVAILABLE` with no C++ payload, from `STACK_TOP`.
fn raise_rpc_unavailable(engine: &mut IcedCpu, state: &mut WinApiState) {
    engine
        .write_rcx(u64::from(RPC_S_SERVER_UNAVAILABLE))
        .expect("rcx");
    crate::seh::dispatch_exception(engine, state).expect("the wine TEB frame claims the exception");
}

/// A raise that no native frame handles goes to the wine TEB frame, which is
/// called with the real `EXCEPTION_RECORD`/`CONTEXT` a Wine `__TRY` filter
/// reads — not with a synthesized C++ payload.
#[test]
fn test_teb_frame_handler_is_called_with_the_exception_record() {
    let mut engine = teb_engine(&[(INNER_FRAME_VA, INNER_HANDLER_VA)]);
    let mut state = default_winapi_state();
    engine
        .write_rcx(u64::from(RPC_S_SERVER_UNAVAILABLE))
        .expect("rcx");
    engine.write_rdx(0).expect("rdx");
    engine.write_r8(1).expect("r8");
    engine.write_r9(0x3000).expect("r9");
    engine
        .mem_write(0x3000, &0xDEAD_BEEF_u64.to_le_bytes())
        .expect("parameter slot");

    let result = crate::seh::dispatch_exception(&mut engine, &mut state)
        .expect("the wine TEB frame claims the exception");

    assert_eq!(result.return_address, INNER_HANDLER_VA);
    assert_eq!(engine.read_rip().expect("rip"), INNER_HANDLER_VA);
    assert_eq!(
        engine.read_rdx().expect("rdx"),
        INNER_FRAME_VA,
        "rdx is the EXCEPTION_REGISTRATION_RECORD"
    );

    let record_va = engine.read_rcx().expect("rcx");
    assert_eq!(
        read_guest_u32(&mut engine, record_va),
        RPC_S_SERVER_UNAVAILABLE
    );
    assert_eq!(read_guest_u32(&mut engine, record_va + 4), 0, "flags");
    assert_eq!(
        read_guest_u32(&mut engine, record_va + 0x18),
        1,
        "NumberParameters"
    );
    assert_eq!(read_guest_u64(&mut engine, record_va + 0x20), 0xDEAD_BEEF);

    let context_va = engine.read_r8().expect("r8");
    assert_eq!(
        read_guest_u32(&mut engine, context_va + 0x30),
        0x0010_000B,
        "CONTEXT_FULL"
    );
    assert_eq!(
        read_guest_u64(&mut engine, context_va + 0x98),
        STACK_TOP + 8,
        "CONTEXT.Rsp is the throw's stack pointer"
    );
    assert_eq!(
        engine.read_r9().expect("r9"),
        record_va - 8,
        "the dispatcher-context slot sits beside the record"
    );
    assert_eq!(read_guest_u64(&mut engine, record_va - 8), 0, "zeroed");

    let ra_slot = engine.read_rsp().expect("rsp");
    assert_eq!(
        read_guest_u64(&mut engine, ra_slot),
        crate::fake_va::seh_continue_trampoline_va()
    );

    let tid = state.kernel.threads.current_tid();
    let pending = state
        .kernel
        .seh_pending
        .get(&tid)
        .expect("the call is recorded as pending");
    assert!(
        pending
            .teb_handler_return
            .as_ref()
            .is_some_and(|teb| teb.remaining.is_empty()),
        "no further frame to try"
    );
}

/// `ExceptionContinueSearch` from the last TEB frame means the chain is
/// exhausted: the native search already found nothing, so the raise is the
/// unhandled-exception error `RaiseException` turns into a process exit.
#[test]
fn test_teb_handler_continue_search_with_no_frames_left_is_unhandled() {
    let mut engine = teb_engine(&[(INNER_FRAME_VA, INNER_HANDLER_VA)]);
    let mut state = default_winapi_state();
    raise_rpc_unavailable(&mut engine, &mut state);

    engine.write_rax(1).expect("the handler declined");
    let error = crate::seh::continue_pending(&mut engine, &mut state)
        .expect_err("no native handler either, so the raise is unhandled");
    assert!(
        error.downcast_ref::<crate::seh::NoHandlerFound>().is_some(),
        "expected NoHandlerFound, got: {error}"
    );

    let tid = state.kernel.threads.current_tid();
    assert!(
        !state.kernel.seh_pending.contains_key(&tid),
        "the exhausted search is dropped"
    );
}

/// `ExceptionContinueSearch` walks the chain: the outer frame's handler is
/// called next, with its own record pointer.
#[test]
fn test_teb_handler_continue_search_calls_the_next_frame() {
    let mut engine = teb_engine(&[
        (INNER_FRAME_VA, INNER_HANDLER_VA),
        (OUTER_FRAME_VA, OUTER_HANDLER_VA),
    ]);
    let mut state = default_winapi_state();
    raise_rpc_unavailable(&mut engine, &mut state);

    engine.write_rax(1).expect("the inner handler declined");
    let result =
        crate::seh::continue_pending(&mut engine, &mut state).expect("the outer frame is called");

    assert_eq!(result.return_address, OUTER_HANDLER_VA);
    assert_eq!(engine.read_rip().expect("rip"), OUTER_HANDLER_VA);
    assert_eq!(
        engine.read_rdx().expect("rdx"),
        OUTER_FRAME_VA,
        "the outer record"
    );
}

/// `ExceptionContinueExecution` resumes the guest at the `CONTEXT` the handler
/// left behind — the filter may have rewritten `Rip` and `Rsp` — and keeps the
/// frame registered.
#[test]
fn test_teb_handler_continue_execution_resumes_at_the_edited_context() {
    const EDITED_RIP: u64 = 0x1234_5678;
    const EDITED_RSP: u64 = 0x100_FF40;
    let mut engine = teb_engine(&[(INNER_FRAME_VA, INNER_HANDLER_VA)]);
    let mut state = default_winapi_state();
    raise_rpc_unavailable(&mut engine, &mut state);

    let context_va = engine.read_r8().expect("r8");
    engine
        .mem_write(context_va + 0xF8, &EDITED_RIP.to_le_bytes())
        .expect("edited Rip");
    engine
        .mem_write(context_va + 0x98, &EDITED_RSP.to_le_bytes())
        .expect("edited Rsp");
    engine
        .write_rax(0)
        .expect("ExceptionContinueExecution is 0");

    let result =
        crate::seh::continue_pending(&mut engine, &mut state).expect("the guest is resumed");
    assert_eq!(result.return_address, EDITED_RIP);
    assert_eq!(engine.read_rip().expect("rip"), EDITED_RIP);
    assert_eq!(engine.read_rsp().expect("rsp"), EDITED_RSP);
    assert_eq!(
        read_guest_u64(&mut engine, wie_cpu::GS_BASE),
        INNER_FRAME_VA,
        "a continued execution keeps its frame in the chain"
    );
}

/// `RtlUnwind` aimed at a TEB frame is `__wine_rtl_unwind`: pop the chain to
/// that frame and resume at the target IP, leaving native frames alone.
#[test]
fn test_rtl_unwind_to_a_teb_frame_pops_the_chain_and_resumes() {
    const TARGET_IP: u64 = 0x5000;
    let mut engine = teb_engine(&[
        (INNER_FRAME_VA, INNER_HANDLER_VA),
        (OUTER_FRAME_VA, OUTER_HANDLER_VA),
    ]);
    let mut state = default_winapi_state();
    // The API call's own return address is `TargetIp` in `__wine_rtl_unwind`.
    engine
        .mem_write(STACK_TOP, &TARGET_IP.to_le_bytes())
        .expect("api return address");
    let tid = state.kernel.threads.current_tid();
    state.kernel.seh_pending.insert(
        tid,
        crate::seh::SehPending {
            ..Default::default()
        },
    );

    let result = crate::seh::forced_unwind_to(
        &mut engine,
        &mut state,
        TARGET_IP,
        Some(OUTER_FRAME_VA),
        0,
        0,
    )
    .expect("the unwind to a TEB frame");

    assert_eq!(
        read_guest_u64(&mut engine, wie_cpu::GS_BASE),
        OUTER_FRAME_VA,
        "the chain head becomes the target frame"
    );
    assert_eq!(result.return_address, TARGET_IP);
    assert_eq!(engine.read_rip().expect("rip"), TARGET_IP);
    assert_eq!(engine.read_rsp().expect("rsp"), STACK_TOP + 8);
    assert!(
        !state.kernel.seh_pending.contains_key(&tid),
        "the in-flight handler call is dropped"
    );
}

/// A target that is not on the TEB chain keeps the native unwind path — the
/// wine hack must not swallow an ordinary `RtlUnwind`.
#[test]
fn test_rtl_unwind_to_a_native_frame_leaves_the_chain_alone() {
    const TARGET_IP: u64 = 0x5000;
    const NATIVE_FRAME_VA: u64 = 0x100_FF40;
    let mut engine = teb_engine(&[(INNER_FRAME_VA, INNER_HANDLER_VA)]);
    let mut state = default_winapi_state();
    engine
        .mem_write(STACK_TOP, &TARGET_IP.to_le_bytes())
        .expect("api return address");

    crate::seh::forced_unwind_to(
        &mut engine,
        &mut state,
        TARGET_IP,
        Some(NATIVE_FRAME_VA),
        0,
        0,
    )
    .expect("the native unwind path");

    assert_eq!(
        read_guest_u64(&mut engine, wie_cpu::GS_BASE),
        INNER_FRAME_VA,
        "the chain is untouched"
    );
    assert_eq!(engine.read_rip().expect("rip"), TARGET_IP);
}

/// Microsoft's `longjmp` unwinds with a `STATUS_LONGJUMP` record: the registers
/// come from its jump buffer, not from the frames in between.
#[test]
fn test_rtl_unwind_with_a_longjump_record_restores_the_jump_buffer() {
    const RECORD_VA: u64 = 0x7000;
    const BUFFER_VA: u64 = 0x7800;
    const RESUME_IP: u64 = 0x5000;
    const RSI: usize = 6;
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let mut write = |va: u64, value: u64| {
        engine
            .mem_write(va, &value.to_le_bytes())
            .expect("guest write");
    };
    write(RECORD_VA, 0x8000_0026);
    write(RECORD_VA + 0x18, 1);
    write(RECORD_VA + 0x20, BUFFER_VA);
    write(BUFFER_VA + 0x10, STACK_TOP + 0x40);
    write(BUFFER_VA + 0x20, 0xBEEF);
    write(BUFFER_VA + 0x50, RESUME_IP);

    let result = crate::seh::forced_unwind_to(
        &mut engine,
        &mut state,
        RESUME_IP,
        Some(STACK_TOP + 0x40),
        RECORD_VA,
        7,
    )
    .expect("the longjmp");

    assert_eq!(result.return_address, RESUME_IP);
    assert_eq!(engine.read_rax().expect("rax"), 7);
    assert_eq!(engine.read_rsp().expect("rsp"), STACK_TOP + 0x40);
    assert_eq!(engine.snapshot_thread_context().gpr[RSI], 0xBEEF);
}
