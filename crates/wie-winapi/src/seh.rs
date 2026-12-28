//! SEH exception dispatcher for Win64.
//!
//! Two-pass dispatch model:
//! - Pass 1 (search): walk the stack, find a frame with a matching handler
//! - Pass 2 (unwind): UnwindMap cleanups (guest calls) + MSVC catch funclet CALL
//!
//! MSVC x64 catch handlers are **funclets**: they are CALLed with
//! `RDX = EstablisherFrame`, return a continuation IP in **RAX**, and `ret`.
//! Jumping into them directly makes `ret` pop garbage (observed as RIP=HRESULT).
//!
//! Supports:
//! - **Mingw / Itanium LSDA** (host parse of call-site table)
//! - **MSVC FuncInfo** (host parse for `_CxxThrowException` / 7za path)

use crate::exception::{self, UnwindContext};
use crate::fake_va::seh_continue_trampoline_va;
use crate::msvc_eh::{self, MsvcCatch};
use crate::{WinApiHandlerResult, WinApiState};
use anyhow::Result;
use wie_cpu::ThreadContext;

/// Guest memory reader: `fn(guest_va, buffer) -> Result<(), ReadError>`.
type MemRead<'a> = dyn FnMut(u64, &mut [u8]) -> Result<(), exception::ReadError> + 'a;

const MAX_FRAMES: usize = 64;

/// Optional C++ throw payload attached to a dispatch.
///
/// - **MSVC** (`_CxxThrowException`): `exception_object` + `throw_info` (ThrowInfo VA).
/// - **GCC/Mingw** (`_Unwind_RaiseException` / `RaiseException(0x20474343)`):
///   `exception_object` is the `_Unwind_Exception*` (ExceptionInformation[0]);
///   `gcc_throw` is set; typeinfo is read from the `__cxa_exception` header.
#[derive(Debug, Clone, Copy, Default)]
pub struct ThrowPayload {
    pub exception_object: u64,
    pub throw_info: u64,
    /// GCC/libstdc++ SEH exception (`ExceptionCode == 0x2047_4343`).
    pub gcc_throw: bool,
}

/// GCC `RaiseException` code: `' GCC'` (`0x20474343`).
pub const GCC_EXCEPTION_CODE: u32 = 0x2047_4343;
/// MSVC C++ exception code: `'msc' | 0xE000_0000`.
pub const MSVC_EXCEPTION_CODE: u32 = 0xE06D_7363;

/// Offset from `_Unwind_Exception*` back to the `__cxa_exception.exceptionType`
/// pointer as laid out by current libstdc++ (object at header+0x40, type at object-0x90
/// → type at header−0x50). Clean-room from public layout / binary observation.
const GCC_TYPEINFO_FROM_UNWIND_HDR: u64 = 0x50;
/// `adjustedPtr` sits immediately before `_Unwind_Exception` (see `__cxa_begin_catch`
/// reading `-8(%header)` on this mingw libstdc++).
const GCC_ADJUSTED_PTR_FROM_UNWIND_HDR: u64 = 8;
/// Thrown object storage is immediately after `_Unwind_Exception` (0x40 bytes) on
/// this libstdc++ (`__cxa_throw` uses `lea -0x40(%object)` for the header).
const GCC_OBJECT_FROM_UNWIND_HDR: u64 = 0x40;

/// A frame whose own handler has to be called to know what it does: WIE reads
/// the tables of the C++ compilers itself, but not those of .NET's nor the filters
/// of a C `__try`.
#[derive(Debug, Clone, Copy)]
pub struct HandlerFrame {
    /// The handler, a `PEXCEPTION_ROUTINE`.
    handler: u64,
    /// Whether it takes part in the search, and whether in the unwind.
    searches: bool,
    unwinds: bool,
    /// The rest is what its `DISPATCHER_CONTEXT` says.
    handler_data_va: u64,
    image_base: u64,
    function_va: u64,
    establisher: u64,
    /// The frame, stopped where it called into the throw.
    frame: UnwindContext,
    /// The frame that called it.
    caller: UnwindContext,
}

/// One step of the SEH continuation machine (guest-callable).
#[derive(Debug, Clone)]
pub enum SehStep {
    /// Call a guest UnwindMap action with `RDX = establisher`, or a destructor
    /// with `RCX = object`.
    Action {
        target: u64,
        establisher: u64,
        object: Option<u64>,
    },
    /// Call an MSVC catch funclet; on return, jump to RAX (continuation).
    MsvcCatch {
        handler: u64,
        /// The frame that catches, stopped where it called into the throw.
        frame: UnwindContext,
        catch: MsvcCatch,
        exception_object: u64,
        image_base: u64,
        throw_info: u64,
    },
    /// Call a frame's own handler for the exception that unwinds past it.
    Handler {
        at: HandlerFrame,
        throw: TebThrow,
        /// Set for the frame the unwind stops at.
        target: Option<UnwindTarget>,
    },
    /// The unwind reached its target: go on there.
    Resume {
        frame: UnwindContext,
        target: UnwindTarget,
    },
    /// Direct transfer (Mingw / Itanium landing pad).
    Jump {
        rip: u64,
        rsp: u64,
        gpr: [u64; 16],
        xmm: [u128; 16],
        /// Exception pointer for RAX (`_Unwind_Exception*` or object).
        rax: Option<u64>,
        /// Handler switch value for RDX (Itanium landing-pad selector).
        rdx: Option<u64>,
    },
}

/// Where `RtlUnwindEx` goes on, and what is in RAX there.
#[derive(Debug, Clone, Copy)]
pub struct UnwindTarget {
    ip: u64,
    return_value: u64,
}

/// In-progress SEH cleanup / catch sequence stored on [`WinApiState`].
#[derive(Debug, Clone, Default)]
pub struct SehPending {
    /// Remaining steps (front = next).
    pub steps: Vec<SehStep>,
    /// After a catch funclet returns, treat RAX as continuation IP.
    pub expect_catch_return: bool,
    /// FH4 continuation table of the running catch: a funclet RAX below 2
    /// indexes it rather than naming an address.
    pub catch_continuation: [u64; 2],
    /// The frame the running catch belongs to, where it continues.
    pub catch_frame: Option<UnwindContext>,
    /// What the running catch caught, which `throw;` throws again.
    pub caught: ThrowPayload,
    /// The catch or handler call this sequence interrupted: code called from
    /// either may throw and catch on its own.
    pub outer: Option<Box<SehPending>>,
    /// After an Itanium cleanup landing pad, guest calls `_Unwind_Resume` /
    /// `RtlUnwindEx` — continue with the next pending step.
    pub expect_cleanup_resume: bool,
    /// A Wine TEB handler (see [`TebSearchState`]) is mid-call; `steps` is
    /// empty and [`continue_pending`] resumes the chain search instead.
    pub teb_handler_return: Option<TebSearchState>,
    /// The frame that called `RtlUnwindEx`, when that is what this carries out.
    /// Every step runs below it.
    pub unwinding_from: Option<UnwindContext>,
    /// RSP once the guest call in flight has returned to the trampoline, which
    /// tells it from one that never will: a guest may resume elsewhere.
    pub returns_at: u64,
}

impl SehPending {
    /// Whether the guest call this waits for still runs once the stack is cut
    /// back to `rsp`.
    fn is_below(&self, engine: &mut dyn wie_cpu::CpuEngine, rsp: u64) -> bool {
        let slot = self.returns_at.saturating_sub(8);
        self.interrupted().is_some_and(|frame| rsp < frame.rsp)
            && rsp <= slot
            && read_arg_slot(engine, slot, 0) == Some(seh_continue_trampoline_va())
    }

    /// The frame a guest call this waits for was made on top of.
    fn interrupted(&self) -> Option<UnwindContext> {
        if let Some(teb) = &self.teb_handler_return {
            return Some(new_ctx(teb.throw.address, teb.throw_rsp, &teb.throw_ctx));
        }
        self.catch_frame
            .filter(|_frame| self.expect_catch_return)
            .or(self.unwinding_from)
    }

    /// The innermost interrupted call that outlives cutting the stack to `rsp`.
    fn outliving(self, engine: &mut dyn wie_cpu::CpuEngine, rsp: u64) -> Option<Box<Self>> {
        let mut pending = Some(Box::new(self));
        while let Some(call) = pending {
            if call.is_below(engine, rsp) {
                return Some(call);
            }
            pending = call.outer;
        }
        None
    }
}

/// The first handle `AddVectoredExceptionHandler` issues.
///
/// Non-zero and far from every other fake handle WIE hands out, so a guest that
/// stores it beside a `HMODULE` or a window handle cannot confuse the two.
pub const VECTORED_HANDLER_HANDLE_BASE: u64 = 0x0000_0000_6900_0000;

/// One guest vectored exception handler registered by
/// `AddVectoredExceptionHandler`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VectoredHandler {
    /// The handle the registration returned.
    pub handle: u64,
    /// The guest `PVECTORED_EXCEPTION_HANDLER` address.
    pub handler: u64,
    /// `First` — run before (`true`) or after (`false`) the SEH chain.
    pub first: bool,
}

/// The process's vectored exception handlers, in registration order.
///
/// Called before any frame's handler, as on Windows. .NET depends on it: a null
/// reference in compiled managed code is an access violation its vectored
/// handler turns into a `NullReferenceException`.
#[derive(Debug, Clone)]
pub struct VectoredHandlers {
    /// Registrations in the order they were added.
    pub entries: Vec<VectoredHandler>,
    /// The next handle to issue; a removed handle is never reissued.
    next_handle: u64,
    /// `SetUnhandledExceptionFilter`'s filter, asked last; 0 for none.
    pub unhandled_filter: u64,
}

impl Default for VectoredHandlers {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            next_handle: VECTORED_HANDLER_HANDLE_BASE,
            unhandled_filter: 0,
        }
    }
}

impl VectoredHandlers {
    /// Register `handler` and return the handle Windows would hand back.
    pub fn add(&mut self, handler: u64, first: bool) -> u64 {
        let handle = self.next_handle;
        self.next_handle = handle.saturating_add(1);
        self.entries.push(VectoredHandler {
            handle,
            handler,
            first,
        });
        handle
    }

    /// The handlers in the order an exception visits them: the ones registered
    /// as first, latest before earliest, then the others as they came.
    fn call_order(&self) -> Vec<u64> {
        let first = self.entries.iter().rev().filter(|entry| entry.first);
        let last = self.entries.iter().filter(|entry| !entry.first);
        first.chain(last).map(|entry| entry.handler).collect()
    }

    /// Remove the registration `handle` names; false when it was never issued.
    pub fn remove(&mut self, handle: u64) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.handle != handle);
        self.entries.len() != before
    }
}

// ═══════════════════════════════════════════════════════════════════════
// Entry points
// ═══════════════════════════════════════════════════════════════════════

/// `RaiseException` entry: throw site = return address of the API call.
///
/// Win64 ABI of `RaiseException` (kernel32):
/// ```text
/// RCX = dwExceptionCode
/// RDX = dwExceptionFlags
/// R8  = nNumberOfArguments
/// R9  = lpArguments  (ULONG_PTR*)
/// ```
///
/// Also accepts the internal/MSVC-style convention used by our
/// `_CxxThrowException` stub: RCX = `EXCEPTION_RECORD*` with code at `*RCX`
/// (high dword of code is never a canonical user VA, so we disambiguate).
pub fn dispatch_exception(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
) -> Result<WinApiHandlerResult> {
    let payload = read_raise_exception_payload(engine).unwrap_or_default();
    dispatch_exception_with_payload(engine, state, payload)
}

/// Recover C++ throw payload from `RaiseException` register arguments.
fn read_raise_exception_payload(engine: &mut dyn wie_cpu::CpuEngine) -> Result<ThrowPayload> {
    let rcx = engine.read_rcx()?;
    let r8 = engine.read_r8()?;
    let r9 = engine.read_r9()?;

    // Path A: standard WinAPI — RCX is the exception code (32-bit value).
    if rcx == u64::from(GCC_EXCEPTION_CODE) {
        let record_va = read_arg_slot(engine, r9, 0).unwrap_or(0);
        tracing::debug!(
            record_va = format_args!("{record_va:#x}"),
            n = r8,
            "seh GCC RaiseException (WinAPI args)"
        );
        return Ok(ThrowPayload {
            exception_object: record_va,
            throw_info: 0,
            gcc_throw: true,
        });
    }
    if rcx == u64::from(MSVC_EXCEPTION_CODE) {
        // Guest CRT may call RaiseException(0xE06D7363, flags, 3, &info).
        let object_va = read_arg_slot(engine, r9, 1).unwrap_or(0);
        let type_info_va = read_arg_slot(engine, r9, 2).unwrap_or(0);
        // Some layouts put magic in [0], object in [1], ThrowInfo in [2].
        let (exception_object, throw_info) = if type_info_va != 0 {
            (object_va, type_info_va)
        } else {
            // Fallback: [0]=obj [1]=throwinfo
            (
                read_arg_slot(engine, r9, 0).unwrap_or(0),
                read_arg_slot(engine, r9, 1).unwrap_or(0),
            )
        };
        return Ok(ThrowPayload {
            exception_object,
            throw_info,
            gcc_throw: false,
        });
    }

    // Path B: RCX points at an EXCEPTION_RECORD (our `_CxxThrowException` stub
    // and some internal paths). Codes live in the low 32 bits at *RCX.
    if rcx >= 0x10000 {
        let mut code_buf = [0u8; 4];
        if engine.mem_read(rcx, &mut code_buf).is_ok() {
            let code = u32::from_le_bytes(code_buf);
            if code == GCC_EXCEPTION_CODE {
                let mut arg0_bytes = [0u8; 8];
                // ExceptionInformation[0] at +32
                if engine
                    .mem_read(rcx.saturating_add(32), &mut arg0_bytes)
                    .is_ok()
                {
                    let record_va = u64::from_le_bytes(arg0_bytes);
                    return Ok(ThrowPayload {
                        exception_object: record_va,
                        throw_info: 0,
                        gcc_throw: true,
                    });
                }
            }
            if code == MSVC_EXCEPTION_CODE {
                let mut arg1_bytes = [0u8; 8];
                let mut arg2_bytes = [0u8; 8];
                if engine
                    .mem_read(rcx.saturating_add(40), &mut arg1_bytes)
                    .is_ok()
                    && engine
                        .mem_read(rcx.saturating_add(48), &mut arg2_bytes)
                        .is_ok()
                {
                    return Ok(ThrowPayload {
                        exception_object: u64::from_le_bytes(arg1_bytes),
                        throw_info: u64::from_le_bytes(arg2_bytes),
                        gcc_throw: false,
                    });
                }
            }
        }
    }

    Ok(ThrowPayload::default())
}

/// What a `throw;` throws: it raises with neither object nor `ThrowInfo`, and
/// means the exception of the innermost catch block that runs.
fn caught_again(state: &WinApiState, throw: &TebThrow) -> Option<ThrowPayload> {
    let [_magic, object, throw_info, ..] = throw.parameters;
    if throw.code != MSVC_EXCEPTION_CODE || object != 0 || throw_info != 0 {
        return None;
    }
    let tid = state.kernel.threads.current_tid();
    let mut pending = state.kernel.seh_pending.get(&tid);
    while let Some(call) = pending {
        if call.expect_catch_return {
            return Some(call.caught);
        }
        pending = call.outer.as_deref();
    }
    None
}

fn read_arg_slot(engine: &mut dyn wie_cpu::CpuEngine, args_base: u64, index: u64) -> Option<u64> {
    if args_base == 0 {
        return None;
    }
    let mut scratch = [0u8; 8];
    engine
        .mem_read(
            args_base.saturating_add(index.saturating_mul(8)),
            &mut scratch,
        )
        .ok()?;
    Some(u64::from_le_bytes(scratch))
}

/// Read `std::type_info*` from a GCC `__cxa_exception` given its `_Unwind_Exception*`.
fn gcc_thrown_typeinfo_from_mem(read_mem: &mut MemRead<'_>, unwind_exception: u64) -> Option<u64> {
    if unwind_exception == 0 {
        return None;
    }
    let type_slot = unwind_exception.saturating_sub(GCC_TYPEINFO_FROM_UNWIND_HDR);
    let mut scratch = [0u8; 8];
    read_mem(type_slot, &mut scratch).ok()?;
    let type_info_va = u64::from_le_bytes(scratch);
    if type_info_va == 0 {
        None
    } else {
        Some(type_info_va)
    }
}

/// Dispatch with an optional C++ throw payload (MSVC path).
pub fn dispatch_exception_with_payload(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    payload: ThrowPayload,
) -> Result<WinApiHandlerResult> {
    let tctx = engine.snapshot_thread_context();
    let rsp = engine.read_rsp()?;
    let mut ra_buf = [0u8; 8];
    engine
        .mem_read(rsp, &mut ra_buf)
        .map_err(|e| anyhow::anyhow!("RaiseException: failed to read return address: {e}"))?;
    let throw_rip = u64::from_le_bytes(ra_buf);
    let throw_rsp = rsp.saturating_add(8);
    let throw = read_raise_throw(engine, throw_rip)?;
    let payload = caught_again(state, &throw).unwrap_or(payload);

    dispatch_through_teb_frames(engine, state, tctx, throw, throw_rsp, payload)
}

/// Dispatch a hardware fault (access violation, divide-by-zero) through the
/// guest SEH handler chain.
///
/// Captures the thread context at the fault point, builds an `EXCEPTION_RECORD`
/// in guest memory so filter expressions can inspect it via `GetExceptionCode`,
/// and reuses the existing two-pass search + unwind machinery.
///
/// Returns `Ok(WinApiHandlerResult)` when a handler is found and the guest can
/// continue. Returns an error / `ExitThread` control signal when the exception
/// is unhandled.
pub fn dispatch_hardware_fault(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    exception_code: u32,
    fault_address: u64,
) -> Result<WinApiHandlerResult> {
    let tctx = engine.snapshot_thread_context();
    let throw_rsp = tctx.gpr.get(4).copied().unwrap_or(0);
    let throw_rip = tctx.rip;

    // Build a minimal EXCEPTION_RECORD on the guest stack so that
    // __except filter expressions can inspect it via GetExceptionCode().
    //
    // x64 EXCEPTION_RECORD layout (80 bytes):
    //   +0x00 ExceptionCode        (u32)
    //   +0x04 ExceptionFlags       (u32)  — 1 = noncontinuable
    //   +0x08 ExceptionRecord      (u64)  — chain
    //   +0x10 ExceptionAddress     (u64)  — RIP at fault
    //   +0x18 NumberParameters     (u32)
    //   +0x20 ExceptionInformation (u64 × 15)
    //
    // For ACCESS_VIOLATION:
    //   param[0] = 0 (read) or 1 (write)
    //   param[1] = faulting address
    let rec_va = throw_rsp.saturating_sub(128);
    let mut record = [0u8; 80];
    record[0..4].copy_from_slice(&exception_code.to_le_bytes());
    record[4..8].copy_from_slice(&1_u32.to_le_bytes()); // noncontinuable
    record[8..16].copy_from_slice(&0_u64.to_le_bytes()); // no chain
    record[16..24].copy_from_slice(&fault_address.to_le_bytes());
    record[24..28].copy_from_slice(&2_u32.to_le_bytes()); // NumberParameters
    record[32..40].copy_from_slice(&0_u64.to_le_bytes()); // param[0] = 0 (read)
    record[40..48].copy_from_slice(&fault_address.to_le_bytes()); // param[1] = addr
    drop(engine.mem_write(rec_va, &record));

    // Build an empty ThrowPayload — no C++ type info for hardware faults.
    // The __except filter is matched by `adjectives & 8 != 0` (frame handler).
    let payload = ThrowPayload::default();

    let throw = TebThrow {
        code: exception_code,
        flags: 0,
        address: throw_rip,
        parameter_count: 2,
        parameters: exception_parameters(&[0, fault_address]),
    };
    dispatch_through_teb_frames(engine, state, tctx, throw, throw_rsp, payload)
}

/// Continue a pending SEH sequence after a guest UnwindMap action or catch funclet returns.
pub fn continue_pending(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
) -> Result<WinApiHandlerResult> {
    let tid = state.kernel.threads.current_tid();
    let mut pending = state
        .kernel
        .seh_pending
        .remove(&tid)
        .ok_or_else(|| anyhow::anyhow!("SEH continue trampoline with no pending work"))?;

    if let Some(teb) = pending.teb_handler_return.take() {
        resume_outer(state, tid, pending.outer.take());
        return resume_teb_handler(engine, state, teb);
    }

    if pending.expect_catch_return {
        // MSVC catch funclet returned: RAX = continuation IP inside the catching function.
        let mut cont = engine.read_rax()?;
        pending.expect_catch_return = false;
        // FH4 funclets may return an index into the handler's continuation table.
        if let Some(&mapped) = usize::try_from(cont)
            .ok()
            .and_then(|i| pending.catch_continuation.get(i))
            && mapped != 0
        {
            cont = mapped;
        }
        if cont == 0 || cont >= 0x8000_0000_0000 {
            state.kernel.seh_pending.insert(tid, pending);
            return Err(anyhow::anyhow!(
                "MSVC catch funclet returned invalid continuation RAX={cont:#x}"
            ));
        }
        tracing::debug!(
            cont = format_args!("{cont:#x}"),
            "seh catch funclet continuation"
        );
        let frame_rsp = pending.catch_frame.map_or(0, |frame| frame.rsp);
        engine.write_rsp(frame_rsp)?;
        engine.write_rip(cont)?;
        if pending.steps.is_empty() {
            resume_outer(state, tid, pending.outer.take());
            return Ok(WinApiHandlerResult {
                return_address: cont,
                return_value: 0,
            });
        }
        // Unusual: more steps after catch — keep going.
        state.kernel.seh_pending.insert(tid, pending);
        return run_next_step(engine, state);
    }

    if pending.expect_cleanup_resume {
        pending.expect_cleanup_resume = false;
        tracing::debug!(
            remaining = pending.steps.len(),
            "seh cleanup _Unwind_Resume → next step"
        );
        state.kernel.seh_pending.insert(tid, pending);
        return run_next_step(engine, state);
    }

    state.kernel.seh_pending.insert(tid, pending);
    run_next_step(engine, state)
}

/// Put back the catch a finished sequence interrupted.
fn resume_outer(state: &mut WinApiState, tid: u32, outer: Option<Box<SehPending>>) {
    if let Some(outer) = outer {
        drop(state.kernel.seh_pending.insert(tid, *outer));
    }
}

/// True when a cleanup landing pad is in progress and `_Unwind_Resume`/`RtlUnwindEx`
/// should drain the next [`SehPending`] step instead of a generic forced unwind.
#[must_use]
pub fn has_cleanup_resume(state: &WinApiState) -> bool {
    let tid = state.kernel.threads.current_tid();
    state
        .kernel
        .seh_pending
        .get(&tid)
        .is_some_and(|p| p.expect_cleanup_resume && !p.steps.is_empty())
}

/// `RtlUnwindEx`-style forced unwind to `target_ip` (and optional target frame RSP).
///
/// When an Itanium cleanup pad left [`SehPending::expect_cleanup_resume`], drain
/// the next planned step (usually the real catch) instead of a blind unwind.
pub fn forced_unwind_to(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    target_ip: u64,
    target_frame_rsp: Option<u64>,
    exception_record: u64,
    return_value: u64,
) -> Result<WinApiHandlerResult> {
    if let Some(buffer) = crate::ntdll::rtl::longjump_buffer(engine, exception_record)
        && let Some(result) =
            crate::ntdll::rtl::resume_at_jump_buffer(engine, buffer, return_value)?
    {
        return Ok(result);
    }
    // Wine's `__wine_rtl_unwind` unwinds its own TEB frame, not a native one:
    // the target is a member of the thread's `EXCEPTION_REGISTRATION_RECORD`
    // chain, so pop the chain to it and resume at the target IP instead of
    // walking `.pdata` (which knows nothing about that frame).
    if let Some(target) = target_frame_rsp
        && teb_frame_is_registered(engine, target)
    {
        return unwind_to_teb_frame(engine, state, target, target_ip, return_value);
    }
    if has_cleanup_resume(state) {
        return continue_pending(engine, state);
    }
    if target_ip == 0 && target_frame_rsp.is_none() {
        let return_address = engine.return_from_win64_api(return_value)?;
        return Ok(WinApiHandlerResult {
            return_address,
            return_value,
        });
    }

    let tctx = engine.snapshot_thread_context();
    let rsp = engine.read_rsp()?;
    let mut ra_buf = [0u8; 8];
    engine
        .mem_read(rsp, &mut ra_buf)
        .map_err(|e| anyhow::anyhow!("RtlUnwindEx: failed to read return address: {e}"))?;
    let start_rip = u64::from_le_bytes(ra_buf);
    let start_rsp = rsp.saturating_add(8);

    let throw = read_exception_record(engine, exception_record).unwrap_or(TebThrow {
        code: STATUS_UNWIND,
        address: start_rip,
        ..TebThrow::default()
    });
    let caller = new_ctx(start_rip, start_rsp, &tctx);
    let (frame, steps) = plan_forced_unwind(
        engine,
        state,
        caller,
        &throw,
        target_frame_rsp,
        UnwindTarget {
            ip: target_ip,
            return_value,
        },
    )?;
    if steps.is_empty() {
        return resume_unwound(
            engine,
            state,
            &frame,
            UnwindTarget {
                ip: target_ip,
                return_value,
            },
        );
    }
    let tid = state.kernel.threads.current_tid();
    let outer = state.kernel.seh_pending.remove(&tid).map(Box::new);
    let pending = SehPending {
        steps,
        outer,
        unwinding_from: Some(caller),
        ..SehPending::default()
    };
    drop(state.kernel.seh_pending.insert(tid, pending));
    run_next_step(engine, state)
}

/// The frame an `RtlUnwindEx` ends in, and what to call on the way there.
///
/// shortcut: Mingw cleanup pads are left out; run them when a guest unwinds past
/// such a frame with something other than a C++ exception.
fn plan_forced_unwind(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &WinApiState,
    caller: UnwindContext,
    throw: &TebThrow,
    target_frame: Option<u64>,
    target: UnwindTarget,
) -> Result<(UnwindContext, Vec<SehStep>)> {
    let mut read = |va: u64, scratch: &mut [u8]| {
        engine
            .mem_read(va, scratch)
            .map_err(|_e| exception::ReadError::Unmapped)
    };
    let mut steps = Vec::new();
    let mut frame = caller;
    let mut interrupted = state
        .kernel
        .seh_pending
        .get(&state.kernel.threads.current_tid());
    for _ in 0..MAX_FRAMES {
        if target_frame.is_some_and(|at| frame.rsp == at)
            && exception::lookup_function_entry(&state.kernel.sync, frame.rip).is_none()
        {
            break;
        }
        let (unwound, handler_data) =
            unwind_through_calls(&mut read, state, &mut frame, &mut interrupted)?;
        if target_frame.is_some_and(|at| frame.rsp == at || unwound.establisher == at) {
            if let Some(at) = unwound.handler.filter(|at| at.unwinds) {
                steps.push(SehStep::Handler {
                    at,
                    throw: *throw,
                    target: Some(target),
                });
            }
            break;
        }
        if unwound.ctx.rip == 0 {
            break;
        }
        plan_frame_cleanup(
            &mut read,
            &mut steps,
            &frame,
            &unwound,
            handler_data,
            throw,
            ThrowPayload::default(),
        );
        frame = unwound.ctx;
        if target.ip != 0 && frame.rip == target.ip {
            break;
        }
    }
    steps.retain(|step| !matches!(step, SehStep::Jump { .. }));
    if !steps.is_empty() {
        steps.push(SehStep::Resume { frame, target });
    }
    Ok((frame, steps))
}

/// Go on in the frame an unwind ended in.
fn resume_unwound(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    frame: &UnwindContext,
    target: UnwindTarget,
) -> Result<WinApiHandlerResult> {
    let tid = state.kernel.threads.current_tid();
    let outer = state
        .kernel
        .seh_pending
        .remove(&tid)
        .and_then(|pending| pending.outliving(engine, frame.rsp));
    resume_outer(state, tid, outer);
    let mut ctx = engine.snapshot_thread_context();
    ctx.gpr = frame.gpr;
    ctx.xmm = frame.xmm;
    ctx.rip = if target.ip != 0 { target.ip } else { frame.rip };
    ctx.gpr[4] = frame.rsp;
    engine.restore_thread_context(&ctx);
    engine.write_rip(ctx.rip)?;
    engine.write_rsp(frame.rsp)?;
    engine.write_rax(target.return_value)?;
    Ok(WinApiHandlerResult {
        return_address: ctx.rip,
        return_value: target.return_value,
    })
}

// ═══════════════════════════════════════════════════════════════════════
// Pass 1 — Search + plan pass-2 steps
// ═══════════════════════════════════════════════════════════════════════

struct HandlerFound {
    landing_pad: u64,
    catch_ctx: UnwindContext,
    exception_object: Option<u64>,
    msvc: Option<MsvcCatch>,
    image_base: u64,
    /// Itanium landing-pad switch value (RDX); `None` for MSVC funclets.
    switch_value: Option<u64>,
}

/// What the walk over the native frames found.
struct NativeSearch {
    /// The frame that catches, and the cleanups on the way there.
    found: Option<(HandlerFound, Vec<SehStep>)>,
    /// The frames before it whose own handler may still take the exception.
    asked: Vec<HandlerFrame>,
}

/// Pass 1: walk the native frames and plan pass 2.
///
/// No frame `found` is "no native frame claims it", which is *not* the end of the
/// search on Windows: a Wine TEB frame may still be waiting above the throw
/// (see [`dispatch_through_teb_frames`]). Only the fall-through
/// ([`finish_native`]) turns it into the unhandled-exception error.
fn search_and_plan_opt(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &WinApiState,
    tctx: &ThreadContext,
    throw_rsp: u64,
    throw: &TebThrow,
    payload: ThrowPayload,
) -> Result<NativeSearch> {
    let mut asked: Vec<HandlerFrame> = Vec::new();
    let mut read = |va: u64, scratch: &mut [u8]| {
        engine
            .mem_read(va, scratch)
            .map_err(|_e| exception::ReadError::Unmapped)
    };
    let mut frame = new_ctx(throw.address, throw_rsp, tctx);
    let mut action_steps: Vec<SehStep> = Vec::new();
    let thrown_typeinfo = if payload.gcc_throw {
        gcc_thrown_typeinfo_from_mem(&mut read, payload.exception_object)
    } else {
        None
    };

    // The guest calls WIE made and waits for, innermost first. The stack goes on
    // below them, in the frame each one interrupted.
    let mut interrupted = state
        .kernel
        .seh_pending
        .get(&state.kernel.threads.current_tid());

    for i in 0..MAX_FRAMES {
        tracing::debug!(
            frame = i,
            rip = format_args!("{:#x}", frame.rip),
            "seh search frame"
        );
        let (unwound, handler_data) =
            unwind_through_calls(&mut read, state, &mut frame, &mut interrupted)?;

        if let Some(hdata) = handler_data
            && let Some(resolved) = resolve_landing_pad(
                &mut read,
                frame.rip,
                &unwound,
                hdata,
                payload,
                thrown_typeinfo,
            )
        {
            tracing::debug!(
                frame = i,
                landing_pad = format_args!("{:#x}", resolved.landing_pad),
                disp_catch_obj = resolved.msvc.as_ref().map_or(0, |m| m.disp_catch_obj),
                switch = resolved.switch_value.unwrap_or(0),
                "seh found landing pad"
            );

            // Catch-frame UnwindMap: destroy locals with state > try_low.
            if let Some(msvc) = resolved.msvc {
                let acts = msvc_eh::collect_unwind_actions(
                    &mut read,
                    unwound.image_base,
                    msvc.func_info.unwind_map_rva,
                    msvc.func_info.max_state,
                    msvc.state,
                    msvc.try_low,
                );
                for a in acts {
                    action_steps.push(SehStep::Action {
                        target: unwound.image_base.saturating_add(u64::from(a)),
                        establisher: frame.rsp,
                        object: None,
                    });
                }
                push_fh4_unwind(
                    &mut read,
                    &mut action_steps,
                    unwound.image_base,
                    frame.rsp,
                    msvc.fh4_unwind_map_rva,
                    (msvc.state, msvc.try_low),
                );
            }

            let handler = HandlerFound {
                landing_pad: resolved.landing_pad,
                catch_ctx: frame,
                exception_object: if payload.exception_object != 0 {
                    Some(payload.exception_object)
                } else {
                    None
                },
                msvc: resolved.msvc,
                image_base: unwound.image_base,
                switch_value: resolved.switch_value,
            };
            return Ok(NativeSearch {
                found: Some((handler, action_steps)),
                asked,
            });
        }

        plan_frame_cleanup(
            &mut read,
            &mut action_steps,
            &frame,
            &unwound,
            handler_data,
            throw,
            payload,
        );
        asked.extend(unwound.handler.filter(|at| at.searches));

        frame = unwound.ctx;
        if frame.rip == 0 || frame.rsp == 0 {
            break;
        }
    }
    Ok(NativeSearch { found: None, asked })
}

/// [`unwind_one`], also across the guest calls WIE made and waits for, innermost
/// first in `interrupted`: the stack goes on below such a call in the frame it
/// interrupted.
fn unwind_through_calls(
    read: &mut MemRead<'_>,
    state: &WinApiState,
    frame: &mut UnwindContext,
    interrupted: &mut Option<&SehPending>,
) -> Result<(Unwound, Option<u32>)> {
    let (mut unwound, handler_data) = unwind_one(read, state, frame)?;
    if unwound.ctx.rip != seh_continue_trampoline_va() {
        return Ok((unwound, handler_data));
    }
    while let Some(call) = *interrupted {
        *interrupted = call.outer.as_deref();
        let Some(below) = call
            .interrupted()
            .filter(|_frame| call.returns_at == unwound.ctx.rsp)
        else {
            continue;
        };
        if call.expect_catch_return {
            // A catch block is part of the function it belongs to: its position
            // there says what is still to be destroyed or caught, in that
            // function's frame, and the caller of both comes next.
            unwound.ctx = unwind_one(read, state, &below)?.0.ctx;
            *frame = UnwindContext {
                rip: frame.rip,
                ..below
            };
        } else {
            unwound.ctx = below;
        }
        break;
    }
    Ok((unwound, handler_data))
}

/// Plan what an exception does to a frame it passes: MSVC destructor calls, a
/// Mingw cleanup pad, or a call of the frame's own handler.
fn plan_frame_cleanup(
    read: &mut MemRead<'_>,
    action_steps: &mut Vec<SehStep>,
    frame: &UnwindContext,
    unwound: &Unwound,
    handler_data: Option<u32>,
    throw: &TebThrow,
    payload: ThrowPayload,
) {
    if let Some(at) = unwound.handler
        && at.unwinds
    {
        action_steps.push(SehStep::Handler {
            at,
            throw: *throw,
            target: None,
        });
    }
    let Some(hdata) = handler_data else {
        return;
    };
    let candidates = exception::language_data_candidates(
        unwound.image_base,
        unwound.unwind_va,
        hdata,
        unwound.exception_data_va,
    );
    let mut saw_msvc = false;
    for &fi_va in &candidates {
        if let Some(info) = msvc_eh::parse_func_info(read, fi_va) {
            if let Some(st) = msvc_eh::state_for_ip(read, unwound.image_base, &info, frame.rip) {
                let acts = msvc_eh::collect_unwind_actions(
                    read,
                    unwound.image_base,
                    info.unwind_map_rva,
                    info.max_state,
                    st,
                    -1,
                );
                for a in acts {
                    action_steps.push(SehStep::Action {
                        target: unwound.image_base.saturating_add(u64::from(a)),
                        establisher: frame.rsp,
                        object: None,
                    });
                }
            }
            saw_msvc = true;
            break;
        }
        if let Some((unwind_map_rva, st)) = msvc_eh::fh4_frame_state(
            read,
            unwound.image_base,
            fi_va,
            unwound.entry.begin_va(unwound.image_base),
            unwound.entry.end_va(unwound.image_base),
            frame.rip,
        ) {
            push_fh4_unwind(
                read,
                action_steps,
                unwound.image_base,
                frame.rsp,
                unwind_map_rva,
                (st, -1),
            );
            saw_msvc = true;
            break;
        }
    }
    if !saw_msvc {
        // Mingw intermediate cleanup landing pad (action_index == 0).
        let func_start = unwound.entry.begin_va(unwound.image_base);
        for &lsda_va in &candidates {
            // An `FuncInfo4` can pass for a GCC table, whose first byte
            // is always `DW_EH_PE_omit` in what GCC and Clang emit.
            let mut first = [0u8; 1];
            if payload.throw_info != 0 && (read(lsda_va, &mut first).is_err() || first != [0xff]) {
                continue;
            }
            if let Some(c) = exception::find_cleanup_landing_pad(
                read,
                lsda_va,
                unwound.image_base,
                func_start,
                frame.rip,
            ) {
                action_steps.push(SehStep::Jump {
                    rip: c.landing_pad,
                    rsp: frame.rsp,
                    gpr: frame.gpr,
                    xmm: frame.xmm,
                    rax: if payload.exception_object != 0 {
                        Some(payload.exception_object)
                    } else {
                        None
                    },
                    rdx: Some(0),
                });
                break;
            }
        }
    }
}

/// Plan the destructor calls of one FH4 frame, from its state down to another.
fn push_fh4_unwind(
    read_mem: &mut MemRead<'_>,
    steps: &mut Vec<SehStep>,
    image_base: u64,
    establisher: u64,
    unwind_map_rva: u32,
    (from_state, to_state): (i32, i32),
) {
    let calls = msvc_eh::fh4_unwind_calls(
        read_mem,
        image_base,
        unwind_map_rva,
        establisher,
        from_state,
        to_state,
    );
    steps.extend(calls.into_iter().map(|call| SehStep::Action {
        target: call.target,
        establisher,
        object: call.object,
    }));
}

/// The search pass walked every frame and none takes the exception: Windows'
/// unhandled-exception path, which ends the process rather than the emulator
/// failing an API. Typed so `RaiseException` can tell it from a broken walk.
#[derive(Debug)]
pub struct NoHandlerFound {
    pub code: u32,
    pub throw_rip: u64,
    pub exception_object: u64,
}

impl std::fmt::Display for NoHandlerFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "RaiseException: no handler found (throw_rip={:#x}, pExceptionObject={:#x})",
            self.throw_rip, self.exception_object
        )
    }
}

impl std::error::Error for NoHandlerFound {}

struct ResolvedPad {
    landing_pad: u64,
    msvc: Option<MsvcCatch>,
    switch_value: Option<u64>,
}

fn begin_or_finish(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    handler: &HandlerFound,
    mut action_steps: Vec<SehStep>,
    payload: ThrowPayload,
) -> Result<WinApiHandlerResult> {
    // Append terminal transfer step.
    if let Some(msvc) = handler.msvc {
        let object_va = handler.exception_object.unwrap_or(0);
        action_steps.push(SehStep::MsvcCatch {
            handler: handler.landing_pad,
            frame: handler.catch_ctx,
            catch: msvc,
            exception_object: object_va,
            image_base: handler.image_base,
            throw_info: payload.throw_info,
        });
    } else {
        action_steps.push(SehStep::Jump {
            rip: handler.landing_pad,
            rsp: handler.catch_ctx.rsp,
            gpr: handler.catch_ctx.gpr,
            xmm: handler.catch_ctx.xmm,
            rax: handler.exception_object,
            rdx: handler.switch_value,
        });
    }

    let tid = state.kernel.threads.current_tid();
    // A catch block still running further up the stack goes on afterwards; one
    // this exception unwinds past is over.
    let outer = state
        .kernel
        .seh_pending
        .remove(&tid)
        .and_then(|pending| pending.outliving(engine, handler.catch_ctx.rsp));
    state.kernel.seh_pending.insert(
        tid,
        SehPending {
            steps: action_steps,
            outer,
            ..SehPending::default()
        },
    );
    run_next_step(engine, state)
}

fn run_next_step(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
) -> Result<WinApiHandlerResult> {
    let tid = state.kernel.threads.current_tid();
    let pending = state
        .kernel
        .seh_pending
        .get_mut(&tid)
        .ok_or_else(|| anyhow::anyhow!("SEH run_next_step with empty pending"))?;

    if pending.steps.is_empty() {
        state.kernel.seh_pending.remove(&tid);
        return Err(anyhow::anyhow!("SEH pending queue empty"));
    }

    let step = pending.steps.remove(0);
    if let Some(caller) = pending.unwinding_from {
        engine.write_rsp(caller.rsp.saturating_sub(8))?;
    }
    match step {
        SehStep::Handler { at, throw, target } => {
            let mut registers = engine.snapshot_thread_context();
            registers.gpr = at.frame.gpr;
            registers.xmm = at.frame.xmm;
            let target_flag = target.map_or(0, |target| {
                registers.gpr[0] = target.return_value;
                EXCEPTION_TARGET_UNWIND
            });
            let record_va = engine
                .read_rsp()?
                .saturating_sub(TEB_SCRATCH_GAP)
                .saturating_sub(span(EXCEPTION_RECORD_SIZE))
                & !0xf;
            let throw = TebThrow {
                flags: throw.flags | EXCEPTION_UNWINDING | target_flag,
                ..throw
            };
            write_exception_record(engine, record_va, &throw)?;
            let target_ip = target.map_or(0, |target| target.ip);
            let called = call_frame_handler(
                engine, &at, record_va, None, &registers, &at.frame, target_ip,
            )?;
            note_call(engine, state)?;
            Ok(called)
        }
        SehStep::Resume { frame, target } => resume_unwound(engine, state, &frame, target),
        SehStep::Action {
            target,
            establisher,
            object,
        } => {
            tracing::debug!(
                target = format_args!("{target:#x}"),
                establisher = format_args!("{establisher:#x}"),
                object = format_args!("{:#x}", object.unwrap_or(0)),
                "seh UnwindMap action call"
            );
            if let Some(object) = object {
                engine.write_rcx(object)?;
            }
            setup_guest_call(engine, target, establisher)?;
            Ok(WinApiHandlerResult {
                return_address: target,
                return_value: 0,
            })
        }
        SehStep::MsvcCatch {
            handler,
            frame,
            catch,
            exception_object,
            image_base,
            throw_info,
        } => {
            // Restore catch-frame nonvolatiles, place object, CALL funclet. The
            // funclet runs below the throw, not on its own frame: the exception
            // object is a local of the thrower and would be overwritten.
            let establisher = frame.rsp;
            let mut tctx = engine.snapshot_thread_context();
            let rsp = tctx.gpr[4];
            tctx.gpr = frame.gpr;
            tctx.xmm = frame.xmm;
            tctx.gpr[4] = rsp;
            tctx.rip = handler;
            engine.restore_thread_context(&tctx);
            engine.write_rsp(rsp)?;
            engine.write_rdx(establisher)?;
            if exception_object != 0 {
                place_msvc_catch_object(
                    engine,
                    establisher,
                    image_base,
                    &catch,
                    exception_object,
                    throw_info,
                )?;
            }
            pending.expect_catch_return = true;
            pending.catch_continuation = catch.continuation;
            pending.catch_frame = Some(frame);
            pending.caught = ThrowPayload {
                exception_object,
                throw_info,
                gcc_throw: false,
            };
            tracing::debug!(
                handler = format_args!("{handler:#x}"),
                establisher = format_args!("{establisher:#x}"),
                "seh MSVC catch funclet call"
            );
            setup_guest_call(engine, handler, establisher)?;
            note_call(engine, state)?;
            Ok(WinApiHandlerResult {
                return_address: handler,
                return_value: exception_object,
            })
        }
        SehStep::Jump {
            rip,
            rsp,
            gpr,
            xmm,
            rax,
            rdx,
        } => {
            // Intermediate cleanup pads end in `_Unwind_Resume`; keep remaining
            // steps and mark expect_cleanup_resume so RtlUnwindEx continues us.
            let more = !pending.steps.is_empty();
            if more {
                pending.expect_cleanup_resume = true;
            }
            // Drop the borrow before clearing pending on the terminal jump.
            let cleanup_resume = more;
            if !more {
                let outer = pending.outer.take();
                state.kernel.seh_pending.remove(&tid);
                resume_outer(state, tid, outer);
            }
            let mut tctx = engine.snapshot_thread_context();
            tctx.gpr = gpr;
            tctx.xmm = xmm;
            tctx.gpr[4] = rsp;
            tctx.rip = rip;
            engine.restore_thread_context(&tctx);
            engine.write_rip(rip)?;
            engine.write_rsp(rsp)?;
            if let Some(record_va) = rax {
                // Personality normally sets `__cxa_exception.adjustedPtr` to the
                // (possibly base-adjusted) thrown object before entering the pad.
                let object = record_va.saturating_add(GCC_OBJECT_FROM_UNWIND_HDR);
                let adj_slot = record_va.saturating_sub(GCC_ADJUSTED_PTR_FROM_UNWIND_HDR);
                if let Err(e) = engine.mem_write(adj_slot, &object.to_le_bytes()) {
                    tracing::warn!(
                        slot = format_args!("{adj_slot:#x}"),
                        "seh GCC adjustedPtr write failed: {e}"
                    );
                }
                engine.write_rax(record_va)?;
            }
            if let Some(sv) = rdx {
                engine.write_rdx(sv)?;
            }
            tracing::debug!(
                rip = format_args!("{rip:#x}"),
                rsp = format_args!("{rsp:#x}"),
                rax = format_args!("{:#x}", rax.unwrap_or(0)),
                rdx = format_args!("{:#x}", rdx.unwrap_or(0)),
                cleanup_resume,
                "seh Itanium landing pad jump"
            );
            Ok(WinApiHandlerResult {
                return_address: rip,
                return_value: rax.unwrap_or(0),
            })
        }
    }
}

/// Set up a Win64 CALL to `target` with `RDX = establisher`.
///
/// Return address is the SEH continue trampoline. Entry RSP ≡ 8 (mod 16).
fn setup_guest_call(
    engine: &mut dyn wie_cpu::CpuEngine,
    target: u64,
    establisher: u64,
) -> Result<()> {
    let cont = seh_continue_trampoline_va();
    // Use stack below current RSP; keep 32-byte shadow above the RA slot
    // (higher addresses) by only placing the RA at rsp_entry.
    let mut rsp = engine.read_rsp()?;
    // Ensure entry RSP % 16 == 8 (post-CALL alignment).
    rsp = rsp.saturating_sub(8);
    if rsp & 0xf != 8 {
        rsp = rsp.saturating_sub(8);
    }
    engine
        .mem_write(rsp, &cont.to_le_bytes())
        .map_err(|e| anyhow::anyhow!("SEH call RA write: {e}"))?;
    engine.write_rsp(rsp)?;
    engine.write_rdx(establisher)?;
    engine.write_rip(target)?;
    Ok(())
}

fn place_msvc_catch_object(
    engine: &mut dyn wie_cpu::CpuEngine,
    establisher: u64,
    image_base: u64,
    msvc: &MsvcCatch,
    exception_object: u64,
    throw_info: u64,
) -> Result<()> {
    let Some(slot) = msvc_eh::catch_object_address(establisher, msvc) else {
        return Ok(());
    };

    if msvc_eh::catch_is_reference(msvc.adjectives) || msvc.type_rva == 0 {
        engine
            .mem_write(slot, &exception_object.to_le_bytes())
            .map_err(|e| anyhow::anyhow!("MSVC catch object (ref) write at {slot:#x}: {e}"))?;
        tracing::debug!(
            slot = format_args!("{slot:#x}"),
            object_va = format_args!("{exception_object:#x}"),
            "seh MSVC catch object pointer placed"
        );
        return Ok(());
    }

    let mut read = |va: u64, scratch: &mut [u8]| {
        engine
            .mem_read(va, scratch)
            .map_err(|_e| exception::ReadError::Unmapped)
    };
    let size = msvc_eh::throw_object_size(&mut read, image_base, throw_info).unwrap_or(0);
    let copy_len = usize::try_from(size).unwrap_or(0);
    let copy_len = if copy_len > 0 && copy_len <= 256 {
        copy_len
    } else {
        0
    };
    if copy_len > 0 {
        let mut scratch = vec![0u8; copy_len];
        engine
            .mem_read(exception_object, &mut scratch)
            .map_err(|e| anyhow::anyhow!("MSVC catch object read: {e}"))?;
        engine
            .mem_write(slot, &scratch)
            .map_err(|e| anyhow::anyhow!("MSVC catch object (value) write at {slot:#x}: {e}"))?;
    } else {
        engine
            .mem_write(slot, &exception_object.to_le_bytes())
            .map_err(|e| anyhow::anyhow!("MSVC catch object (ptr fallback) at {slot:#x}: {e}"))?;
    }
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════
// Unwind one frame
// ═══════════════════════════════════════════════════════════════════════

struct Unwound {
    /// The frame's own handler, when only calling it tells what it does.
    handler: Option<HandlerFrame>,
    /// What the target of an `RtlUnwindEx` names the frame by.
    establisher: u64,
    ctx: UnwindContext,
    image_base: u64,
    entry: exception::RuntimeFunction,
    unwind_va: u64,
    exception_data_va: Option<u64>,
}

fn unwind_one(
    read_mem: &mut MemRead<'_>,
    state: &WinApiState,
    current: &UnwindContext,
) -> Result<(Unwound, Option<u32>)> {
    let Some(entry) = exception::lookup_function_entry(&state.kernel.sync, current.rip) else {
        let mut scratch = [0u8; 8];
        read_mem(current.rsp, &mut scratch).map_err(|e| {
            anyhow::anyhow!(
                "leaf unwind: stack unreadable at {:#x} ({e:?})",
                current.rsp
            )
        })?;
        let caller = UnwindContext {
            rip: u64::from_le_bytes(scratch),
            rsp: current.rsp.saturating_add(8),
            gpr: current.gpr,
            xmm: current.xmm,
        };
        return Ok((
            Unwound {
                handler: None,
                establisher: current.rsp,
                ctx: caller,
                image_base: 0,
                entry: dummy_entry(),
                unwind_va: 0,
                exception_data_va: None,
            },
            None,
        ));
    };
    let unwind_va = entry
        .image_base
        .saturating_add(u64::from(entry.entry.unwind_data));
    let result = exception::virtual_unwind(read_mem, entry.image_base, entry.entry, *current)
        .map_err(|e| anyhow::anyhow!("virtual_unwind failed at rip={:#x} ({e:?})", current.rip))?;
    let handler = result
        .handler_rva
        .filter(|rva| {
            state.kernel.sync.is_runtime_code(entry.image_base)
                || (has_scope_table(read_mem, &entry, result.exception_data_va)
                    && !is_host_import(read_mem, entry.image_base.saturating_add(u64::from(*rva))))
        })
        .map(|rva| HandlerFrame {
            handler: entry.image_base.saturating_add(u64::from(rva)),
            searches: result.handler_flags & exception::UnwindInfo::FLAG_EHANDLER != 0,
            unwinds: result.handler_flags & exception::UnwindInfo::FLAG_UHANDLER != 0,
            handler_data_va: result.exception_data_va.unwrap_or(0),
            image_base: entry.image_base,
            function_va: state.kernel.sync.function_entry_va(&entry),
            establisher: result.establisher,
            frame: *current,
            caller: result.ctx,
        });
    // Its tables would only be misread as a C++ compiler's.
    let handler_data = result.handler_data.filter(|_data| handler.is_none());
    Ok((
        Unwound {
            handler,
            establisher: result.establisher,
            ctx: result.ctx,
            image_base: entry.image_base,
            entry: *entry.entry,
            unwind_va,
            exception_data_va: result.exception_data_va,
        },
        handler_data,
    ))
}

/// Whether a frame's handler data is the `SCOPE_TABLE_AMD64` of a C `__try`: a
/// count, then the begin, end, filter and target of each block. The filters are
/// the program's functions, and `__C_specific_handler`, also below the wrappers
/// the C runtime puts around it, is what calls them.
fn has_scope_table(
    read_mem: &mut MemRead<'_>,
    entry: &exception::FunctionEntry<'_>,
    data_va: Option<u64>,
) -> bool {
    let mut table = [0_u8; 20];
    if data_va.is_none_or(|at| read_mem(at, &mut table).is_err()) {
        return false;
    }
    let mut fields = table
        .as_chunks::<4>()
        .0
        .iter()
        .map(|raw| u32::from_le_bytes(*raw));
    let mut field = || fields.next().unwrap_or(0);
    let (count, begin, end, filter) = (field(), field(), field(), field());
    // What the C++ compilers put there instead starts with an RVA or with the
    // `0xff` of a GCC table, either of them no count.
    (1..0x1000).contains(&count)
        && begin < end
        && begin >= entry.entry.begin_address
        && end <= entry.entry.end_address
        && filter != 0
}

/// Whether the code at `va` only jumps to a function WIE serves on the host.
fn is_host_import(read_mem: &mut MemRead<'_>, va: u64) -> bool {
    let mut jump = [0_u8; 6];
    let mut slot = [0_u8; 8];
    if read_mem(va, &mut jump).is_err() {
        return false;
    }
    let [0xff, 0x25, offset @ ..] = jump else {
        return false;
    };
    let offset = i64::from(i32::from_le_bytes(offset));
    let slot_va = va.wrapping_add(6).wrapping_add_signed(offset);
    read_mem(slot_va, &mut slot).is_ok()
        && crate::decode_fake_va(u64::from_le_bytes(slot)).is_some()
}

/// The guest call stack at the engine's current context, innermost first, as
/// `(rip, rsp)` per frame, for fault reports.
///
/// Walks the registered `.pdata` the way the exception dispatcher does, so a
/// frame without unwind info is treated as a leaf. Stops at the first frame it
/// cannot unwind, at a zero `rip`, or after `max_frames`.
pub fn guest_backtrace(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &WinApiState,
    max_frames: usize,
) -> Vec<(u64, u64)> {
    let tctx = engine.snapshot_thread_context();
    let mut frame = new_ctx(tctx.rip, tctx.gpr[4], &tctx);
    let mut read = |va: u64, scratch: &mut [u8]| {
        engine
            .mem_read(va, scratch)
            .map_err(|_e| exception::ReadError::Unmapped)
    };
    let mut frames = vec![(frame.rip, frame.rsp)];
    while frames.len() < max_frames {
        let Ok((unwound, _)) = unwind_one(&mut read, state, &frame) else {
            break;
        };
        // A frame that did not move would repeat forever.
        if unwound.ctx.rip == 0 || unwound.ctx.rsp <= frame.rsp {
            break;
        }
        frame = unwound.ctx;
        frames.push((frame.rip, frame.rsp));
        // Past the faulting frame, code without unwind info (hand-written or
        // generated stubs) is not a leaf: guessing would print stack words as
        // frames.
        if exception::lookup_function_entry(&state.kernel.sync, frame.rip).is_none() {
            break;
        }
    }
    frames
}

fn dummy_entry() -> exception::RuntimeFunction {
    exception::RuntimeFunction {
        begin_address: 0,
        end_address: 0,
        unwind_data: 0,
    }
}

fn new_ctx(rip: u64, rsp: u64, tctx: &ThreadContext) -> UnwindContext {
    let mut gpr = tctx.gpr;
    gpr[4] = rsp;
    UnwindContext {
        rip,
        rsp,
        gpr,
        xmm: tctx.xmm,
    }
}

// ═══════════════════════════════════════════════════════════════════════
// Landing pad resolution (Mingw LSDA + MSVC FuncInfo)
// ═══════════════════════════════════════════════════════════════════════

fn resolve_landing_pad(
    read_mem: &mut MemRead<'_>,
    control_pc: u64,
    unwound: &Unwound,
    language_data: u32,
    payload: ThrowPayload,
    thrown_typeinfo: Option<u64>,
) -> Option<ResolvedPad> {
    if unwound.image_base == 0 || unwound.unwind_va == 0 {
        return None;
    }
    let func_start = unwound.entry.begin_va(unwound.image_base);
    let func_end = unwound.entry.end_va(unwound.image_base);
    let candidates = exception::language_data_candidates(
        unwound.image_base,
        unwound.unwind_va,
        language_data,
        unwound.exception_data_va,
    );

    // MSVC FuncInfo path only for real `_CxxThrowException` (ThrowInfo present).
    let msvc_throw = !payload.gcc_throw && payload.throw_info != 0;

    let in_image = |va: u64| -> bool {
        unwound.image_base != 0
            && va >= unwound.image_base
            && va < unwound.image_base.saturating_add(64 * 1024 * 1024)
            && va >= func_start.saturating_sub(0x10_0000)
    };

    if msvc_throw {
        // Two metadata generations answer to the same handler data: the
        // `0x1993052x` `FuncInfo` of `__CxxFrameHandler3` and the compressed
        // `FuncInfo4` of `__CxxFrameHandler4`, which MSVC 19.28+ emits by
        // default. Each reader rejects the other's tables, so trying both is
        // how a throw inside either kind of module finds its catch.
        for &fi_va in &candidates {
            let found = msvc_eh::find_msvc_catch(
                read_mem,
                unwound.image_base,
                fi_va,
                control_pc,
                payload.throw_info,
            )
            .or_else(|| {
                msvc_eh::find_fh4_catch(
                    read_mem,
                    unwound.image_base,
                    fi_va,
                    control_pc,
                    payload.throw_info,
                    func_start,
                )
            });
            if let Some(c) = found
                && in_image(c.landing_pad)
            {
                return Some(ResolvedPad {
                    landing_pad: c.landing_pad,
                    msvc: Some(c),
                    switch_value: None,
                });
            }
        }
        return None;
    }

    // Mingw / Itanium LSDA (embedded ExceptionData or relocated pointer). GCC's
    // personality lets every exception it did not throw pass, and the scope table
    // of a `__try` reads as an LSDA with a landing pad in no code.
    for &lsda_va in candidates.iter().filter(|_| payload.gcc_throw) {
        if let Some(m) = exception::find_landing_pad_ex(
            read_mem,
            lsda_va,
            unwound.image_base,
            func_start,
            control_pc,
            thrown_typeinfo,
        ) && m.landing_pad != 0
            && in_image(m.landing_pad)
        {
            return Some(ResolvedPad {
                landing_pad: m.landing_pad,
                msvc: None,
                switch_value: Some(m.switch_value.cast_unsigned()),
            });
        }
        // Retry without type filter if typed match failed (allows catch-all-only tables).
        if thrown_typeinfo.is_some()
            && let Some(m) = exception::find_landing_pad_ex(
                read_mem,
                lsda_va,
                unwound.image_base,
                func_start,
                control_pc,
                None,
            )
            && m.landing_pad != 0
            && in_image(m.landing_pad)
            && m.switch_value == 0
        {
            // Only accept untyped retry when the match is catch-all.
            return Some(ResolvedPad {
                landing_pad: m.landing_pad,
                msvc: None,
                switch_value: Some(0),
            });
        }
        let _ = func_end;
    }

    // Fallback: MSVC FuncInfo without ThrowInfo (catch-all only).
    if !payload.gcc_throw {
        for &fi_va in &candidates {
            if let Some(c) =
                msvc_eh::find_msvc_catch(read_mem, unwound.image_base, fi_va, control_pc, 0)
                && in_image(c.landing_pad)
            {
                return Some(ResolvedPad {
                    landing_pad: c.landing_pad,
                    msvc: Some(c),
                    switch_value: None,
                });
            }
        }
    }

    // Clang `__except` format (llvm-mingw with -fms-extensions).
    // Scope table format: [count: u32, entries...]
    // Each entry: [try_low: u32, try_high: u32, filter: u32, handler: u32]
    //   filter == 1 (EXCEPTION_EXECUTE_HANDLER) → always match (like __except(1))
    //   filter > 1 → RVA of filter function (not yet supported)
    for &cand in &candidates {
        let mut scratch = [0u8; 4];
        if read_mem(cand, &mut scratch).is_err() {
            continue;
        }
        let count = u32::from_le_bytes(scratch);
        if count == 0 || count > 64 {
            continue;
        }
        // Read the first entry to check if format looks like Clang __except
        let mut entry_buf = [0u8; 16];
        if read_mem(cand.wrapping_add(4), &mut entry_buf).is_err() {
            continue;
        }
        let try_low = u32::from_le_bytes(entry_buf[..4].try_into().unwrap_or([0u8; 4]));
        let try_high = u32::from_le_bytes(entry_buf[4..8].try_into().unwrap_or([0u8; 4]));
        let filter = u32::from_le_bytes(entry_buf[8..12].try_into().unwrap_or([0u8; 4]));
        let handler = u32::from_le_bytes(entry_buf[12..16].try_into().unwrap_or([0u8; 4]));
        // Sanity check: try range should be within the function, filter should be 1 or a valid RVA
        if try_low >= try_high {
            continue;
        }
        let func_start_rva =
            u32::try_from(func_start.saturating_sub(unwound.image_base)).unwrap_or(0);
        let func_end_rva = u32::try_from(func_end.saturating_sub(unwound.image_base)).unwrap_or(0);
        if try_low < func_start_rva || try_high > func_end_rva {
            continue;
        }
        // __except(1) always matches; otherwise check if control_pc falls in try range
        if filter == 1 {
            let landing_pad = unwound.image_base.wrapping_add(u64::from(handler));
            if in_image(landing_pad) {
                return Some(ResolvedPad {
                    landing_pad,
                    msvc: None,
                    switch_value: None,
                });
            }
        }
    }

    None
}

// ═══════════════════════════════════════════════════════════════════════
// Wine TEB frame chain (`winecrt0`'s `__TRY` / `__EXCEPT`)
// ═══════════════════════════════════════════════════════════════════════
//
// Wine's C runtime does not use compiler SEH on x86-64. `__TRY` pushes an
// `EXCEPTION_REGISTRATION_RECORD` onto `NtCurrentTeb()->Tib.ExceptionList`
// (TEB offset 0, reached as `gs:[0]`) and registers
// `__wine_exception_handler` as that frame's handler. No native unwinder walks
// that list; Wine's own `RtlDispatchException` does, as its "call wine handlers
// registered in the tib list" hack, and `RtlUnwindEx` pops those frames before
// resuming at `TargetIp`.
//
// So an exception raised inside a Wine DLL's `__TRY` — VSCodium's
// `CoCreateInstance` → combase → rpcrt4 `RpcRaiseException(0x6BA)` — is
// invisible to a dispatcher that only knows host-planned steps: the native walk
// finds no handler and the process dies. These frames are the missing half.

/// Offset of `NT_TIB.ExceptionList` from the GS base — the head of the
/// thread's frame chain, read as `gs:[0]`.
const TEB_EXCEPTION_LIST_OFFSET: u64 = 0x00;
/// Records walked before the chain is treated as corrupt.
const MAX_TEB_FRAMES: usize = 64;
/// `sizeof(EXCEPTION_REGISTRATION_RECORD)`: `{ Prev: u64, Handler: u64 }`.
const TEB_RECORD_BYTES: usize = 16;
/// Distance from the dispatcher-context slot down to the call's
/// return-address slot: the 32-byte shadow space the handler may spill into,
/// its own 8-byte return slot, and 8 bytes of slack so the slot can still land
/// on `Rsp % 16 == 8`.
const TEB_CALL_GAP: u64 = 0x30;

/// `EXCEPTION_MAXIMUM_PARAMETERS`, the length of
/// `EXCEPTION_RECORD.ExceptionInformation`.
const MAX_EXCEPTION_PARAMETERS: usize = 15;
/// `sizeof(EXCEPTION_RECORD)` on AMD64 (`0x98`).
const EXCEPTION_RECORD_SIZE: usize = 0x98;
/// `EXCEPTION_RECORD.ExceptionInformation[0]`.
const EXCEPTION_RECORD_INFORMATION: usize = 0x20;

/// `ExceptionContinueExecution` — `__wine_exception_handler`'s return for a
/// `CONTINUE_EXECUTION` filter verdict (the guest was resumed).
const EXCEPTION_CONTINUE_EXECUTION: u64 = 0;
/// `ExceptionContinueSearch` — the handler declined the exception.
const EXCEPTION_CONTINUE_SEARCH: u64 = 1;
/// The record `RtlUnwindEx` makes when it is given none.
const STATUS_UNWIND: u32 = 0xC000_0027;
/// `ExceptionFlags` of a handler call in the unwind, and in the frame it ends in.
const EXCEPTION_UNWINDING: u32 = 0x02;
const EXCEPTION_TARGET_UNWIND: u32 = 0x20;

// `_CONTEXT` (AMD64) offsets, read off `winnt.h`'s
// `struct DECLSPEC_ALIGN(16) _CONTEXT` and checked by compiling static
// assertions against mingw-w64's copy (the whole struct is 0x4D0 bytes).
/// `sizeof(CONTEXT)` on AMD64.
pub(crate) const CONTEXT_SIZE: usize = 0x4D0;
/// `ContextFlags`.
pub(crate) const CONTEXT_FLAGS: usize = 0x30;
/// `MxCsr`.
const CONTEXT_MXCSR: usize = 0x34;
/// `EFlags`.
const CONTEXT_EFLAGS: usize = 0x44;
/// `Rax`, then `Rcx Rdx Rbx Rsp Rbp Rsi Rdi R8..R15` 8 bytes apart — the order
/// of [`ThreadContext::gpr`].
const CONTEXT_GPRS: usize = 0x78;
/// The `Rsp` member's own offset (a GPR slot, named for the resume path).
const CONTEXT_RSP: usize = CONTEXT_GPRS + 4 * 8;
/// `Rip`.
const CONTEXT_RIP: usize = 0xF8;
/// `SegCs` and `SegSs`, and what 64-bit Windows has in them.
const CONTEXT_SEG_CS: usize = 0x38;
const CONTEXT_SEG_SS: usize = 0x42;
const USER_CS: u16 = 0x33;
const USER_SS: u16 = 0x2B;
/// `FltSave`, an `XSAVE_FORMAT`: `ControlWord` first, `MxCsr` at 0x18.
const CONTEXT_FLTSAVE: usize = 0x100;
/// `Xmm0..Xmm15`, inside the `FltSave` arm that starts at `0x100`.
pub(crate) const CONTEXT_XMMS: usize = 0x1A0;
/// `CONTEXT_AMD64 | CONTEXT_CONTROL | CONTEXT_INTEGER | CONTEXT_FLOATING_POINT`
/// — what `winnt.h` calls `CONTEXT_FULL`, and what ntdll hands a dispatcher.
///
/// `0x0010_001F` is `CONTEXT_ALL`, which also asks for the segment and debug
/// register groups; this CONTEXT leaves those zero, so it must not claim them.
const CONTEXT_FULL: u32 = 0x0010_000B;

/// Distance from the throw's `Rsp` down to the helper structures.
///
/// Clears the 32-byte shadow space a callee may write into at `[rsp+8]` and the
/// 32-byte red zone a leaf function may use below `rsp`, so a structure never
/// lands in memory a live frame still owns.
const TEB_SCRATCH_GAP: u64 = 0x800;

/// One `EXCEPTION_REGISTRATION_RECORD` on the thread's TEB chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TebFrame {
    /// Address of the record — the pointer `__wine_exception_handler` receives
    /// as its `frame` argument.
    pub frame: u64,
    /// Address of the frame's handler (`__wine_exception_handler`).
    pub handler: u64,
}

/// A frame whose handler is called in the search.
#[derive(Debug, Clone, Copy)]
pub enum AskedFrame {
    /// On Wine's own chain.
    Teb(TebFrame),
    /// On the stack.
    Native(HandlerFrame),
}

impl AskedFrame {
    /// Where on the stack it is.
    fn position(&self) -> u64 {
        match self {
            Self::Teb(frame) => frame.frame,
            Self::Native(at) => at.frame.rsp,
        }
    }
}

/// The raise as a guest handler sees it in its `EXCEPTION_RECORD`.
#[derive(Debug, Clone, Copy, Default)]
pub struct TebThrow {
    /// `ExceptionCode`.
    pub code: u32,
    /// `ExceptionFlags`.
    pub flags: u32,
    /// `ExceptionAddress` — the instruction that raised.
    pub address: u64,
    /// `NumberParameters` (`<= 15`).
    pub parameter_count: u32,
    /// `ExceptionInformation`.
    pub parameters: [u64; MAX_EXCEPTION_PARAMETERS],
}

/// A Wine TEB-handler call in flight, resumable from [`continue_pending`].
///
/// The native search is deliberately **not** saved: it only reads the
/// registered `.pdata` tables, so re-running it on fall-through produces the
/// same plan without carrying `MsvcCatch` and `UnwindContext` through the
/// pending state.
#[derive(Debug, Clone)]
pub struct TebSearchState {
    /// Vectored handlers still to call; they come before every frame.
    pub vectored: Vec<u64>,
    /// The call in flight is a vectored handler's, not a frame's.
    pub calling_vectored: bool,
    /// The call in flight is the unhandled-exception filter's: nobody is left
    /// to ask after it.
    pub calling_filter: bool,
    /// Frames still to try, innermost first.
    pub remaining: Vec<AskedFrame>,
    /// Guest VA of the `CONTEXT` the handlers read and may edit.
    pub context_va: u64,
    /// The raise, so every frame in the chain sees the same record.
    pub throw: TebThrow,
    /// Thread context at the throw site (`Rip` is the throw site, `Rsp` the
    /// throw's stack pointer).
    pub throw_ctx: ThreadContext,
    /// Throw `Rsp` — the floor a candidate frame must be above, and the anchor
    /// the helper structures are rebuilt under for each call.
    pub throw_rsp: u64,
    /// The C++ payload, one of the native search's inputs.
    pub payload: ThrowPayload,
}

/// `bytes` sized for address arithmetic (guest buffers are indexed with `usize`).
fn span(bytes: usize) -> u64 {
    u64::try_from(bytes).unwrap_or(0)
}

/// Little-endian `u64` at `offset`, or `None` when the window does not fit.
fn le_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    let slice = bytes.get(offset..offset.checked_add(8)?)?;
    Some(u64::from_le_bytes(<[u8; 8]>::try_from(slice).ok()?))
}

/// Little-endian `u32` at `offset`, or `None` when the window does not fit.
fn le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes(<[u8; 4]>::try_from(slice).ok()?))
}

/// Copy `src` into `dst` at `offset`, ignoring a window that does not fit.
pub(crate) fn copy_into(dst: &mut [u8], offset: usize, src: &[u8]) {
    if let Some(slot) = dst.get_mut(offset..offset.saturating_add(src.len())) {
        slot.copy_from_slice(src);
    }
}

/// A raise's `EXCEPTION_INFORMATION` table, zero-padded at the end.
fn exception_parameters(values: &[u64]) -> [u64; MAX_EXCEPTION_PARAMETERS] {
    let mut table = [0_u64; MAX_EXCEPTION_PARAMETERS];
    for (slot, value) in table.iter_mut().zip(values) {
        *slot = *value;
    }
    table
}

/// A chain link that ends the walk: `0` is Wine's, and Windows accepts the
/// `-1` / `0xFFFFFFFF` sentinels some runtimes put there.
fn teb_chain_end(link: u64) -> bool {
    link == 0 || link == u64::MAX || link == u64::from(u32::MAX)
}

/// The thread's `EXCEPTION_REGISTRATION_RECORD` chain, innermost first.
///
/// Best effort by design: a process that never registered a frame (every
/// non-Wine binary, and the unit fixtures) has an unmapped or zero TEB slot,
/// which means "no frames" rather than a dispatch failure. The walk stops at a
/// sentinel link, an unreadable record, or after [`MAX_TEB_FRAMES`].
fn teb_frames(engine: &mut dyn wie_cpu::CpuEngine) -> Vec<TebFrame> {
    let head_va = engine.gs_base().saturating_add(TEB_EXCEPTION_LIST_OFFSET);
    let mut head_bytes = [0_u8; 8];
    if engine.mem_read(head_va, &mut head_bytes).is_err() {
        return Vec::new();
    }
    let Some(mut link) = le_u64(&head_bytes, 0) else {
        return Vec::new();
    };

    let mut frames = Vec::new();
    for _ in 0..MAX_TEB_FRAMES {
        if teb_chain_end(link) {
            break;
        }
        let mut raw = [0_u8; TEB_RECORD_BYTES];
        if engine.mem_read(link, &mut raw).is_err() {
            break;
        }
        let (Some(prev), Some(handler)) = (le_u64(&raw, 0), le_u64(&raw, 8)) else {
            break;
        };
        frames.push(TebFrame {
            frame: link,
            handler,
        });
        link = prev;
    }
    frames
}

/// True when `frame` is a member of the thread's TEB chain.
fn teb_frame_is_registered(engine: &mut dyn wie_cpu::CpuEngine, frame: u64) -> bool {
    teb_frames(engine)
        .iter()
        .any(|candidate| candidate.frame == frame)
}

/// The contents of an `EXCEPTION_RECORD` the guest built.
fn read_exception_record(engine: &mut dyn wie_cpu::CpuEngine, va: u64) -> Option<TebThrow> {
    let mut raw = vec![0_u8; EXCEPTION_RECORD_SIZE];
    engine.mem_read(va, &mut raw).ok()?;
    let limit = u32::try_from(MAX_EXCEPTION_PARAMETERS).unwrap_or(0);
    let parameter_count = le_u32(&raw, 0x18)?.min(limit);
    let mut parameters = [0_u64; MAX_EXCEPTION_PARAMETERS];
    let given = usize::try_from(parameter_count).unwrap_or(0);
    for (index, slot) in parameters.iter_mut().enumerate().take(given) {
        let offset = EXCEPTION_RECORD_INFORMATION.saturating_add(index.saturating_mul(8));
        *slot = le_u64(&raw, offset).unwrap_or(0);
    }
    Some(TebThrow {
        code: le_u32(&raw, 0)?,
        flags: le_u32(&raw, 4)?,
        address: le_u64(&raw, 0x10)?,
        parameter_count,
        parameters,
    })
}

/// The `EXCEPTION_RECORD` contents the raise was made with.
///
/// `RCX` is either `dwExceptionCode` (`<= u32::MAX`) or, for the internal throw
/// stubs in this crate (`__cxa_throw`, the C++ translator), an
/// `EXCEPTION_RECORD *` whose code is at `*RCX` — the same either/or
/// [`read_raise_exception_payload`] resolves with a canonical-VA heuristic.
/// Here the test is exact: every record lives above 4 GiB, no exception code
/// does.
fn read_raise_throw(engine: &mut dyn wie_cpu::CpuEngine, address: u64) -> Result<TebThrow> {
    let rcx = engine.read_rcx()?;
    let rdx = engine.read_rdx()?;
    let r8 = engine.read_r8()?;
    let r9 = engine.read_r9()?;

    if rcx > u64::from(u32::MAX) {
        // A record the guest built for an internal throw. One that cannot be
        // read is not fatal: the dispatch only needs *something* consistent.
        return Ok(read_exception_record(engine, rcx).unwrap_or(TebThrow {
            address,
            ..TebThrow::default()
        }));
    }

    let limit = u64::try_from(MAX_EXCEPTION_PARAMETERS).unwrap_or(0);
    let mut parameters = [0_u64; MAX_EXCEPTION_PARAMETERS];
    for (index, slot) in parameters.iter_mut().enumerate() {
        if u64::try_from(index).unwrap_or(u64::MAX) >= r8.min(limit) {
            break;
        }
        *slot = read_arg_slot(engine, r9, u64::try_from(index).unwrap_or(0)).unwrap_or(0);
    }
    Ok(TebThrow {
        code: u32::try_from(rcx & 0xffff_ffff).unwrap_or(0),
        flags: u32::try_from(rdx & 0xffff_ffff).unwrap_or(0),
        address,
        parameter_count: u32::try_from(r8.min(limit)).unwrap_or(0),
        parameters,
    })
}

/// Search the native frames, then hand the exception to the Wine TEB frames
/// the search did not claim.
///
/// A TEB frame is an *outer* frame: its record sits above the throw's stack
/// pointer. Wine calls such a frame as it walks past the stack position the
/// frame occupies, so the frames below the native handler's `Rsp` go first, in
/// chain order (innermost first). Only when every one of them returns
/// `ExceptionContinueSearch` does the native plan — or the unhandled-exception
/// error — get its turn.
fn dispatch_through_teb_frames(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    tctx: ThreadContext,
    throw: TebThrow,
    throw_rsp: u64,
    payload: ThrowPayload,
) -> Result<WinApiHandlerResult> {
    let vectored = state.kernel.vectored_handlers.call_order();
    if vectored.is_empty() {
        return dispatch_through_frames(engine, state, tctx, throw, throw_rsp, payload);
    }
    call_next_teb_handler(
        engine,
        state,
        TebSearchState {
            vectored,
            calling_vectored: true,
            calling_filter: false,
            remaining: Vec::new(),
            context_va: 0,
            throw,
            throw_ctx: tctx,
            throw_rsp,
            payload,
        },
    )
}

/// The part of the search after the vectored handlers.
fn dispatch_through_frames(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    tctx: ThreadContext,
    throw: TebThrow,
    throw_rsp: u64,
    payload: ThrowPayload,
) -> Result<WinApiHandlerResult> {
    let NativeSearch { found, asked } =
        search_and_plan_opt(engine, state, &tctx, throw_rsp, &throw, payload)?;
    // `catch_ctx.rsp` is the frame that owns the native handler: a TEB frame at
    // or below it belongs to a frame the handler's own unwind will handle.
    let bound = found.as_ref().map(|(handler, _)| handler.catch_ctx.rsp);
    let mut remaining: Vec<AskedFrame> = teb_frames(engine)
        .into_iter()
        .filter(|candidate| {
            candidate.frame > throw_rsp && bound.is_none_or(|b| candidate.frame < b)
        })
        .map(AskedFrame::Teb)
        .chain(asked.into_iter().map(AskedFrame::Native))
        .collect();
    if remaining.is_empty() {
        let unasked = TebSearchState {
            vectored: Vec::new(),
            calling_vectored: false,
            calling_filter: false,
            remaining,
            context_va: 0,
            throw,
            throw_ctx: tctx,
            throw_rsp,
            payload,
        };
        return finish_native(engine, state, found, unasked);
    }
    remaining.sort_by_key(AskedFrame::position);
    tracing::debug!(
        frames = remaining.len(),
        code = format_args!("{:#x}", throw.code),
        "seh: frames to ask about this exception"
    );
    call_next_teb_handler(
        engine,
        state,
        TebSearchState {
            vectored: Vec::new(),
            calling_vectored: false,
            calling_filter: false,
            remaining,
            // Filled in by the first call: the layout is anchored on the throw.
            context_va: 0,
            throw,
            throw_ctx: tctx,
            throw_rsp,
            payload,
        },
    )
}

/// Call the next vectored or Wine TEB frame's handler, or fall through to the native plan
/// when the chain is exhausted.
fn call_next_teb_handler(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    mut teb: TebSearchState,
) -> Result<WinApiHandlerResult> {
    if !teb.vectored.is_empty() {
        return call_vectored_handler(engine, state, teb);
    }
    let Some(frame) = teb.remaining.first().copied() else {
        let NativeSearch { found, .. } = search_and_plan_opt(
            engine,
            state,
            &teb.throw_ctx,
            teb.throw_rsp,
            &teb.throw,
            teb.payload,
        )?;
        return finish_native(engine, state, found, teb);
    };
    teb.remaining.remove(0);

    let (record_va, context_va, dispatcher_va) = build_teb_handler_arguments(engine, &teb)?;
    teb.context_va = context_va;
    let frame = match frame {
        AskedFrame::Teb(frame) => frame,
        AskedFrame::Native(at) => {
            let caller = ThreadContext {
                gpr: at.caller.gpr,
                xmm: at.caller.xmm,
                ..teb.throw_ctx.clone()
            };
            expect_handler_return(engine, state, teb);
            let context_va = Some(context_va);
            let called =
                call_frame_handler(engine, &at, record_va, context_va, &caller, &at.caller, 0)?;
            note_call(engine, state)?;
            return Ok(called);
        }
    };
    tracing::debug!(
        frame = format_args!("{:#x}", frame.frame),
        handler = format_args!("{:#x}", frame.handler),
        code = format_args!("{:#x}", teb.throw.code),
        flags = format_args!("{:#x}", teb.throw.flags),
        "seh: wine TEB handler call"
    );

    expect_handler_return(engine, state, teb);
    let arguments = [record_va, frame.frame, context_va, dispatcher_va];
    let called = setup_handler_call(engine, frame.handler, dispatcher_va, arguments)?;
    note_call(engine, state)?;
    Ok(called)
}

/// Remember where the guest call just set up returns to.
fn note_call(engine: &mut dyn wie_cpu::CpuEngine, state: &mut WinApiState) -> Result<()> {
    let returns_at = engine.read_rsp()?.saturating_add(8);
    let tid = state.kernel.threads.current_tid();
    if let Some(pending) = state.kernel.seh_pending.get_mut(&tid) {
        pending.returns_at = returns_at;
    }
    Ok(())
}

/// Call a frame's own handler, as `RtlDispatchException` and `RtlUnwindEx` do.
///
/// The `CONTEXT` for `position`, which `registers` complete, goes below the
/// record, and the `DISPATCHER_CONTEXT` below that. In the search the handler
/// also gets the throw's `CONTEXT`, at `context_va`.
fn call_frame_handler(
    engine: &mut dyn wie_cpu::CpuEngine,
    at: &HandlerFrame,
    record_va: u64,
    context_va: Option<u64>,
    registers: &ThreadContext,
    position: &UnwindContext,
    target_ip: u64,
) -> Result<WinApiHandlerResult> {
    let own_context_va = record_va.saturating_sub(span(CONTEXT_SIZE)) & !0xf;
    write_context(
        engine,
        own_context_va,
        registers,
        position.rip,
        position.rsp,
    )?;
    // `DISPATCHER_CONTEXT` (winnt.h), without a history table.
    let fields = [
        at.frame.rip,
        at.image_base,
        at.function_va,
        at.establisher,
        target_ip,
        own_context_va,
        at.handler,
        at.handler_data_va,
        0,
        0,
    ];
    let dispatcher_va = own_context_va.saturating_sub(span(fields.len() * 8));
    let bytes: Vec<u8> = fields
        .iter()
        .flat_map(|field| field.to_le_bytes())
        .collect();
    engine
        .mem_write(dispatcher_va, &bytes)
        .map_err(|e| anyhow::anyhow!("DISPATCHER_CONTEXT write at {dispatcher_va:#x}: {e}"))?;
    tracing::debug!(
        handler = format_args!("{:#x}", at.handler),
        rip = format_args!("{:#x}", at.frame.rip),
        establisher = format_args!("{:#x}", at.establisher),
        target_ip = format_args!("{target_ip:#x}"),
        "seh frame handler call"
    );
    let context_va = context_va.unwrap_or(own_context_va);
    let arguments = [record_va, at.establisher, context_va, dispatcher_va];
    setup_handler_call(engine, at.handler, dispatcher_va, arguments)
}

/// Remember the search across the guest call that comes next, on top of the
/// call the exception interrupted.
fn expect_handler_return(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    teb: TebSearchState,
) {
    let tid = state.kernel.threads.current_tid();
    let outer = state
        .kernel
        .seh_pending
        .remove(&tid)
        .and_then(|pending| pending.outliving(engine, teb.throw_rsp));
    let pending = SehPending {
        teb_handler_return: Some(teb),
        outer,
        ..SehPending::default()
    };
    drop(state.kernel.seh_pending.insert(tid, pending));
}

/// Call the next `PVECTORED_EXCEPTION_HANDLER` with its `EXCEPTION_POINTERS`.
fn call_vectored_handler(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    mut teb: TebSearchState,
) -> Result<WinApiHandlerResult> {
    let handler = teb.vectored.remove(0);
    call_with_exception_pointers(engine, state, teb, handler)
}

/// Call a handler that takes an `EXCEPTION_POINTERS` and answers with a `LONG`.
fn call_with_exception_pointers(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    mut teb: TebSearchState,
    handler: u64,
) -> Result<WinApiHandlerResult> {
    let (record_va, context_va, dispatcher_va) = build_teb_handler_arguments(engine, &teb)?;
    teb.context_va = context_va;
    let pointers_va = dispatcher_va.saturating_sub(16);
    let mut pointers = [0_u8; 16];
    copy_into(&mut pointers, 0, &record_va.to_le_bytes());
    copy_into(&mut pointers, 8, &context_va.to_le_bytes());
    engine
        .mem_write(pointers_va, &pointers)
        .map_err(|e| anyhow::anyhow!("EXCEPTION_POINTERS write at {pointers_va:#x}: {e}"))?;
    expect_handler_return(engine, state, teb);
    let called = setup_handler_call(engine, handler, pointers_va, [pointers_va, 0, 0, 0])?;
    note_call(engine, state)?;
    Ok(called)
}

/// A frame took the exception: run the planned steps. Else the process's
/// unhandled-exception filter has the last word, when there is one.
fn finish_native(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    native: Option<(HandlerFound, Vec<SehStep>)>,
    mut search: TebSearchState,
) -> Result<WinApiHandlerResult> {
    let payload = search.payload;
    let throw_rip = search.throw.address;
    let Some((handler, steps)) = native else {
        let filter = state.kernel.vectored_handlers.unhandled_filter;
        if filter != 0 && !search.calling_filter {
            search.calling_filter = true;
            return call_with_exception_pointers(engine, state, search, filter);
        }
        let count = usize::try_from(search.throw.parameter_count).unwrap_or(0);
        let parameters = search.throw.parameters.get(..count).unwrap_or_default();
        tracing::warn!(
            code = format_args!("{:#x}", search.throw.code),
            parameters = format_args!("{parameters:x?}"),
            throw_rip,
            object_va = payload.exception_object,
            gcc = payload.gcc_throw,
            "seh: no handler found"
        );
        return Err(anyhow::Error::new(NoHandlerFound {
            code: search.throw.code,
            throw_rip,
            exception_object: payload.exception_object,
        }));
    };
    begin_or_finish(engine, state, &handler, steps, payload)
}

/// Lay out and write the structures a Wine TEB handler takes, below the throw.
///
/// Returns `(EXCEPTION_RECORD, CONTEXT, dispatcher-context slot)`.
fn build_teb_handler_arguments(
    engine: &mut dyn wie_cpu::CpuEngine,
    teb: &TebSearchState,
) -> Result<(u64, u64, u64)> {
    let context_va = teb.throw_rsp.saturating_sub(TEB_SCRATCH_GAP) & !0xf;
    let record_va = context_va.saturating_sub(span(EXCEPTION_RECORD_SIZE));
    let dispatcher_va = record_va.saturating_sub(8);

    write_exception_record(engine, record_va, &teb.throw)?;
    write_context(
        engine,
        context_va,
        &teb.throw_ctx,
        teb.throw.address,
        teb.throw_rsp,
    )?;
    engine
        .mem_write(dispatcher_va, &0_u64.to_le_bytes())
        .map_err(|e| anyhow::anyhow!("seh TEB dispatcher slot write at {dispatcher_va:#x}: {e}"))?;
    Ok((record_va, context_va, dispatcher_va))
}

/// Write the `EXCEPTION_RECORD` a handler's filter inspects.
fn write_exception_record(
    engine: &mut dyn wie_cpu::CpuEngine,
    va: u64,
    throw: &TebThrow,
) -> Result<()> {
    let mut raw = vec![0_u8; EXCEPTION_RECORD_SIZE];
    let limit = u32::try_from(MAX_EXCEPTION_PARAMETERS).unwrap_or(0);
    let count = throw.parameter_count.min(limit);
    copy_into(&mut raw, 0, &throw.code.to_le_bytes());
    copy_into(&mut raw, 4, &throw.flags.to_le_bytes());
    copy_into(&mut raw, 0x10, &throw.address.to_le_bytes());
    copy_into(&mut raw, 0x18, &count.to_le_bytes());
    for (index, value) in throw
        .parameters
        .iter()
        .take(usize::try_from(count).unwrap_or(0))
        .enumerate()
    {
        let offset = EXCEPTION_RECORD_INFORMATION.saturating_add(index.saturating_mul(8));
        copy_into(&mut raw, offset, &value.to_le_bytes());
    }
    engine
        .mem_write(va, &raw)
        .map_err(|e| anyhow::anyhow!("seh TEB EXCEPTION_RECORD write at {va:#x}: {e}"))
}

/// Write the `CONTEXT` a handler reads the faulting state from and may edit.
///
/// `rip` and `rsp` stand in for the ones in `throw_ctx`, which are those of the
/// API stub when a call captured it. Of the segment registers only the two
/// `CONTEXT_CONTROL` covers are set.
pub(crate) fn write_context(
    engine: &mut dyn wie_cpu::CpuEngine,
    va: u64,
    throw_ctx: &ThreadContext,
    rip: u64,
    rsp: u64,
) -> Result<()> {
    let mut raw = vec![0_u8; CONTEXT_SIZE];
    copy_into(&mut raw, CONTEXT_FLAGS, &CONTEXT_FULL.to_le_bytes());
    copy_into(&mut raw, CONTEXT_MXCSR, &throw_ctx.mxcsr.to_le_bytes());
    copy_into(&mut raw, CONTEXT_FLTSAVE, &throw_ctx.x87_cw.to_le_bytes());
    copy_into(
        &mut raw,
        CONTEXT_FLTSAVE + 0x18,
        &throw_ctx.mxcsr.to_le_bytes(),
    );
    copy_into(&mut raw, CONTEXT_SEG_CS, &USER_CS.to_le_bytes());
    copy_into(&mut raw, CONTEXT_SEG_SS, &USER_SS.to_le_bytes());
    let eflags = u32::try_from(u64::from(throw_ctx.rflags) & 0xffff_ffff).unwrap_or(0);
    copy_into(&mut raw, CONTEXT_EFLAGS, &eflags.to_le_bytes());
    for (index, value) in throw_ctx.gpr.iter().enumerate() {
        copy_into(
            &mut raw,
            CONTEXT_GPRS + index.saturating_mul(8),
            &value.to_le_bytes(),
        );
    }
    copy_into(&mut raw, CONTEXT_RSP, &rsp.to_le_bytes());
    copy_into(&mut raw, CONTEXT_RIP, &rip.to_le_bytes());
    for (index, value) in throw_ctx.xmm.iter().enumerate() {
        copy_into(
            &mut raw,
            CONTEXT_XMMS + index.saturating_mul(16),
            &value.to_le_bytes(),
        );
    }
    engine
        .mem_write(va, &raw)
        .map_err(|e| anyhow::anyhow!("CONTEXT write at {va:#x}: {e}"))
}

/// The thread's `Rsp` as the throw recorded it.
fn throw_ctx_rsp(throw_ctx: &ThreadContext) -> u64 {
    throw_ctx.gpr.get(4).copied().unwrap_or(0)
}

/// Read a `CONTEXT` a guest wrote or edited, over the live registers.
pub(crate) fn read_edited_context(
    engine: &mut dyn wie_cpu::CpuEngine,
    va: u64,
) -> Result<ThreadContext> {
    let mut ctx = engine.snapshot_thread_context();
    let mut raw = vec![0_u8; CONTEXT_SIZE];
    engine
        .mem_read(va, &mut raw)
        .map_err(|e| anyhow::anyhow!("CONTEXT read at {va:#x}: {e}"))?;
    for (index, slot) in ctx.gpr.iter_mut().enumerate() {
        if let Some(value) = le_u64(&raw, CONTEXT_GPRS + index.saturating_mul(8)) {
            *slot = value;
        }
    }
    if let Some(rip) = le_u64(&raw, CONTEXT_RIP) {
        ctx.rip = rip;
    }
    if let Some(mxcsr) = le_u32(&raw, CONTEXT_MXCSR) {
        ctx.mxcsr = mxcsr;
    }
    if let Some(eflags) = le_u32(&raw, CONTEXT_EFLAGS) {
        ctx.rflags = wie_cpu::Rflags::from(u64::from(eflags));
    }
    for (index, slot) in ctx.xmm.iter_mut().enumerate() {
        let offset = CONTEXT_XMMS + index.saturating_mul(16);
        let Some(chunk) = raw.get(offset..offset.saturating_add(16)) else {
            continue;
        };
        if let Ok(bytes) = <[u8; 16]>::try_from(chunk) {
            *slot = u128::from_le_bytes(bytes);
        }
    }
    Ok(ctx)
}

/// Call an exception handler: four register arguments, 32 bytes of shadow
/// space, return address back on the SEH trampoline. `lowest_va` is the lowest
/// structure the arguments point at.
fn setup_handler_call(
    engine: &mut dyn wie_cpu::CpuEngine,
    handler: u64,
    lowest_va: u64,
    [rcx, rdx, r8, r9]: [u64; 4],
) -> Result<WinApiHandlerResult> {
    // The return-address slot sits one shadow space below those structures,
    // and `[slot+8, slot+0x28)` is that shadow space — so the structures above
    // it cannot be clobbered by the handler's own spills.
    let ra_slot = (lowest_va.saturating_sub(TEB_CALL_GAP) & !0xf) | 0x8;
    engine
        .mem_write(ra_slot, &seh_continue_trampoline_va().to_le_bytes())
        .map_err(|e| {
            anyhow::anyhow!("seh TEB handler return address write at {ra_slot:#x}: {e}")
        })?;
    engine.write_rsp(ra_slot)?;
    engine.write_rcx(rcx)?;
    engine.write_rdx(rdx)?;
    engine.write_r8(r8)?;
    engine.write_r9(r9)?;
    engine.write_rip(handler)?;
    Ok(WinApiHandlerResult {
        return_address: handler,
        return_value: 0,
    })
}

/// The handler returned: follow its verdict.
fn resume_teb_handler(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    teb: TebSearchState,
) -> Result<WinApiHandlerResult> {
    if teb.calling_vectored || teb.calling_filter {
        // A `LONG`: `EXCEPTION_CONTINUE_EXECUTION` is -1, all else goes on.
        if engine.read_rax()? & 0xffff_ffff == 0xffff_ffff {
            return continue_execution(engine, &teb);
        }
        if teb.calling_filter {
            return finish_native(engine, state, None, teb);
        }
        if teb.vectored.is_empty() {
            let (ctx, rsp, payload) = (teb.throw_ctx, teb.throw_rsp, teb.payload);
            return dispatch_through_frames(engine, state, ctx, teb.throw, rsp, payload);
        }
        return call_next_teb_handler(engine, state, teb);
    }
    match engine.read_rax()? {
        EXCEPTION_CONTINUE_SEARCH => call_next_teb_handler(engine, state, teb),
        EXCEPTION_CONTINUE_EXECUTION => continue_execution(engine, &teb),
        other => Err(anyhow::anyhow!(
            "seh: wine TEB handler returned {other:#x}; expected ExceptionContinueSearch (1) \
             or ExceptionContinueExecution (0)"
        )),
    }
}

/// `ExceptionContinueExecution`: the filter fixed the state and the guest
/// resumes where the (possibly edited) `CONTEXT` says.
///
/// The frame stays registered — the `__TRY` it belongs to is still running.
fn continue_execution(
    engine: &mut dyn wie_cpu::CpuEngine,
    teb: &TebSearchState,
) -> Result<WinApiHandlerResult> {
    let ctx = read_edited_context(engine, teb.context_va)?;
    let rip = ctx.rip;
    let rsp = throw_ctx_rsp(&ctx);
    engine.restore_thread_context(&ctx);
    engine.write_rip(rip)?;
    engine.write_rsp(rsp)?;
    tracing::debug!(
        rip = format_args!("{rip:#x}"),
        rsp = format_args!("{rsp:#x}"),
        "seh: wine TEB handler continued execution"
    );
    Ok(WinApiHandlerResult {
        return_address: rip,
        return_value: 0,
    })
}

/// `RtlUnwind` / `RtlUnwindEx` aimed at a TEB frame: pop the chain to it and
/// resume at `target_ip`.
///
/// This is `__wine_rtl_unwind`'s own unwind. The chain head becomes
/// `target_frame`, so every frame the handler unwound (strictly before it) is
/// gone and `target_frame` is left for `unwind_target()` to pop before it
/// longjmps into the `__EXCEPT` block. The in-flight handler call never
/// returns through the continue trampoline, so its pending state is dropped.
fn unwind_to_teb_frame(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    target_frame: u64,
    target_ip: u64,
    return_value: u64,
) -> Result<WinApiHandlerResult> {
    let head_va = engine.gs_base().saturating_add(TEB_EXCEPTION_LIST_OFFSET);
    engine
        .mem_write(head_va, &target_frame.to_le_bytes())
        .map_err(|e| anyhow::anyhow!("RtlUnwind: TEB chain head write at {head_va:#x}: {e}"))?;
    let tid = state.kernel.threads.current_tid();
    state.kernel.seh_pending.remove(&tid);

    // `target_ip` is the instruction after `__wine_rtl_unwind`'s `RtlUnwind`
    // call, i.e. this API call's own return address — the usual API return is
    // then exactly right. A different target is a resume without that frame.
    let rsp = engine.read_rsp()?;
    let mut ra_bytes = [0_u8; 8];
    let return_address = engine
        .mem_read(rsp, &mut ra_bytes)
        .map(|()| u64::from_le_bytes(ra_bytes))
        .unwrap_or(0);
    tracing::debug!(
        target_frame = format_args!("{target_frame:#x}"),
        target_ip = format_args!("{target_ip:#x}"),
        "seh: RtlUnwind popped the wine TEB chain"
    );
    if target_ip == 0 || target_ip == return_address {
        let resumed = engine.return_from_win64_api(return_value)?;
        return Ok(WinApiHandlerResult {
            return_address: resumed,
            return_value,
        });
    }
    engine.write_rsp(rsp.saturating_add(8))?;
    engine.write_rax(return_value)?;
    engine.write_rip(target_ip)?;
    Ok(WinApiHandlerResult {
        return_address: target_ip,
        return_value,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scope_table_is_told_from_other_handler_data() {
        let function = exception::RuntimeFunction {
            begin_address: 0x1000,
            end_address: 0x1100,
            unwind_data: 0,
        };
        let entry = exception::FunctionEntry {
            entry: &function,
            image_base: 0,
        };
        let is_table = |fields: [u32; 5]| {
            let bytes: Vec<u8> = fields
                .iter()
                .flat_map(|field| field.to_le_bytes())
                .collect();
            let mut read = |_: u64, out: &mut [u8]| {
                out.copy_from_slice(&bytes);
                Ok(())
            };
            has_scope_table(&mut read, &entry, Some(0x2000))
        };
        assert!(is_table([1, 0x1010, 0x1020, 0x5000, 0x1030]));
        assert!(!is_table([0, 0x1010, 0x1020, 0x5000, 0x1030]), "empty");
        assert!(!is_table([0x5000, 0x1010, 0x1020, 0x5000, 0]), "an RVA");
        assert!(!is_table([1, 0x1010, 0x1200, 0x5000, 0]), "past the end");
        assert!(!is_table([1, 0x1010, 0x1020, 0, 0]), "no filter");
        let mut unmapped = |_: u64, _: &mut [u8]| Err(exception::ReadError::Unmapped);
        assert!(!has_scope_table(&mut unmapped, &entry, Some(0x2000)));
        assert!(!has_scope_table(&mut unmapped, &entry, None));
    }
}
