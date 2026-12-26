//! `InitializeProcThreadAttributeList` and its two siblings, plus the one
//! consumer that matters: `CreateProcessW`'s extended `STARTUPINFOEXW`.
//!
//! ## Why the record layout lives in the guest buffer
//!
//! Windows documents `PROC_THREAD_ATTRIBUTE_LIST` as an opaque,
//! caller-allocated buffer and never states its contents, so nothing in a guest
//! can inspect one: it is allocated to the size `Initialize` reports, filled by
//! `Update`, handed to `CreateProcess`, and freed. That makes the guest buffer
//! itself the natural place for WIE to keep its own records — no host table, no
//! key to invalidate when the guest frees the block, and no state to leak
//! between a parent session and the child session it spawns (each child builds
//! its own lists). `DeleteProcThreadAttributeList` becomes a single store, and
//! a list left behind by a guest that forgot to delete it is reclaimed by the
//! guest heap like any other block.
//!
//! The size contract is the real one: with a null list, or a list whose
//! declared size is under the requirement, the call fails with
//! `ERROR_INSUFFICIENT_BUFFER` and writes the requirement to `*lpSize`, which
//! is what makes the documented probe-then-allocate idiom work.
//!
//! ## Attribute values are captured at `Update` time
//!
//! Windows copies the value into the list, so a caller may free the value
//! buffer before `CreateProcess`. WIE does the same for every value that fits
//! [`INLINE_CAPACITY`] (12 handles — every real handle list is 3 to 6), and
//! keeps the guest pointer only as the fallback for a larger one, which is read
//! at spawn time from memory the caller has no documented reason to have
//! released. Both paths are bounded reads: a value larger than the inline
//! window is copied to the host, never stored as a slice of guest memory.

use super::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, HandlerContext, Result,
    WinApiHandlerResult, low_u32, read_u32, read_u64, write_guest_u32, write_guest_u64,
};
use crate::win64_args::arg;

/// `LIST_MAGIC` — 'WTPL' (WIE thread-proc attribute list) at offset 0.
///
/// A list whose first word is not this was never initialized by this API (or
/// was deleted), which is how `Update` rejects a caller that skipped
/// `Initialize`.
pub(crate) const LIST_MAGIC: u32 = 0x4C50_5457;

/// Header: magic, capacity, used, reserved.
pub(crate) const LIST_HEADER: u64 = 0x10;

/// One attribute record: kind, byte size, value pointer, inline length, then
/// the inline value bytes.
pub(crate) const ATTRIBUTE_RECORD: u64 = 0x80;

/// Bytes of an attribute value copied into the list itself.
pub(crate) const INLINE_CAPACITY: u64 = 0x60;

const RECORD_ATTRIBUTE: u64 = 0x00;
const RECORD_CB_SIZE: u64 = 0x08;
const RECORD_VALUE_VA: u64 = 0x10;
const RECORD_INLINE_LEN: u64 = 0x18;
const RECORD_INLINE: u64 = 0x20;
const HEADER_USED: u64 = 0x08;

/// `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` (winbase.h `ProcThreadAttributeHandleList`).
///
/// The one attribute WIE acts on: the handles a child inherits when the
/// `CreateProcess` call also sets `bInheritHandles`.
pub(crate) const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: u64 = 0x0002_0002;

/// `PROC_THREAD_ATTRIBUTE_PARENT_PROCESS` — accept-and-record.
pub(crate) const PROC_THREAD_ATTRIBUTE_PARENT_PROCESS: u64 = 0x0002_0000;
/// `PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY` — accept-and-record.
pub(crate) const PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY: u64 = 0x0002_0007;
/// `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES` — accept-and-record.
pub(crate) const PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES: u64 = 0x0002_0009;
/// `PROC_THREAD_ATTRIBUTE_JOB_LIST` — accept-and-record.
pub(crate) const PROC_THREAD_ATTRIBUTE_JOB_LIST: u64 = 0x0002_000D;
/// `PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY` — accept-and-record.
pub(crate) const PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY: u64 = 0x0002_000E;
/// `PROC_THREAD_ATTRIBUTE_DESKTOP_APP_POLICY` — accept-and-record.
pub(crate) const PROC_THREAD_ATTRIBUTE_DESKTOP_APP_POLICY: u64 = 0x0002_0012;

/// The SDK name of an attribute, for the trace line `Update` emits.
///
/// WIE records every attribute it is handed and acts on only the handle list, so
/// this table exists to tell the *reader of a log* which launch knobs a guest
/// asked for — the first question when a sandboxed child behaves differently
/// from an unsandboxed one. An unknown id is logged as a number rather than
/// rejected, because rejecting one turns a launch into a hard failure.
#[must_use]
pub(crate) fn attribute_name(attribute: u64) -> &'static str {
    match attribute {
        PROC_THREAD_ATTRIBUTE_PARENT_PROCESS => "ParentProcess",
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST => "HandleList",
        PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY => "MitigationPolicy",
        PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES => "SecurityCapabilities",
        PROC_THREAD_ATTRIBUTE_JOB_LIST => "JobList",
        PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY => "ChildProcessPolicy",
        PROC_THREAD_ATTRIBUTE_DESKTOP_APP_POLICY => "DesktopAppPolicy",
        PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE => "PseudoConsole",
        _ => "Unknown",
    }
}

/// `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`: the console the child runs on. Its
/// value is the `HPCON` itself, not a pointer to one.
pub(crate) const PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE: u64 = 0x0002_0016;

/// `EXTENDED_STARTUPINFO_PRESENT` (`dwCreationFlags` bit 19).
///
/// The flag that says `lpStartupInfo` is a `STARTUPINFOEXW` — 0x70 bytes, with
/// `lpAttributeList` in the eight bytes past `STARTUPINFOW`'s 0x68.
pub(crate) const EXTENDED_STARTUPINFO_PRESENT: u64 = 0x0008_0000;

/// `STARTUPINFOEXW` size: `STARTUPINFOW` (104) plus the attribute-list pointer.
pub(crate) const STARTUPINFOEX_CB: u64 = 0x70;

/// Offset of `STARTUPINFOEXW.lpAttributeList`.
pub(crate) const STARTUPINFOEX_ATTRIBUTE_LIST: u64 = 0x68;

/// Cap on a single attribute value, so a bogus `cbSize` cannot make the handler
/// allocate an arbitrary amount of host memory.
const VALUE_MAX: u64 = 0x1_0000;

/// Cap on an attribute count, for the same reason: the requirement is only
/// written out, never reserved, but it must not overflow.
const ATTRIBUTE_COUNT_MAX: u64 = 1_024;

/// Bytes needed for a list that can hold `count` attributes.
#[must_use]
pub(crate) fn required_list_size(count: u64) -> u64 {
    LIST_HEADER.saturating_add(count.saturating_mul(ATTRIBUTE_RECORD))
}

/// Handles `KERNEL32.dll!InitializeProcThreadAttributeList`.
pub fn handle_initialize_proc_thread_attribute_list(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let list_va = engine.read_rcx()?;
    let count = engine.read_rdx()?.min(ATTRIBUTE_COUNT_MAX);
    let _flags = engine.read_r8()?;
    let size_va = engine.read_r9()?;

    // `lpSize` is not optional: it is both the in-parameter (the buffer the
    // caller allocated) and the out-parameter (what it should allocate).
    if size_va == 0 {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }

    let required = required_list_size(count);
    let declared = read_u64(engine, size_va).unwrap_or(0);
    if list_va == 0 || declared < required {
        write_guest_u64(engine, size_va, required)?;
        state.process.last_error = ERROR_INSUFFICIENT_BUFFER;
        return ctx.finish(0);
    }

    write_guest_u32(engine, list_va, LIST_MAGIC)?;
    write_guest_u32(
        engine,
        list_va + 4,
        low_u32(count, "InitializeProcThreadAttributeList capacity")?,
    )?;
    write_guest_u32(engine, list_va + HEADER_USED, 0)?;
    write_guest_u32(engine, list_va + 0x0C, 0)?;
    state.process.last_error = 0;
    ctx.finish(1)
}

/// The `(capacity, used)` pair a live list header declares, or `None` when the
/// magic is absent (never initialized, or deleted).
fn read_list_state(engine: &mut dyn wie_cpu::CpuEngine, list_va: u64) -> (bool, u64, u64) {
    let magic = read_u32(engine, list_va).unwrap_or(0);
    let capacity = u64::from(read_u32(engine, list_va + 4).unwrap_or(0));
    let used = u64::from(read_u32(engine, list_va + HEADER_USED).unwrap_or(0));
    (magic == LIST_MAGIC, capacity, used)
}

/// Handles `KERNEL32.dll!UpdateProcThreadAttribute`.
pub fn handle_update_proc_thread_attribute(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let list_va = engine.read_rcx()?;
    let _flags = engine.read_rdx()?;
    let attribute = engine.read_r8()?;
    let value_va = engine.read_r9()?;
    let cb_size = arg(engine, 4).unwrap_or(0).min(VALUE_MAX);
    let previous_va = arg(engine, 5).unwrap_or(0);
    let return_size_va = arg(engine, 6).unwrap_or(0);

    let (initialized, capacity, used) = read_list_state(engine, list_va);
    if !initialized || used >= capacity {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }

    let record_va = list_va + LIST_HEADER + used.saturating_mul(ATTRIBUTE_RECORD);
    let inline_len = if attribute == PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE {
        0
    } else {
        cb_size.min(INLINE_CAPACITY)
    };
    if inline_len > 0 && value_va != 0 {
        let mut value = vec![0_u8; usize::try_from(inline_len).unwrap_or(0)];
        engine.mem_read(value_va, &mut value)?;
        engine.mem_write(record_va + RECORD_INLINE, &value)?;
    }
    write_guest_u64(engine, record_va + RECORD_ATTRIBUTE, attribute)?;
    write_guest_u64(engine, record_va + RECORD_CB_SIZE, cb_size)?;
    write_guest_u64(engine, record_va + RECORD_VALUE_VA, value_va)?;
    write_guest_u64(engine, record_va + RECORD_INLINE_LEN, inline_len)?;

    // The previous-value and return-size out-parameters are the documented
    // shape of an attribute *update*, and there is no previous value for an
    // attribute this list has not held before — which is every case here, since
    // WIE never replaces a record in place.
    if previous_va != 0 && cb_size > 0 {
        let zeros = vec![0_u8; usize::try_from(cb_size).unwrap_or(0)];
        engine.mem_write(previous_va, &zeros)?;
    }
    if return_size_va != 0 && cb_size > 0 {
        write_guest_u64(engine, return_size_va, cb_size)?;
    }

    tracing::debug!(
        attribute = attribute_name(attribute),
        id = format_args!("{attribute:#x}"),
        bytes = cb_size,
        "UpdateProcThreadAttribute: recorded"
    );

    write_guest_u32(
        engine,
        list_va + HEADER_USED,
        low_u32(used.saturating_add(1), "UpdateProcThreadAttribute used")?,
    )?;
    state.process.last_error = 0;
    ctx.finish(1)
}

/// Handles `KERNEL32.dll!DeleteProcThreadAttributeList`.
///
/// The documented contract is `void`, so the return value is not observable;
/// clearing the magic is what makes a later `Update` on the same block fail the
/// way a real uninitialized list does.
pub fn handle_delete_proc_thread_attribute_list(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let list_va = engine.read_rcx()?;
    if list_va != 0 {
        write_guest_u32(engine, list_va, 0)?;
        write_guest_u32(engine, list_va + HEADER_USED, 0)?;
    }
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// The `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` a `STARTUPINFOEXW` carries, when it
/// has one.
///
/// Returns `None` for a plain `STARTUPINFOW` (`cb` under the extended size), for
/// a list without the handle-list attribute, and for any header that does not
/// validate — in all three cases the caller has not restricted inheritance, so
/// `bInheritHandles` keeps its ordinary meaning.
pub(crate) fn startup_info_handle_list(
    engine: &mut dyn wie_cpu::CpuEngine,
    startup_info_va: u64,
) -> Option<Vec<u64>> {
    let list_va = startup_info_attribute_list(engine, startup_info_va)?;
    handle_list_from_attributes(engine, list_va)
}

/// The `HPCON` a `STARTUPINFOEXW` carries, when it has one.
pub(crate) fn startup_info_pseudo_console(
    engine: &mut dyn wie_cpu::CpuEngine,
    startup_info_va: u64,
) -> Option<u64> {
    let list_va = startup_info_attribute_list(engine, startup_info_va)?;
    let record_va = find_attribute(engine, list_va, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE)?;
    read_u64(engine, record_va + RECORD_VALUE_VA).ok()
}

/// `lpAttributeList`, unless the block is a plain `STARTUPINFOW`.
fn startup_info_attribute_list(
    engine: &mut dyn wie_cpu::CpuEngine,
    startup_info_va: u64,
) -> Option<u64> {
    if startup_info_va == 0 {
        return None;
    }
    let cb = u64::from(read_u32(engine, startup_info_va).ok()?);
    if cb < STARTUPINFOEX_CB {
        return None;
    }
    read_u64(engine, startup_info_va + STARTUPINFOEX_ATTRIBUTE_LIST).ok()
}

/// The record of `wanted` in the attribute list at `list_va`.
fn find_attribute(engine: &mut dyn wie_cpu::CpuEngine, list_va: u64, wanted: u64) -> Option<u64> {
    if list_va == 0 {
        return None;
    }
    let (initialized, capacity, used) = read_list_state(engine, list_va);
    if !initialized {
        return None;
    }
    (0..used.min(capacity))
        .map(|index| list_va + LIST_HEADER + index.saturating_mul(ATTRIBUTE_RECORD))
        .find(|&record_va| {
            read_u64(engine, record_va + RECORD_ATTRIBUTE).is_ok_and(|found| found == wanted)
        })
}

/// The handle list stored in an initialized attribute list at `list_va`.
pub(crate) fn handle_list_from_attributes(
    engine: &mut dyn wie_cpu::CpuEngine,
    list_va: u64,
) -> Option<Vec<u64>> {
    let record_va = find_attribute(engine, list_va, PROC_THREAD_ATTRIBUTE_HANDLE_LIST)?;
    let cb_size = read_u64(engine, record_va + RECORD_CB_SIZE)
        .ok()?
        .min(VALUE_MAX);
    let inline_len = read_u64(engine, record_va + RECORD_INLINE_LEN)
        .ok()?
        .min(cb_size);
    let value_va = read_u64(engine, record_va + RECORD_VALUE_VA).ok()?;
    let mut value = vec![0_u8; usize::try_from(cb_size).unwrap_or(0)];
    if inline_len >= cb_size {
        engine
            .mem_read(record_va + RECORD_INLINE, &mut value)
            .ok()?;
    } else if value_va != 0 {
        engine.mem_read(value_va, &mut value).ok()?;
    } else {
        return None;
    }
    let (words, _remainder) = value.as_chunks::<8>();
    let handles = words
        .iter()
        .map(|word| u64::from_le_bytes(*word))
        .filter(|handle| *handle != 0)
        .collect();
    Some(handles)
}

#[cfg(test)]
mod tests {
    use super::{
        ATTRIBUTE_RECORD, EXTENDED_STARTUPINFO_PRESENT, LIST_HEADER, LIST_MAGIC,
        PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY, PROC_THREAD_ATTRIBUTE_DESKTOP_APP_POLICY,
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
        PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY, PROC_THREAD_ATTRIBUTE_PARENT_PROCESS,
        PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, read_list_state, required_list_size,
        startup_info_handle_list,
    };
    use crate::HandlerContext;
    use crate::state::tests::winapi_state_default_with_bump_heap;
    use crate::test_support::{test_engine, test_environment};
    use wie_cpu::{CpuEngine, IcedCpu};

    /// Top of the fixture stack: the slot the handler's return address is in.
    const STACK_TOP: u64 = 0x100_FF00;
    /// First stack-passed argument slot, from `win64_args::FIRST_STACK_ARG`.
    const STACK_ARG0: u64 = 0x28;

    /// Lay out one Win64 call: four register arguments plus the spilled ones.
    fn write_call(cpu: &mut IcedCpu, regs: [u64; 4], stack_args: &[u64]) {
        cpu.write_rcx(regs[0]).ok();
        cpu.write_rdx(regs[1]).ok();
        cpu.write_r8(regs[2]).ok();
        cpu.write_r9(regs[3]).ok();
        cpu.write_rsp(STACK_TOP).ok();
        for (index, value) in stack_args.iter().enumerate() {
            let slot = STACK_TOP + STACK_ARG0 + 8 * u64::try_from(index).unwrap_or(0);
            cpu.mem_write(slot, &value.to_le_bytes())
                .expect("stack argument");
        }
    }

    /// The SDK values, spelled out: a wrong attribute id here means WIE acts on
    /// the wrong attribute, which no other test can see.
    #[test]
    fn attribute_ids_match_the_sdk() {
        assert_eq!(PROC_THREAD_ATTRIBUTE_PARENT_PROCESS, 0x0002_0000);
        assert_eq!(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, 0x0002_0002);
        assert_eq!(PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY, 0x0002_0007);
        assert_eq!(PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, 0x0002_0009);
        assert_eq!(PROC_THREAD_ATTRIBUTE_JOB_LIST, 0x0002_000D);
        assert_eq!(PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY, 0x0002_000E);
        assert_eq!(PROC_THREAD_ATTRIBUTE_DESKTOP_APP_POLICY, 0x0002_0012);
    }

    #[test]
    fn required_size_matches_record_layout() {
        assert_eq!(required_list_size(0), LIST_HEADER);
        assert_eq!(required_list_size(1), LIST_HEADER + ATTRIBUTE_RECORD);
        assert_eq!(
            required_list_size(3),
            LIST_HEADER + 3 * ATTRIBUTE_RECORD,
            "the requirement is linear in the attribute count"
        );
    }

    #[test]
    fn size_query_reports_required_size_and_insufficient_buffer() {
        let mut engine = test_engine();
        let mut state = winapi_state_default_with_bump_heap();
        write_call(&mut engine, [0, 2, 0, 0x5000], &[]);
        engine
            .mem_write(0x5000, &0_u64.to_le_bytes())
            .expect("seed lpSize");
        let result = super::handle_initialize_proc_thread_attribute_list(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("InitializeProcThreadAttributeList");
        assert_eq!(result.return_value, 0, "a null list cannot be initialized");
        assert_eq!(state.process.last_error, 122, "ERROR_INSUFFICIENT_BUFFER");
        let mut probe = [0_u8; 8];
        engine.mem_read(0x5000, &mut probe).expect("read lpSize");
        assert_eq!(
            u64::from_le_bytes(probe),
            required_list_size(2),
            "lpSize comes back as the requirement"
        );
    }

    #[test]
    fn initialize_then_update_records_one_attribute() {
        let mut engine = test_engine();
        let mut state = winapi_state_default_with_bump_heap();
        let list_va = 0x8000_u64;
        engine
            .mem_write(0x5000, &required_list_size(1).to_le_bytes())
            .expect("seed lpSize");
        write_call(&mut engine, [list_va, 1, 0, 0x5000], &[]);
        let result = super::handle_initialize_proc_thread_attribute_list(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("InitializeProcThreadAttributeList");
        assert_eq!(result.return_value, 1);
        assert_eq!(state.process.last_error, 0);

        let mut magic = [0_u8; 4];
        engine.mem_read(list_va, &mut magic).expect("read magic");
        assert_eq!(u32::from_le_bytes(magic), LIST_MAGIC);

        engine
            .mem_write(0x9000, &0x2000_u64.to_le_bytes())
            .expect("seed value");
        write_call(
            &mut engine,
            [list_va, 0, PROC_THREAD_ATTRIBUTE_PARENT_PROCESS, 0x9000],
            &[8, 0, 0xFF00],
        );
        let result = super::handle_update_proc_thread_attribute(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("UpdateProcThreadAttribute");
        assert_eq!(result.return_value, 1);
        assert_eq!(state.process.last_error, 0);
        assert_eq!(
            read_list_state(&mut engine, list_va),
            (true, 1, 1),
            "capacity stays, the used count advances"
        );
    }

    #[test]
    fn update_without_initialize_fails() {
        let mut engine = test_engine();
        let mut state = winapi_state_default_with_bump_heap();
        write_call(&mut engine, [0x8000, 0, 1, 0x9000], &[8, 0, 0]);
        let result = super::handle_update_proc_thread_attribute(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("UpdateProcThreadAttribute");
        assert_eq!(result.return_value, 0);
        assert_eq!(state.process.last_error, 87, "ERROR_INVALID_PARAMETER");
    }

    /// The whole point of the surface: a `STARTUPINFOEXW` whose attribute list
    /// carries a handle list must yield exactly those handles.
    #[test]
    fn startup_info_exposes_the_handle_list() {
        let mut engine = test_engine();
        let mut state = winapi_state_default_with_bump_heap();
        let list_va = 0x8000_u64;
        let startup_info_va = 0xC000_u64;
        engine
            .mem_write(0x5000, &required_list_size(1).to_le_bytes())
            .expect("seed lpSize");
        write_call(&mut engine, [list_va, 1, 0, 0x5000], &[]);
        super::handle_initialize_proc_thread_attribute_list(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("InitializeProcThreadAttributeList");

        let handle_va = 0x9000_u64;
        engine
            .mem_write(handle_va, &0xA0_u64.to_le_bytes())
            .expect("seed handle 0");
        engine
            .mem_write(handle_va + 8, &0xB0_u64.to_le_bytes())
            .expect("seed handle 1");
        write_call(
            &mut engine,
            [list_va, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, handle_va],
            &[16, 0, 0],
        );
        super::handle_update_proc_thread_attribute(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("UpdateProcThreadAttribute");

        // STARTUPINFOEXW: cb = 0x70, lpAttributeList at +0x68.
        engine
            .mem_write(startup_info_va, &0x70_u32.to_le_bytes())
            .expect("seed cb");
        engine
            .mem_write(startup_info_va + 0x68, &list_va.to_le_bytes())
            .expect("seed lpAttributeList");

        assert_eq!(
            startup_info_handle_list(&mut engine, startup_info_va),
            Some(vec![0xA0, 0xB0])
        );
        // A plain STARTUPINFOW (cb = 104) has no attribute list.
        engine
            .mem_write(startup_info_va, &104_u32.to_le_bytes())
            .expect("seed cb");
        assert_eq!(startup_info_handle_list(&mut engine, startup_info_va), None);
        assert_eq!(
            EXTENDED_STARTUPINFO_PRESENT, 0x80000,
            "the flag value CreateProcessW tests"
        );
    }

    #[test]
    fn delete_clears_the_list() {
        let mut engine = test_engine();
        let mut state = winapi_state_default_with_bump_heap();
        let list_va = 0x8000_u64;
        engine
            .mem_write(0x5000, &required_list_size(1).to_le_bytes())
            .expect("seed lpSize");
        write_call(&mut engine, [list_va, 1, 0, 0x5000], &[]);
        super::handle_initialize_proc_thread_attribute_list(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("InitializeProcThreadAttributeList");
        write_call(&mut engine, [list_va, 0, 0, 0], &[]);
        super::handle_delete_proc_thread_attribute_list(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("DeleteProcThreadAttributeList");
        // The magic is gone (so a later `Update` fails) and the used count is
        // reset; the capacity field is left as the caller allocated it.
        assert_eq!(read_list_state(&mut engine, list_va), (false, 1, 0));
    }
}
