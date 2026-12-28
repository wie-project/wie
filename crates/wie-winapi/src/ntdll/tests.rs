//! Unit tests for the ntdll Nt*/Rtl* surface (handler smoke tests + the
//! dispatch-census guard). The user-facing api-set completeness contracts live
//! in `tests/api_sets.rs`; this module holds what needs private access.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::indexing_slicing)]

use super::*;
use crate::WinApiState;

use crate::test_support::{
    test_engine, test_environment_with_process_heap, test_state_with_bump_heap,
};
use wie_cpu::{CpuEngine, IcedCpu, RwxPerms};

const STACK_TOP: u64 = 0x100_FF00;
/// Guest base of the TEB the PEB tests bind as the engine's GS base.
const PEB_TEB_BASE: u64 = wie_cpu::GS_BASE;
const HEAP_CTRL: u64 = 0x2000;

// ─── Dispatch-census guard ────────────────────────────────────────────
//
// The user-facing completeness contracts (CRT families, oracle reporting,
// graceful gaps) live in `tests/api_sets.rs`; this module keeps the
// sync guard that needs private access to `NTDL_EXPORTS` plus the handler
// smoke tests.

/// Every reported export must dispatch to a handler (no `NTDL_EXPORTS` entry
/// may dangle). All-zero registers keep every handler on a safe early path,
/// and the guest-heap bump cursor is seeded so the heap forwards are safe too.
///
/// This also serves as the ntdll oracle contract that used to be duplicated
/// out to `tests/api_sets.rs` as a hand-copied `NTDL_EXPORTS` twin; importing
/// [`NTDL_EXPORTS`] here means the two can no longer drift.
#[test]
fn every_reported_export_dispatches() {
    for name in NTDL_EXPORTS {
        assert!(
            super::is_export(name),
            "{name} must be reported by is_export"
        );
        assert!(
            crate::is_winapi_implemented("ntdll.dll", name),
            "ntdll.dll!{name} must resolve through the dispatch oracle"
        );
    }
    assert!(super::is_export("NtClose"));
    assert!(crate::is_winapi_implemented("ntdll.dll", "NtClose"));

    let mut engine = test_engine();
    engine
        .mem_write(HEAP_CTRL, &HEAP_CTRL.to_le_bytes())
        .expect("seed heap bump cursor");
    let mut state = test_state();
    let mut errors = Vec::new();
    for name in NTDL_EXPORTS {
        // These read a context, and there is none at address zero.
        if name == &"RtlRestoreContext" || name.starts_with("RtlVirtualUnwind") {
            continue;
        }
        write_regs(&mut engine, 0, 0, 0, 0);
        engine
            .mem_write(STACK_TOP + 0x28, &0_u64.to_le_bytes())
            .expect("zero stack arg 5");
        engine
            .mem_write(STACK_TOP + 0x30, &0_u64.to_le_bytes())
            .expect("zero stack arg 6");
        let mut ctx = HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        );
        let result = match dispatch_ntdll(&mut ctx, name) {
            Ok(result) => result,
            // A control signal is a successful dispatch: the handler matched
            // and asked the runtime to act. `NtTerminateProcess` is the case
            // here — a NULL handle means the current process (Wine's own
            // contract), so the all-zero register set asks to terminate it.
            Err(error) if error.downcast_ref::<crate::WinApiControlSignal>().is_some() => continue,
            Err(e) => {
                errors.push(format!("{name}: {e}"));
                continue;
            }
        };
        assert!(result.is_some(), "{name} must be dispatched");
    }
    assert!(errors.is_empty(), "{errors:#?}");
}

// ─── Handler smoke tests ───────────────────────────────────────────────

/// The shared bump-heap state, with the guest environment block left empty:
/// no test in this module reads it, and the handlers are handed their own
/// `WinApiEnvironment` instead.
fn test_state() -> WinApiState {
    let mut state = test_state_with_bump_heap();
    state.process.environment.clear();
    state
}

fn write_regs(cpu: &mut IcedCpu, rcx: u64, rdx: u64, r8: u64, r9: u64) {
    cpu.write_rcx(rcx).ok();
    cpu.write_rdx(rdx).ok();
    cpu.write_r8(r8).ok();
    cpu.write_r9(r9).ok();
    cpu.write_rsp(STACK_TOP).ok();
}

/// Drive the ntdll string dispatch; panics unless a handler ran.
fn dispatch(engine: &mut IcedCpu, state: &mut WinApiState, name: &str) -> WinApiHandlerResult {
    let mut ctx = HandlerContext::new(engine, test_environment_with_process_heap(), state);
    dispatch_ntdll(&mut ctx, name)
        .expect("ntdll dispatch must not error")
        .expect("export must be implemented")
}

fn read_guest_u64(engine: &mut IcedCpu, va: u64) -> u64 {
    let mut bytes = [0_u8; 8];
    engine.mem_read(va, &mut bytes).expect("read guest u64");
    u64::from_le_bytes(bytes)
}

fn read_guest_u32(engine: &mut IcedCpu, va: u64) -> u32 {
    let mut bytes = [0_u8; 4];
    engine.mem_read(va, &mut bytes).expect("read guest u32");
    u32::from_le_bytes(bytes)
}

// ─── Dispatch-census guard ────────────────────────────────────────────

#[test]
fn nt_query_information_process_writes_pbi() {
    let mut engine = test_engine();
    let mut state = test_state();
    let out_va: u64 = 0x5000;
    let ret_len_va: u64 = 0x5100;
    engine
        .mem_write(STACK_TOP + 0x28, &ret_len_va.to_le_bytes())
        .expect("stack arg 5");
    write_regs(&mut engine, 0, 0, out_va, 48); // handle, class 0, buffer, len

    // A mapped TEB whose `ProcessEnvironmentBlock` points at the session PEB:
    // `PebBaseAddress` must report that pointer, not a fixed address.
    let peb_va: u64 = 0x0000_0000_7EFD_2000;
    engine
        .mem_map(
            PEB_TEB_BASE,
            wie_cpu::guest_layout::TEB_PAGE_SIZE,
            RwxPerms::ALL,
        )
        .expect("map primary TEB");
    engine
        .mem_write(
            PEB_TEB_BASE + wie_cpu::guest_layout::TEB_PEB_OFFSET,
            &peb_va.to_le_bytes(),
        )
        .expect("write TEB.ProcessEnvironmentBlock");
    engine.set_gs_base(PEB_TEB_BASE);

    let result = dispatch(&mut engine, &mut state, "ntqueryinformationprocess");
    assert_eq!(result.return_value, STATUS_SUCCESS);
    let mut buf = [0_u8; 48];
    engine.mem_read(out_va, &mut buf).expect("read PBI");
    assert_eq!(
        u32::from_le_bytes(buf[0..4].try_into().unwrap()),
        259,
        "ExitStatus = STILL_ACTIVE"
    );
    assert_eq!(
        u64::from_le_bytes(buf[8..16].try_into().unwrap()),
        peb_va,
        "PebBaseAddress = TEB.ProcessEnvironmentBlock"
    );
    assert_eq!(
        u64::from_le_bytes(buf[16..24].try_into().unwrap()),
        crate::kernel32::processor_mask(),
        "AffinityMask"
    );
    assert_eq!(
        u64::from_le_bytes(buf[32..40].try_into().unwrap()),
        u64::from(wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID),
        "UniqueProcessId is this session's pid"
    );
    assert_eq!(
        u64::from_le_bytes(buf[40..48].try_into().unwrap()),
        0,
        "the root session has no parent pid"
    );
    assert_eq!(read_guest_u64(&mut engine, ret_len_va), PBI_SIZE);

    // Unknown classes → STATUS_INVALID_INFO_CLASS.
    write_regs(&mut engine, 0, 1, out_va, 48);
    let result = dispatch(&mut engine, &mut state, "ntqueryinformationprocess");
    assert_eq!(result.return_value, STATUS_INVALID_INFO_CLASS);
}

#[test]
fn nt_query_system_information_writes_sbi() {
    let mut engine = test_engine();
    let mut state = test_state();
    let out_va = 0x5200;
    write_regs(&mut engine, 0, out_va, 56, 0x5300); // class 0, buffer, len, retlen

    let result = dispatch(&mut engine, &mut state, "ntquerysysteminformation");
    assert_eq!(result.return_value, STATUS_SUCCESS);
    assert_eq!(read_guest_u32(&mut engine, out_va + 8), PAGE_SIZE);
    assert_eq!(
        read_guest_u64(&mut engine, out_va + 44),
        crate::kernel32::processor_mask(),
        "affinity mask"
    );
    assert_eq!(
        read_guest_u64(&mut engine, 0x5300),
        SBI_SIZE,
        "ReturnLength"
    );

    write_regs(&mut engine, 0xFFFF, out_va, 56, 0);
    let result = dispatch(&mut engine, &mut state, "ntquerysysteminformation");
    assert_eq!(result.return_value, STATUS_INVALID_INFO_CLASS);
}

#[test]
fn nt_close_returns_ntstatus() {
    let mut engine = test_engine();
    let mut state = test_state();
    write_regs(&mut engine, 0, 0, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "ntclose").return_value,
        STATUS_INVALID_HANDLE
    );
    // Unknown nonzero handles are accepted (fake kernel objects), like
    // CloseHandle's no-op accept path — but with an NTSTATUS success.
    write_regs(&mut engine, 0x7777, 0, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "ntclose").return_value,
        STATUS_SUCCESS
    );
    write_regs(&mut engine, 0x7777, 0, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlclosehandle").return_value,
        STATUS_SUCCESS
    );
}

#[test]
fn nt_query_performance_counter_writes_counter_and_frequency() {
    let mut engine = test_engine();
    let mut state = test_state();
    write_regs(&mut engine, 0x5400, 0x5410, 0, 0);
    let result = dispatch(&mut engine, &mut state, "ntqueryperformancecounter");
    assert_eq!(result.return_value, STATUS_SUCCESS);
    assert!(
        read_guest_u64(&mut engine, 0x5400) > 0,
        "counter above zero"
    );
    assert_eq!(read_guest_u64(&mut engine, 0x5410), QPC_FREQUENCY);
}

#[test]
fn nt_query_system_time_writes_filetime() {
    let mut engine = test_engine();
    let mut state = test_state();
    write_regs(&mut engine, 0x5500, 0, 0, 0);
    let result = dispatch(&mut engine, &mut state, "ntquerysystemtime");
    assert_eq!(result.return_value, STATUS_SUCCESS);
    // Post-1601 FILETIME is always nonzero (frozen clock pins it too).
    let filetime = u64::from(read_guest_u32(&mut engine, 0x5504)) << 32
        | u64::from(read_guest_u32(&mut engine, 0x5500));
    assert_ne!(filetime, 0);
}

#[test]
fn rtl_compare_memory_counts_equal_prefix() {
    let mut engine = test_engine();
    let mut state = test_state();
    engine.mem_write(0x6000, b"abcdefghij").expect("write src1");
    engine
        .mem_write(0x6100, b"abcdefxyz!") // 'abcdef' matches, then diverge
        .expect("write src2");
    write_regs(&mut engine, 0x6000, 0x6100, 10, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlcomparememory").return_value,
        6
    );
    // Fully equal buffers return the whole length (not the 64 B chunk).
    engine
        .mem_write(0x6200, b"twelve bytes!")
        .expect("write src3");
    write_regs(&mut engine, 0x6200, 0x6200, 12, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlcomparememory").return_value,
        12
    );
}

#[test]
fn rtl_init_unicode_string_writes_struct() {
    let mut engine = test_engine();
    let mut state = test_state();
    engine
        .mem_write(0x6200, &[b'H', 0, b'i', 0, 0, 0])
        .expect("write source");
    write_regs(&mut engine, 0x6300, 0x6200, 0, 0);
    let result = dispatch(&mut engine, &mut state, "rtlinitunicodestring");
    assert_eq!(result.return_value, STATUS_SUCCESS);
    let header = read_guest_u32(&mut engine, 0x6300);
    assert_eq!(header & 0xffff, 4, "Length = 4 bytes");
    assert_eq!(header >> 16, 6, "MaximumLength = 6");
    assert_eq!(
        read_guest_u64(&mut engine, 0x6308),
        0x6200,
        "Buffer = source VA"
    );
}

#[test]
fn rtl_move_and_zero_memory_roundtrip() {
    let mut engine = test_engine();
    let mut state = test_state();
    engine.mem_write(0x6400, b"payload!").expect("write source");
    write_regs(&mut engine, 0x6500, 0x6400, 8, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlmovememory").return_value,
        STATUS_SUCCESS
    );
    let mut bytes = [0_u8; 8];
    engine.mem_read(0x6500, &mut bytes).expect("read dest");
    assert_eq!(&bytes, b"payload!");

    write_regs(&mut engine, 0x6600, 8, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlzeromemory").return_value,
        STATUS_SUCCESS
    );
    engine.mem_read(0x6600, &mut bytes).expect("read zeroed");
    assert_eq!(bytes, [0_u8; 8]);
}

#[test]
fn rtl_allocate_heap_maps_null_handle_to_process_heap() {
    let mut engine = test_engine();
    engine
        .mem_write(HEAP_CTRL, &HEAP_CTRL.to_le_bytes())
        .expect("seed heap bump cursor");
    let mut state = test_state();
    write_regs(&mut engine, 0, 0, 64, 0); // HeapHandle = NULL
    let result = dispatch(&mut engine, &mut state, "rtlallocateheap");
    assert_ne!(
        result.return_value, 0,
        "NULL heap handle maps to the process heap"
    );
    assert!(
        state
            .heap_state
            .heap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_live(result.return_value)
    );

    write_regs(&mut engine, 0, 0, result.return_value, 0);
    let result = dispatch(&mut engine, &mut state, "rtlfreeheap");
    assert_eq!(result.return_value, 1, "RtlFreeHeap returns TRUE");
    assert!(
        !state
            .heap_state
            .heap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_live(result.return_value)
    );
}

#[test]
fn rtl_critical_section_handlers_forward_to_kernel32() {
    let mut engine = test_engine();
    let mut state = test_state();
    let cs = 0x6700;

    write_regs(&mut engine, cs, 0, 0, 0);
    dispatch(&mut engine, &mut state, "rtlinitializecriticalsection");
    assert_eq!(read_guest_u32(&mut engine, cs + 8), u32::MAX, "unlocked");

    write_regs(&mut engine, cs, 0, 0, 0);
    dispatch(&mut engine, &mut state, "rtlentercriticalsection");
    let tid = u64::from(state.kernel.threads.current_tid());
    assert_eq!(
        read_guest_u64(&mut engine, cs + 16),
        tid,
        "OwningThread set"
    );

    write_regs(&mut engine, cs, 0, 0, 0);
    dispatch(&mut engine, &mut state, "rtlleavecriticalsection");
    assert_eq!(
        read_guest_u64(&mut engine, cs + 16),
        0,
        "OwningThread cleared"
    );

    write_regs(&mut engine, cs, 0, 0, 0);
    dispatch(&mut engine, &mut state, "rtldeletecriticalsection");
    assert_eq!(read_guest_u32(&mut engine, cs + 8), u32::MAX);
}

#[test]
fn unknown_ntdll_names_return_none() {
    let mut engine = test_engine();
    let mut state = test_state();
    let mut ctx = HandlerContext::new(
        &mut engine,
        test_environment_with_process_heap(),
        &mut state,
    );
    let result = dispatch_ntdll(&mut ctx, "ntcreateprocess")
        .expect("dispatch must not error for unknown names");
    assert!(result.is_none());
}

// ─── The NT key surface (combase / ole32) ──────────────────────────────

/// Write a NUL-terminated UTF-16 string into guest memory.
fn write_wide(engine: &mut IcedCpu, va: u64, text: &str) {
    let mut bytes: Vec<u8> = Vec::new();
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes.extend_from_slice(&0_u16.to_le_bytes());
    engine.mem_write(va, &bytes).expect("write wide string");
}

/// Build an `OBJECT_ATTRIBUTES` (x64, 48 bytes) at `attrs_va` whose
/// `ObjectName` is a `UNICODE_STRING` at `attrs_va + 0x40` naming `path` from
/// the widestring at `attrs_va + 0x140`.
fn write_object_attributes(engine: &mut IcedCpu, attrs_va: u64, root: u64, path: &str) {
    let string_va = attrs_va + 0x40;
    let buffer_va = attrs_va + 0x140;
    write_wide(engine, buffer_va, path);

    let mut attrs = [0_u8; 48];
    attrs[0..4].copy_from_slice(&48_u32.to_le_bytes()); // Length
    attrs[8..16].copy_from_slice(&root.to_le_bytes()); // RootDirectory
    attrs[16..24].copy_from_slice(&string_va.to_le_bytes()); // ObjectName
    engine
        .mem_write(attrs_va, &attrs)
        .expect("write OBJECT_ATTRIBUTES");

    let length = u16::try_from(path.encode_utf16().count() * 2).expect("path length");
    let mut string = [0_u8; 16];
    string[0..2].copy_from_slice(&length.to_le_bytes());
    string[2..4].copy_from_slice(&length.saturating_add(2).to_le_bytes());
    string[8..16].copy_from_slice(&buffer_va.to_le_bytes());
    engine
        .mem_write(string_va, &string)
        .expect("write UNICODE_STRING");
}

/// The key-surface fixture: a session starts its registry handle counter at
/// `0x7000_0000`, so the tests do too — otherwise the first allocated handle
/// would be 0, which no real key handle is.
fn key_state() -> WinApiState {
    let mut state = test_state();
    state.process.next_registry_key_handle = crate::RegistryKeyHandle::from(0x7000_0000);
    state
}

/// One `NtCreateKey` / `NtOpenKey` call's inputs, so a test reads as the API
/// call it models.
struct KeyCall {
    key_handle_va: u64,
    attrs_va: u64,
    disposition_va: u64,
}

const KEY_ATTRS: u64 = 0x8000;
const KEY_HANDLE_OUT: u64 = 0x9000;
const KEY_DISPOSITION_OUT: u64 = 0x9100;

fn key_call() -> KeyCall {
    KeyCall {
        key_handle_va: KEY_HANDLE_OUT,
        attrs_va: KEY_ATTRS,
        disposition_va: KEY_DISPOSITION_OUT,
    }
}

impl KeyCall {
    /// Dispatch one of the two key entry points with this call's pointers in
    /// the Win64 argument positions (`NtCreateKey`'s `Disposition` is the 7th
    /// argument, so it rides in the stack slot at `rsp + 0x38`).
    fn run(&self, engine: &mut IcedCpu, state: &mut WinApiState, api: &str) -> u64 {
        write_regs(engine, self.key_handle_va, 0, self.attrs_va, 0);
        engine
            .mem_write(STACK_TOP + 0x38, &self.disposition_va.to_le_bytes())
            .expect("stack arg 7");
        dispatch(engine, state, api).return_value
    }
}

#[test]
fn nt_create_key_then_reopen_reports_both_dispositions() {
    let mut engine = test_engine();
    let mut state = key_state();
    let call = key_call();
    write_object_attributes(
        &mut engine,
        KEY_ATTRS,
        0,
        r"\Registry\Machine\Software\WIE Test",
    );

    // First create: a new key, whose handle resolves to the HKLM path.
    assert_eq!(
        call.run(&mut engine, &mut state, "ntcreatekey"),
        STATUS_SUCCESS
    );
    let handle = read_guest_u64(&mut engine, KEY_HANDLE_OUT);
    assert_ne!(handle, 0, "NtCreateKey wrote a key handle");
    assert_eq!(
        read_guest_u32(&mut engine, KEY_DISPOSITION_OUT),
        1,
        "REG_CREATED_NEW_KEY"
    );
    assert_eq!(
        registry::key_path(&state, handle).as_deref(),
        Some(r"HKLM\Software\WIE Test")
    );

    // Second create of the same path: the same handle, opened-existing.
    assert_eq!(
        call.run(&mut engine, &mut state, "ntcreatekey"),
        STATUS_SUCCESS
    );
    assert_eq!(read_guest_u64(&mut engine, KEY_HANDLE_OUT), handle);
    assert_eq!(
        read_guest_u32(&mut engine, KEY_DISPOSITION_OUT),
        2,
        "REG_OPENED_EXISTING_KEY"
    );

    // NtOpenKey finds it, and does not touch the disposition slot.
    assert_eq!(
        call.run(&mut engine, &mut state, "ntopenkey"),
        STATUS_SUCCESS
    );
    assert_eq!(read_guest_u64(&mut engine, KEY_HANDLE_OUT), handle);
}

#[test]
fn nt_open_key_missing_path_is_object_name_not_found() {
    let mut engine = test_engine();
    let mut state = key_state();
    let call = key_call();
    write_object_attributes(
        &mut engine,
        KEY_ATTRS,
        0,
        r"\Registry\Machine\Software\Absent",
    );

    assert_eq!(
        call.run(&mut engine, &mut state, "ntopenkey"),
        STATUS_OBJECT_NAME_NOT_FOUND
    );
    assert_eq!(
        read_guest_u64(&mut engine, KEY_HANDLE_OUT),
        0,
        "the out slot is zeroed on failure"
    );
    // NtOpenKey never materializes a key, so a create then sees it as new.
    assert_eq!(
        call.run(&mut engine, &mut state, "ntcreatekey"),
        STATUS_SUCCESS
    );
    assert_eq!(read_guest_u32(&mut engine, KEY_DISPOSITION_OUT), 1);
}

#[test]
fn nt_create_key_relative_to_a_root_directory_handle() {
    let mut engine = test_engine();
    let mut state = key_state();
    let call = key_call();
    write_object_attributes(
        &mut engine,
        KEY_ATTRS,
        0,
        r"\Registry\User\S-1-5-21-1-2-3\Software\WIE",
    );
    assert_eq!(
        call.run(&mut engine, &mut state, "ntcreatekey"),
        STATUS_SUCCESS
    );
    let parent = read_guest_u64(&mut engine, KEY_HANDLE_OUT);
    assert_eq!(
        registry::key_path(&state, parent).as_deref(),
        Some(r"HKCU\Software\WIE"),
        "the account SID collapses into HKCU"
    );

    // A relative create under that handle, then a relative open of it.
    write_object_attributes(&mut engine, KEY_ATTRS, parent, "Child");
    assert_eq!(
        call.run(&mut engine, &mut state, "ntcreatekey"),
        STATUS_SUCCESS
    );
    let child = read_guest_u64(&mut engine, KEY_HANDLE_OUT);
    assert_eq!(
        registry::key_path(&state, child).as_deref(),
        Some(r"HKCU\Software\WIE\Child")
    );
    assert_eq!(
        read_guest_u32(&mut engine, KEY_DISPOSITION_OUT),
        1,
        "REG_CREATED_NEW_KEY for the child"
    );
    assert_eq!(
        call.run(&mut engine, &mut state, "ntopenkey"),
        STATUS_SUCCESS
    );
    assert_eq!(read_guest_u64(&mut engine, KEY_HANDLE_OUT), child);

    // A relative open under a handle that names no key is an invalid handle.
    write_object_attributes(&mut engine, KEY_ATTRS, 0x1234_5678, "Ghost");
    assert_eq!(
        call.run(&mut engine, &mut state, "ntopenkey"),
        STATUS_INVALID_HANDLE
    );
}

#[test]
fn nt_create_key_rejects_paths_outside_the_hive_namespace() {
    let mut engine = test_engine();
    let mut state = key_state();
    let call = key_call();
    write_object_attributes(&mut engine, KEY_ATTRS, 0, r"\Registry\A\Nope");
    assert_eq!(
        call.run(&mut engine, &mut state, "ntcreatekey"),
        STATUS_OBJECT_PATH_NOT_FOUND
    );
    // A bare hive root has no subkey: it opens as the root handle itself.
    write_object_attributes(&mut engine, KEY_ATTRS, 0, r"\Registry\Machine");
    assert_eq!(
        call.run(&mut engine, &mut state, "ntopenkey"),
        STATUS_SUCCESS
    );
    assert_eq!(
        read_guest_u64(&mut engine, KEY_HANDLE_OUT),
        crate::registry::HKEY_LOCAL_MACHINE,
        "the root constant is the handle"
    );
}

// ─── The Rtl* helpers ──────────────────────────────────────────────────

#[test]
fn rtl_nt_status_to_dos_error_maps_the_common_codes() {
    let mut engine = test_engine();
    let mut state = test_state();
    for (status, expected) in [
        (0_u64, 0_u64),
        (0xC000_0034, 2),
        (0xC000_0008, 6),
        (0xC000_000D, 87),
        (0xC000_0017, 8),
        (0xC000_0022, 5),
        (0xC000_003A, 3),
        (0xC000_0035, 183),
        (0x8000_0005, 234),
        (0xC000_0023, 122),
        (0xC000_014B, 109),
        (0xC000_0120, 995),
        // ERROR_BROKEN_PIPE wrapped the way libuv stores it.
        (0x8007_006D, 109),
        // No Win32 equivalent: the message-table miss code.
        (0xC000_0135, 317),
    ] {
        write_regs(&mut engine, status, 0, 0, 0);
        assert_eq!(
            dispatch(&mut engine, &mut state, "rtlntstatustodoserror").return_value,
            expected,
            "status {status:#x}"
        );
    }
}

#[test]
fn rtl_bitmap_trio_sets_tests_and_crosses_words() {
    let mut engine = test_engine();
    let mut state = test_state();
    let header: u64 = 0x7000;
    let bits: u64 = 0x7100;

    write_regs(&mut engine, header, bits, 64, 0);
    dispatch(&mut engine, &mut state, "rtlinitializebitmap");
    assert_eq!(read_guest_u32(&mut engine, header), 64, "SizeOfBitMap");
    assert_eq!(read_guest_u64(&mut engine, header + 8), bits, "Buffer");

    // Set five bits starting at 3: bits 3..8 of the first word.
    write_regs(&mut engine, header, 3, 5, 0);
    dispatch(&mut engine, &mut state, "rtlsetbits");
    assert_eq!(
        read_guest_u32(&mut engine, bits),
        0b1111_1000,
        "bits 3..=7 set"
    );

    write_regs(&mut engine, header, 3, 5, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlarebitsset").return_value,
        1,
        "the whole range is set"
    );
    write_regs(&mut engine, header, 3, 5, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlarebitsclear").return_value,
        0
    );
    write_regs(&mut engine, header, 8, 1, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlarebitsclear").return_value,
        1,
        "bit 8 is untouched"
    );

    // A range with one bit set is not clear, and a search skips it.
    write_regs(&mut engine, header, 6, 4, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlarebitsclear").return_value,
        0
    );
    write_regs(&mut engine, header, 4, 1, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlfindclearbitsandset").return_value,
        8
    );
    write_regs(&mut engine, header, 8, 4, 0);
    dispatch(&mut engine, &mut state, "rtlclearbits");
    assert_eq!(read_guest_u32(&mut engine, bits), 0b1111_1000);

    // A range that crosses the word boundary: bits 30..34.
    write_regs(&mut engine, header, 30, 4, 0);
    dispatch(&mut engine, &mut state, "rtlsetbits");
    assert_eq!(
        read_guest_u32(&mut engine, bits),
        0b1111_1000 | 0b1100_0000_0000_0000_0000_0000_0000_0000
    );
    assert_eq!(read_guest_u32(&mut engine, bits + 4), 0b011, "bits 32..=33");
    write_regs(&mut engine, header, 30, 4, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlarebitsset").return_value,
        1
    );

    // Past the end of the bitmap is neither all-set nor all-clear.
    write_regs(&mut engine, header, 62, 4, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlarebitsclear").return_value,
        0
    );
}

#[test]
fn rtl_compute_crc32_matches_the_standard_vector() {
    let mut engine = test_engine();
    let mut state = test_state();
    engine
        .mem_write(0x7200, b"123456789")
        .expect("write CRC input");

    write_regs(&mut engine, 0, 0x7200, 9, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlcomputecrc32").return_value,
        0xCBF4_3926,
        "CRC-32 of 123456789 with a zero partial"
    );

    // Chaining two calls continues one CRC instead of restarting it.
    write_regs(&mut engine, 0, 0x7200, 4, 0);
    let partial = dispatch(&mut engine, &mut state, "rtlcomputecrc32").return_value;
    write_regs(&mut engine, partial, 0x7204, 5, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlcomputecrc32").return_value,
        0xCBF4_3926
    );
}

#[test]
fn rtl_time_to_seconds_since1970_round_trips() {
    let mut engine = test_engine();
    let mut state = test_state();
    let time_va: u64 = 0x7300;
    let out_va: u64 = 0x7310;

    // 2000-01-01T00:00:00Z is 946684800 seconds after the UNIX epoch.
    let ticks = (946_684_800_i64 + 11_644_473_600) * 10_000_000;
    engine
        .mem_write(time_va, &ticks.to_le_bytes())
        .expect("write FILETIME");
    write_regs(&mut engine, time_va, out_va, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtltimetosecondssince1970").return_value,
        1
    );
    assert_eq!(read_guest_u32(&mut engine, out_va), 946_684_800);

    // Exactly the epoch is zero seconds, and one tick before it is a failure.
    let epoch = 11_644_473_600_i64 * 10_000_000;
    engine
        .mem_write(time_va, &epoch.to_le_bytes())
        .expect("write epoch");
    write_regs(&mut engine, time_va, out_va, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtltimetosecondssince1970").return_value,
        1
    );
    assert_eq!(read_guest_u32(&mut engine, out_va), 0);

    engine
        .mem_write(time_va, &(epoch - 1).to_le_bytes())
        .expect("write pre-epoch");
    write_regs(&mut engine, time_va, out_va, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtltimetosecondssince1970").return_value,
        0,
        "a time before 1970 cannot be converted"
    );
}

#[test]
fn rtl_guid_from_string_parses_braced_and_bare_forms() {
    let mut engine = test_engine();
    let mut state = test_state();
    let string_va: u64 = 0x7400;
    let text_va: u64 = 0x7410;
    let guid_va: u64 = 0x7500;
    let expected: [u8; 16] = [
        0x78, 0x56, 0x34, 0x12, // Data1
        0xbc, 0x9a, // Data2
        0xf0, 0xde, // Data3
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88,
    ];

    for text in [
        "{12345678-9abc-def0-1122-334455667788}",
        "12345678-9abc-def0-1122-334455667788",
    ] {
        write_wide(&mut engine, text_va, text);
        let length = u16::try_from(text.encode_utf16().count() * 2).expect("length");
        let mut string = [0_u8; 16];
        string[0..2].copy_from_slice(&length.to_le_bytes());
        string[2..4].copy_from_slice(&length.saturating_add(2).to_le_bytes());
        string[8..16].copy_from_slice(&text_va.to_le_bytes());
        engine
            .mem_write(string_va, &string)
            .expect("write UNICODE_STRING");

        write_regs(&mut engine, string_va, guid_va, 0, 0);
        assert_eq!(
            dispatch(&mut engine, &mut state, "rtlguidfromstring").return_value,
            STATUS_SUCCESS,
            "{text}"
        );
        let mut parsed = [0_u8; 16];
        engine.mem_read(guid_va, &mut parsed).expect("read GUID");
        assert_eq!(parsed, expected, "{text}");
    }

    // A malformed text is an invalid parameter, not a zeroed GUID.
    write_wide(&mut engine, text_va, "not-a-guid");
    let mut string = [0_u8; 16];
    string[0..2].copy_from_slice(&20_u16.to_le_bytes());
    string[8..16].copy_from_slice(&text_va.to_le_bytes());
    engine
        .mem_write(string_va, &string)
        .expect("write UNICODE_STRING");
    write_regs(&mut engine, string_va, guid_va, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlguidfromstring").return_value,
        STATUS_INVALID_PARAMETER
    );
}

#[test]
fn rtl_dos_path_name_to_nt_path_name_u_prefixes_the_device_namespace() {
    let mut engine = test_engine();
    let mut state = test_state();
    let dos_va: u64 = 0x7600;
    let nt_string_va: u64 = 0x7700;
    let part_name_va: u64 = 0x7710;
    // The guest heap allocates the widened copy, so its bump cursor must be live.
    engine
        .mem_write(HEAP_CTRL, &HEAP_CTRL.to_le_bytes())
        .expect("seed heap bump cursor");
    write_wide(&mut engine, dos_va, r"C:\Windows\system32\kernel32.dll");

    write_regs(&mut engine, dos_va, nt_string_va, part_name_va, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtldospathnametontpathname_u").return_value,
        1
    );
    let expected = "\\??\\C:\\Windows\\system32\\kernel32.dll\0";
    let length = read_guest_u32(&mut engine, nt_string_va) & 0xffff;
    assert_eq!(
        length,
        u32::try_from(expected.encode_utf16().count() * 2 - 2).expect("length"),
        "Length excludes the terminating NUL"
    );
    let buffer = read_guest_u64(&mut engine, nt_string_va + 8);
    assert_ne!(buffer, 0, "Buffer is a fresh guest-heap block");
    let mut text = vec![0_u8; usize::try_from(length).expect("length") + 2];
    engine.mem_read(buffer, &mut text).expect("read NT path");
    let wanted: Vec<u8> = expected.encode_utf16().flat_map(u16::to_le_bytes).collect();
    assert_eq!(
        text, wanted,
        "the NT path is the device prefix plus the DOS path"
    );
    assert_eq!(
        read_guest_u64(&mut engine, part_name_va),
        0,
        "a fully converted path leaves PartName NULL"
    );
}

#[test]
fn setjmp_and_longjmp_restore_the_saved_frame() {
    let mut engine = test_engine();
    let mut state = test_state();
    let buffer: u64 = 0x7800;
    // A recognisable return address, so the resume target is unambiguous.
    let return_address: u64 = 0x0030_0000;
    engine
        .mem_write(STACK_TOP, &return_address.to_le_bytes())
        .expect("write return address");

    let mut context = engine.snapshot_thread_context();
    context.gpr[3] = 0xAAAA; // RBX
    engine.restore_thread_context(&context);
    write_regs(&mut engine, buffer, 0, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "_setjmp").return_value,
        0,
        "_setjmp returns zero"
    );
    assert_eq!(
        read_guest_u64(&mut engine, buffer + 0x10),
        STACK_TOP + 8,
        "the saved Rsp is the post-return stack pointer"
    );
    assert_eq!(
        read_guest_u64(&mut engine, buffer + 0x50),
        return_address,
        "the saved Rip is this call's return address"
    );
    assert_eq!(
        read_guest_u64(&mut engine, buffer + 0x08),
        0xAAAA,
        "Rbx is snapshotted"
    );

    // longjmp: resume at the saved Rip with the value in RAX and no stack pop.
    write_regs(&mut engine, buffer, 7, 0, 0);
    let result = dispatch(&mut engine, &mut state, "longjmp");
    assert_eq!(result.return_value, 7);
    assert_eq!(result.return_address, return_address);
    assert_eq!(
        engine.read_rip().expect("rip"),
        return_address,
        "execution resumes where _setjmp returns to"
    );
    assert_eq!(
        engine.read_rsp().expect("rsp"),
        STACK_TOP + 8,
        "the saved stack pointer is restored"
    );

    // A zero value becomes 1, per the C standard.
    write_regs(&mut engine, buffer, 0, 0, 0);
    assert_eq!(dispatch(&mut engine, &mut state, "longjmp").return_value, 1);
}

#[test]
fn rtl_random_advances_the_seed_in_place() {
    let mut engine = test_engine();
    let mut state = test_state();
    let seed_va: u64 = 0x7900;
    engine
        .mem_write(seed_va, &1_u32.to_le_bytes())
        .expect("write seed");

    write_regs(&mut engine, seed_va, 0, 0, 0);
    let first = dispatch(&mut engine, &mut state, "rtlrandom").return_value;
    assert_eq!(
        read_guest_u32(&mut engine, seed_va),
        69_070,
        "seed = seed * 69069 + 1"
    );
    write_regs(&mut engine, seed_va, 0, 0, 0);
    let second = dispatch(&mut engine, &mut state, "rtlrandom").return_value;
    assert_ne!(first, second, "the sequence advances");
    assert_eq!(
        read_guest_u32(&mut engine, seed_va),
        69_070_u32.wrapping_mul(69_069).wrapping_add(1)
    );
}

#[test]
fn rtl_wait_on_address_compares_and_reports_timeout() {
    let mut engine = test_engine();
    let mut state = test_state();
    let value_va: u64 = 0x7A00;
    let compare_va: u64 = 0x7A10;

    engine
        .mem_write(value_va, &7_u32.to_le_bytes())
        .expect("write value");
    engine
        .mem_write(compare_va, &9_u32.to_le_bytes())
        .expect("write compare");

    // Differing values: the caller is told to re-check, immediately.
    write_regs(&mut engine, value_va, compare_va, 4, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlwaitonaddress").return_value,
        STATUS_SUCCESS
    );

    // Matching values with a zero timeout: a timeout, never a fake success.
    engine
        .mem_write(compare_va, &7_u32.to_le_bytes())
        .expect("write matching compare");
    let timeout_va: u64 = 0x7A20;
    engine
        .mem_write(timeout_va, &0_i64.to_le_bytes())
        .expect("write timeout");
    write_regs(&mut engine, value_va, compare_va, 4, timeout_va);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlwaitonaddress").return_value,
        STATUS_TIMEOUT
    );

    // RtlWakeAddressSingle is a void no-op with nothing queued.
    write_regs(&mut engine, value_va, 0, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlwakeaddresssingle").return_value,
        0
    );
}

#[test]
fn rtl_is_current_process_and_critical_section_owner() {
    let mut engine = test_engine();
    let mut state = test_state();

    write_regs(&mut engine, u64::MAX, 0, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtliscurrentprocess").return_value,
        1,
        "(HANDLE)-1 is the current process"
    );
    write_regs(&mut engine, 0x9999, 0, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtliscurrentprocess").return_value,
        0
    );

    let cs: u64 = 0x7B00;
    let tid = u64::from(state.kernel.threads.current_tid());
    engine
        .mem_write(cs + 16, &tid.to_le_bytes())
        .expect("OwningThread");
    write_regs(&mut engine, cs, 0, 0, 0);
    assert_eq!(
        dispatch(
            &mut engine,
            &mut state,
            "rtliscriticalsectionlockedbythread"
        )
        .return_value,
        1
    );
    engine
        .mem_write(cs + 16, &(tid + 1).to_le_bytes())
        .expect("OwningThread");
    write_regs(&mut engine, cs, 0, 0, 0);
    assert_eq!(
        dispatch(
            &mut engine,
            &mut state,
            "rtliscriticalsectionlockedbythread"
        )
        .return_value,
        0
    );
}

// ─── NtQueryInformationFile / NtFsControlFile / NtQueryObject ──────────

const FILE_HANDLE: u64 = 0x40;
const IO_STATUS: u64 = 0xA000;
const INFO_OUT: u64 = 0xA100;

/// A state with one 5000-byte open file at `C:\dir\a.txt`, cursor at 7.
fn file_state() -> WinApiState {
    let mut state = test_state();
    state.kernel.sync.objects.insert(
        crate::KernelHandle::from(FILE_HANDLE),
        crate::KernelObject::File(Box::new(crate::OpenGuestFile {
            handle: FILE_HANDLE,
            path: std::sync::Arc::from(r"C:\dir\a.txt"),
            bytes: vec![0_u8; 5000],
            cursor: 7,
            ..Default::default()
        })),
    );
    state
}

/// Call an API whose fifth argument sits in the first stack slot.
fn call5(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    api: &str,
    regs: [u64; 4],
    arg5: u64,
) -> u64 {
    write_regs(engine, regs[0], regs[1], regs[2], regs[3]);
    engine
        .mem_write(STACK_TOP + 0x28, &arg5.to_le_bytes())
        .expect("write stack arg 5");
    dispatch(engine, state, api).return_value
}

fn query_file(engine: &mut IcedCpu, state: &mut WinApiState, len: u64, class: u64) -> u64 {
    call5(
        engine,
        state,
        "ntqueryinformationfile",
        [FILE_HANDLE, IO_STATUS, INFO_OUT, len],
        class,
    )
}

#[test]
fn nt_query_information_file_reports_standard_and_position() {
    let mut engine = test_engine();
    let mut state = file_state();
    assert_eq!(query_file(&mut engine, &mut state, 24, 5), STATUS_SUCCESS);
    assert_eq!(
        read_guest_u64(&mut engine, INFO_OUT),
        8192,
        "AllocationSize"
    );
    assert_eq!(read_guest_u64(&mut engine, INFO_OUT + 8), 5000, "EndOfFile");
    assert_eq!(
        read_guest_u32(&mut engine, INFO_OUT + 16),
        1,
        "NumberOfLinks"
    );
    assert_eq!(read_guest_u32(&mut engine, IO_STATUS), 0);
    assert_eq!(
        read_guest_u64(&mut engine, IO_STATUS + 8),
        24,
        "Information"
    );

    assert_eq!(query_file(&mut engine, &mut state, 8, 14), STATUS_SUCCESS);
    assert_eq!(read_guest_u64(&mut engine, INFO_OUT), 7);

    assert_eq!(query_file(&mut engine, &mut state, 40, 4), STATUS_SUCCESS);
    assert_eq!(
        read_guest_u32(&mut engine, INFO_OUT + 32),
        0x20,
        "FILE_ATTRIBUTE_ARCHIVE"
    );
}

#[test]
fn nt_query_information_file_names_the_file_without_its_drive() {
    let mut engine = test_engine();
    let mut state = file_state();
    let name: Vec<u8> = r"\dir\a.txt"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();

    assert_eq!(query_file(&mut engine, &mut state, 256, 9), STATUS_SUCCESS);
    assert_eq!(read_guest_u32(&mut engine, INFO_OUT), 20);
    let mut got = vec![0_u8; name.len()];
    engine.mem_read(INFO_OUT + 4, &mut got).expect("read name");
    assert_eq!(got, name);

    // Too short for the name: the length is still the full one.
    assert_eq!(query_file(&mut engine, &mut state, 8, 9), 0x8000_0005);
    assert_eq!(read_guest_u32(&mut engine, INFO_OUT), 20);
    assert_eq!(read_guest_u64(&mut engine, IO_STATUS + 8), 8);

    // FILE_ALL_INFORMATION carries the same name at @96.
    assert_eq!(query_file(&mut engine, &mut state, 256, 18), STATUS_SUCCESS);
    assert_eq!(
        read_guest_u64(&mut engine, INFO_OUT + 48),
        5000,
        "Standard.EndOfFile"
    );
    assert_eq!(read_guest_u64(&mut engine, INFO_OUT + 80), 7, "Position");
    assert_eq!(
        read_guest_u32(&mut engine, INFO_OUT + 96),
        20,
        "FileNameLength"
    );
}

#[test]
fn nt_query_information_file_rejects_bad_handle_class_and_length() {
    let mut engine = test_engine();
    let mut state = file_state();
    assert_eq!(
        query_file(&mut engine, &mut state, 23, 5),
        STATUS_INFO_LENGTH_MISMATCH
    );
    assert_eq!(
        query_file(&mut engine, &mut state, 64, 1),
        STATUS_INVALID_INFO_CLASS
    );
    let status = call5(
        &mut engine,
        &mut state,
        "ntqueryinformationfile",
        [0x99, IO_STATUS, INFO_OUT, 64],
        5,
    );
    assert_eq!(status, STATUS_INVALID_HANDLE);
    assert_eq!(
        u64::from(read_guest_u32(&mut engine, IO_STATUS)),
        STATUS_INVALID_HANDLE
    );
}

#[test]
fn nt_fs_control_file_answers_like_a_disk_file_system() {
    let mut engine = test_engine();
    let mut state = file_state();
    let fs_control = |engine: &mut IcedCpu, state: &mut WinApiState, handle: u64, code: u64| {
        write_regs(engine, handle, 0, 0, 0);
        engine
            .mem_write(STACK_TOP + 0x28, &IO_STATUS.to_le_bytes())
            .expect("io status");
        engine
            .mem_write(STACK_TOP + 0x30, &code.to_le_bytes())
            .expect("code");
        dispatch(engine, state, "ntfscontrolfile").return_value
    };
    assert_eq!(
        fs_control(&mut engine, &mut state, FILE_HANDLE, 0x0009_00A8),
        0xC000_0275
    );
    // FSCTL_PIPE_TRANSCEIVE on a disk file.
    assert_eq!(
        fs_control(&mut engine, &mut state, FILE_HANDLE, 0x0011_C017),
        0xC000_0010
    );
    assert_eq!(
        fs_control(&mut engine, &mut state, 0x99, 0x0011_C017),
        STATUS_INVALID_HANDLE
    );
}

#[test]
fn nt_query_object_reports_type_and_name() {
    let mut engine = test_engine();
    let mut state = file_state();
    let return_len = 0xA800;
    let query = |engine: &mut IcedCpu, state: &mut WinApiState, handle: u64, class: u64| {
        call5(
            engine,
            state,
            "ntqueryobject",
            [handle, class, INFO_OUT, 512],
            return_len,
        )
    };
    let read_unicode = |engine: &mut IcedCpu| -> String {
        let length = read_guest_u32(engine, INFO_OUT) & 0xFFFF;
        let buffer = read_guest_u64(engine, INFO_OUT + 8);
        let mut bytes = vec![0_u8; usize::try_from(length).unwrap()];
        engine.mem_read(buffer, &mut bytes).expect("read string");
        let units: Vec<u16> = bytes
            .chunks(2)
            .map(|p| u16::from_le_bytes([p[0], p[1]]))
            .collect();
        String::from_utf16(&units).unwrap()
    };

    assert_eq!(
        query(&mut engine, &mut state, FILE_HANDLE, 2),
        STATUS_SUCCESS
    );
    assert_eq!(read_unicode(&mut engine), "File");
    assert_eq!(
        query(&mut engine, &mut state, FILE_HANDLE, 1),
        STATUS_SUCCESS
    );
    assert_eq!(
        read_unicode(&mut engine),
        r"\Device\HarddiskVolume1\dir\a.txt"
    );
    assert_eq!(query(&mut engine, &mut state, u64::MAX, 2), STATUS_SUCCESS);
    assert_eq!(read_unicode(&mut engine), "Process");
    assert_eq!(
        query(&mut engine, &mut state, u64::MAX - 1, 0),
        STATUS_SUCCESS
    );
    assert_eq!(read_guest_u32(&mut engine, return_len), 56);

    // Unnamed object: empty UNICODE_STRING, NULL buffer.
    assert_eq!(query(&mut engine, &mut state, u64::MAX, 1), STATUS_SUCCESS);
    assert_eq!(read_guest_u32(&mut engine, INFO_OUT), 0);
    assert_eq!(read_guest_u64(&mut engine, INFO_OUT + 8), 0);

    // A file-mapping section lives in the IPC table rather than the kernel
    // object table. Chromium identifies a shared-memory handle it was handed on
    // the command line by this type name, and a `STATUS_INVALID_HANDLE` here
    // aborts the child.
    let section = state.kernel.sync.open_section(
        std::sync::Arc::new(
            crate::ipc::SharedSection::new("wie-ntquery-section", 64).expect("section"),
        ),
        crate::ipc::SECTION_ALL_ACCESS,
    );
    assert_eq!(query(&mut engine, &mut state, section, 2), STATUS_SUCCESS);
    assert_eq!(read_unicode(&mut engine), "Section");
    assert_eq!(
        read_guest_u32(&mut engine, INFO_OUT + 84),
        0x000F_001F,
        "ValidAccessMask is SECTION_ALL_ACCESS"
    );

    assert_eq!(
        query(&mut engine, &mut state, 0x99, 2),
        STATUS_INVALID_HANDLE
    );
    assert_eq!(
        query(&mut engine, &mut state, FILE_HANDLE, 3),
        STATUS_INVALID_INFO_CLASS
    );
    // Too small: ReturnLength still says how much is needed.
    write_regs(&mut engine, FILE_HANDLE, 0, INFO_OUT, 8);
    engine
        .mem_write(STACK_TOP + 0x28, &return_len.to_le_bytes())
        .expect("ret len");
    assert_eq!(
        dispatch(&mut engine, &mut state, "ntqueryobject").return_value,
        STATUS_INFO_LENGTH_MISMATCH
    );
    assert_eq!(read_guest_u32(&mut engine, return_len), 56);
}

// ─── `__wine_dbg_*` ───────────────────────────────────────────────────
//
// Wine's own PE modules emit one diagnostic as two host stops — the header
// (class, channel, function) and then the body — and the class/channel prefix
// Wine prints from the header has to survive between them.

/// Guest layout of `struct __wine_debug_channel`: a flags byte followed by the
/// NUL-terminated 15-byte channel name.
const DBG_CHANNEL_VA: u64 = 0x5400;
/// Guest copy of the `function` name a header carries.
const DBG_FUNCTION_VA: u64 = 0x5450;
/// Guest copy of the message body `__wine_dbg_output` receives.
const DBG_TEXT_VA: u64 = 0x5500;

/// `WINE_DECLARE_DEBUG_CHANNEL`'s static initializer: every class set plus the
/// `__WINE_DBCL_INIT` lazy-init bit, which is what lets the first message
/// through the macro's inline `flags & (1 << class)` gate.
fn write_dbg_channel(engine: &mut IcedCpu, name: &str) {
    let mut bytes = vec![0xff_u8];
    bytes.extend_from_slice(name.as_bytes());
    bytes.push(0);
    engine
        .mem_write(DBG_CHANNEL_VA, &bytes)
        .expect("write debug channel");
}

#[test]
fn wine_dbg_header_parks_its_prefix_for_the_next_message() {
    let mut engine = test_engine();
    let mut state = test_state();
    write_dbg_channel(&mut engine, "ole");
    engine
        .mem_write(DBG_FUNCTION_VA, b"CoUninitialize\0")
        .expect("write function name");

    // `__wine_dbg_header(__WINE_DBCL_ERR, &__wine_dbch_ole, __func__)`.
    write_regs(&mut engine, 1, DBG_CHANNEL_VA, DBG_FUNCTION_VA, 0);
    let header = dispatch(&mut engine, &mut state, "__wine_dbg_header");
    assert_eq!(header.return_value, 0, "ERR is an enabled class");
    assert_eq!(
        read_guest_u32(&mut engine, DBG_CHANNEL_VA) & 0xff,
        3,
        "the channel byte becomes the real FIXME|ERR set"
    );
    assert_eq!(
        state
            .kernel
            .wine_dbg_prefix
            .get(&state.current_tid())
            .map(String::as_str),
        Some("err:ole:CoUninitialize ")
    );

    // The body follows in the same host stop pair, and consumes the prefix.
    let text = "Mismatched CoUninitialize\n";
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    engine.mem_write(DBG_TEXT_VA, &bytes).expect("write body");
    write_regs(&mut engine, DBG_TEXT_VA, 0, 0, 0);
    let output = dispatch(&mut engine, &mut state, "__wine_dbg_output");
    assert_eq!(
        output.return_value, 26,
        "length of the body without its NUL"
    );
    assert!(
        !state
            .kernel
            .wine_dbg_prefix
            .contains_key(&state.current_tid()),
        "the prefix is spent on the message it opened"
    );

    // A body with no header (WINE_MESSAGE) is passed through unprefixed: it
    // simply finds no pending prefix and adds none.
    let standalone = dispatch(&mut engine, &mut state, "__wine_dbg_output");
    assert_eq!(standalone.return_value, 26);
}

#[test]
fn wine_dbg_header_drops_the_classes_wie_leaves_off() {
    let mut engine = test_engine();
    let mut state = test_state();
    write_dbg_channel(&mut engine, "ole");
    engine
        .mem_write(DBG_FUNCTION_VA, b"CoUninitialize\0")
        .expect("write function name");

    // WARN (2) and TRACE (3) are off in `ENABLED_CLASSES`, so the header
    // answers -1 and the guest skips the body entirely.
    for class in [2_u64, 3] {
        write_regs(&mut engine, class, DBG_CHANNEL_VA, DBG_FUNCTION_VA, 0);
        let header = dispatch(&mut engine, &mut state, "__wine_dbg_header");
        assert_eq!(header.return_value, u64::from(u32::MAX), "class {class}");
        assert!(
            !state
                .kernel
                .wine_dbg_prefix
                .contains_key(&state.current_tid()),
            "no prefix for a dropped class {class}"
        );
    }

    // A NULL function name is legal (`wine_dbg_log` nulls it for the `\1`
    // no-prefix marker), and a NULL channel must not be dereferenced.
    write_regs(&mut engine, 0, 0, 0, 0);
    let header = dispatch(&mut engine, &mut state, "__wine_dbg_header");
    assert_eq!(header.return_value, 0);
    assert_eq!(
        state
            .kernel
            .wine_dbg_prefix
            .get(&state.current_tid())
            .map(String::as_str),
        Some("fixme ")
    );
}

// ─── The Tier 1 + Tier 2 DLL imports ──────────────────────────────────
//
// `powrprof` (NtPowerInformation), `userenv` (the RTL environment block) and
// `setupapi` (the resource directory, RtlIsTextUnicode, the multi-byte
// conversions and NtDeleteKey) are the pinned importers these handlers exist
// for, so each test drives the entry point the way its importer calls it.

fn read_guest_u16(engine: &mut IcedCpu, va: u64) -> u16 {
    let mut bytes = [0_u8; 2];
    engine.mem_read(va, &mut bytes).expect("read guest u16");
    u16::from_le_bytes(bytes)
}

/// Write a `UNICODE_STRING` at `string_va` naming a NUL-terminated copy of
/// `text` at `buffer_va`.
fn write_unicode_string(engine: &mut IcedCpu, string_va: u64, buffer_va: u64, text: &str) {
    write_wide(engine, buffer_va, text);
    let length = u16::try_from(text.encode_utf16().count() * 2).expect("string length");
    let mut string = [0_u8; 16];
    string[0..2].copy_from_slice(&length.to_le_bytes());
    string[2..4].copy_from_slice(&length.saturating_add(2).to_le_bytes());
    string[8..16].copy_from_slice(&buffer_va.to_le_bytes());
    engine
        .mem_write(string_va, &string)
        .expect("write UNICODE_STRING");
}

/// Write an out `UNICODE_STRING` at `string_va`: `Length` 0, `MaximumLength`
/// `capacity_units` units, `Buffer` at `buffer_va`.
fn write_unicode_string_out(
    engine: &mut IcedCpu,
    string_va: u64,
    buffer_va: u64,
    capacity_units: u16,
) {
    let mut string = [0_u8; 16];
    string[2..4].copy_from_slice(&capacity_units.saturating_mul(2).to_le_bytes());
    string[8..16].copy_from_slice(&buffer_va.to_le_bytes());
    engine
        .mem_write(string_va, &string)
        .expect("write out UNICODE_STRING");
}

/// Encode `text` the way the environment block stores it: UTF-16LE bytes.
fn utf16_bytes(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

#[test]
fn nt_power_information_zero_fills_then_checks_the_buffer() {
    let mut engine = test_engine();
    let mut state = test_state();
    let out_va: u64 = 0xA000;
    let input_va: u64 = 0xA100;
    let output_length_va = STACK_TOP + 0x28;

    // `SystemPowerCapabilities` (4): a full-size buffer succeeds, all zero —
    // no battery, no sleep states, no thermal policy.
    engine
        .mem_write(output_length_va, &88_u64.to_le_bytes())
        .expect("stack arg 5");
    write_regs(&mut engine, 4, 0, 0, out_va);
    assert_eq!(
        dispatch(&mut engine, &mut state, "ntpowerinformation").return_value,
        STATUS_SUCCESS
    );
    let mut caps = [0_u8; 88];
    engine
        .mem_read(out_va, &mut caps)
        .expect("read capabilities");
    assert_eq!(caps, [0_u8; 88], "WIE reports no power policy");

    // An under-sized buffer reports the shortfall and writes nothing.
    engine
        .mem_write(output_length_va, &31_u64.to_le_bytes())
        .expect("stack arg 5");
    write_regs(&mut engine, 5, 0, 0, out_va);
    assert_eq!(
        dispatch(&mut engine, &mut state, "ntpowerinformation").return_value,
        STATUS_BUFFER_TOO_SMALL
    );

    // `ProcessorInformation` (11) carries the MHz fields a caller divides by.
    engine
        .mem_write(output_length_va, &24_u64.to_le_bytes())
        .expect("stack arg 5");
    write_regs(&mut engine, 11, 0, 0, out_va);
    assert_eq!(
        dispatch(&mut engine, &mut state, "ntpowerinformation").return_value,
        STATUS_SUCCESS
    );
    assert_eq!(read_guest_u32(&mut engine, out_va), 0, "processor Number");
    for offset in [4_u64, 8, 12] {
        assert_eq!(
            read_guest_u32(&mut engine, out_va + offset),
            2_400,
            "MHz field at +{offset}"
        );
    }

    // `SystemExecutionState` (16) reads its request from the input buffer.
    engine
        .mem_write(output_length_va, &0_u64.to_le_bytes())
        .expect("stack arg 5");
    write_regs(&mut engine, 16, 0, 4, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "ntpowerinformation").return_value,
        STATUS_INVALID_PARAMETER,
        "a NULL input buffer is the invalid form"
    );
    engine
        .mem_write(input_va, &1_u32.to_le_bytes())
        .expect("write EXECUTION_STATE");
    write_regs(&mut engine, 16, input_va, 4, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "ntpowerinformation").return_value,
        STATUS_SUCCESS
    );

    // A level this does not model is rejected, never answered with garbage.
    engine
        .mem_write(output_length_va, &88_u64.to_le_bytes())
        .expect("stack arg 5");
    write_regs(&mut engine, 999, 0, 0, out_va);
    assert_eq!(
        dispatch(&mut engine, &mut state, "ntpowerinformation").return_value,
        STATUS_INVALID_PARAMETER
    );
}

#[test]
fn rtl_create_environment_clones_the_process_environment() {
    let mut engine = test_engine();
    let mut state = test_state();
    engine
        .mem_write(HEAP_CTRL, &HEAP_CTRL.to_le_bytes())
        .expect("seed heap bump cursor");
    state
        .process
        .environment
        .push(("WIE_CLONE".to_owned(), "1".to_owned()));
    let out_va: u64 = 0xA200;

    // Clone-current: the block carries the process environment.
    write_regs(&mut engine, 1, out_va, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlcreateenvironment").return_value,
        STATUS_SUCCESS
    );
    let block = read_guest_u64(&mut engine, out_va);
    assert_ne!(block, 0, "the block is a fresh guest-heap allocation");
    let mut text = [0_u8; 32];
    engine.mem_read(block, &mut text).expect("read the block");
    let expected = utf16_bytes("WIE_CLONE=1\0\0");
    assert_eq!(
        text.get(..expected.len()),
        Some(expected.as_slice()),
        "one variable, then the double NUL terminator"
    );

    // No clone: the block is just the terminator, and the process
    // environment is untouched.
    write_regs(&mut engine, 0, out_va, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlcreateenvironment").return_value,
        STATUS_SUCCESS
    );
    let empty = read_guest_u64(&mut engine, out_va);
    assert_ne!(empty, 0);
    assert_eq!(read_guest_u16(&mut engine, empty), 0);
    assert_eq!(read_guest_u16(&mut engine, empty + 2), 0);
    assert_eq!(state.process.environment.len(), 1);

    // A NULL out pointer is the invalid form, not a silent success.
    write_regs(&mut engine, 1, 0, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlcreateenvironment").return_value,
        STATUS_INVALID_PARAMETER
    );
}

/// `CreateProcess` takes either encoding; both walk to the double NUL, step by
/// guest units rather than decoded characters, and split at the first `=`.
#[test]
fn an_environment_block_reads_the_same_in_utf16_and_ansi() {
    let mut engine = test_engine();
    let block: u64 = 0xA300;
    let expected = [
        ("PLACE".to_owned(), "caf\u{e9}".to_owned()),
        ("ENTRY".to_owned(), "vs/a=b".to_owned()),
    ];

    let wide: Vec<u8> = "PLACE=caf\u{e9}\0ENTRY=vs/a=b\0\0AFTER=1\0"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    engine.mem_write(block, &wide).expect("write UTF-16 block");
    let entries = super::env::read_env_block(&mut engine, block, true).expect("UTF-16 block");
    assert_eq!(entries, expected);

    engine
        .mem_write(block, b"PLACE=caf\xC3\xA9\0ENTRY=vs/a=b\0\0AFTER=1\0")
        .expect("write ANSI block");
    let entries = super::env::read_env_block(&mut engine, block, false).expect("ANSI block");
    assert_eq!(entries, expected);
}

#[test]
fn rtl_environment_block_set_then_query_round_trips() {
    let mut engine = test_engine();
    let mut state = test_state();
    engine
        .mem_write(HEAP_CTRL, &HEAP_CTRL.to_le_bytes())
        .expect("seed heap bump cursor");
    let env_out: u64 = 0xA300;
    let name_string: u64 = 0xA400;
    let name_buffer: u64 = 0xA440;
    let value_string: u64 = 0xA500;
    let value_buffer: u64 = 0xA540;
    let query_string: u64 = 0xA600;
    let query_buffer: u64 = 0xA640;

    write_regs(&mut engine, 0, env_out, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlcreateenvironment").return_value,
        STATUS_SUCCESS
    );
    let block = read_guest_u64(&mut engine, env_out);
    write_unicode_string(&mut engine, name_string, name_buffer, "WIE_TEST");
    write_unicode_string_out(&mut engine, query_string, query_buffer, 64);

    // Nothing in the block yet.
    write_regs(&mut engine, block, name_string, query_string, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlqueryenvironmentvariable_u").return_value,
        STATUS_VARIABLE_NOT_FOUND
    );

    // Set it: the block pointer moves to the re-encoded copy.
    write_unicode_string(&mut engine, value_string, value_buffer, "value");
    write_regs(&mut engine, env_out, name_string, value_string, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlsetenvironmentvariable").return_value,
        STATUS_SUCCESS
    );
    let updated = read_guest_u64(&mut engine, env_out);
    assert_ne!(updated, 0);
    let mut text = [0_u8; 32];
    engine.mem_read(updated, &mut text).expect("read the block");
    let expected = utf16_bytes("WIE_TEST=value\0\0");
    assert_eq!(text.get(..expected.len()), Some(expected.as_slice()));

    // Query it back: `Length` is the value alone, no terminator.
    write_regs(&mut engine, updated, name_string, query_string, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlqueryenvironmentvariable_u").return_value,
        STATUS_SUCCESS
    );
    assert_eq!(read_guest_u16(&mut engine, query_string), 10);
    let mut value = [0_u8; 10];
    engine
        .mem_read(query_buffer, &mut value)
        .expect("read value");
    assert_eq!(value, utf16_bytes("value").as_slice());

    // A Value buffer too small for the text is the documented shortfall.
    write_unicode_string_out(&mut engine, query_string, query_buffer, 2);
    write_regs(&mut engine, updated, name_string, query_string, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlqueryenvironmentvariable_u").return_value,
        STATUS_BUFFER_TOO_SMALL
    );

    // A NULL block is the process environment; a NULL Value deletes.
    write_regs(&mut engine, env_out, name_string, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlsetenvironmentvariable").return_value,
        STATUS_SUCCESS
    );
    assert!(
        state
            .process
            .environment
            .iter()
            .all(|(name, _)| name != "WIE_TEST"),
        "the NULL-block form edits the process environment, and deletes here"
    );

    // Destroy accepts the block, and a NULL block is not an error.
    write_regs(&mut engine, updated, 0, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtldestroyenvironment").return_value,
        STATUS_SUCCESS
    );
    write_regs(&mut engine, 0, 0, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtldestroyenvironment").return_value,
        STATUS_SUCCESS
    );
}

#[test]
fn rtl_expand_environment_strings_u_substitutes_from_the_block() {
    let mut engine = test_engine();
    let mut state = test_state();
    engine
        .mem_write(HEAP_CTRL, &HEAP_CTRL.to_le_bytes())
        .expect("seed heap bump cursor");
    let block_va: u64 = 0xA700;
    let source_string: u64 = 0xA800;
    let source_buffer: u64 = 0xA840;
    let target_string: u64 = 0xA900;
    let target_buffer: u64 = 0xA940;
    let return_length_va: u64 = 0xA980;

    // A block with two variables, written the way the RTL stores them.
    let block = utf16_bytes("WIE_DIR=C:\\wie\0WIE_EMPTY=\0\0");
    engine.mem_write(block_va, &block).expect("write block");
    write_unicode_string(
        &mut engine,
        source_string,
        source_buffer,
        "%WIE_DIR%\\bin;%UNKNOWN%;%WIE_EMPTY%",
    );
    write_unicode_string_out(&mut engine, target_string, target_buffer, 128);

    write_regs(
        &mut engine,
        block_va,
        source_string,
        target_string,
        return_length_va,
    );
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlexpandenvironmentstrings_u").return_value,
        STATUS_SUCCESS
    );
    let expected = "C:\\wie\\bin;%UNKNOWN%;";
    assert_eq!(
        read_guest_u16(&mut engine, target_string),
        u16::try_from(expected.encode_utf16().count() * 2).expect("length")
    );
    let mut expanded = vec![0_u8; expected.encode_utf16().count() * 2];
    engine
        .mem_read(target_buffer, &mut expanded)
        .expect("read expansion");
    assert_eq!(expanded, utf16_bytes(expected));
    assert_eq!(
        read_guest_u32(&mut engine, return_length_va),
        u32::try_from(expected.encode_utf16().count() * 2).expect("returns length")
    );

    // A target too small reports the required byte count and fails.
    write_unicode_string_out(&mut engine, target_string, target_buffer, 4);
    write_regs(
        &mut engine,
        block_va,
        source_string,
        target_string,
        return_length_va,
    );
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlexpandenvironmentstrings_u").return_value,
        STATUS_BUFFER_TOO_SMALL
    );
    assert_eq!(
        read_guest_u32(&mut engine, return_length_va),
        u32::try_from(expected.encode_utf16().count() * 2).expect("required length")
    );
}

#[test]
fn rtl_is_text_unicode_forwards_the_shared_analysis() {
    let mut engine = test_engine();
    let mut state = test_state();
    let buffer_va: u64 = 0xAA00;
    let result_va: u64 = 0xAB00;
    // A leading BOM plus UTF-16LE text: STAT_REVERSEBYTE (0x0008).
    let bytes = [0xff_u8, 0xfe, 0x41, 0x00, 0x42, 0x00];
    engine
        .mem_write(buffer_va, &bytes)
        .expect("write text buffer");
    engine
        .mem_write(result_va, &0xffff_u32.to_le_bytes())
        .expect("write caller mask");

    write_regs(&mut engine, buffer_va, 6, result_va, 0);
    let result = dispatch(&mut engine, &mut state, "rtlistextunicode");
    assert_ne!(result.return_value, 0, "Unicode text is a positive answer");
    assert_ne!(
        read_guest_u32(&mut engine, result_va) & 0x0008,
        0,
        "the BOM signature is reported through the caller's mask"
    );

    // An odd length is still reported as text (STAT_ILLEGALODDSIZE), so the
    // forward is the analysis, not a blanket answer.
    write_regs(&mut engine, buffer_va, 5, 0, 0);
    let result = dispatch(&mut engine, &mut state, "rtlistextunicode");
    assert_ne!(result.return_value, 0);
}

#[test]
fn rtl_unicode_to_multi_byte_converts_acp_and_reports_the_size() {
    let mut engine = test_engine();
    let mut state = test_state();
    let source_va: u64 = 0xAC00;
    let destination_va: u64 = 0xAD00;
    let size_va: u64 = 0xAE00;
    let written_va: u64 = 0xAF00;
    let source_length_va = STACK_TOP + 0x28;
    // "ABé": two ASCII bytes and a Windows-1252 0xE9, three units.
    write_wide(&mut engine, source_va, "AB\u{e9}");

    write_regs(&mut engine, size_va, source_va, 6, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlunicodetomultibytesize").return_value,
        STATUS_SUCCESS
    );
    assert_eq!(
        read_guest_u32(&mut engine, size_va),
        3,
        "one ACP byte per unit"
    );

    engine
        .mem_write(source_length_va, &6_u64.to_le_bytes())
        .expect("stack arg 5");
    write_regs(&mut engine, destination_va, 8, written_va, source_va);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlunicodetomultibyten").return_value,
        STATUS_SUCCESS
    );
    let mut converted = [0_u8; 8];
    engine
        .mem_read(destination_va, &mut converted)
        .expect("read conversion");
    assert_eq!(converted.get(..3), Some([b'A', b'B', 0xE9_u8].as_slice()));
    assert_eq!(read_guest_u32(&mut engine, written_va), 3);

    // A destination that cannot hold the whole string fails without a partial
    // write — the caller is expected to have asked for the size first.
    engine
        .mem_write(source_length_va, &6_u64.to_le_bytes())
        .expect("stack arg 5");
    write_regs(&mut engine, destination_va, 2, written_va, source_va);
    assert_eq!(
        dispatch(&mut engine, &mut state, "rtlunicodetomultibyten").return_value,
        STATUS_BUFFER_TOO_SMALL
    );
}

#[test]
fn nt_delete_key_drops_the_key_and_its_subkeys() {
    let mut engine = test_engine();
    let mut state = key_state();
    let call = key_call();
    write_object_attributes(
        &mut engine,
        KEY_ATTRS,
        0,
        r"\Registry\Machine\Software\WIE Delete",
    );
    assert_eq!(
        call.run(&mut engine, &mut state, "ntcreatekey"),
        STATUS_SUCCESS
    );
    let parent = read_guest_u64(&mut engine, KEY_HANDLE_OUT);

    write_object_attributes(&mut engine, KEY_ATTRS, parent, "Child");
    assert_eq!(
        call.run(&mut engine, &mut state, "ntcreatekey"),
        STATUS_SUCCESS
    );
    let child = read_guest_u64(&mut engine, KEY_HANDLE_OUT);
    assert_ne!(child, parent);
    assert!(registry::key_path(&state, child).is_some());

    // Deleting the parent handle drops the key and the record below it.
    write_regs(&mut engine, parent, 0, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "ntdeletekey").return_value,
        STATUS_SUCCESS
    );
    assert!(registry::key_path(&state, parent).is_none());
    assert!(
        registry::key_path(&state, child).is_none(),
        "a subkey handle goes with the key it names"
    );

    // The path is gone: reopening it (from the hive root, since the parent
    // record the child was opened through is gone too) is
    // OBJECT_NAME_NOT_FOUND, and a create sees a brand new key again.
    write_object_attributes(
        &mut engine,
        KEY_ATTRS,
        0,
        r"\Registry\Machine\Software\WIE Delete",
    );
    assert_eq!(
        call.run(&mut engine, &mut state, "ntopenkey"),
        STATUS_OBJECT_NAME_NOT_FOUND
    );
    assert_eq!(
        call.run(&mut engine, &mut state, "ntcreatekey"),
        STATUS_SUCCESS
    );
    assert_eq!(read_guest_u32(&mut engine, KEY_DISPOSITION_OUT), 1);

    // A hive root has no record to delete, and a NULL handle is not one either.
    write_regs(&mut engine, crate::registry::HKEY_LOCAL_MACHINE, 0, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "ntdeletekey").return_value,
        STATUS_INVALID_HANDLE
    );
    write_regs(&mut engine, 0, 0, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "ntdeletekey").return_value,
        STATUS_INVALID_HANDLE
    );
}

/// Write an `IMAGE_RESOURCE_DIRECTORY` header with `named` string entries and
/// `by_id` numeric ones.
fn write_resource_directory(engine: &mut IcedCpu, va: u64, named: u16, by_id: u16) {
    let mut header = [0_u8; 16];
    header[12..14].copy_from_slice(&named.to_le_bytes());
    header[14..16].copy_from_slice(&by_id.to_le_bytes());
    engine
        .mem_write(va, &header)
        .expect("write resource directory");
}

/// Write one `IMAGE_RESOURCE_DIRECTORY_ENTRY`.
fn write_resource_entry(engine: &mut IcedCpu, va: u64, name: u32, data: u32) {
    let mut entry = [0_u8; 8];
    entry[0..4].copy_from_slice(&name.to_le_bytes());
    entry[4..8].copy_from_slice(&data.to_le_bytes());
    engine.mem_write(va, &entry).expect("write resource entry");
}

/// Map a one-section PE32+ image at `image_base` whose `.rsrc` tree carries
/// `(RT_RCDATA 10, name 1, language 0x409)`. Each level has a single entry, so
/// every directory `LdrFindResourceDirectory_U` accepts has a distinct answer.
fn write_image_with_resources(engine: &mut IcedCpu, image_base: u64) {
    let mut dos = [0_u8; 0x40];
    dos[0..2].copy_from_slice(b"MZ");
    dos[0x3c..0x40].copy_from_slice(&0x80_u32.to_le_bytes());
    engine
        .mem_write(image_base, &dos)
        .expect("write DOS header");

    let mut nt = [0_u8; 24];
    nt[0..4].copy_from_slice(b"PE\0\0");
    nt[6..8].copy_from_slice(&1_u16.to_le_bytes()); // NumberOfSections
    nt[20..22].copy_from_slice(&240_u16.to_le_bytes()); // SizeOfOptionalHeader
    engine
        .mem_write(image_base + 0x80, &nt)
        .expect("write NT headers");

    // The optional header starts after the signature and the COFF header.
    let optional = image_base + 0x98;
    engine
        .mem_write(optional, &0x020b_u16.to_le_bytes())
        .expect("write PE32+ magic");
    engine
        .mem_write(optional + 108, &16_u32.to_le_bytes())
        .expect("write NumberOfRvaAndSizes");
    // `IMAGE_DIRECTORY_ENTRY_RESOURCE` (index 2): RVA 0x200, 0x100 bytes.
    engine
        .mem_write(optional + 112 + 16, &0x200_u32.to_le_bytes())
        .expect("write resource RVA");
    engine
        .mem_write(optional + 112 + 20, &0x100_u32.to_le_bytes())
        .expect("write resource size");
    // One `.rsrc` section at RVA 0x200, 0x100 bytes of virtual and raw size.
    let section = optional + 240;
    engine
        .mem_write(section + 8, &0x100_u32.to_le_bytes())
        .expect("write VirtualSize");
    engine
        .mem_write(section + 12, &0x200_u32.to_le_bytes())
        .expect("write VirtualAddress");
    engine
        .mem_write(section + 16, &0x100_u32.to_le_bytes())
        .expect("write SizeOfRawData");

    let rsrc = image_base + 0x200;
    write_resource_directory(engine, rsrc, 0, 1);
    write_resource_directory(engine, rsrc + 0x40, 0, 1);
    write_resource_directory(engine, rsrc + 0x80, 0, 1);
    write_resource_directory(engine, rsrc + 0xC0, 0, 1);
    // Root -> type 10 (RT_RCDATA), type -> name 1, name -> language 0x409,
    // and the language entry is the leaf (a data entry, high bit clear).
    write_resource_entry(engine, rsrc + 0x10, 10, 0x8000_0000 | 0x40);
    write_resource_entry(engine, rsrc + 0x50, 1, 0x8000_0000 | 0x80);
    write_resource_entry(engine, rsrc + 0x90, 0x409, 0x8000_0000 | 0xC0);
    write_resource_entry(engine, rsrc + 0xD0, 0x409, 0xA0);
}

/// Dispatch one ntdll export with `image_base` as the process image, so the
/// resource handlers resolve a module the test mapped itself.
fn dispatch_with_image(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    image_base: u64,
    name: &str,
) -> WinApiHandlerResult {
    let environment = crate::WinApiEnvironment {
        image_base,
        ..test_environment_with_process_heap()
    };
    let mut ctx = HandlerContext::new(engine, environment, state);
    dispatch_ntdll(&mut ctx, name)
        .expect("ntdll dispatch must not error")
        .expect("export must be implemented")
}

#[test]
fn ldr_find_resource_directory_walks_each_level() {
    const IMAGE_BASE: u64 = 0x1000;
    let mut engine = test_engine();
    let mut state = test_state();
    write_image_with_resources(&mut engine, IMAGE_BASE);
    let out_va: u64 = 0xB000;
    let info_va: u64 = 0xB100;

    // Level 0 is the root directory itself.
    write_regs(&mut engine, IMAGE_BASE, info_va, 0, out_va);
    assert_eq!(
        dispatch_with_image(
            &mut engine,
            &mut state,
            IMAGE_BASE,
            "ldrfindresourcedirectory_u"
        )
        .return_value,
        STATUS_SUCCESS
    );
    assert_eq!(read_guest_u64(&mut engine, out_va), IMAGE_BASE + 0x200);

    // Level 1 descends into the type directory.
    engine
        .mem_write(info_va, &10_u64.to_le_bytes())
        .expect("write LDR_RESOURCE_INFO");
    write_regs(&mut engine, IMAGE_BASE, info_va, 1, out_va);
    assert_eq!(
        dispatch_with_image(
            &mut engine,
            &mut state,
            IMAGE_BASE,
            "ldrfindresourcedirectory_u"
        )
        .return_value,
        STATUS_SUCCESS
    );
    assert_eq!(read_guest_u64(&mut engine, out_va), IMAGE_BASE + 0x240);

    // Level 2 descends into the name directory.
    engine
        .mem_write(info_va + 8, &1_u64.to_le_bytes())
        .expect("write LDR_RESOURCE_INFO.Name");
    write_regs(&mut engine, IMAGE_BASE, info_va, 2, out_va);
    assert_eq!(
        dispatch_with_image(
            &mut engine,
            &mut state,
            IMAGE_BASE,
            "ldrfindresourcedirectory_u"
        )
        .return_value,
        STATUS_SUCCESS
    );
    assert_eq!(read_guest_u64(&mut engine, out_va), IMAGE_BASE + 0x280);

    // A type the tree does not carry is STATUS_RESOURCE_DATA_NOT_FOUND.
    engine
        .mem_write(info_va, &77_u64.to_le_bytes())
        .expect("write LDR_RESOURCE_INFO");
    write_regs(&mut engine, IMAGE_BASE, info_va, 1, out_va);
    assert_eq!(
        dispatch_with_image(
            &mut engine,
            &mut state,
            IMAGE_BASE,
            "ldrfindresourcedirectory_u"
        )
        .return_value,
        STATUS_RESOURCE_DATA_NOT_FOUND
    );

    // Level 3 is the data-entry walk, which is LdrFindResource_U's job.
    write_regs(&mut engine, IMAGE_BASE, info_va, 3, out_va);
    assert_eq!(
        dispatch_with_image(
            &mut engine,
            &mut state,
            IMAGE_BASE,
            "ldrfindresourcedirectory_u"
        )
        .return_value,
        STATUS_INVALID_PARAMETER
    );

    // An unmapped image base has no resource directory at all.
    write_regs(&mut engine, 0, info_va, 1, out_va);
    assert_eq!(
        dispatch_with_image(
            &mut engine,
            &mut state,
            0x20_0000,
            "ldrfindresourcedirectory_u"
        )
        .return_value,
        STATUS_RESOURCE_DATA_NOT_FOUND
    );

    // A handle that names no loaded module is an invalid handle.
    write_regs(&mut engine, 0x5000, info_va, 0, out_va);
    assert_eq!(
        dispatch_with_image(
            &mut engine,
            &mut state,
            IMAGE_BASE,
            "ldrfindresourcedirectory_u"
        )
        .return_value,
        STATUS_INVALID_HANDLE
    );
}

// ─── NtQueryDirectoryFile ──────────────────────────────────────────────
//
// libuv's `uv_fs_scandir` (so every Node `fs.readdirSync`) walks a directory
// opened with `FILE_FLAG_BACKUP_SEMANTICS` through this NT call. The layouts
// below are asserted field by field, because a wrong offset is invisible to a
// test that only counts names.

const DIR_HANDLE: u64 = 0xC0;
const DIR_IO_STATUS: u64 = 0xB000;
const DIR_INFO: u64 = 0xB100;
/// A `UNICODE_STRING` (`Length` @0, `MaximumLength` @2, `Buffer` @8).
const DIR_MASK_STRING: u64 = 0xB900;
const DIR_MASK_TEXT: u64 = 0xBA00;

/// A bottle whose `C:\lsdir` holds `files`, plus an open directory handle for
/// it: exactly the handle shape `CreateFileW` gives libuv.
fn directory_state(tag: &str, files: &[&str]) -> (WinApiState, u64) {
    let root = std::env::temp_dir().join(format!("wie-nt-query-dir-{tag}-{}", std::process::id()));
    let host = root.join("drive_c").join("lsdir");
    std::fs::create_dir_all(&host).expect("create the fixture directory");
    for name in files {
        std::fs::write(host.join(name), b"x").expect("seed a fixture entry");
    }
    let mut state = test_state();
    state.file_io.bottle_root = Some(root.clone());
    state.file_io.volumes = crate::vfs::VolumeConfig {
        bottle_root: Some(root),
        drive_d_root: None,
    };
    state.kernel.sync.objects.insert(
        crate::KernelHandle::from(DIR_HANDLE),
        crate::KernelObject::File(Box::new(crate::OpenGuestFile {
            handle: DIR_HANDLE,
            path: std::sync::Arc::from(r"C:\lsdir"),
            host_path: Some(std::sync::Arc::from(host)),
            ..Default::default()
        })),
    );
    (state, DIR_HANDLE)
}

/// One `NtQueryDirectoryFile` call: status, `Information`, and the bytes it
/// wrote.
struct DirCall {
    status: u64,
    information: u64,
    buffer: Vec<u8>,
}

/// The `NtQueryDirectoryFile` arguments a call varies.
#[derive(Clone, Copy)]
struct Query {
    class: u64,
    length: u64,
    single: bool,
    mask_va: u64,
    restart: bool,
}

impl Query {
    /// A walk of `class` into a `length`-byte buffer, no mask, no restart.
    const fn new(class: u64, length: u64) -> Self {
        Self {
            class,
            length,
            single: false,
            mask_va: 0,
            restart: false,
        }
    }

    /// Ask for one entry per call (`ReturnSingleEntry`).
    const fn single(self) -> Self {
        Self {
            single: true,
            ..self
        }
    }

    /// Filter the directory with the `UNICODE_STRING` at `mask_va`.
    const fn masked(self, mask_va: u64) -> Self {
        Self { mask_va, ..self }
    }

    /// Re-match from the first entry (`RestartScan`).
    const fn restarting(self) -> Self {
        Self {
            restart: true,
            ..self
        }
    }
}

fn query_directory(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    handle: u64,
    query: Query,
) -> DirCall {
    write_regs(engine, handle, 0, 0, 0);
    let args = [
        DIR_IO_STATUS,
        DIR_INFO,
        query.length,
        query.class,
        u64::from(query.single),
        query.mask_va,
        u64::from(query.restart),
    ];
    for (slot, value) in args.iter().enumerate() {
        let at = STACK_TOP + 0x28 + u64::try_from(slot).expect("slot fits") * 8;
        engine
            .mem_write(at, &value.to_le_bytes())
            .expect("write a stack argument");
    }
    let status = dispatch(engine, state, "ntquerydirectoryfile").return_value;
    let information = read_guest_u64(engine, DIR_IO_STATUS + 8);
    let wanted = usize::try_from(information.min(query.length)).unwrap_or(0);
    let mut buffer = vec![0_u8; wanted];
    if !buffer.is_empty() {
        engine
            .mem_read(DIR_INFO, &mut buffer)
            .expect("read the entry buffer");
    }
    DirCall {
        status,
        information,
        buffer,
    }
}

fn slice_u32(bytes: &[u8], at: usize) -> u32 {
    let mut raw = [0_u8; 4];
    if let Some(slot) = bytes.get(at..at + 4) {
        raw.copy_from_slice(slot);
    }
    u32::from_le_bytes(raw)
}

fn slice_u64(bytes: &[u8], at: usize) -> u64 {
    let mut raw = [0_u8; 8];
    if let Some(slot) = bytes.get(at..at + 8) {
        raw.copy_from_slice(slot);
    }
    u64::from_le_bytes(raw)
}

/// Split a returned buffer into its records, following `NextEntryOffset` the
/// way a guest does.
fn records(buffer: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut offset = 0_usize;
    while let Some(head) = buffer.get(offset..) {
        let next = usize::try_from(slice_u32(head, 0)).unwrap_or(0);
        let end = if next == 0 {
            buffer.len()
        } else {
            offset.saturating_add(next)
        };
        let Some(record) = buffer.get(offset..end) else {
            break;
        };
        out.push(record.to_vec());
        if next == 0 {
            break;
        }
        offset = end;
    }
    out
}

/// The `FileName` of one record, cut to its `FileNameLength`.
fn record_name(record: &[u8], length_at: usize, header: usize) -> String {
    let length = usize::try_from(slice_u32(record, length_at)).unwrap_or(0);
    let bytes = record
        .get(header..header.saturating_add(length))
        .unwrap_or_default();
    let (pairs, _odd_tail) = bytes.as_chunks::<2>();
    let units: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
    String::from_utf16_lossy(&units)
}

fn names_of(call: &DirCall, length_at: usize, header: usize) -> Vec<String> {
    records(&call.buffer)
        .iter()
        .map(|record| record_name(record, length_at, header))
        .collect()
}

/// The names in a returned buffer with `.`/`..` kept first and the host
/// directory's own (unspecified) order sorted out.
fn sorted_names(call: &DirCall, length_at: usize, header: usize) -> Vec<String> {
    let mut names = names_of(call, length_at, header);
    let mut rest = names.split_off(names.len().min(2));
    rest.sort();
    names.extend(rest);
    names
}

#[test]
fn nt_query_directory_file_writes_id_both_entries() {
    let (mut state, handle) = directory_state("id-both", &["a.txt", "b.txt"]);
    let mut engine = test_engine();
    let call = query_directory(&mut engine, &mut state, handle, Query::new(37, 1024));

    assert_eq!(call.status, STATUS_SUCCESS);
    assert_eq!(
        sorted_names(&call, 60, 104),
        vec![".", "..", "a.txt", "b.txt"]
    );
    // 112 + 112 + 120 + 120: each record is `align8(104 + FileNameLength)`.
    assert_eq!(call.information, 464);
    assert_eq!(
        u64::from(read_guest_u32(&mut engine, DIR_IO_STATUS)),
        STATUS_SUCCESS
    );

    let first = &records(&call.buffer)[0];
    assert_eq!(slice_u32(first, 0), 112, "NextEntryOffset");
    assert_eq!(slice_u32(first, 4), 0, "FileIndex");
    for slot in 0..4 {
        assert_eq!(
            slice_u64(first, 8 + slot * 8),
            crate::kernel32::FIXED_SYSTEM_FILETIME,
            "times @{}",
            8 + slot * 8
        );
    }
    assert_eq!(slice_u64(first, 40), 0, "EndOfFile");
    assert_eq!(slice_u64(first, 48), 0, "AllocationSize");
    assert_eq!(
        slice_u32(first, 56),
        crate::vfs::FILE_ATTRIBUTE_DIRECTORY,
        "FileAttributes"
    );
    assert_eq!(slice_u32(first, 60), 2, "FileNameLength");
    assert_eq!(slice_u32(first, 64), 0, "EaSize");
    assert_eq!(first[68], 0, "ShortNameLength");
    assert_ne!(slice_u64(first, 96), 0, "FileId");
    assert_eq!(record_name(first, 60, 104), ".");

    // The file record carries its size and the archive attribute.
    let file = &records(&call.buffer)[2];
    assert_eq!(slice_u64(file, 40), 1, "EndOfFile");
    assert_eq!(slice_u64(file, 48), 4096, "AllocationSize");
    assert_eq!(
        slice_u32(file, 56),
        crate::vfs::FILE_ATTRIBUTE_ARCHIVE,
        "FileAttributes"
    );
    assert_eq!(slice_u32(file, 4), 2, "FileIndex");

    // The walk ends with the warning NT uses, and no bytes: STATUS_NO_MORE_FILES.
    let last = query_directory(&mut engine, &mut state, handle, Query::new(37, 1024));
    assert_eq!(last.status, 0x8000_0006);
    assert_eq!(last.information, 0);
    assert_eq!(
        u64::from(read_guest_u32(&mut engine, DIR_IO_STATUS)),
        0x8000_0006
    );
}

#[test]
fn nt_query_directory_file_writes_both_entries() {
    let (mut state, handle) = directory_state("both", &["a.txt", "b.txt"]);
    let mut engine = test_engine();
    let call = query_directory(&mut engine, &mut state, handle, Query::new(3, 1024));

    assert_eq!(call.status, STATUS_SUCCESS);
    assert_eq!(
        sorted_names(&call, 60, 94),
        vec![".", "..", "a.txt", "b.txt"]
    );
    // 96 + 104 + 104 + 104: `align8(94 + FileNameLength)` per record, where
    // `..`'s four name bytes push it over the first 8-byte boundary.
    assert_eq!(call.information, 408);

    let first = &records(&call.buffer)[0];
    assert_eq!(slice_u32(first, 0), 96, "NextEntryOffset");
    assert_eq!(slice_u32(first, 64), 0, "EaSize");
    assert_eq!(first[68], 0, "ShortNameLength");
    // `ShortName[12]` occupies @70..@94 and ends exactly where the name starts.
    assert_eq!(slice_u32(first, 60), 2, "FileNameLength");
    assert_eq!(record_name(first, 60, 94), ".");
}

#[test]
fn nt_query_directory_file_writes_directory_entries() {
    let (mut state, handle) = directory_state("dir-info", &["a.txt", "b.txt"]);
    let mut engine = test_engine();
    let call = query_directory(&mut engine, &mut state, handle, Query::new(1, 1024));

    assert_eq!(call.status, STATUS_SUCCESS);
    assert_eq!(
        sorted_names(&call, 60, 64),
        vec![".", "..", "a.txt", "b.txt"]
    );
    // 72 + 72 + 80 + 80: `align8(64 + FileNameLength)` per record.
    assert_eq!(call.information, 304);

    let first = &records(&call.buffer)[0];
    assert_eq!(slice_u32(first, 0), 72, "NextEntryOffset");
    assert_eq!(slice_u32(first, 4), 0, "FileIndex");
    assert_eq!(slice_u64(first, 8), crate::kernel32::FIXED_SYSTEM_FILETIME);
    assert_eq!(
        slice_u32(first, 56),
        crate::vfs::FILE_ATTRIBUTE_DIRECTORY,
        "FileAttributes"
    );
    assert_eq!(record_name(first, 60, 64), ".");
}

#[test]
fn nt_query_directory_file_writes_names_entries() {
    let (mut state, handle) = directory_state("names", &["a.txt", "b.txt"]);
    let mut engine = test_engine();
    let call = query_directory(&mut engine, &mut state, handle, Query::new(12, 1024));

    assert_eq!(call.status, STATUS_SUCCESS);
    assert_eq!(
        sorted_names(&call, 8, 12),
        vec![".", "..", "a.txt", "b.txt"]
    );
    // 16 + 16 + 24 + 24: `align8(12 + FileNameLength)` per record.
    assert_eq!(call.information, 80);

    let first = &records(&call.buffer)[0];
    assert_eq!(slice_u32(first, 0), 16, "NextEntryOffset");
    assert_eq!(slice_u32(first, 4), 0, "FileIndex");
    assert_eq!(slice_u32(first, 8), 2, "FileNameLength");
    assert_eq!(record_name(first, 8, 12), ".");
}

/// The two classes no caller in WIE reaches yet, checked at their own offsets:
/// `FileFullDirectoryInformation` (2) and `FileIdFullDirectoryInformation` (38).
#[test]
fn nt_query_directory_file_writes_full_and_id_full_entries() {
    let (mut state, handle) = directory_state("full", &["a.txt"]);
    let mut engine = test_engine();

    let full = query_directory(
        &mut engine,
        &mut state,
        handle,
        Query::new(2, 1024).restarting(),
    );
    assert_eq!(full.status, STATUS_SUCCESS);
    assert_eq!(sorted_names(&full, 60, 68), vec![".", "..", "a.txt"]);
    let first = &records(&full.buffer)[0];
    assert_eq!(slice_u32(first, 0), 72, "align8(68 + 2)");
    assert_eq!(slice_u32(first, 64), 0, "EaSize");
    assert_eq!(record_name(first, 60, 68), ".");

    let id_full = query_directory(
        &mut engine,
        &mut state,
        handle,
        Query::new(38, 1024).restarting(),
    );
    assert_eq!(id_full.status, STATUS_SUCCESS);
    assert_eq!(sorted_names(&id_full, 60, 80), vec![".", "..", "a.txt"]);
    let first = &records(&id_full.buffer)[0];
    assert_eq!(slice_u32(first, 0), 88, "align8(80 + 2)");
    assert_ne!(slice_u64(first, 72), 0, "FileId");
    assert_eq!(record_name(first, 60, 80), ".");
}

#[test]
fn nt_query_directory_file_paginates_until_no_more_files() {
    let (mut state, handle) = directory_state("pages", &["a.txt", "b.txt"]);
    let mut engine = test_engine();
    let mut seen: Vec<String> = Vec::new();
    // 130 bytes holds one record at a time (a name record is 112..120 bytes).
    for _ in 0..16 {
        let call = query_directory(&mut engine, &mut state, handle, Query::new(37, 130));
        if call.status == 0x8000_0006 {
            assert_eq!(call.information, 0);
            break;
        }
        assert_eq!(call.status, STATUS_SUCCESS);
        let page = records(&call.buffer);
        assert_eq!(page.len(), 1, "one record per page at 130 bytes");
        assert!(call.information <= 130);
        // The page's last (here only) record ends the buffer.
        assert_eq!(slice_u32(page[0].get(..).expect("record"), 0), 0);
        seen.extend(names_of(&call, 60, 104));
    }
    seen.sort();
    assert_eq!(seen, vec![".", "..", "a.txt", "b.txt"]);
}

#[test]
fn nt_query_directory_file_restart_scan_rewinds_the_walk() {
    let (mut state, handle) = directory_state("restart", &["a.txt", "b.txt"]);
    let mut engine = test_engine();
    let whole = query_directory(&mut engine, &mut state, handle, Query::new(37, 1024));
    assert_eq!(records(&whole.buffer).len(), 4);

    // A second call without RestartScan has nothing left.
    let drained = query_directory(&mut engine, &mut state, handle, Query::new(37, 1024));
    assert_eq!(drained.status, 0x8000_0006);

    let restarted = query_directory(
        &mut engine,
        &mut state,
        handle,
        Query::new(37, 1024).restarting(),
    );
    assert_eq!(restarted.status, STATUS_SUCCESS);
    assert_eq!(records(&restarted.buffer).len(), 4);
    assert_eq!(
        names_of(&restarted, 60, 104).first().map(String::as_str),
        Some(".")
    );
}

#[test]
fn nt_query_directory_file_return_single_entry_writes_one() {
    let (mut state, handle) = directory_state("single", &["a.txt", "b.txt"]);
    let mut engine = test_engine();
    let mut seen: Vec<String> = Vec::new();
    for _ in 0..16 {
        let call = query_directory(
            &mut engine,
            &mut state,
            handle,
            Query::new(37, 1024).single(),
        );
        if call.status == 0x8000_0006 {
            break;
        }
        assert_eq!(call.status, STATUS_SUCCESS);
        let page = records(&call.buffer);
        assert_eq!(
            page.len(),
            1,
            "ReturnSingleEntry caps the page at one record"
        );
        seen.extend(names_of(&call, 60, 104));
    }
    seen.sort();
    assert_eq!(seen, vec![".", "..", "a.txt", "b.txt"]);
}

#[test]
fn nt_query_directory_file_reports_buffer_overflow_without_consuming() {
    let (mut state, handle) = directory_state("overflow", &["a.txt", "b.txt"]);
    let mut engine = test_engine();
    // `FileIdBothDirectoryInformation` needs 104 bytes of header alone.
    let small = query_directory(&mut engine, &mut state, handle, Query::new(37, 8));
    assert_eq!(small.status, 0x8000_0005);
    assert_eq!(small.information, 0);
    assert_eq!(
        u64::from(read_guest_u32(&mut engine, DIR_IO_STATUS)),
        0x8000_0005
    );

    // The cursor did not move: the first entry is still the next one out.
    let grown = query_directory(&mut engine, &mut state, handle, Query::new(37, 1024));
    assert_eq!(grown.status, STATUS_SUCCESS);
    assert_eq!(
        names_of(&grown, 60, 104).first().map(String::as_str),
        Some(".")
    );
}

#[test]
fn nt_query_directory_file_rejects_bad_handles_classes_and_buffers() {
    let (mut state, handle) = directory_state("rejects", &["a.txt"]);
    let mut engine = test_engine();

    let unknown = query_directory(&mut engine, &mut state, 0x99, Query::new(37, 1024));
    assert_eq!(unknown.status, STATUS_INVALID_HANDLE);
    assert_eq!(unknown.information, 0);
    assert_eq!(
        u64::from(read_guest_u32(&mut engine, DIR_IO_STATUS)),
        STATUS_INVALID_HANDLE
    );

    let bad_class = query_directory(&mut engine, &mut state, handle, Query::new(4, 1024));
    assert_eq!(bad_class.status, STATUS_INVALID_INFO_CLASS);
    assert_eq!(bad_class.information, 0);

    // A NULL output buffer is a parameter error, not an empty directory: the
    // call cannot report anything without it.
    write_regs(&mut engine, handle, 0, 0, 0);
    for (slot, value) in [DIR_IO_STATUS, 0_u64, 1024, 37, 0, 0, 0].iter().enumerate() {
        let at = STACK_TOP + 0x28 + u64::try_from(slot).expect("slot fits") * 8;
        engine
            .mem_write(at, &value.to_le_bytes())
            .expect("write a stack argument");
    }
    assert_eq!(
        dispatch(&mut engine, &mut state, "ntquerydirectoryfile").return_value,
        STATUS_INVALID_PARAMETER
    );
}

#[test]
fn nt_query_directory_file_rejects_a_file_handle() {
    let mut engine = test_engine();
    let mut state = file_state();
    // `C:\dir\a.txt` has no directory behind its handle.
    let call = query_directory(&mut engine, &mut state, FILE_HANDLE, Query::new(37, 1024));
    assert_eq!(call.status, 0xC000_0103);
    assert_eq!(call.information, 0);
    assert_eq!(
        u64::from(read_guest_u32(&mut engine, DIR_IO_STATUS)),
        0xC000_0103
    );
}

#[test]
fn nt_query_directory_file_applies_the_mask() {
    let (mut state, handle) = directory_state("mask", &["a.txt", "b.bin"]);
    let mut engine = test_engine();
    write_unicode_string(&mut engine, DIR_MASK_STRING, DIR_MASK_TEXT, "*.txt");

    let txt = query_directory(
        &mut engine,
        &mut state,
        handle,
        Query::new(37, 1024).masked(DIR_MASK_STRING),
    );
    assert_eq!(txt.status, STATUS_SUCCESS);
    // `.` and `..` do not match a `*.txt` mask.
    assert_eq!(names_of(&txt, 60, 104), vec!["a.txt"]);

    // A mask matching nothing is STATUS_NO_SUCH_FILE, not an empty walk.
    write_unicode_string(&mut engine, DIR_MASK_STRING, DIR_MASK_TEXT, "*.zzz");
    let none = query_directory(
        &mut engine,
        &mut state,
        handle,
        Query::new(37, 1024).masked(DIR_MASK_STRING).restarting(),
    );
    assert_eq!(none.status, 0xC000_000F);
    assert_eq!(none.information, 0);
}

#[test]
fn nt_query_directory_file_reports_an_empty_listing_as_no_more_files() {
    let (mut state, handle) = directory_state("empty", &[]);
    let mut engine = test_engine();

    // An empty directory still lists `.` and `..`, so only a mask can match
    // nothing here — and that is STATUS_NO_SUCH_FILE, not the end of a walk.
    write_unicode_string(&mut engine, DIR_MASK_STRING, DIR_MASK_TEXT, "*.none");
    let none = query_directory(
        &mut engine,
        &mut state,
        handle,
        Query::new(37, 1024).masked(DIR_MASK_STRING),
    );
    assert_eq!(none.status, 0xC000_000F);

    // A handle whose guest path no longer resolves in the VFS is a listing with
    // nothing in it: the default mask then ends the walk with no bytes.
    if let Some(open_file) = state.kernel.sync.file_mut(handle) {
        open_file.path = std::sync::Arc::from(r"C:\absent");
    }
    let gone = query_directory(
        &mut engine,
        &mut state,
        handle,
        Query::new(37, 1024).restarting(),
    );
    assert_eq!(gone.status, 0x8000_0006);
    assert_eq!(gone.information, 0);
}

#[test]
fn nt_query_directory_file_close_handle_drops_the_scan() {
    let (mut state, handle) = directory_state("close", &["a.txt"]);
    let mut engine = test_engine();
    let first = query_directory(&mut engine, &mut state, handle, Query::new(37, 1024));
    assert_eq!(first.status, STATUS_SUCCESS);
    let scanning = |state: &WinApiState| {
        let directory = state.kernel.sync.file(handle);
        directory.is_some_and(|directory| directory.scan.is_some())
    };
    assert!(scanning(&state));

    write_regs(&mut engine, handle, 0, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "ntclose").return_value,
        STATUS_SUCCESS
    );
    assert!(!scanning(&state));
    let after = query_directory(&mut engine, &mut state, handle, Query::new(37, 1024));
    assert_eq!(after.status, STATUS_INVALID_HANDLE);
}

/// The two exports `api-ms-win-power-base-l1-1-0.dll` publishes, which
/// Chromium delay-loads during startup: `CallNtPowerInformation` is the NT call
/// under another name, and the platform role answers desktop so a guest does
/// not throttle itself against a battery this emulator cannot have.
#[test]
fn power_api_set_exports_answer_the_desktop_role_and_forward_to_nt_power() {
    let mut engine = test_engine();
    let mut state = test_state();
    let out_va: u64 = 0xA000;
    let output_length_va = STACK_TOP + 0x28;

    // `PowerDeterminePlatformRoleEx(POWER_PLATFORM_ROLE_VERSION)` → a role, not
    // a status: `PlatformRoleDesktop`.
    write_regs(&mut engine, 2, 0, 0, 0);
    assert_eq!(
        dispatch(&mut engine, &mut state, "powerdetermineplatformroleex").return_value,
        1,
        "PlatformRoleDesktop"
    );

    // `CallNtPowerInformation` keeps the NTSTATUS contract of the call it wraps:
    // a full-size buffer succeeds, an under-sized one reports the shortfall.
    engine
        .mem_write(output_length_va, &88_u64.to_le_bytes())
        .expect("stack arg 5");
    write_regs(&mut engine, 4, 0, 0, out_va);
    assert_eq!(
        dispatch(&mut engine, &mut state, "callntpowerinformation").return_value,
        STATUS_SUCCESS
    );
    engine
        .mem_write(output_length_va, &31_u64.to_le_bytes())
        .expect("stack arg 5");
    write_regs(&mut engine, 4, 0, 0, out_va);
    assert_eq!(
        dispatch(&mut engine, &mut state, "callntpowerinformation").return_value,
        STATUS_BUFFER_TOO_SMALL
    );
}
