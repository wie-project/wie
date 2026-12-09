use super::*;
use crate::registry::HKEY_CURRENT_USER;
use crate::state::WinApiEnvironment;
use crate::test_support::test_engine;
use crate::{HandlerContext, WinApiState};
use wie_cpu::{CpuEngine, IcedCpu};

// 0x100_0000 + 0x1_0000 - 0x100 (leave room for a dummy return address).
const STACK_TOP: u64 = 0x100_FF00;
const NOTEPAD_KEY: u64 = 0x100;
/// A scratch guest address for the SID readers.
const SID_VA: u64 = 0x3000;

fn write_regs(cpu: &mut IcedCpu, rcx: u64, rdx: u64, r8: u64, r9: u64) {
    cpu.write_rcx(rcx).ok();
    cpu.write_rdx(rdx).ok();
    cpu.write_r8(r8).ok();
    cpu.write_r9(r9).ok();
    // `return_from_win64_api` pops the return address, so RSP drifts 8
    // bytes past STACK_TOP after the first call; reset it every call.
    cpu.write_rsp(STACK_TOP).ok();
}

/// Write the 5th/6th stack arguments at their Win64 shadow-space slots.
fn write_stack_args(cpu: &mut IcedCpu, fifth: u64, sixth: u64) {
    cpu.mem_write(STACK_TOP + 0x28, &fifth.to_le_bytes())
        .expect("write 5th stack arg");
    cpu.mem_write(STACK_TOP + 0x30, &sixth.to_le_bytes())
        .expect("write 6th stack arg");
}

fn write_utf16(cpu: &mut IcedCpu, addr: u64, s: &str) {
    let mut bytes = Vec::new();
    for unit in s.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes.extend_from_slice(&0_u16.to_le_bytes());
    cpu.mem_write(addr, &bytes).expect("write utf16 string");
}

fn write_ansi(cpu: &mut IcedCpu, addr: u64, s: &str) {
    let mut bytes = s.as_bytes().to_vec();
    bytes.push(0);
    cpu.mem_write(addr, &bytes).expect("write ansi string");
}

fn test_env() -> WinApiEnvironment {
    WinApiEnvironment {
        image_base: 0x0000_0000_1400_0000,
        command_line_a_ptr: 0,
        command_line_w_ptr: 0,
        environment_strings_w_ptr: 0,
        module_file_name_a_ptr: 0,
        module_file_name_w_ptr: 0,
        process_heap_handle: 1,
    }
}

/// Default state with a bump heap covering [0x2000, 0x10000).
fn default_winapi_state() -> WinApiState {
    crate::state::tests::winapi_state_default_with_bump_heap()
}

/// The Notepad key record exists under HKCU, as RNotepad creates it.
fn seed_notepad_key(state: &mut WinApiState) {
    state.process.registry_keys.push(crate::RegistryKey {
        handle: NOTEPAD_KEY,
        parent: HKEY_CURRENT_USER,
        subkey: "Software\\Microsoft\\Notepad".into(),
    });
}

fn run_set_value_w(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    name_va: u64,
    value_type: u32,
    data_va: u64,
    cb_data: u32,
) -> u64 {
    write_regs(engine, NOTEPAD_KEY, name_va, 0, u64::from(value_type));
    write_stack_args(engine, data_va, u64::from(cb_data));
    let result = handle_reg_set_value_ex_w(&mut HandlerContext::new(engine, test_env(), state))
        .expect("RegSetValueExW handler");
    result.return_value
}

fn run_query_value_w(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    name_va: u64,
    type_va: u64,
    data_va: u64,
    cb_va: u64,
) -> u64 {
    write_regs(engine, NOTEPAD_KEY, name_va, 0, type_va);
    write_stack_args(engine, data_va, cb_va);
    let result = handle_reg_query_value_ex_w(&mut HandlerContext::new(engine, test_env(), state))
        .expect("RegQueryValueExW handler");
    result.return_value
}

fn read_u32_at(engine: &mut IcedCpu, addr: u64) -> u32 {
    let mut buf = [0_u8; 4];
    engine.mem_read(addr, &mut buf).expect("read guest u32");
    u32::from_le_bytes(buf)
}

fn read_bytes_at(engine: &mut IcedCpu, addr: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0_u8; len];
    engine.mem_read(addr, &mut buf).expect("read guest bytes");
    buf
}

#[test]
fn test_set_query_dword_round_trip_w() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    seed_notepad_key(&mut state);
    let name_va = 0x5000;
    write_utf16(&mut engine, name_va, "fWrap");
    let data_va = 0x4200;
    engine
        .mem_write(data_va, &1_u32.to_le_bytes())
        .expect("write dword value");
    assert_eq!(
        run_set_value_w(&mut engine, &mut state, name_va, 4, data_va, 4),
        0
    );

    // Query with a 16-byte buffer: expect type + data + exact size back.
    let type_va = 0x4300;
    let query_buf = 0x4400;
    let cb_va = 0x4500;
    engine
        .mem_write(cb_va, &16_u32.to_le_bytes())
        .expect("write buffer capacity");
    assert_eq!(
        run_query_value_w(&mut engine, &mut state, name_va, type_va, query_buf, cb_va),
        0 // ERROR_SUCCESS
    );
    assert_eq!(read_u32_at(&mut engine, type_va), 4); // REG_DWORD
    assert_eq!(read_u32_at(&mut engine, query_buf), 1);
    assert_eq!(read_u32_at(&mut engine, cb_va), 4); // required size, not capacity
}

#[test]
fn test_query_missing_value_returns_file_not_found() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    seed_notepad_key(&mut state);
    let name_va = 0x5000;
    write_utf16(&mut engine, name_va, "noSuchValue");
    let cb_va = 0x4500;
    engine
        .mem_write(cb_va, &8_u32.to_le_bytes())
        .expect("write cbData");
    let status = run_query_value_w(&mut engine, &mut state, name_va, 0, 0, cb_va);
    assert_eq!(status, 2); // ERROR_FILE_NOT_FOUND
    assert_eq!(read_u32_at(&mut engine, cb_va), 0); // real Windows zeroes *lpcbData
}

#[test]
fn test_query_small_buffer_returns_more_data() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    seed_notepad_key(&mut state);
    let name_va = 0x5000;
    write_utf16(&mut engine, name_va, "szHeader");
    let data_va = 0x4200;
    let stored = b"&f\0";
    engine.mem_write(data_va, stored).expect("write sz value");
    assert_eq!(
        run_set_value_w(&mut engine, &mut state, name_va, 1, data_va, 3),
        0
    );
    // Buffer of 2 bytes < stored 3 bytes.
    let query_buf = 0x4400;
    let cb_va = 0x4500;
    engine
        .mem_write(cb_va, &2_u32.to_le_bytes())
        .expect("write small capacity");
    // Sentinel the guest buffer; real Windows must leave it untouched on
    // ERROR_MORE_DATA (it only reports the required size in *lpcbData).
    let sentinel = [0xAA, 0xBB, 0xCC, 0xDD];
    engine
        .mem_write(query_buf, &sentinel)
        .expect("write sentinel into query buffer");
    let status = run_query_value_w(&mut engine, &mut state, name_va, 0, query_buf, cb_va);
    assert_eq!(status, 234); // ERROR_MORE_DATA
    assert_eq!(read_u32_at(&mut engine, cb_va), 3); // required size
    assert_eq!(read_bytes_at(&mut engine, query_buf, 4), sentinel); // buffer untouched
}

#[test]
fn test_query_size_probe_with_null_data_succeeds() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    seed_notepad_key(&mut state);
    let name_va = 0x5000;
    write_utf16(&mut engine, name_va, "szTrailer");
    let data_va = 0x4200;
    let stored = b"&t\0";
    engine.mem_write(data_va, stored).expect("write sz value");
    assert_eq!(
        run_set_value_w(&mut engine, &mut state, name_va, 1, data_va, 3),
        0
    );
    // lpData = NULL: sizing query returns success and the required size.
    let cb_va = 0x4500;
    engine
        .mem_write(cb_va, &0_u32.to_le_bytes())
        .expect("write cbData");
    let status = run_query_value_w(&mut engine, &mut state, name_va, 0, 0, cb_va);
    assert_eq!(status, 0); // ERROR_SUCCESS
    assert_eq!(read_u32_at(&mut engine, cb_va), 3);
}

#[test]
fn test_set_query_ansi_variant_round_trip() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    seed_notepad_key(&mut state);
    let name_va = 0x5000;
    write_ansi(&mut engine, name_va, "searchString");
    let data_va = 0x4200;
    engine
        .mem_write(data_va, b"notepad\0")
        .expect("write ansi sz value");
    // RegSetValueExA(hKey, "searchString", 0, REG_SZ, data, 8)
    write_regs(&mut engine, NOTEPAD_KEY, name_va, 0, u64::from(1_u32));
    write_stack_args(&mut engine, data_va, 8);
    let result = handle_reg_set_value_ex_a(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("RegSetValueExA handler");
    assert_eq!(result.return_value, 0);

    // Query via W (value names are store-wide; encoding only affects the call).
    let wname_va = 0x5100;
    write_utf16(&mut engine, wname_va, "searchString");
    let type_va = 0x4300;
    let query_buf = 0x4400;
    let cb_va = 0x4500;
    engine
        .mem_write(cb_va, &64_u32.to_le_bytes())
        .expect("write capacity");
    let status = run_query_value_w(&mut engine, &mut state, wname_va, type_va, query_buf, cb_va);
    assert_eq!(status, 0);
    assert_eq!(read_u32_at(&mut engine, type_va), 1); // REG_SZ
    assert_eq!(read_bytes_at(&mut engine, query_buf, 8), b"notepad\0");
    assert_eq!(read_u32_at(&mut engine, cb_va), 8); // includes the NUL
}

#[test]
fn test_delete_value_then_missing() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    seed_notepad_key(&mut state);
    let name_va = 0x5000;
    write_utf16(&mut engine, name_va, "fWrap");
    let data_va = 0x4200;
    engine
        .mem_write(data_va, &1_u32.to_le_bytes())
        .expect("write dword value");
    assert_eq!(
        run_set_value_w(&mut engine, &mut state, name_va, 4, data_va, 4),
        0
    );

    // RegDeleteValueA takes an ANSI name; the set used a UTF-16 buffer.
    let ansi_name_va = 0x5200;
    write_ansi(&mut engine, ansi_name_va, "fWrap");
    write_regs(&mut engine, NOTEPAD_KEY, ansi_name_va, 0, 0);
    let result = handle_reg_delete_value_a(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("RegDeleteValueA handler");
    assert_eq!(result.return_value, 0); // ERROR_SUCCESS

    let result = handle_reg_delete_value_a(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("RegDeleteValueA handler");
    assert_eq!(result.return_value, 2); // ERROR_FILE_NOT_FOUND
}

#[test]
fn test_unknown_key_returns_invalid_handle() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    seed_notepad_key(&mut state);
    let name_va = 0x5000;
    write_utf16(&mut engine, name_va, "fWrap");
    let data_va = 0x4200;
    engine
        .mem_write(data_va, &1_u32.to_le_bytes())
        .expect("write dword value");
    // Handle 0x999 does not exist.
    write_regs(&mut engine, 0x999, name_va, 0, u64::from(4_u32));
    write_stack_args(&mut engine, data_va, 4);
    let result = handle_reg_set_value_ex_w(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("RegSetValueExW handler");
    assert_eq!(result.return_value, 6); // ERROR_INVALID_HANDLE
}

#[test]
fn test_values_persist_across_sessions() {
    let root = std::env::temp_dir().join("wie_registry_test_advapi32");
    std::fs::remove_dir_all(&root).ok();
    let name_va = 0x5000;
    let data_va = 0x4200;

    // Session 1: set iWindowPosX = 300 and let go of the state.
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.file_io.bottle_root = Some(root.clone());
    seed_notepad_key(&mut state);
    write_utf16(&mut engine, name_va, "iWindowPosX");
    engine
        .mem_write(data_va, &300_u32.to_le_bytes())
        .expect("write dword value");
    assert_eq!(
        run_set_value_w(&mut engine, &mut state, name_va, 4, data_va, 4),
        0
    );
    drop(state);

    // Session 2 (fresh state, same bottle): the value comes back.
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.file_io.bottle_root = Some(root.clone());
    seed_notepad_key(&mut state);
    write_utf16(&mut engine, name_va, "iWindowPosX");
    let type_va = 0x4300;
    let query_buf = 0x4400;
    let cb_va = 0x4500;
    engine
        .mem_write(cb_va, &64_u32.to_le_bytes())
        .expect("write capacity");
    let status = run_query_value_w(&mut engine, &mut state, name_va, type_va, query_buf, cb_va);
    assert_eq!(status, 0);
    assert_eq!(read_u32_at(&mut engine, type_va), 4);
    assert_eq!(read_u32_at(&mut engine, query_buf), 300);
    assert_eq!(read_u32_at(&mut engine, cb_va), 4);

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn test_nested_key_handles_share_value_path() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // Two record shapes for the same logical key: opened in two steps
    // (Software, then Microsoft\Notepad) vs opened directly from HKCU.
    state.process.registry_keys.push(crate::RegistryKey {
        handle: 0x200,
        parent: HKEY_CURRENT_USER,
        subkey: "Software".into(),
    });
    state.process.registry_keys.push(crate::RegistryKey {
        handle: 0x201,
        parent: 0x200,
        subkey: "Microsoft\\Notepad".into(),
    });
    state.process.registry_keys.push(crate::RegistryKey {
        handle: 0x202,
        parent: HKEY_CURRENT_USER,
        subkey: "Software\\Microsoft\\Notepad".into(),
    });

    let name_va = 0x5000;
    let data_va = 0x4200;
    write_utf16(&mut engine, name_va, "fWrap");
    engine
        .mem_write(data_va, &1_u32.to_le_bytes())
        .expect("write dword value");
    // Set through the nested handle.
    write_regs(&mut engine, 0x201, name_va, 0, u64::from(4_u32));
    write_stack_args(&mut engine, data_va, 4);
    let result = handle_reg_set_value_ex_w(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("RegSetValueExW handler");
    assert_eq!(result.return_value, 0);

    // Query through the directly-opened handle: same path, same value.
    let type_va = 0x4300;
    let query_buf = 0x4400;
    let cb_va = 0x4500;
    engine
        .mem_write(cb_va, &64_u32.to_le_bytes())
        .expect("write capacity");
    write_regs(&mut engine, 0x202, name_va, 0, type_va);
    write_stack_args(&mut engine, query_buf, cb_va);
    let result = handle_reg_query_value_ex_w(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("RegQueryValueExW handler");
    assert_eq!(result.return_value, 0);
    assert_eq!(read_u32_at(&mut engine, query_buf), 1);
}

/// `GetSecurityInfo` answers "no security": success, every SID and ACL
/// out-parameter NULL, and a self-relative descriptor the caller can free.
///
/// A missing export here is not a soft failure: the app delay-loads the whole
/// advapi32 security surface, and `__delayLoadHelper2` raises
/// `VcppException(ERROR_PROC_NOT_FOUND)` when one cannot be resolved.
#[test]
fn test_get_security_info_reports_no_security() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    // The bump heap keeps its cursor in the guest control block; start it past
    // that block so the descriptor allocation has room.
    engine
        .mem_write(0x2000, &0x4000_u64.to_le_bytes())
        .expect("seed heap cursor");

    // Eight Win64 parameters: handle, SE_OBJECT_TYPE, SECURITY_INFORMATION,
    // then four PSID/PACL out-pointers and the descriptor out-pointer.
    const OUT: u64 = STACK_TOP - 0x80;
    const SD_VA: u64 = OUT + 32;
    write_regs(&mut engine, 0x1234, 6, 0x4, OUT);
    for (i, va) in [OUT + 8, OUT + 16, OUT + 24].into_iter().enumerate() {
        let offset = 0x28 + u64::try_from(i).unwrap_or(0) * 8;
        engine
            .mem_write(STACK_TOP + offset, &va.to_le_bytes())
            .expect("write stack arg");
    }
    engine
        .mem_write(STACK_TOP + 0x40, &SD_VA.to_le_bytes())
        .expect("write descriptor out");

    let result = handle_get_security_info(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("GetSecurityInfo handler");
    assert_eq!(result.return_value, 0, "GetSecurityInfo says ERROR_SUCCESS");

    for i in 0..4 {
        let mut buf = [0xff_u8; 8];
        engine
            .mem_read(OUT + i * 8, &mut buf)
            .expect("read out-param");
        assert_eq!(
            u64::from_le_bytes(buf),
            0,
            "an absent SID/ACL is a NULL out-param (slot {i})"
        );
    }

    let mut pointer = [0_u8; 8];
    engine
        .mem_read(SD_VA, &mut pointer)
        .expect("read descriptor pointer");
    let sd = u64::from_le_bytes(pointer);
    assert_ne!(sd, 0, "the descriptor must be delivered");
    let descriptor = read_bytes_at(&mut engine, sd, EMPTY_SD_BYTES as usize);
    assert_eq!(descriptor[0], 1, "SECURITY_DESCRIPTOR_REVISION");
    assert_eq!(
        u16::from_le_bytes([descriptor[2], descriptor[3]]),
        SE_SELF_RELATIVE,
        "the offsets are RVAs, so the control word must say self-relative"
    );
    assert!(
        descriptor[4..].iter().all(|&b| b == 0),
        "no owner, group, DACL or SACL offsets"
    );
}

/// `IsValidSecurityDescriptor` accepts the descriptor `GetSecurityInfo` hands
/// out and rejects a buffer that does not carry `SECURITY_DESCRIPTOR_REVISION`.
///
/// The pair matters together: the caller asks for a descriptor, then asks
/// whether it is one, and a FALSE here makes it take its "we have no security
/// information" path even though the query succeeded.
#[test]
fn test_is_valid_security_descriptor_accepts_an_empty_descriptor() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    const SD: u64 = 0x5000;
    let mut descriptor = [0_u8; EMPTY_SD_BYTES as usize];
    descriptor[0] = 1; // SECURITY_DESCRIPTOR_REVISION
    descriptor[2..4].copy_from_slice(&SE_SELF_RELATIVE.to_le_bytes());
    engine
        .mem_write(SD, &descriptor)
        .expect("write security descriptor");

    write_regs(&mut engine, SD, 0, 0, 0);
    let result = handle_is_valid_security_descriptor(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("IsValidSecurityDescriptor handler");
    assert_eq!(result.return_value, 1, "an empty descriptor is still valid");

    // Revision 0 is not a security descriptor on any Windows.
    engine
        .mem_write(SD, &[0_u8; EMPTY_SD_BYTES as usize])
        .expect("zero the descriptor");
    let result = handle_is_valid_security_descriptor(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("IsValidSecurityDescriptor handler");
    assert_eq!(result.return_value, 0, "revision 0 must be rejected");
}

/// The descriptor accessors read WIE's empty self-relative descriptor back:
/// the control word and revision, and every absent section as "not present",
/// a NULL pointer, and not defaulted.
#[test]
fn test_security_descriptor_accessors_report_the_empty_descriptor() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    const SD: u64 = 0x5000;
    const CONTROL: u64 = 0x5100;
    const REVISION: u64 = 0x5110;
    const PRESENT: u64 = 0x5120;
    const SECTION: u64 = 0x5130;
    const DEFAULTED: u64 = 0x5140;

    let mut descriptor = [0_u8; EMPTY_SD_BYTES as usize];
    descriptor[0] = 1; // SECURITY_DESCRIPTOR_REVISION
    descriptor[2..4].copy_from_slice(&SE_SELF_RELATIVE.to_le_bytes());
    engine
        .mem_write(SD, &descriptor)
        .expect("write security descriptor");

    write_regs(&mut engine, SD, CONTROL, REVISION, 0);
    let result = handle_get_security_descriptor_control(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("GetSecurityDescriptorControl handler");
    assert_eq!(result.return_value, 1);
    let mut word = [0_u8; 2];
    engine
        .mem_read(CONTROL, &mut word)
        .expect("read control word");
    assert_eq!(u16::from_le_bytes(word), SE_SELF_RELATIVE);
    assert_eq!(read_u32_at(&mut engine, REVISION), 1);

    // A present bit left set must be cleared: the section really is absent.
    engine
        .mem_write(PRESENT, &1_u32.to_le_bytes())
        .expect("pre-set present");
    engine
        .mem_write(SECTION, &0xdead_beef_u64.to_le_bytes())
        .expect("pre-set section");
    engine
        .mem_write(DEFAULTED, &1_u32.to_le_bytes())
        .expect("pre-set defaulted");
    write_regs(&mut engine, SD, PRESENT, SECTION, DEFAULTED);
    let result = handle_get_security_descriptor_dacl(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("GetSecurityDescriptorDacl handler");
    assert_eq!(result.return_value, 1);
    assert_eq!(read_u32_at(&mut engine, PRESENT), 0, "no DACL present");
    assert_eq!(
        read_bytes_at(&mut engine, SECTION, 8),
        vec![0_u8; 8],
        "an absent DACL is a NULL pointer"
    );
    assert_eq!(read_u32_at(&mut engine, DEFAULTED), 0, "nothing defaulted");
}

/// The SID accessors take `(sd, PSID *out, LPBOOL defaulted)` — three
/// parameters, no present flag.
///
/// Dispatching them through the DACL shape writes the section pointer over the
/// caller's `BOOL` and eight bytes of `BOOL` over the slot after it. Chromium
/// keeps a `/GS` cookie there, so the mistake surfaced as
/// `__report_gsfailure` (fast-fail 2) rather than as a wrong value.
#[test]
fn test_security_descriptor_owner_writes_only_the_bool_slot() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    const SD: u64 = 0x5000;
    const OWNER: u64 = 0x5200;
    const DEFAULTED: u64 = 0x5210;
    /// Immediately after the 4-byte `BOOL` the handler may write — the slot the
    /// guest keeps its stack cookie in.
    const SENTINEL: u64 = 0x5214;
    const GUARD: u64 = 0xfeed_face_dead_beef;

    let mut descriptor = [0_u8; EMPTY_SD_BYTES as usize];
    descriptor[0] = 1; // SECURITY_DESCRIPTOR_REVISION
    descriptor[2..4].copy_from_slice(&SE_SELF_RELATIVE.to_le_bytes());
    engine
        .mem_write(SD, &descriptor)
        .expect("write security descriptor");
    engine
        .mem_write(SENTINEL, &GUARD.to_le_bytes())
        .expect("write guard");

    write_regs(&mut engine, SD, OWNER, DEFAULTED, 0);
    let result = handle_get_security_descriptor_owner(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("GetSecurityDescriptorOwner handler");
    assert_eq!(result.return_value, 1);

    assert_eq!(
        read_bytes_at(&mut engine, SENTINEL, 8),
        GUARD.to_le_bytes().to_vec(),
        "nothing past the BOOL may be written"
    );
    assert_eq!(
        read_bytes_at(&mut engine, OWNER, 8),
        vec![0_u8; 8],
        "an absent owner SID is a NULL pointer"
    );
    assert_eq!(read_u32_at(&mut engine, DEFAULTED), 0, "nothing defaulted");
}

/// The SID readers agree on one layout: a 2-byte header, a 6-byte authority,
/// then 4-byte sub-authorities. `IsValidSid` rejects the NULL that
/// `GetSecurityDescriptorOwner` hands back for an absent owner.
#[test]
fn test_sid_readers_walk_one_layout() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    // S-1-5-32-544 (Builtin\Administrators): revision 1, 2 sub-authorities.
    let mut sid = vec![1_u8, 2];
    sid.extend_from_slice(&[0, 0, 0, 0, 0, 5]); // IdentifierAuthority = 5
    sid.extend_from_slice(&32_u32.to_le_bytes());
    sid.extend_from_slice(&544_u32.to_le_bytes());
    engine.mem_write(SID_VA, &sid).expect("write SID");

    write_regs(&mut engine, SID_VA, 0, 0, 0);
    let result = handle_is_valid_sid(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("IsValidSid handler");
    assert_eq!(result.return_value, 1, "a well-formed SID is valid");

    write_regs(&mut engine, SID_VA, 0, 0, 0);
    let result = handle_get_length_sid(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("GetLengthSid handler");
    assert_eq!(
        result.return_value,
        u64::try_from(sid.len()).unwrap_or(0),
        "8 + 4 * SubAuthorityCount"
    );

    write_regs(&mut engine, SID_VA, 0, 0, 0);
    let result = handle_get_sid_sub_authority_count(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("GetSidSubAuthorityCount handler");
    assert_eq!(result.return_value, SID_VA + 1, "the count byte is SID + 1");

    write_regs(&mut engine, SID_VA, 1, 0, 0);
    let result = handle_get_sid_sub_authority(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("GetSidSubAuthority handler");
    assert_eq!(
        result.return_value,
        SID_VA + SID_HEADER_BYTES + 4,
        "index 1 starts after the first sub-authority"
    );
    let mut word = [0_u8; 4];
    engine
        .mem_read(result.return_value, &mut word)
        .expect("read sub-authority");
    assert_eq!(u32::from_le_bytes(word), 544);

    // Past the count, and the NULL that stands for "no owner".
    write_regs(&mut engine, SID_VA, 2, 0, 0);
    let result = handle_get_sid_sub_authority(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("GetSidSubAuthority handler");
    assert_eq!(result.return_value, 0, "past the count is NULL");

    write_regs(&mut engine, 0, 0, 0, 0);
    let result = handle_is_valid_sid(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("IsValidSid handler");
    assert_eq!(result.return_value, 0, "the absent-owner NULL is not a SID");
}

/// `BuildTrusteeWithSidW` fills the x64 `TRUSTEE_W` exactly as Windows does:
/// no multiple trustee, `TRUSTEE_IS_SID` form, unknown type, SID by reference.
#[test]
fn test_build_trustee_with_sid_w_fills_the_struct() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    const TRUSTEE: u64 = 0x3400;
    engine
        .mem_write(TRUSTEE, &[0xcc_u8; TRUSTEE_W_BYTES as usize])
        .expect("poison trustee");

    write_regs(&mut engine, TRUSTEE, SID_VA, 0, 0);
    handle_build_trustee_with_sid_w(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("BuildTrusteeWithSidW handler");

    let bytes = read_bytes_at(&mut engine, TRUSTEE, TRUSTEE_W_BYTES as usize);
    assert_eq!(bytes[0..8], [0_u8; 8], "pMultipleTrustee is NULL");
    assert_eq!(
        u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
        NO_MULTIPLE_TRUSTEE
    );
    assert_eq!(
        u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
        TRUSTEE_IS_SID,
        "the name field holds a SID"
    );
    assert_eq!(
        u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]),
        TRUSTEE_IS_UNKNOWN
    );
    assert_eq!(
        u64::from_le_bytes(bytes[24..32].try_into().expect("name slot")),
        SID_VA,
        "the SID is stored by reference"
    );
}

/// `SetEntriesInAclW` writes a real ACL: a header with the ACE count, then one
/// `ACCESS_ALLOWED_ACE` per granted SID trustee carrying its mask and SID.
#[test]
fn test_set_entries_in_acl_w_builds_grant_aces() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    engine
        .mem_write(0x2000, &0x4000_u64.to_le_bytes())
        .expect("seed heap cursor");

    /// One `EXPLICIT_ACCESS_W`: mask `FILE_ALL_ACCESS`, `GRANT_ACCESS`, SID
    /// trustee, then the trustee itself.
    const ENTRY: u64 = 0x3800;
    const NEW_ACL: u64 = 0x3900;
    const FILE_ALL_ACCESS: u32 = 0x001F_01FF;

    let mut entry = [0_u8; EXPLICIT_ACCESS_W_BYTES as usize];
    entry[0..4].copy_from_slice(&FILE_ALL_ACCESS.to_le_bytes());
    entry[4..8].copy_from_slice(&1_u32.to_le_bytes()); // GRANT_ACCESS
    // Trustee: form at +12 (TRUSTEE_IS_SID = 0), name at +24.
    entry[16 + 24..16 + 32].copy_from_slice(&SID_VA.to_le_bytes());
    engine
        .mem_write(ENTRY, &entry)
        .expect("write explicit access");

    // S-1-5-18 (LocalSystem): revision 1, one sub-authority.
    let mut sid = vec![1_u8, 1];
    sid.extend_from_slice(&[0, 0, 0, 0, 0, 5]);
    sid.extend_from_slice(&18_u32.to_le_bytes());
    engine.mem_write(SID_VA, &sid).expect("write SID");

    write_regs(&mut engine, 1, ENTRY, 0, NEW_ACL);
    let result = handle_set_entries_in_acl_w(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("SetEntriesInAclW handler");
    assert_eq!(result.return_value, 0, "ERROR_SUCCESS");

    let mut pointer = [0_u8; 8];
    engine
        .mem_read(NEW_ACL, &mut pointer)
        .expect("read new ACL");
    let acl = u64::from_le_bytes(pointer);
    assert_ne!(acl, 0, "the ACL is delivered");

    let header = read_bytes_at(&mut engine, acl, ACL_HEADER_BYTES as usize);
    assert_eq!(header[0], ACL_REVISION);
    assert_eq!(u16::from_le_bytes([header[4], header[5]]), 1, "one ACE");
    // ACL+2 is the ACL size; the ACE's own size is the word at ACL+8+2.
    let ace_size = 8 + sid.len();
    assert_eq!(
        usize::from(u16::from_le_bytes([header[2], header[3]])),
        ACL_HEADER_BYTES as usize + ace_size,
        "the ACL is its header plus one ACE"
    );

    let ace = read_bytes_at(&mut engine, acl + ACL_HEADER_BYTES, ace_size);
    assert_eq!(ace[0], ACCESS_ALLOWED_ACE_TYPE);
    assert_eq!(
        u32::from_le_bytes([ace[4], ace[5], ace[6], ace[7]]),
        FILE_ALL_ACCESS,
        "the caller's mask is carried through"
    );
    assert_eq!(&ace[8..8 + sid.len()], &sid[..], "and so is the SID");
}

/// ETW: a provider registers (getting the zero handle that means "no session is
/// listening"), writes succeed silently, and nothing is ever enabled.
#[test]
fn test_etw_provider_registers_without_a_session() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    const HANDLE: u64 = 0x3600;
    engine
        .mem_write(HANDLE, &0xff_u64.to_le_bytes())
        .expect("poison handle");

    write_regs(&mut engine, 0x4000, 0, 0, HANDLE);
    let result = etw::handle_event_register(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("EventRegister handler");
    assert_eq!(result.return_value, 0, "ERROR_SUCCESS");
    let mut handle = [0_u8; 8];
    engine.mem_read(HANDLE, &mut handle).expect("read handle");
    assert_eq!(
        u64::from_le_bytes(handle),
        0,
        "no session, so no registration handle"
    );

    write_regs(&mut engine, 0, 0x4100, 2, 0x4200);
    let result = etw::handle_event_write(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("EventWrite handler");
    assert_eq!(
        result.return_value, 0,
        "a disabled provider's write succeeds"
    );

    write_regs(&mut engine, 0, 0x4100, 0, 0);
    let result = etw::handle_event_enabled(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("EventEnabled handler");
    assert_eq!(result.return_value, 0, "nothing is enabled");

    write_regs(&mut engine, 0, 0, 0, 0);
    let result = etw::handle_event_unregister(&mut HandlerContext::new(
        &mut engine,
        test_env(),
        &mut state,
    ))
    .expect("EventUnregister handler");
    assert_eq!(result.return_value, 0);
}

fn run_get_token_information(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    class: u32,
    info_va: u64,
    info_len: u32,
    return_len_va: u64,
) -> u64 {
    write_regs(
        engine,
        FAKE_PROCESS_TOKEN,
        u64::from(class),
        info_va,
        u64::from(info_len),
    );
    write_stack_args(engine, return_len_va, 0);
    let result = handle_get_token_information(&mut HandlerContext::new(engine, test_env(), state))
        .expect("GetTokenInformation handler");
    result.return_value
}

/// `TokenIntegrityLevel` (`S-1-16-8192`, medium): the two-call size probe
/// reports the 28 bytes a `TOKEN_MANDATORY_LABEL` plus its inline SID needs, and
/// the full write points `Label.Sid` at that SID with the label enabled.
///
/// The class went unmodelled until Audacity's Qt startup asked for it and got
/// `ERROR_INVALID_PARAMETER` — a WARN nobody could act on.
#[test]
fn test_get_token_information_reports_the_medium_integrity_level() {
    const TOKEN_INTEGRITY_LEVEL_CLASS: u32 = 25;
    const INFO_VA: u64 = 0x4000;
    const RETURN_LEN_VA: u64 = 0x4100;
    const ERROR_INVALID_PARAMETER: u32 = 87;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    /// `sizeof(TOKEN_MANDATORY_LABEL)` plus `sizeof(SID)` for one sub-authority.
    const NEEDED: u32 = 28;

    let mut engine = test_engine();
    let mut state = default_winapi_state();
    engine
        .mem_write(RETURN_LEN_VA, &0_u32.to_le_bytes())
        .expect("zero ReturnLength");

    // First call: no buffer at all, only the size comes back (and the call
    // still fails with ERROR_INSUFFICIENT_BUFFER, as Windows does).
    assert_eq!(
        run_get_token_information(
            &mut engine,
            &mut state,
            TOKEN_INTEGRITY_LEVEL_CLASS,
            0,
            0,
            RETURN_LEN_VA
        ),
        0
    );
    assert_eq!(state.process.last_error, ERROR_INSUFFICIENT_BUFFER);
    assert_eq!(read_u32_at(&mut engine, RETURN_LEN_VA), NEEDED);

    // A buffer one byte short is refused the same way.
    assert_eq!(
        run_get_token_information(
            &mut engine,
            &mut state,
            TOKEN_INTEGRITY_LEVEL_CLASS,
            INFO_VA,
            NEEDED - 1,
            RETURN_LEN_VA
        ),
        0
    );
    assert_eq!(state.process.last_error, ERROR_INSUFFICIENT_BUFFER);
    assert_eq!(read_u32_at(&mut engine, RETURN_LEN_VA), NEEDED);

    // The full write: TOKEN_MANDATORY_LABEL then the SID it points at.
    assert_eq!(
        run_get_token_information(
            &mut engine,
            &mut state,
            TOKEN_INTEGRITY_LEVEL_CLASS,
            INFO_VA,
            NEEDED,
            RETURN_LEN_VA
        ),
        1,
        "a modelled class succeeds once the buffer fits"
    );
    assert_ne!(
        state.process.last_error, ERROR_INVALID_PARAMETER,
        "the class must no longer report invalid parameter"
    );
    assert_eq!(read_u32_at(&mut engine, RETURN_LEN_VA), NEEDED);

    let label = read_bytes_at(&mut engine, INFO_VA, NEEDED as usize);
    let sid_va = u64::from_le_bytes(
        label[0..8]
            .try_into()
            .expect("Label.Sid is 8 bytes at offset 0"),
    );
    assert_eq!(
        sid_va,
        INFO_VA + u64::from(MANDATORY_LABEL_SIZE),
        "Label.Sid points at the SID right behind the struct"
    );
    assert_eq!(
        u32::from_le_bytes(label[8..12].try_into().expect("Label.Attributes")),
        MANDATORY_LABEL_ATTRIBUTES,
        "SE_GROUP_INTEGRITY | SE_GROUP_INTEGRITY_ENABLED"
    );
    assert_eq!(&label[12..16], &[0_u8; 4], "Label padding stays zero");
    // S-1-16-8192: revision 1, one sub-authority, authority {0,0,0,0,0,16},
    // sub-authority SECURITY_MANDATORY_MEDIUM_RID (0x2000).
    assert_eq!(&label[16..28], &MEDIUM_MANDATORY_SID[..]);
}

#[test]
fn test_crypt_derive_key_derives_handle_and_validates_inputs() {
    const CALG_SHA_256: u64 = 0x800c;
    const CALG_AES_256: u64 = 0x6610;
    const NTE_BAD_HASH: u32 = 0x8009_0002;
    const ERROR_INVALID_PARAMETER: u32 = 87;
    const PROV_VA: u64 = 0x4000;
    const HASH_VA: u64 = 0x4008;
    const DATA_VA: u64 = 0x4010;
    const KEY_VA: u64 = 0x4020;

    let mut engine = test_engine();
    let mut state = default_winapi_state();

    // Acquire provider.
    write_regs(&mut engine, PROV_VA, 0, 0, 1);
    write_stack_args(&mut engine, 0, 0);
    let res = dispatch_advapi32_extra(
        &mut HandlerContext::new(&mut engine, test_env(), &mut state),
        "CryptAcquireContextW",
    )
    .expect("CryptAcquireContextW")
    .expect("dispatched");
    assert_eq!(res.return_value, 1);
    let h_prov = u64::from_le_bytes(
        read_bytes_at(&mut engine, PROV_VA, 8)
            .try_into()
            .expect("8-byte HCRYPTPROV"),
    );

    // Create SHA-256 hash and feed data.
    write_regs(&mut engine, h_prov, CALG_SHA_256, 0, 0);
    write_stack_args(&mut engine, HASH_VA, 0);
    let res = dispatch_advapi32_extra(
        &mut HandlerContext::new(&mut engine, test_env(), &mut state),
        "CryptCreateHash",
    )
    .expect("CryptCreateHash")
    .expect("dispatched");
    assert_eq!(res.return_value, 1);
    let h_hash = u64::from_le_bytes(
        read_bytes_at(&mut engine, HASH_VA, 8)
            .try_into()
            .expect("8-byte HCRYPTHASH"),
    );

    engine.mem_write(DATA_VA, b"secret").expect("write data");
    write_regs(&mut engine, h_hash, DATA_VA, 6, 0);
    let res = dispatch_advapi32_extra(
        &mut HandlerContext::new(&mut engine, test_env(), &mut state),
        "CryptHashData",
    )
    .expect("CryptHashData")
    .expect("dispatched");
    assert_eq!(res.return_value, 1);

    // NULL phKey fails with ERROR_INVALID_PARAMETER.
    write_regs(&mut engine, h_prov, CALG_AES_256, h_hash, 0);
    write_stack_args(&mut engine, 0, 0);
    let res = dispatch_advapi32_extra(
        &mut HandlerContext::new(&mut engine, test_env(), &mut state),
        "CryptDeriveKey",
    )
    .expect("CryptDeriveKey null phKey")
    .expect("dispatched");
    assert_eq!(res.return_value, 0);
    assert_eq!(state.process.last_error, ERROR_INVALID_PARAMETER);

    // Bogus hash handle fails with NTE_BAD_HASH.
    write_regs(&mut engine, h_prov, CALG_AES_256, 0xdead_beef, 0);
    write_stack_args(&mut engine, KEY_VA, 0);
    let res = dispatch_advapi32_extra(
        &mut HandlerContext::new(&mut engine, test_env(), &mut state),
        "CryptDeriveKey",
    )
    .expect("CryptDeriveKey bad hash")
    .expect("dispatched");
    assert_eq!(res.return_value, 0);
    assert_eq!(state.process.last_error, NTE_BAD_HASH);

    // Valid hash succeeds and writes a non-zero HCRYPTKEY handle.
    write_regs(&mut engine, h_prov, CALG_AES_256, h_hash, 0);
    write_stack_args(&mut engine, KEY_VA, 0);
    let res = dispatch_advapi32_extra(
        &mut HandlerContext::new(&mut engine, test_env(), &mut state),
        "CryptDeriveKey",
    )
    .expect("CryptDeriveKey valid")
    .expect("dispatched");
    assert_eq!(res.return_value, 1);
    let h_key = u64::from_le_bytes(
        read_bytes_at(&mut engine, KEY_VA, 8)
            .try_into()
            .expect("8-byte HCRYPTKEY"),
    );
    assert_ne!(h_key, 0);
    assert_ne!(h_key, h_hash);
}
