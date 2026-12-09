//! The CLR's window onto the emulator: [`WieHostBridge`].
//!
//! [`wie_clr`] never depends on `wie-winapi`. Everything the runtime needs from
//! the Windows side arrives through its [`wie_clr::HostBridge`] trait — console
//! output, assembly resolution, and P/Invoke — and this module implements that
//! trait against the live [`HandlerContext`], which is what makes the IL the
//! runtime executes behave like a Windows program rather than like a calculator.
//!
//! # P/Invoke is a real Win64 call
//!
//! `invoke_pinvoke` does not re-implement any API. It marshals the managed
//! arguments into the Win64 argument registers, parks a returned-to sentinel on
//! the guest stack, and dispatches the name through the same table the guest's
//! own imports go through ([`crate::dispatch_table::dispatch_winapi`] after the
//! dense id lookup). The handler runs once, writes `RAX`, and this module
//! restores the CPU state the CLR was using, so a managed `Marshal.ReadInt32`
//! and a native `ReadProcessMemory` reach the same code.
//!
//! # What cannot cross, and why it says so
//!
//! * A managed **reference** argument (`string`, array, object) cannot be
//!   marshalled here: reading it needs the VM's heap, and the VM holds this
//!   bridge mutably while it calls `invoke_pinvoke`, so the heap is not
//!   reachable. Such an argument fails with a named error instead of being
//!   passed as a null pointer, because a silently null `LPCWSTR` turns into a
//!   confusing guest-side `E_INVALIDARG` three frames away.
//! * A handler that answers with a [`crate::WinApiControlSignal`] (park, guest
//!   callback, host dialog) cannot be honoured from inside a managed call: the
//!   signal is the emulator's way of unwinding to the session pump, and there is
//!   no managed-frame equivalent of that unwind. It surfaces as a CLR error that
//!   names the signal.

use anyhow::Result;
use wie_clr::{ClrError, ClrResult, ClrValue, HostBridge};
use wie_cpu::CpuEngine;

use crate::{HandlerContext, WinApiEnvironment, WinApiState};

use super::fusion;

/// Room reserved below the CLR's stack pointer for one P/Invoke: the Win64
/// shadow space (0x20) plus the returned-to slot (0x8).
const CALL_FRAME: u64 = 0x28;

/// Extra slack so the frame base can be aligned down without ever overlapping
/// the CLR's own stack use.
const FRAME_ALIGNMENT: u64 = 0x10;

/// Number of integer arguments Win64 passes in registers.
const REGISTER_ARGS: usize = 4;

/// [`wie_clr::HostBridge`] over the live WinAPI context.
pub(crate) struct WieHostBridge<'a> {
    engine: &'a mut dyn CpuEngine,
    state: &'a mut WinApiState,
    environment: WinApiEnvironment,
}

impl<'a> WieHostBridge<'a> {
    /// Bridge the window the CLR will run against.
    pub(crate) fn from_context(ctx: &'a mut HandlerContext<'_>) -> Self {
        Self {
            engine: &mut *ctx.engine,
            state: &mut *ctx.state,
            environment: ctx.environment,
        }
    }
}

impl HostBridge for WieHostBridge<'_> {
    /// Call an unmanaged function through the WinAPI dispatch table.
    fn invoke_pinvoke(&mut self, dll: &str, func: &str, args: &[ClrValue]) -> ClrResult<ClrValue> {
        let mut values = Vec::with_capacity(args.len());
        for (index, value) in args.iter().enumerate() {
            values.push(abi_value(dll, func, index, value)?);
        }
        let saved = self
            .engine
            .read_rsp()
            .map_err(|error| ClrError::Host(format!("P/Invoke {dll}!{func}: {error}")))?;
        let saved_rip = self
            .engine
            .read_rip()
            .map_err(|error| ClrError::Host(format!("P/Invoke {dll}!{func}: {error}")))?;
        let stack_args = values.len().saturating_sub(REGISTER_ARGS);
        let need = CALL_FRAME.saturating_add(
            u64::try_from(stack_args)
                .unwrap_or(u64::MAX)
                .saturating_mul(8),
        );
        let frame =
            saved.saturating_sub(need).saturating_sub(FRAME_ALIGNMENT) & !(FRAME_ALIGNMENT - 1);
        self.engine
            .write_rsp(frame)
            .map_err(|error| ClrError::Host(format!("P/Invoke {dll}!{func}: {error}")))?;
        if let Err(error) = self
            .engine
            .mem_write(frame, &vec![0_u8; usize::try_from(need).unwrap_or(0)])
        {
            return Err(ClrError::Host(format!(
                "P/Invoke {dll}!{func}: cannot lay the call frame ({error})"
            )));
        }
        if let Err(error) = self.write_arguments(frame, &values) {
            return Err(ClrError::Host(format!("P/Invoke {dll}!{func}: {error}")));
        }
        let outcome = self.dispatch(dll, func);
        // The CLR's own CPU state comes back whatever the handler did: the
        // managed code resumes at the next IL instruction either way.
        let restored = self
            .engine
            .write_rsp(saved)
            .and_then(|()| self.engine.write_rip(saved_rip));
        if let Err(error) = restored {
            return Err(ClrError::Host(format!(
                "P/Invoke {dll}!{func}: cannot restore the engine ({error})"
            )));
        }
        let rax = outcome?;
        Ok(abi_result(rax))
    }

    /// `System.Console.Write*` — the guest console stream, immediately flushed.
    ///
    /// Writing through [`crate::console::ConsoleState`] rather than straight to
    /// host stdout is what keeps managed output ordered against the guest's own
    /// `printf` and visible under the cell renderer.
    fn write_console(&mut self, text: &str) {
        let console = self.state.console();
        console.stream_buf.extend_from_slice(text.as_bytes());
        console.needs_flush = true;
        console.flush_stream_output();
    }

    /// Resolve an assembly by display name.
    ///
    /// Probing order is the CLR's own: the application directory first (a
    /// private assembly shipped beside the exe wins), then the GAC through
    /// [`fusion::probe_assembly_bytes`].
    fn load_assembly(&mut self, name: &str) -> Option<Vec<u8>> {
        let simple = fusion::simple_assembly_name(name);
        if simple.is_empty() {
            return None;
        }
        if let Some(directory) = self.state.process.main_module_host_dir.clone() {
            for extension in ["dll", "exe"] {
                let candidate = directory.join(format!("{simple}.{extension}"));
                if let Some(bytes) = fusion::read_assembly_file(&candidate) {
                    return Some(bytes);
                }
            }
        }
        fusion::probe_assembly_bytes(self.state.volumes(), name)
    }
}

impl WieHostBridge<'_> {
    /// Lay the arguments out per the Win64 convention: four registers, the rest
    /// spilled into the shadow space.
    pub(super) fn write_arguments(&mut self, frame: u64, values: &[u64]) -> Result<()> {
        for (index, value) in values.iter().enumerate() {
            match index {
                0 => self.engine.write_rcx(*value)?,
                1 => self.engine.write_rdx(*value)?,
                2 => self.engine.write_r8(*value)?,
                3 => self.engine.write_r9(*value)?,
                other => {
                    // Argument 4 sits at the return-address slot plus the shadow
                    // space: `rsp + 0x28`.
                    let offset = CALL_FRAME
                        .saturating_add(u64::try_from(other - REGISTER_ARGS)?.saturating_mul(8));
                    self.engine
                        .mem_write(frame.saturating_add(offset), &value.to_le_bytes())?;
                }
            }
        }
        Ok(())
    }

    /// Run one WinAPI handler and return what it left in `RAX`.
    ///
    /// The dense id table is tried first, exactly as `wie-runtime` does for a
    /// guest import; the string dispatchers follow.
    fn dispatch(&mut self, dll: &str, func: &str) -> ClrResult<u64> {
        let mut ctx = HandlerContext::new(self.engine, self.environment, self.state);
        let outcome = match crate::resolve_winapi_id(dll, func) {
            Some(id) => crate::dispatch_table::dispatch_winapi_id(&mut ctx, id),
            None => crate::dispatch_table::dispatch_winapi(&mut ctx, dll, func),
        };
        match outcome {
            Ok(result) => Ok(result.return_value),
            Err(error) => Err(control_error(dll, func, &error)),
        }
    }
}

/// One managed value as the `u64` the Win64 ABI carries.
///
/// Integer-shaped values pass through; `Null` becomes the null pointer, which is
/// a legitimate argument; everything that would need the managed heap to
/// interpret is refused by name.
fn abi_value(dll: &str, func: &str, index: usize, value: &ClrValue) -> ClrResult<u64> {
    match value {
        ClrValue::I4(number) => Ok(u64::from_ne_bytes(i64::from(*number).to_ne_bytes())),
        ClrValue::I8(number) => Ok(u64::from_ne_bytes(number.to_ne_bytes())),
        ClrValue::Bool(flag) => Ok(u64::from(*flag)),
        ClrValue::Char(character) => Ok(u64::from(u32::from(*character))),
        ClrValue::R4(number) => Ok(u64::from(f32::to_bits(*number))),
        ClrValue::R8(number) => Ok(f64::to_bits(*number)),
        ClrValue::Null => Ok(0),
        ClrValue::ObjectRef(_) => Err(ClrError::Host(format!(
            "P/Invoke {dll}!{func}: argument {index} is a managed reference; \
             the bridge cannot read the managed heap while the VM holds it"
        ))),
        ClrValue::ManagedPtr(_) => Err(ClrError::Host(format!(
            "P/Invoke {dll}!{func}: argument {index} is a managed pointer \
             (a by-ref parameter is not marshalled)"
        ))),
        ClrValue::ValueType(_) | ClrValue::Struct { .. } => Err(ClrError::Host(format!(
            "P/Invoke {dll}!{func}: argument {index} is a value type \
             (struct marshalling is not implemented)"
        ))),
        ClrValue::MethodPtr { .. }
        | ClrValue::TypeHandle(_)
        | ClrValue::FieldHandle { .. }
        | ClrValue::TypedRef { .. } => Err(ClrError::Host(format!(
            "P/Invoke {dll}!{func}: argument {index} is a runtime handle or typed \
             reference, which has no Win64 representation"
        ))),
    }
}

/// A handler's `RAX` as a managed value.
///
/// The return type is not carried by [`wie_clr::HostBridge`], so the value keeps
/// the widest shape that round-trips: an `int32`-fits value stays `I4`, which is
/// what every declaration in the `Marshal`/`kernel32` surface expects; anything
/// wider becomes `I8`. `I4` is also readable as `i64` (`ClrValue::as_i8` widens
/// it), so the only lossy direction is a genuine 64-bit value that happens to
/// fit 32 bits — and that one reads back identically.
fn abi_result(rax: u64) -> ClrValue {
    let narrowed = rax as i64;
    match i32::try_from(narrowed) {
        Ok(value) => ClrValue::I4(value),
        Err(_) => ClrValue::I8(narrowed),
    }
}

/// Turn a handler failure into a CLR error, naming a control signal distinctly.
///
/// A control signal is not a failed API call — it is the handler asking the
/// emulator to do something only the session pump can do. Saying so is the
/// difference between a diagnosable stop and an "unsupported WinAPI call".
fn control_error(dll: &str, func: &str, error: &anyhow::Error) -> ClrError {
    match error.downcast_ref::<crate::WinApiControlSignal>() {
        Some(signal) => ClrError::Host(format!(
            "P/Invoke {dll}!{func} needs the session pump ({signal}); \
             a managed call cannot be parked mid-frame"
        )),
        None => ClrError::Host(format!("P/Invoke {dll}!{func}: {error:#}")),
    }
}

/// End the process with `code`, the way the CLR does when `Main` returns.
///
/// The jump goes through the process import resolver to `kernel32.dll!
/// ExitProcess`, so the runtime's own exit path runs: every loaded module's
/// `DllMain(DLL_PROCESS_DETACH)` fires, other threads stop, and the session
/// reports `code`. Reaching it by dispatching the export (rather than setting a
/// state flag) is what keeps that teardown in one place.
///
/// Without an import resolver — a unit-test fixture, or a session that never
/// planted one — there is no stop address to jump to, so the handler returns
/// `code` as its own result and the process ends on the caller's return.
pub(crate) fn exit_process(
    ctx: &mut HandlerContext<'_>,
    code: u32,
) -> anyhow::Result<crate::WinApiHandlerResult> {
    let target = ctx
        .state
        .module_state
        .import_resolver
        .as_mut()
        .and_then(|resolver| resolver.resolve("kernel32.dll", "ExitProcess", 0).ok());
    let Some(target) = target else {
        return ctx.finish(u64::from(code));
    };
    ctx.engine.write_rcx(u64::from(code))?;
    Ok(crate::WinApiHandlerResult {
        return_address: target,
        return_value: 0,
    })
}
