//! `CONTEXT` records and the unwinder a guest runs itself: capture, restore,
//! the extended-state helpers, `RtlVirtualUnwind`, and the function tables of
//! code generated at run time.
//!
//! .NET walks its own stacks with these, compiled code included, so a wrong
//! register or save address here is a corrupted garbage collection there.

use super::process_thread::thread_object_for_handle;
use super::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, HandlerContext, Result, low_u32,
    write_guest_u32, write_guest_u64,
};
use crate::WinApiHandlerResult;
use crate::exception::{ReadError, RuntimeFunction, UnwindContext, UnwindInfo, UnwindResult};
use crate::guest_memory::{read_u32, read_u64};
use crate::seh::{
    CONTEXT_FLAGS, CONTEXT_SIZE, CONTEXT_XMMS, copy_into, read_edited_context, write_context,
};
use crate::win64_args::arg;

/// `ERROR_GEN_FAILURE`.
const ERROR_GEN_FAILURE: u32 = 31;
/// `STATUS_INVALID_PARAMETER`.
const STATUS_INVALID_PARAMETER: u64 = 0xC000_000D;
/// `XSTATE_MASK_LEGACY`: x87 and SSE, the states inside a plain `CONTEXT`.
const XSTATE_MASK_LEGACY: u64 = 3;
/// `CONTEXT` is `DECLSPEC_ALIGN(16)`.
const CONTEXT_ALIGN: u64 = 16;

fn fail(ctx: &mut HandlerContext<'_>, error: u32) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(error);
    ctx.finish(0)
}

fn context_field(offset: usize) -> u64 {
    u64::try_from(offset).unwrap_or(0)
}

/// `VOID RtlCaptureContext(PCONTEXT)`: the caller's registers as they are once
/// this call has returned.
pub(crate) fn handle_rtl_capture_context(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let context_va = ctx.engine.read_rcx()?;
    if context_va != 0 {
        write_caller_context(ctx, context_va)?;
    }
    ctx.finish(0)
}

fn write_caller_context(ctx: &mut HandlerContext<'_>, context_va: u64) -> Result<()> {
    let registers = ctx.engine.snapshot_thread_context();
    let rsp = ctx.engine.read_rsp()?;
    let rip = read_u64(ctx.engine, rsp)?;
    write_context(ctx.engine, context_va, &registers, rip, rsp.wrapping_add(8))
}

/// `VOID RtlRestoreContext(PCONTEXT, PEXCEPTION_RECORD)`: go on from the
/// context. Does not return.
pub(crate) fn handle_rtl_restore_context(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let context_va = ctx.engine.read_rcx()?;
    let registers = read_edited_context(ctx.engine, context_va)?;
    ctx.engine.restore_thread_context(&registers);
    ctx.engine.write_rip(registers.rip)?;
    Ok(WinApiHandlerResult {
        return_address: registers.rip,
        return_value: registers.gpr[0],
    })
}

/// `BOOL GetThreadContext(HANDLE, LPCONTEXT)`: the calling thread's own.
///
/// A running guest thread cannot be stopped between two instructions here, so
/// there is no consistent answer for another one. Callers handle the failure:
/// Windows gives it for a thread that is on its way out.
pub(crate) fn handle_get_thread_context(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let context_va = ctx.engine.read_rdx()?;
    if context_va == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    if !names_current_thread(ctx, handle) {
        return fail(ctx, ERROR_GEN_FAILURE);
    }
    write_caller_context(ctx, context_va)?;
    ctx.finish(1)
}

/// `BOOL SetThreadContext(HANDLE, const CONTEXT *)`, with the limit of
/// [`handle_get_thread_context`].
pub(crate) fn handle_set_thread_context(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    if !names_current_thread(ctx, handle) {
        return fail(ctx, ERROR_GEN_FAILURE);
    }
    let context_va = ctx.engine.read_rdx()?;
    ctx.engine.write_rcx(context_va)?;
    handle_rtl_restore_context(ctx)
}

fn names_current_thread(ctx: &HandlerContext<'_>, handle: u64) -> bool {
    thread_object_for_handle(ctx.state, handle)
        .is_some_and(|thread| thread.tid == ctx.state.kernel.threads.current_tid())
}

/// `DWORD64 GetEnabledXStateFeatures()`.
///
/// Only what a plain `CONTEXT` holds: no context WIE writes has an extended
/// area behind it.
pub(crate) fn handle_get_enabled_xstate_features(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(XSTATE_MASK_LEGACY)
}

/// `BOOL InitializeContext(PVOID Buffer, DWORD ContextFlags, PCONTEXT *Context,
/// PDWORD ContextLength)`: an aligned, empty `CONTEXT` inside the buffer.
pub(crate) fn handle_initialize_context(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let buffer_va = ctx.engine.read_rcx()?;
    let flags = low_u32(ctx.engine.read_rdx()?, "InitializeContext flags")?;
    let context_out = ctx.engine.read_r8()?;
    let length_va = ctx.engine.read_r9()?;
    if length_va == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    let needed = u32::try_from(context_field(CONTEXT_SIZE) + CONTEXT_ALIGN - 1)?;
    let given = read_u32(ctx.engine, length_va)?;
    write_guest_u32(ctx.engine, length_va, needed)?;
    if buffer_va == 0 || given < needed {
        return fail(ctx, ERROR_INSUFFICIENT_BUFFER);
    }
    if context_out == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    let context_va = buffer_va.next_multiple_of(CONTEXT_ALIGN);
    let mut raw = vec![0_u8; CONTEXT_SIZE];
    copy_into(&mut raw, CONTEXT_FLAGS, &flags.to_le_bytes());
    ctx.engine.mem_write(context_va, &raw)?;
    write_guest_u64(ctx.engine, context_out, context_va)?;
    ctx.finish(1)
}

/// `BOOL CopyContext(PCONTEXT Destination, DWORD ContextFlags, PCONTEXT Source)`.
pub(crate) fn handle_copy_context(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let destination = ctx.engine.read_rcx()?;
    let flags = low_u32(ctx.engine.read_rdx()?, "CopyContext flags")?;
    let source = ctx.engine.read_r8()?;
    let mut raw = vec![0_u8; CONTEXT_SIZE];
    ctx.engine.mem_read(source, &mut raw)?;
    copy_into(&mut raw, CONTEXT_FLAGS, &flags.to_le_bytes());
    ctx.engine.mem_write(destination, &raw)?;
    ctx.finish(1)
}

/// `PVOID LocateXStateFeature(PCONTEXT, DWORD FeatureId, PDWORD Length)`: NULL
/// for everything past the legacy states.
pub(crate) fn handle_locate_xstate_feature(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const LEGACY_FLOATING_POINT: u32 = 0;
    const LEGACY_SSE: u32 = 1;
    let context_va = ctx.engine.read_rcx()?;
    let feature = low_u32(ctx.engine.read_rdx()?, "LocateXStateFeature id")?;
    let length_va = ctx.engine.read_r8()?;
    let (offset, length) = match feature {
        // `FltSave` up to its `XmmRegisters`, then those sixteen.
        LEGACY_FLOATING_POINT => (0x100, 0xA0_u32),
        LEGACY_SSE => (CONTEXT_XMMS, 0x100),
        _ => return ctx.finish(0),
    };
    if length_va != 0 {
        write_guest_u32(ctx.engine, length_va, length)?;
    }
    ctx.finish(context_va.wrapping_add(context_field(offset)))
}

/// `BOOL SetXStateFeaturesMask(PCONTEXT, DWORD64 FeatureMask)`.
pub(crate) fn handle_set_xstate_features_mask(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let mask = ctx.engine.read_rdx()?;
    ctx.finish(u64::from(mask & !XSTATE_MASK_LEGACY == 0))
}

/// `PEXCEPTION_ROUTINE RtlVirtualUnwind(DWORD HandlerType, DWORD64 ImageBase,
/// DWORD64 ControlPc, PRUNTIME_FUNCTION, PCONTEXT, PVOID *HandlerData,
/// PDWORD64 EstablisherFrame, PKNONVOLATILE_CONTEXT_POINTERS)`: turn the
/// context into the caller's.
pub(crate) fn handle_rtl_virtual_unwind(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handler_type = low_u32(ctx.engine.read_rcx()?, "RtlVirtualUnwind handler type")?;
    let image_base = ctx.engine.read_rdx()?;
    let control_pc = ctx.engine.read_r8()?;
    let function_va = ctx.engine.read_r9()?;
    let context_va = arg(ctx.engine, 4)?;
    let handler_data_va = arg(ctx.engine, 5)?;
    let establisher_va = arg(ctx.engine, 6)?;
    let pointers_va = arg(ctx.engine, 7)?;

    let entry = match read_function(ctx, function_va)? {
        // Bit 0: this entry only points at the real one.
        Some(entry) if entry.unwind_data & 1 != 0 => read_function(
            ctx,
            image_base.wrapping_add(u64::from(entry.unwind_data & !1)),
        )?,
        entry => entry,
    };
    let mut registers = read_edited_context(ctx.engine, context_va)?;
    let unwound = {
        let engine = &mut *ctx.engine;
        let mut read = |va: u64, bytes: &mut [u8]| {
            engine
                .mem_read(va, bytes)
                .map_err(|_unmapped| ReadError::Unmapped)
        };
        let frame = UnwindContext {
            rip: control_pc,
            rsp: registers.gpr[4],
            gpr: registers.gpr,
            xmm: registers.xmm,
        };
        // No entry is a leaf function: only its return address is on the stack.
        let entry = entry.unwrap_or(RuntimeFunction {
            begin_address: 0,
            end_address: 0,
            unwind_data: 0,
        });
        crate::exception::virtual_unwind(&mut read, image_base, &entry, frame)
            .map_err(|error| anyhow::anyhow!("RtlVirtualUnwind at {control_pc:#x}: {error:?}"))?
    };

    registers.gpr = unwound.ctx.gpr;
    registers.xmm = unwound.ctx.xmm;
    let flags = read_u32(
        ctx.engine,
        context_va.wrapping_add(context_field(CONTEXT_FLAGS)),
    )?;
    write_context(
        ctx.engine,
        context_va,
        &registers,
        unwound.ctx.rip,
        unwound.ctx.rsp,
    )?;
    write_guest_u32(
        ctx.engine,
        context_va.wrapping_add(context_field(CONTEXT_FLAGS)),
        flags,
    )?;
    if pointers_va != 0 {
        write_saved_locations(ctx, pointers_va, &unwound)?;
    }
    if establisher_va != 0 {
        write_guest_u64(ctx.engine, establisher_va, unwound.establisher)?;
    }
    let wanted = u32::from(UnwindInfo::FLAG_EHANDLER | UnwindInfo::FLAG_UHANDLER);
    let handler = unwound
        .handler_rva
        .filter(|_rva| handler_type & wanted != 0)
        .map_or(0, |rva| image_base.wrapping_add(u64::from(rva)));
    if handler_data_va != 0 {
        let data = unwound.exception_data_va.filter(|_va| handler != 0);
        write_guest_u64(ctx.engine, handler_data_va, data.unwrap_or(0))?;
    }
    ctx.finish(handler)
}

/// Fill the `KNONVOLATILE_CONTEXT_POINTERS` slots of the registers this frame
/// saved: sixteen XMM pointers, then sixteen integer ones. The others keep what
/// an earlier frame put there.
fn write_saved_locations(
    ctx: &mut HandlerContext<'_>,
    pointers_va: u64,
    unwound: &UnwindResult,
) -> Result<()> {
    let slots = unwound.saved.xmm.iter().chain(&unwound.saved.gpr);
    let mut slot_va = pointers_va;
    for &saved_at in slots {
        if saved_at != 0 {
            write_guest_u64(ctx.engine, slot_va, saved_at)?;
        }
        slot_va = slot_va.wrapping_add(8);
    }
    Ok(())
}

fn read_function(ctx: &mut HandlerContext<'_>, va: u64) -> Result<Option<RuntimeFunction>> {
    if va == 0 {
        return Ok(None);
    }
    let mut raw = [0_u8; RuntimeFunction::SIZE];
    ctx.engine.mem_read(va, &mut raw)?;
    Ok(RuntimeFunction::from_bytes(&raw, 0))
}

/// `DWORD RtlAddGrowableFunctionTable(PVOID *DynamicTable, PRUNTIME_FUNCTION,
/// DWORD EntryCount, DWORD MaximumEntryCount, ULONG_PTR RangeBase, ULONG_PTR
/// RangeEnd)`: like `RtlAddFunctionTable`, for a table that gets longer. The
/// handle is the table's own address.
pub(crate) fn handle_rtl_add_growable_function_table(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle_out = ctx.engine.read_rcx()?;
    let table_va = ctx.engine.read_rdx()?;
    let count = low_u32(ctx.engine.read_r8()?, "function table entry count")?;
    let range_base = arg(ctx.engine, 4)?;
    if handle_out == 0 || table_va == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let table = crate::sync_obj::DynamicFunctionTable {
        base_address: range_base,
        begin_rvas: Vec::new(),
    };
    drop(
        ctx.state
            .kernel
            .sync
            .dynamic_function_tables
            .insert(table_va, table),
    );
    grow(ctx, table_va, count)?;
    write_guest_u64(ctx.engine, handle_out, table_va)?;
    ctx.finish(0)
}

/// `VOID RtlGrowFunctionTable(PVOID DynamicTable, DWORD NewEntryCount)`.
pub(crate) fn handle_rtl_grow_function_table(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let table_va = ctx.engine.read_rcx()?;
    let count = low_u32(ctx.engine.read_rdx()?, "function table entry count")?;
    grow(ctx, table_va, count)?;
    ctx.finish(0)
}

/// Take in the entries of a growable table past the ones already known.
fn grow(ctx: &mut HandlerContext<'_>, table_va: u64, count: u32) -> Result<()> {
    let sync = &mut ctx.state.kernel.sync;
    let Some(table) = sync.dynamic_function_tables.get_mut(&table_va) else {
        return Ok(());
    };
    let known = table.begin_rvas.len();
    let added = usize::try_from(count).unwrap_or(0).saturating_sub(known);
    let mut raw = vec![0_u8; added.saturating_mul(RuntimeFunction::SIZE)];
    let first_va = table_va.wrapping_add(context_field(known * RuntimeFunction::SIZE));
    ctx.engine.mem_read(first_va, &mut raw)?;
    let entries = crate::exception::parse_pdata(&raw);
    let begins = entries.iter().map(|entry| entry.begin_address);
    table.begin_rvas.extend(begins);
    let base_address = table.base_address;
    sync.add_functions(base_address, entries);
    Ok(())
}

/// `BOOLEAN RtlInstallFunctionTableCallback(...)`: accepted, never called.
///
/// shortcut: code covered only by a callback unwinds as a leaf. .NET also
/// publishes the same code through a growable table, which is read; call the
/// callback if a guest relies on it alone.
pub(crate) fn handle_rtl_install_function_table_callback(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}
