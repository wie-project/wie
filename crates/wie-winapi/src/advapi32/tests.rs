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

/// `TokenLogonSid` (class 28) must answer a `TOKEN_GROUPS` whose single entry
/// is the logon SID `S-1-5-5-0-1000` carrying `SE_GROUP_LOGON_ID`.
///
/// Chromium's restricted-token builder asks for exactly this class and treats
/// the unmodelled `ERROR_INVALID_PARAMETER` as a sandbox launch failure, which
/// surfaced only as `GPU process launch failed: error_code=49`.
#[test]
fn test_get_token_information_reports_the_logon_sid() {
    const TOKEN_LOGON_SID_CLASS: u32 = 28;
    const INFO_VA: u64 = 0x4000;
    const RETURN_LEN_VA: u64 = 0x4200;
    const ERROR_INVALID_PARAMETER: u32 = 87;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    /// `TOKEN_GROUPS` header (8) + one `SID_AND_ATTRIBUTES` (16) + the 20-byte
    /// logon SID.
    const NEEDED: u32 = 44;
    /// `SE_GROUP_MANDATORY | SE_GROUP_ENABLED_BY_DEFAULT | SE_GROUP_ENABLED |
    /// SE_GROUP_LOGON_ID`.
    const LOGON_SID_ATTRIBUTES: u32 = 0xC000_0007;

    let mut engine = test_engine();
    let mut state = default_winapi_state();

    // Size probe with no buffer.
    assert_eq!(
        run_get_token_information(
            &mut engine,
            &mut state,
            TOKEN_LOGON_SID_CLASS,
            0,
            0,
            RETURN_LEN_VA
        ),
        0
    );
    assert_eq!(state.process.last_error, ERROR_INSUFFICIENT_BUFFER);
    assert_eq!(read_u32_at(&mut engine, RETURN_LEN_VA), NEEDED);

    // The full write.
    assert_eq!(
        run_get_token_information(
            &mut engine,
            &mut state,
            TOKEN_LOGON_SID_CLASS,
            INFO_VA,
            NEEDED,
            RETURN_LEN_VA
        ),
        1,
        "TokenLogonSid must be a modelled class"
    );
    assert_ne!(state.process.last_error, ERROR_INVALID_PARAMETER);

    let payload = read_bytes_at(&mut engine, INFO_VA, NEEDED as usize);
    assert_eq!(
        u32::from_le_bytes(payload[0..4].try_into().expect("GroupCount")),
        1,
        "one group: the logon SID"
    );
    assert_eq!(&payload[4..8], &[0_u8; 4], "GroupCount padding stays zero");
    let sid_va = u64::from_le_bytes(payload[8..16].try_into().expect("Groups[0].Sid"));
    assert_eq!(
        sid_va,
        INFO_VA + 24,
        "the SID sits right behind the entry array"
    );
    assert_eq!(
        u32::from_le_bytes(payload[16..20].try_into().expect("Groups[0].Attributes")),
        LOGON_SID_ATTRIBUTES
    );
    // S-1-5-5-0-1000: revision 1, three sub-authorities, authority NT (5),
    // then 5, 0 and 1000.
    assert_eq!(
        &payload[24..],
        &[
            1, 3, 0, 0, 0, 0, 0, 5, 5, 0, 0, 0, 0, 0, 0, 0, 0xE8, 3, 0, 0
        ][..]
    );
}

#[test]
fn test_crypt_context_add_ref_keeps_the_provider_alive_until_the_last_release() {
    const PROV_VA: u64 = 0x4000;
    const ERROR_INVALID_HANDLE: u32 = 6;
    const ERROR_INVALID_PARAMETER: u32 = 87;
    const PP_PROVTYPE: u64 = 16;
    const DATA: u64 = 0x3000;
    const LENGTH: u64 = 0x3100;

    let mut engine = test_engine();
    let mut state = default_winapi_state();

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

    // A NULL `pdwReserved` and zero flags take a second reference.
    write_regs(&mut engine, h_prov, 0, 0, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptContextAddRef"),
        1
    );
    assert_eq!(state.process.last_error, 0);

    // The first release drops one reference: the provider still answers a
    // query, and only the second release frees it.
    write_regs(&mut engine, h_prov, 0, 0, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptReleaseContext"),
        1
    );
    engine
        .mem_write(LENGTH, &4_u32.to_le_bytes())
        .expect("seed length");
    write_regs(&mut engine, h_prov, PP_PROVTYPE, DATA, LENGTH);
    write_stack_arg(&mut engine, 4, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptGetProvParam"),
        1,
        "a doubly-referenced provider survives its first release"
    );
    write_regs(&mut engine, h_prov, 0, 0, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptReleaseContext"),
        1
    );
    engine
        .mem_write(LENGTH, &4_u32.to_le_bytes())
        .expect("seed length");
    write_regs(&mut engine, h_prov, PP_PROVTYPE, DATA, LENGTH);
    write_stack_arg(&mut engine, 4, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptGetProvParam"),
        0,
        "the last release frees the provider"
    );

    // Reserved/flags must be NULL/zero, and an unknown handle is invalid.
    write_regs(&mut engine, h_prov, 0x5000, 0, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptContextAddRef"),
        0
    );
    assert_eq!(state.process.last_error, ERROR_INVALID_PARAMETER);
    write_regs(&mut engine, h_prov, 0, 1, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptContextAddRef"),
        0
    );
    assert_eq!(state.process.last_error, ERROR_INVALID_PARAMETER);
    write_regs(&mut engine, 0xDEAD_BEEF, 0, 0, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptContextAddRef"),
        0
    );
    assert_eq!(state.process.last_error, ERROR_INVALID_HANDLE);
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

/// The `CryptEncrypt`/`CryptDecrypt` round trip Wine's `CryptProtectData` goes
/// through: derive a 3DES key from a SHA-1 hash, encrypt with a final call, and
/// decrypt the ciphertext back with the same key handle.
#[test]
fn test_crypt_3des_encrypt_decrypt_round_trip() {
    const CALG_SHA1: u64 = 0x8004;
    const CALG_3DES: u64 = 0x6603;
    const NTE_BAD_KEY: u32 = 0x8009_0003;
    const ERROR_MORE_DATA: u32 = 234;
    const PROV_VA: u64 = 0x4000;
    const HASH_VA: u64 = 0x4008;
    const KEY_VA: u64 = 0x4010;
    const DATA_VA: u64 = 0x4100;
    const LEN_VA: u64 = 0x4200;
    const PLAINTEXT: &[u8] = b"DPAPI round trip";

    /// The 5th/6th/7th arguments: shadow-space slot `0x28` onwards.
    fn write_args(cpu: &mut IcedCpu, fifth: u64, sixth: u64, seventh: u64) {
        write_stack_args(cpu, fifth, sixth);
        cpu.mem_write(STACK_TOP + 0x38, &seventh.to_le_bytes())
            .expect("write 7th stack arg");
    }

    let mut engine = test_engine();
    let mut state = default_winapi_state();

    let dispatch = |engine: &mut IcedCpu, state: &mut WinApiState, name: &str| {
        dispatch_advapi32_extra(&mut HandlerContext::new(engine, test_env(), state), name)
            .expect("dispatched")
            .expect("handled")
            .return_value
    };

    write_regs(&mut engine, PROV_VA, 0, 0, 1);
    write_stack_args(&mut engine, 0, 0);
    assert_eq!(dispatch(&mut engine, &mut state, "CryptAcquireContextW"), 1);
    let h_prov = u64::from_le_bytes(
        read_bytes_at(&mut engine, PROV_VA, 8)
            .try_into()
            .expect("8-byte HCRYPTPROV"),
    );

    write_regs(&mut engine, h_prov, CALG_SHA1, 0, 0);
    write_stack_args(&mut engine, HASH_VA, 0);
    assert_eq!(dispatch(&mut engine, &mut state, "CryptCreateHash"), 1);
    let h_hash = u64::from_le_bytes(
        read_bytes_at(&mut engine, HASH_VA, 8)
            .try_into()
            .expect("8-byte HCRYPTHASH"),
    );

    engine
        .mem_write(DATA_VA, PLAINTEXT)
        .expect("write plaintext");
    write_regs(&mut engine, h_hash, DATA_VA, PLAINTEXT.len() as u64, 0);
    assert_eq!(dispatch(&mut engine, &mut state, "CryptHashData"), 1);

    write_regs(&mut engine, h_prov, CALG_3DES, h_hash, 0);
    write_stack_args(&mut engine, KEY_VA, 0);
    assert_eq!(dispatch(&mut engine, &mut state, "CryptDeriveKey"), 1);
    let h_key = u64::from_le_bytes(
        read_bytes_at(&mut engine, KEY_VA, 8)
            .try_into()
            .expect("8-byte HCRYPTKEY"),
    );
    assert_ne!(h_key, 0);

    // A NULL buffer only reports the padded length and fails with
    // ERROR_MORE_DATA, without consuming the key's chaining state.
    engine
        .mem_write(LEN_VA, &(PLAINTEXT.len() as u32).to_le_bytes())
        .expect("write length");
    write_regs(&mut engine, h_key, 0, 1, 0);
    write_args(&mut engine, 0, LEN_VA, 0);
    assert_eq!(dispatch(&mut engine, &mut state, "CryptEncrypt"), 0);
    assert_eq!(state.process.last_error, ERROR_MORE_DATA);
    assert_eq!(read_u32_at(&mut engine, LEN_VA), 24, "one padding block");

    // The real call: 24 bytes of ciphertext in place.
    engine
        .mem_write(LEN_VA, &(PLAINTEXT.len() as u32).to_le_bytes())
        .expect("reset length");
    write_regs(&mut engine, h_key, 0, 1, 0);
    write_args(&mut engine, DATA_VA, LEN_VA, 32);
    assert_eq!(dispatch(&mut engine, &mut state, "CryptEncrypt"), 1);
    assert_eq!(read_u32_at(&mut engine, LEN_VA), 24);
    let ciphertext = read_bytes_at(&mut engine, DATA_VA, 24);
    assert_ne!(&ciphertext[..PLAINTEXT.len()], PLAINTEXT, "must encrypt");

    // And back again through the same key handle.
    write_regs(&mut engine, h_key, 0, 1, 0);
    write_stack_args(&mut engine, DATA_VA, LEN_VA);
    assert_eq!(dispatch(&mut engine, &mut state, "CryptDecrypt"), 1);
    assert_eq!(read_u32_at(&mut engine, LEN_VA) as usize, PLAINTEXT.len());
    assert_eq!(
        read_bytes_at(&mut engine, DATA_VA, PLAINTEXT.len()),
        PLAINTEXT
    );

    write_regs(&mut engine, h_key, 0, 0, 0);
    assert_eq!(dispatch(&mut engine, &mut state, "CryptDestroyKey"), 1);
    write_regs(&mut engine, h_key, 0, 0, 0);
    assert_eq!(dispatch(&mut engine, &mut state, "CryptDestroyKey"), 0);
    assert_eq!(state.process.last_error, NTE_BAD_KEY);
}

/// Dispatch one export of the soft ADVAPI32 surface and hand back `RAX`.
fn dispatch_advapi32(engine: &mut IcedCpu, state: &mut WinApiState, name: &str) -> u64 {
    dispatch_advapi32_extra(&mut HandlerContext::new(engine, test_env(), state), name)
        .expect("dispatched")
        .expect("handled")
        .return_value
}

/// Write one Win64 stack argument (the 5th and up) at its shadow-space slot.
fn write_stack_arg(cpu: &mut IcedCpu, index: usize, value: u64) {
    let slot = u64::try_from(index.saturating_sub(4)).expect("stack argument index");
    cpu.mem_write(STACK_TOP + 0x28 + slot * 8, &value.to_le_bytes())
        .expect("write stack arg");
}

/// Read a NUL-terminated UTF-16 string, capped so a missing terminator fails the
/// assertion instead of hanging the test.
fn read_utf16_string(engine: &mut IcedCpu, addr: u64) -> String {
    let mut units = Vec::new();
    for index in 0..64_u64 {
        let mut buf = [0_u8; 2];
        engine
            .mem_read(addr + index * 2, &mut buf)
            .expect("read utf16 unit");
        let unit = u16::from_le_bytes(buf);
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    String::from_utf16_lossy(&units)
}

/// Read a `PSID` out-pointer from guest memory.
fn read_guest_ptr(engine: &mut IcedCpu, addr: u64) -> u64 {
    let mut buf = [0_u8; 8];
    engine.mem_read(addr, &mut buf).expect("read guest pointer");
    u64::from_le_bytes(buf)
}

/// `AllocateAndInitializeSid` writes a real SID and `ConvertSidToStringSidW`
/// reads it back as `S-1-5-32-545` — the pair Chromium's sandbox probe walks
/// before it trusts any group check.
#[test]
fn test_allocate_and_initialize_sid_round_trips_to_text() {
    const AUTHORITY: u64 = 0x3400;
    const SID_OUT: u64 = 0x3410;
    const TEXT_OUT: u64 = 0x3420;

    let mut engine = test_engine();
    let mut state = default_winapi_state();
    engine
        .mem_write(0x2000, &0x4000_u64.to_le_bytes())
        .expect("seed heap cursor");
    // NT AUTHORITY: 6-byte big-endian identifier authority, value 5.
    engine
        .mem_write(AUTHORITY, &[0, 0, 0, 0, 0, 5])
        .expect("write identifier authority");

    // AllocateAndInitializeSid(authority, 2, 32, 545, ... , pSid).
    write_regs(&mut engine, AUTHORITY, 2, 32, 545);
    for index in 4..=9 {
        write_stack_arg(&mut engine, index, 0);
    }
    write_stack_arg(&mut engine, 10, SID_OUT);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "AllocateAndInitializeSid"),
        1,
        "AllocateAndInitializeSid must succeed"
    );

    let sid = read_guest_ptr(&mut engine, SID_OUT);
    assert_ne!(sid, 0, "the SID is delivered");
    assert_eq!(
        read_bytes_at(&mut engine, sid, 16),
        vec![
            1, 2, 0, 0, 0, 0, 0, 5, // revision 1, two sub-authorities, authority 5
            32, 0, 0, 0, // BUILTIN, little-endian
            0x21, 2, 0, 0, // 545, little-endian
        ],
        "SID layout: revision, count, big-endian authority, LE sub-authorities"
    );

    write_regs(&mut engine, sid, TEXT_OUT, 0, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "ConvertSidToStringSidW"),
        1
    );
    let text = read_guest_ptr(&mut engine, TEXT_OUT);
    assert_ne!(text, 0, "the string is delivered");
    assert_eq!(read_utf16_string(&mut engine, text), "S-1-5-32-545");
}

/// .NET's `DeleteSubKeyTree`: empty the key, then delete it, both through its
/// own handle and with an empty name.
#[test]
fn test_reg_delete_tree_empties_a_key_that_an_empty_name_then_deletes() {
    const HKCU: u64 = 0xFFFF_FFFF_8000_0001;
    const PATH: u64 = 0x3400;
    const OUT: u64 = 0x3490;
    type Handler = fn(&mut HandlerContext<'_>) -> anyhow::Result<crate::WinApiHandlerResult>;
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let mut call = |handler: Handler, key: u64, name: &str| {
        let units: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let bytes = crate::guest_string::utf16_units_to_le(&units);
        engine.mem_write(PATH, &bytes).expect("name");
        write_regs(&mut engine, key, PATH, OUT, 0);
        let mut ctx = HandlerContext::new(&mut engine, test_env(), &mut state);
        let status = handler(&mut ctx).expect("handler").return_value;
        (status, read_guest_ptr(&mut engine, OUT))
    };
    assert_eq!(call(handle_reg_create_key_w, HKCU, r"T\A\B").0, 0);
    let (status, key) = call(handle_reg_open_key_w, HKCU, r"t\a");
    assert_eq!(status, 0, "a parent without values is a key");

    assert_eq!(call(handle_reg_delete_tree_w, key, "").0, 0);
    assert_ne!(call(handle_reg_open_key_w, HKCU, r"T\A\B").0, 0);
    assert_eq!(call(handle_reg_open_key_w, HKCU, r"T\A").0, 0);

    assert_eq!(call(handle_reg_delete_key_w, key, "").0, 0);
    assert_ne!(call(handle_reg_open_key_w, HKCU, r"T\A").0, 0);
}

/// A descriptor with an owner and one inherited "allow" entry, as text.
#[test]
fn test_a_security_descriptor_has_a_length_and_a_text() {
    const SD: u64 = 0x3400;
    const TEXT_OUT: u64 = 0x3500;
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    engine
        .mem_write(0x2000, &0x4000_u64.to_le_bytes())
        .expect("seed heap cursor");
    let users = [1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 0x21, 2, 0, 0];
    // Self-relative, DACL present and protected; owner at 20, DACL at 36.
    let mut sd = vec![1, 0, 0x04, 0x90, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    sd.extend([36, 0, 0, 0]);
    sd.extend(users);
    sd.extend([2, 0, 32, 0, 1, 0, 0, 0]);
    sd.extend([0, 0x13, 24, 0, 0xFF, 0x01, 0x1F, 0]);
    sd.extend(users);
    engine.mem_write(SD, &sd).expect("write descriptor");

    write_regs(&mut engine, SD, 0, 0, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "GetSecurityDescriptorLength"),
        u64::try_from(sd.len()).expect("length")
    );
    write_regs(&mut engine, SD, 1, 0b1111, TEXT_OUT);
    write_stack_arg(&mut engine, 4, 0);
    let api = "ConvertSecurityDescriptorToStringSecurityDescriptorW";
    assert_eq!(dispatch_advapi32(&mut engine, &mut state, api), 1);
    let text = read_guest_ptr(&mut engine, TEXT_OUT);
    assert_eq!(
        read_utf16_string(&mut engine, text),
        "O:S-1-5-32-545D:P(A;OICIID;0x1f01ff;;;S-1-5-32-545)"
    );
}

/// `ConvertStringSidToSidW("BU")` builds the same SID
/// `AllocateAndInitializeSid(5; 32, 545)` does, and `EqualSid` says so; a string
/// that is not a SID is `ERROR_INVALID_SID`.
#[test]
fn test_convert_string_sid_to_sid_w_matches_allocate() {
    const ERROR_INVALID_SID: u32 = 1337;
    const TEXT: u64 = 0x3500;
    const FROM_TEXT: u64 = 0x3510;
    const AUTHORITY: u64 = 0x3520;
    const FROM_ALLOCATE: u64 = 0x3530;
    const GARBAGE: u64 = 0x3540;
    const GARBAGE_OUT: u64 = 0x3550;

    let mut engine = test_engine();
    let mut state = default_winapi_state();
    engine
        .mem_write(0x2000, &0x4000_u64.to_le_bytes())
        .expect("seed heap cursor");

    write_utf16(&mut engine, TEXT, "BU");
    write_regs(&mut engine, TEXT, FROM_TEXT, 0, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "ConvertStringSidToSidW"),
        1
    );
    let parsed = read_guest_ptr(&mut engine, FROM_TEXT);
    assert_ne!(parsed, 0);

    engine
        .mem_write(AUTHORITY, &[0, 0, 0, 0, 0, 5])
        .expect("write identifier authority");
    write_regs(&mut engine, AUTHORITY, 2, 32, 545);
    for index in 4..=9 {
        write_stack_arg(&mut engine, index, 0);
    }
    write_stack_arg(&mut engine, 10, FROM_ALLOCATE);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "AllocateAndInitializeSid"),
        1
    );
    let allocated = read_guest_ptr(&mut engine, FROM_ALLOCATE);

    write_regs(&mut engine, parsed, allocated, 0, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "EqualSid"),
        1,
        "the alias and the explicit SID must be the same SID"
    );

    // A SID is equal to itself, and the comparison reads both whole SIDs.
    write_regs(&mut engine, parsed, parsed, 0, 0);
    assert_eq!(dispatch_advapi32(&mut engine, &mut state, "EqualSid"), 1);

    write_utf16(&mut engine, GARBAGE, "not-a-sid");
    write_regs(&mut engine, GARBAGE, GARBAGE_OUT, 0, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "ConvertStringSidToSidW"),
        0
    );
    assert_eq!(state.process.last_error, ERROR_INVALID_SID);
}

/// `InitializeAcl` + `AddMandatoryAce` + `GetAce` + `IsValidAcl`: the ACL and
/// the `SYSTEM_MANDATORY_LABEL_ACE` are the layout a caller walks, and an ACL
/// with no room reports `ERROR_ALLOTTED_SPACE_EXCEEDED`.
#[test]
fn test_acl_mandatory_ace_round_trip() {
    const ERROR_INVALID_PARAMETER: u32 = 87;
    const ERROR_ALLOTTED_SPACE_EXCEEDED: u32 = 1344;
    const ACL: u64 = 0x3600;
    const SMALL_ACL: u64 = 0x3700;
    const ACE_OUT: u64 = 0x3800;
    const LABEL_SID: u64 = 0x3900;
    const ACL_LENGTH: u64 = 64;
    const ACL_REVISION: u64 = 2;
    const SYSTEM_MANDATORY_POLICY_NO_WRITE_UP: u64 = 1;

    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // S-1-16-8192: the medium mandatory label.
    engine
        .mem_write(
            LABEL_SID,
            &[1, 1, 0, 0, 0, 0, 0, 16, 0x00, 0x20, 0x00, 0x00],
        )
        .expect("write label SID");
    engine
        .mem_write(ACL, &[0xAA_u8; 64])
        .expect("poison the ACL buffer");

    write_regs(&mut engine, ACL, ACL_LENGTH, ACL_REVISION, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "InitializeAcl"),
        1
    );
    let header = read_bytes_at(&mut engine, ACL, 8);
    assert_eq!(header[0], 2, "AclRevision");
    assert_eq!(
        u16::from_le_bytes([header[2], header[3]]),
        64,
        "AclSize is the caller's length"
    );
    assert_eq!(u16::from_le_bytes([header[4], header[5]]), 0, "AceCount");
    assert_eq!(
        &header[6..8],
        &[0, 0],
        "Sbz2 must be cleared, not left poisoned"
    );

    write_regs(
        &mut engine,
        ACL,
        ACL_REVISION,
        0,
        SYSTEM_MANDATORY_POLICY_NO_WRITE_UP,
    );
    write_stack_arg(&mut engine, 4, LABEL_SID);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "AddMandatoryAce"),
        1
    );

    let header = read_bytes_at(&mut engine, ACL, 8);
    assert_eq!(
        u16::from_le_bytes([header[4], header[5]]),
        1,
        "the append bumped AceCount"
    );

    write_regs(&mut engine, ACL, 0, ACE_OUT, 0);
    assert_eq!(dispatch_advapi32(&mut engine, &mut state, "GetAce"), 1);
    let ace = read_guest_ptr(&mut engine, ACE_OUT);
    assert_eq!(ace, ACL + 8, "the first ACE starts after the ACL header");
    let bytes = read_bytes_at(&mut engine, ace, 8 + 12);
    assert_eq!(bytes[0], 0x11, "SYSTEM_MANDATORY_LABEL_ACE_TYPE");
    assert_eq!(
        u16::from_le_bytes([bytes[2], bytes[3]]),
        20,
        "AceSize covers the header, the mask and the SID"
    );
    assert_eq!(
        u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        1,
        "Mask carries the mandatory policy"
    );
    assert_eq!(
        &bytes[8..],
        &[1_u8, 1, 0, 0, 0, 0, 0, 16, 0x00, 0x20, 0x00, 0x00][..],
        "the label SID follows the mask"
    );

    write_regs(&mut engine, ACL, 0, 0, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "IsValidAcl"),
        1,
        "an ACL WIE built must pass IsValidAcl"
    );

    // One ACE in the list: index 1 is out of range.
    write_regs(&mut engine, ACL, 1, ACE_OUT, 0);
    assert_eq!(dispatch_advapi32(&mut engine, &mut state, "GetAce"), 0);
    assert_eq!(state.process.last_error, ERROR_INVALID_PARAMETER);

    // A 20-byte ACL cannot hold the 20-byte mandatory ACE.
    write_regs(&mut engine, SMALL_ACL, 20, ACL_REVISION, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "InitializeAcl"),
        1
    );
    write_regs(
        &mut engine,
        SMALL_ACL,
        ACL_REVISION,
        0,
        SYSTEM_MANDATORY_POLICY_NO_WRITE_UP,
    );
    write_stack_arg(&mut engine, 4, LABEL_SID);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "AddMandatoryAce"),
        0
    );
    assert_eq!(state.process.last_error, ERROR_ALLOTTED_SPACE_EXCEEDED);
}

/// `MapGenericMask` translates the four `GENERIC_*` bits through the caller's
/// `GENERIC_MAPPING` and clears them.
#[test]
fn test_map_generic_mask_translates_and_clears() {
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const GENERIC_EXECUTE: u32 = 0x2000_0000;
    const GENERIC_ALL: u32 = 0x1000_0000;
    const FILE_GENERIC_READ: u32 = 0x0012_0089;
    const FILE_GENERIC_WRITE: u32 = 0x0012_0116;
    const FILE_GENERIC_EXECUTE: u32 = 0x0012_00A0;
    const FILE_ALL_ACCESS: u32 = 0x001F_01FF;
    const MAPPING: u64 = 0x3A00;
    const MASK: u64 = 0x3A20;

    let mut engine = test_engine();
    let mut state = default_winapi_state();

    let mut mapping = Vec::new();
    for value in [
        FILE_GENERIC_READ,
        FILE_GENERIC_WRITE,
        FILE_GENERIC_EXECUTE,
        FILE_ALL_ACCESS,
    ] {
        mapping.extend_from_slice(&value.to_le_bytes());
    }
    engine
        .mem_write(MAPPING, &mapping)
        .expect("write GENERIC_MAPPING");

    // An object-specific right survives; the generic bits do not.
    engine
        .mem_write(
            MASK,
            &(GENERIC_READ | GENERIC_WRITE | 0x10_u32).to_le_bytes(),
        )
        .expect("write access mask");
    write_regs(&mut engine, MASK, MAPPING, 0, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "MapGenericMask"),
        0,
        "MapGenericMask returns void"
    );
    assert_eq!(
        read_u32_at(&mut engine, MASK),
        0x10 | FILE_GENERIC_READ | FILE_GENERIC_WRITE
    );

    engine
        .mem_write(MASK, &(GENERIC_ALL | GENERIC_EXECUTE).to_le_bytes())
        .expect("write access mask");
    write_regs(&mut engine, MASK, MAPPING, 0, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "MapGenericMask"),
        0
    );
    assert_eq!(
        read_u32_at(&mut engine, MASK),
        FILE_ALL_ACCESS | FILE_GENERIC_EXECUTE
    );
}

/// `OpenThreadToken` on a thread that is not impersonating: FALSE and
/// `ERROR_NO_TOKEN`, which leaves the out-parameter untouched.
///
/// `GetCurrentThread()`'s pseudo-handle (`-2`) is the thread every caller names
/// here; a handle that names no thread at all is `ERROR_INVALID_HANDLE`.
#[test]
fn test_open_thread_token_reports_no_token() {
    const ERROR_NO_TOKEN: u32 = 1008;
    const ERROR_INVALID_HANDLE: u32 = 6;
    const CURRENT_THREAD: u64 = u64::MAX - 1;
    const TOKEN_OUT: u64 = 0x3B00;

    let mut engine = test_engine();
    let mut state = default_winapi_state();
    engine
        .mem_write(TOKEN_OUT, &0xdead_beef_u64.to_le_bytes())
        .expect("poison the out-param");

    write_regs(&mut engine, CURRENT_THREAD, 0x8, 0, TOKEN_OUT);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "OpenThreadToken"),
        0
    );
    assert_eq!(state.process.last_error, ERROR_NO_TOKEN);
    assert_eq!(
        read_guest_ptr(&mut engine, TOKEN_OUT),
        0xdead_beef,
        "a failed OpenThreadToken leaves the out-parameter untouched"
    );

    write_regs(&mut engine, 0x1234, 0x8, 0, TOKEN_OUT);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "OpenThreadToken"),
        0
    );
    assert_eq!(
        state.process.last_error, ERROR_INVALID_HANDLE,
        "a handle that names no thread is not an impersonation question"
    );
}

/// Set a thread's impersonation token and open it back.
///
/// Chromium's sandbox broker is the caller: it applies a duplicated
/// impersonation token with `SetThreadToken(&thread, token)`, then re-opens the
/// thread token through `base::win::AccessToken::FromThread`. The
/// `ERROR_NO_TOKEN` this used to answer unconditionally was
/// `SBOX_ERROR_SET_THREAD_TOKEN` — `GPU process launch failed: error_code=21`.
#[test]
fn test_set_thread_token_is_what_open_thread_token_answers() {
    const CURRENT_THREAD: u64 = u64::MAX - 1;
    const TOKEN_OUT: u64 = 0x3B00;

    let mut engine = test_engine();
    let mut state = default_winapi_state();

    write_regs(&mut engine, CURRENT_THREAD, FAKE_THREAD_TOKEN, 0, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "SetThreadToken"),
        1,
        "applying an impersonation token succeeds"
    );

    write_regs(&mut engine, CURRENT_THREAD, 0x8, 0, TOKEN_OUT);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "OpenThreadToken"),
        1,
        "an impersonating thread has a token"
    );
    assert_eq!(
        read_guest_ptr(&mut engine, TOKEN_OUT),
        FAKE_THREAD_TOKEN,
        "the handle it opens classifies as an impersonation token"
    );

    // `RevertToSelf` leaves the impersonation, and the thread has no token again.
    write_regs(&mut engine, 0, 0, 0, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "RevertToSelf"),
        1
    );
    write_regs(&mut engine, CURRENT_THREAD, 0x8, 0, TOKEN_OUT);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "OpenThreadToken"),
        0
    );
    assert_eq!(state.process.last_error, 1008, "ERROR_NO_TOKEN");
}

/// `SetThreadToken(thread, NULL)` clears the impersonation, and
/// `ImpersonateLoggedOnUser` is the same state entered from the other call.
#[test]
fn test_set_thread_token_null_and_impersonate_logged_on_user_share_one_slot() {
    const CURRENT_THREAD: u64 = u64::MAX - 1;
    const TOKEN_OUT: u64 = 0x3B00;

    let mut engine = test_engine();
    let mut state = default_winapi_state();

    write_regs(&mut engine, FAKE_PROCESS_TOKEN, 0, 0, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "ImpersonateLoggedOnUser"),
        1
    );
    write_regs(&mut engine, CURRENT_THREAD, 0x8, 0, TOKEN_OUT);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "OpenThreadToken"),
        1,
        "ImpersonateLoggedOnUser is impersonation"
    );

    write_regs(&mut engine, CURRENT_THREAD, 0, 0, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "SetThreadToken"),
        1
    );
    write_regs(&mut engine, CURRENT_THREAD, 0x8, 0, TOKEN_OUT);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "OpenThreadToken"),
        0,
        "SetThreadToken(NULL) reverts"
    );
    assert_eq!(state.process.last_error, 1008, "ERROR_NO_TOKEN");
}

/// The impersonation belongs to ONE thread: setting it on a worker handle leaves
/// the calling thread running as itself, and the worker's own token reads back
/// through that handle.
#[test]
fn test_impersonation_token_is_per_thread() {
    const CURRENT_THREAD: u64 = u64::MAX - 1;
    const TOKEN_OUT: u64 = 0x3B00;

    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let worker_tid = state.kernel.threads.alloc_worker();
    let (worker_handle, _object) = state.kernel.sync.register_detached_thread(worker_tid);

    write_regs(&mut engine, worker_handle, FAKE_THREAD_TOKEN, 0, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "SetThreadToken"),
        1
    );
    assert_eq!(
        state.kernel.threads.impersonation_token(worker_tid),
        Some(FAKE_THREAD_TOKEN),
        "the worker holds the token"
    );
    assert_eq!(
        state
            .kernel
            .threads
            .impersonation_token(state.kernel.threads.active.tid),
        None,
        "the calling thread still runs as itself"
    );

    write_regs(&mut engine, worker_handle, 0x8, 0, TOKEN_OUT);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "OpenThreadToken"),
        1
    );
    write_regs(&mut engine, CURRENT_THREAD, 0x8, 0, TOKEN_OUT);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "OpenThreadToken"),
        0,
        "another thread's impersonation is not this thread's"
    );

    // Thread exit drops the body, and the token with it.
    assert!(state.kernel.threads.remove_tid(worker_tid));
    assert_eq!(state.kernel.threads.impersonation_token(worker_tid), None);
}

/// What `AccessToken` reads off the impersonation token: `TokenType` is
/// `TokenImpersonation`, `TokenImpersonationLevel` is `SecurityImpersonation`
/// (anything lower is refused by a sandbox probe), and `TokenStatistics` agrees
/// with both.
#[test]
fn test_get_token_information_classifies_the_impersonation_token() {
    const TOKEN_TYPE_CLASS: u32 = 8;
    const TOKEN_IMPERSONATION_LEVEL_CLASS: u32 = 9;
    const TOKEN_STATISTICS_CLASS: u32 = 10;
    const TOKEN_IMPERSONATION: u32 = 2;
    const SECURITY_IMPERSONATION: u32 = 3;
    const INFO_VA: u64 = 0x3E00;
    const RETURN_LEN_VA: u64 = 0x3E80;

    let mut engine = test_engine();
    let mut state = default_winapi_state();

    write_regs(
        &mut engine,
        FAKE_THREAD_TOKEN,
        u64::from(TOKEN_TYPE_CLASS),
        INFO_VA,
        4,
    );
    write_stack_args(&mut engine, RETURN_LEN_VA, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "GetTokenInformation"),
        1
    );
    assert_eq!(
        read_u32_at(&mut engine, INFO_VA),
        TOKEN_IMPERSONATION,
        "TokenType"
    );

    write_regs(
        &mut engine,
        FAKE_THREAD_TOKEN,
        u64::from(TOKEN_IMPERSONATION_LEVEL_CLASS),
        INFO_VA,
        4,
    );
    write_stack_args(&mut engine, RETURN_LEN_VA, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "GetTokenInformation"),
        1
    );
    assert_eq!(
        read_u32_at(&mut engine, INFO_VA),
        SECURITY_IMPERSONATION,
        "TokenImpersonationLevel"
    );

    write_regs(
        &mut engine,
        FAKE_THREAD_TOKEN,
        u64::from(TOKEN_STATISTICS_CLASS),
        INFO_VA,
        56,
    );
    write_stack_args(&mut engine, RETURN_LEN_VA, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "GetTokenInformation"),
        1
    );
    assert_eq!(read_u32_at(&mut engine, INFO_VA + 24), TOKEN_IMPERSONATION);
    assert_eq!(
        read_u32_at(&mut engine, INFO_VA + 28),
        SECURITY_IMPERSONATION
    );

    // The process token keeps answering as a primary token.
    write_regs(
        &mut engine,
        FAKE_PROCESS_TOKEN,
        u64::from(TOKEN_TYPE_CLASS),
        INFO_VA,
        4,
    );
    write_stack_args(&mut engine, RETURN_LEN_VA, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "GetTokenInformation"),
        1
    );
    assert_eq!(read_u32_at(&mut engine, INFO_VA), 1, "TokenPrimary");
}

/// `CheckTokenMembership` answers from the same group table `GetTokenInformation`
/// reports: Everyone is a member, `S-1-5-18` (LocalSystem) is not.
#[test]
fn test_check_token_membership_answers_the_token_groups() {
    const EVERYONE: u64 = 0x3C00;
    const LOCAL_SYSTEM: u64 = 0x3C20;
    const MEMBER: u64 = 0x3C40;

    let mut engine = test_engine();
    let mut state = default_winapi_state();
    engine
        .mem_write(EVERYONE, &[1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0])
        .expect("write Everyone SID");
    engine
        .mem_write(LOCAL_SYSTEM, &[1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0])
        .expect("write LocalSystem SID");

    write_regs(&mut engine, 0, EVERYONE, MEMBER, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CheckTokenMembership"),
        1
    );
    assert_eq!(read_u32_at(&mut engine, MEMBER), 1, "Everyone is a member");

    write_regs(&mut engine, 0, LOCAL_SYSTEM, MEMBER, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CheckTokenMembership"),
        1
    );
    assert_eq!(
        read_u32_at(&mut engine, MEMBER),
        0,
        "a non-elevated user is not LocalSystem"
    );
}

/// `BuildExplicitAccessWithNameW` fills the x64 `EXPLICIT_ACCESS_W`: three
/// DWORDs, then a `TRUSTEE_W` whose name form and pointer sit at 0x1C and 0x28.
#[test]
fn test_build_explicit_access_with_name_w_fills_the_trustee() {
    const ENTRY: u64 = 0x3D00;
    const NAME: u64 = 0x3D40;
    const FILE_ALL_ACCESS: u32 = 0x001F_01FF;
    const GRANT_ACCESS: u32 = 1;
    const CONTAINER_INHERIT_ACE: u32 = 0x2;

    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_utf16(&mut engine, NAME, "Users");
    engine
        .mem_write(ENTRY, &[0xAA_u8; EXPLICIT_ACCESS_W_BYTES as usize])
        .expect("poison the entry");

    write_regs(
        &mut engine,
        ENTRY,
        NAME,
        u64::from(FILE_ALL_ACCESS),
        u64::from(GRANT_ACCESS),
    );
    write_stack_arg(&mut engine, 4, u64::from(CONTAINER_INHERIT_ACE));
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "BuildExplicitAccessWithNameW"),
        0,
        "the API returns void"
    );

    let entry = read_bytes_at(&mut engine, ENTRY, EXPLICIT_ACCESS_W_BYTES as usize);
    assert_eq!(
        u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]),
        FILE_ALL_ACCESS
    );
    assert_eq!(
        u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]),
        GRANT_ACCESS
    );
    assert_eq!(
        u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]),
        CONTAINER_INHERIT_ACE
    );
    assert_eq!(
        u64::from_le_bytes(entry[0x10..0x18].try_into().expect("pMultipleTrustee")),
        0,
        "NO_MULTIPLE_TRUSTEE names no list"
    );
    assert_eq!(
        u32::from_le_bytes(entry[0x18..0x1C].try_into().expect("operation")),
        0
    );
    assert_eq!(
        u32::from_le_bytes(entry[0x1C..0x20].try_into().expect("trustee form")),
        1,
        "TRUSTEE_IS_NAME"
    );
    assert_eq!(
        u32::from_le_bytes(entry[0x20..0x24].try_into().expect("trustee type")),
        0,
        "TRUSTEE_IS_UNKNOWN"
    );
    assert_eq!(
        u64::from_le_bytes(entry[0x28..0x30].try_into().expect("ptstrName")),
        NAME,
        "the name is stored by reference"
    );
}

/// Both descriptor builders hand back the same permissive descriptor: revision
/// 1, self-relative, `SE_DACL_PRESENT` with a NULL DACL.
#[test]
fn test_descriptor_builders_allow_everyone() {
    const SIZE_OUT: u64 = 0x3D80;
    const SD_OUT: u64 = 0x3D90;
    const SDDL: u64 = 0x3DC0;
    const SDDL_SIZE: u64 = 0x3E00;
    const SDDL_SD: u64 = 0x3E10;

    let mut engine = test_engine();
    let mut state = default_winapi_state();
    engine
        .mem_write(0x2000, &0x4000_u64.to_le_bytes())
        .expect("seed heap cursor");

    // BuildSecurityDescriptorW: nine arguments, the last two being the size and
    // descriptor out-parameters.
    write_regs(&mut engine, 0, 0, 0, 0);
    for (index, value) in [(4, 0), (5, 0), (6, 0), (7, SIZE_OUT), (8, SD_OUT)] {
        write_stack_arg(&mut engine, index, value);
    }
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "BuildSecurityDescriptorW"),
        0,
        "ERROR_SUCCESS"
    );
    assert_eq!(read_u32_at(&mut engine, SIZE_OUT), 20);
    let sd = read_guest_ptr(&mut engine, SD_OUT);
    let descriptor = read_bytes_at(&mut engine, sd, 20);
    assert_eq!(descriptor[0], 1, "SECURITY_DESCRIPTOR_REVISION");
    assert_eq!(
        u16::from_le_bytes([descriptor[2], descriptor[3]]),
        0x8000 | 0x4,
        "self-relative with the DACL present"
    );
    assert!(
        descriptor[4..].iter().all(|&byte| byte == 0),
        "a NULL DACL is offset 0, and so are the SIDs"
    );

    // ConvertStringSecurityDescriptorToSecurityDescriptorW answers the same.
    write_utf16(&mut engine, SDDL, "D:(A;;GA;;;WD)");
    write_regs(&mut engine, SDDL, 1, SDDL_SD, SDDL_SIZE);
    assert_eq!(
        dispatch_advapi32(
            &mut engine,
            &mut state,
            "ConvertStringSecurityDescriptorToSecurityDescriptorW"
        ),
        1
    );
    assert_eq!(read_u32_at(&mut engine, SDDL_SIZE), 20);
    let sd = read_guest_ptr(&mut engine, SDDL_SD);
    assert_eq!(
        u16::from_le_bytes(
            read_bytes_at(&mut engine, sd + 2, 2)
                .try_into()
                .expect("control")
        ),
        0x8000 | 0x4
    );
}

/// `GetNamedSecurityInfoW` hands back the user SID as owner and group, pointing
/// into the descriptor it allocated (the caller frees the descriptor, not them).
#[test]
fn test_get_named_security_info_w_points_into_the_descriptor() {
    const OWNER_OUT: u64 = 0x3E40;
    const GROUP_OUT: u64 = 0x3E48;
    const DACL_OUT: u64 = 0x3E50;
    const SACL_OUT: u64 = 0x3E58;
    const SD_OUT: u64 = 0x3E60;
    const SE_OWNER_SECURITY_INFORMATION: u64 = 0x1;
    const SE_GROUP_SECURITY_INFORMATION: u64 = 0x2;
    const SE_DACL_SECURITY_INFORMATION: u64 = 0x4;

    let mut engine = test_engine();
    let mut state = default_winapi_state();
    engine
        .mem_write(0x2000, &0x4000_u64.to_le_bytes())
        .expect("seed heap cursor");
    for out in [DACL_OUT, SACL_OUT, SD_OUT] {
        engine
            .mem_write(out, &[0xAA_u8; 8])
            .expect("poison the out-param");
    }

    write_regs(
        &mut engine,
        0,
        1,
        SE_OWNER_SECURITY_INFORMATION
            | SE_GROUP_SECURITY_INFORMATION
            | SE_DACL_SECURITY_INFORMATION,
        OWNER_OUT,
    );
    write_stack_arg(&mut engine, 4, GROUP_OUT);
    write_stack_arg(&mut engine, 5, DACL_OUT);
    write_stack_arg(&mut engine, 6, SACL_OUT);
    write_stack_arg(&mut engine, 7, SD_OUT);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "GetNamedSecurityInfoW"),
        0,
        "ERROR_SUCCESS"
    );

    let sd = read_guest_ptr(&mut engine, SD_OUT);
    assert_ne!(sd, 0);
    let owner = read_guest_ptr(&mut engine, OWNER_OUT);
    let group = read_guest_ptr(&mut engine, GROUP_OUT);
    assert_eq!(owner, sd + 20, "the owner SID sits behind the header");
    assert_eq!(group, sd + 48, "and the group SID behind the owner");
    assert_eq!(
        read_guest_ptr(&mut engine, DACL_OUT),
        0,
        "a NULL DACL answers every AccessCheck with yes"
    );
    assert_eq!(read_guest_ptr(&mut engine, SACL_OUT), 0);

    let header = read_bytes_at(&mut engine, sd, 20);
    assert_eq!(
        u16::from_le_bytes([header[2], header[3]]),
        0x8000 | 0x4,
        "self-relative with the DACL present"
    );
    assert_eq!(
        u32::from_le_bytes([header[4], header[5], header[6], header[7]]),
        20
    );
    assert_eq!(
        u32::from_le_bytes([header[8], header[9], header[10], header[11]]),
        48
    );
    assert_eq!(
        read_bytes_at(&mut engine, owner, 28),
        vec![
            1, 5, 0, 0, 0, 0, 0, 5, // NT authority
            21, 0, 0, 0, // the domain words
            0, 0, 0, 0, //
            0, 0, 0, 0, //
            0, 0, 0, 0, //
            0xE8, 0x03, 0, 0, // RID 1000
        ],
        "S-1-5-21-0-0-0-1000"
    );
}

/// `CryptGetProvParam` answers what a caller can observe from the provider it
/// acquired — the CSP name, the type, the container — under the CSP
/// size-query contract (`pbData == NULL` is the probe, a short buffer reports
/// the required size with `ERROR_MORE_DATA`).
#[test]
fn test_crypt_get_prov_param_answers_name_container_and_type() {
    const PP_NAME: u64 = 4;
    const PP_CONTAINER: u64 = 6;
    const PP_PROVTYPE: u64 = 16;
    const ERROR_MORE_DATA: u32 = 234;
    const PROV_RSA_AES: u64 = 24;
    const CSP: &str = "Microsoft Enhanced RSA and AES Cryptographic Provider";
    const CONTAINER: &str = "wie-test-container";
    const PROV_OUT: u64 = 0x4000;
    const CSP_VA: u64 = 0x6000;
    const CONTAINER_VA: u64 = 0x6100;
    const DATA: u64 = 0x3000;
    const LENGTH: u64 = 0x3100;

    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_utf16(&mut engine, CSP_VA, CSP);
    write_utf16(&mut engine, CONTAINER_VA, CONTAINER);

    write_regs(&mut engine, PROV_OUT, CONTAINER_VA, CSP_VA, PROV_RSA_AES);
    write_stack_args(&mut engine, 0, 0);
    let acquired = dispatch_advapi32_extra(
        &mut HandlerContext::new(&mut engine, test_env(), &mut state),
        "CryptAcquireContextW",
    )
    .expect("dispatch")
    .expect("handled");
    assert_eq!(acquired.return_value, 1);
    let h_prov = read_guest_ptr(&mut engine, PROV_OUT);

    // PP_NAME probe: a NULL buffer answers the byte count the name needs.
    engine
        .mem_write(LENGTH, &0_u32.to_le_bytes())
        .expect("seed length");
    write_regs(&mut engine, h_prov, PP_NAME, 0, LENGTH);
    write_stack_arg(&mut engine, 4, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptGetProvParam"),
        1
    );
    assert_eq!(read_u32_at(&mut engine, LENGTH) as usize, CSP.len() + 1);

    // A buffer that cannot hold the name reports the size it needs instead of
    // truncating, and says so with ERROR_MORE_DATA.
    engine
        .mem_write(LENGTH, &4_u32.to_le_bytes())
        .expect("short length");
    write_regs(&mut engine, h_prov, PP_NAME, DATA, LENGTH);
    write_stack_arg(&mut engine, 4, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptGetProvParam"),
        0
    );
    assert_eq!(state.process.last_error, ERROR_MORE_DATA);
    assert_eq!(read_u32_at(&mut engine, LENGTH) as usize, CSP.len() + 1);

    // A sufficient buffer gets the ANSI name WITH its NUL: CSP string
    // parameters are CHAR buffers even through the W entry points.
    engine
        .mem_write(LENGTH, &(CSP.len() as u32 + 1).to_le_bytes())
        .expect("exact length");
    write_regs(&mut engine, h_prov, PP_NAME, DATA, LENGTH);
    write_stack_arg(&mut engine, 4, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptGetProvParam"),
        1
    );
    let mut expected = CSP.as_bytes().to_vec();
    expected.push(0);
    assert_eq!(read_bytes_at(&mut engine, DATA, expected.len()), expected);

    // PP_CONTAINER answers the container the caller acquired.
    engine
        .mem_write(LENGTH, &(CONTAINER.len() as u32 + 1).to_le_bytes())
        .expect("container length");
    write_regs(&mut engine, h_prov, PP_CONTAINER, DATA, LENGTH);
    write_stack_arg(&mut engine, 4, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptGetProvParam"),
        1
    );
    let mut expected = CONTAINER.as_bytes().to_vec();
    expected.push(0);
    assert_eq!(read_bytes_at(&mut engine, DATA, expected.len()), expected);

    // PP_PROVTYPE is one DWORD: the type the provider was acquired for.
    engine
        .mem_write(LENGTH, &4_u32.to_le_bytes())
        .expect("dword length");
    write_regs(&mut engine, h_prov, PP_PROVTYPE, DATA, LENGTH);
    write_stack_arg(&mut engine, 4, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptGetProvParam"),
        1
    );
    assert_eq!(read_u32_at(&mut engine, DATA), PROV_RSA_AES as u32);
}

/// `PP_ENUMALGS` enumerates the provider's algorithms on `dwFlags` and reports
/// `ERROR_NO_MORE_ITEMS` past the last one — the terminator an enumeration
/// loop stops on.
#[test]
fn test_crypt_get_prov_param_enumerates_algorithms() {
    const PP_ENUMALGS: u64 = 1;
    const PP_ENUMALGS_EX: u64 = 22;
    const ERROR_NO_MORE_ITEMS: u32 = 259;
    const CALG_SHA1: u64 = 0x8004;
    const CALG_SHA_256: u64 = 0x800c;
    const CALG_3DES: u64 = 0x6603;
    const CALG_3DES_112: u64 = 0x6609;
    /// `dwFlags` for a `PP_ENUMALGS*` call: restart the walk, or continue it.
    const CRYPT_FIRST: u64 = 1;
    const CRYPT_NEXT: u64 = 2;
    /// `PROV_ENUMALGS`: aiAlgid, dwBitLen, dwNameLen, szName[20].
    const ENUMALGS_SIZE: u32 = 32;
    /// `PROV_ENUMALGS_EX`: six DWORDs then szName[20].
    const ENUMALGS_EX_SIZE: u32 = 44;
    const PROV_OUT: u64 = 0x4000;
    const DATA: u64 = 0x3000;
    const LENGTH: u64 = 0x3100;

    let mut engine = test_engine();
    let mut state = default_winapi_state();

    write_regs(&mut engine, PROV_OUT, 0, 0, 1);
    write_stack_args(&mut engine, 0, 0);
    assert_eq!(
        dispatch_advapi32_extra(
            &mut HandlerContext::new(&mut engine, test_env(), &mut state),
            "CryptAcquireContextW",
        )
        .expect("dispatch")
        .expect("handled")
        .return_value,
        1
    );
    let h_prov = read_guest_ptr(&mut engine, PROV_OUT);

    // The first algorithm: SHA-1, 160-bit, named "SHA1" including the NUL.
    engine
        .mem_write(LENGTH, &ENUMALGS_SIZE.to_le_bytes())
        .expect("seed length");
    write_regs(&mut engine, h_prov, PP_ENUMALGS, DATA, LENGTH);
    write_stack_arg(&mut engine, 4, CRYPT_FIRST);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptGetProvParam"),
        1
    );
    let entry = read_bytes_at(&mut engine, DATA, ENUMALGS_SIZE as usize);
    assert_eq!(
        u32::from_le_bytes(entry[0..4].try_into().expect("aiAlgid")) as u64,
        CALG_SHA1
    );
    assert_eq!(
        u32::from_le_bytes(entry[4..8].try_into().expect("dwBitLen")),
        160
    );
    assert_eq!(
        u32::from_le_bytes(entry[8..12].try_into().expect("dwNameLen")),
        5,
        "the name and its NUL"
    );
    assert_eq!(&entry[12..17], b"SHA1\0");

    // The extended form carries the same algorithm with its length fields.
    engine
        .mem_write(LENGTH, &ENUMALGS_EX_SIZE.to_le_bytes())
        .expect("seed ex length");
    write_regs(&mut engine, h_prov, PP_ENUMALGS_EX, DATA, LENGTH);
    write_stack_arg(&mut engine, 4, CRYPT_FIRST);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptGetProvParam"),
        1
    );
    let entry = read_bytes_at(&mut engine, DATA, ENUMALGS_EX_SIZE as usize);
    assert_eq!(
        u32::from_le_bytes(entry[0..4].try_into().expect("aiAlgid")) as u64,
        CALG_SHA1
    );
    assert_eq!(
        u32::from_le_bytes(entry[4..8].try_into().expect("dwDefaultLen")),
        160
    );
    assert_eq!(
        u32::from_le_bytes(entry[20..24].try_into().expect("dwNameLen")),
        5
    );
    assert_eq!(&entry[24..29], b"SHA1\0");

    // `CRYPT_NEXT` walks on from where the last delivered entry left the
    // cursor, and the walk ENDS: the terminator is what an enumeration loop in
    // the guest stops on, so a flag read as a fixed index (which never runs off
    // the end) is a hang rather than a wrong value.
    for (index, expected_algid) in [CALG_SHA_256, CALG_3DES, CALG_3DES_112]
        .into_iter()
        .enumerate()
    {
        engine
            .mem_write(LENGTH, &ENUMALGS_SIZE.to_le_bytes())
            .expect("seed length");
        write_regs(&mut engine, h_prov, PP_ENUMALGS, DATA, LENGTH);
        write_stack_arg(&mut engine, 4, CRYPT_NEXT);
        assert_eq!(
            dispatch_advapi32(&mut engine, &mut state, "CryptGetProvParam"),
            1
        );
        assert_eq!(
            read_u32_at(&mut engine, DATA) as u64,
            expected_algid,
            "entry {index} of the walk"
        );
    }
    engine
        .mem_write(LENGTH, &ENUMALGS_SIZE.to_le_bytes())
        .expect("seed length");
    write_regs(&mut engine, h_prov, PP_ENUMALGS, DATA, LENGTH);
    write_stack_arg(&mut engine, 4, CRYPT_NEXT);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptGetProvParam"),
        0
    );
    assert_eq!(state.process.last_error, ERROR_NO_MORE_ITEMS);

    // A NULL-buffer size probe answers the length of the entry `CRYPT_FIRST`
    // points at, and does not consume it; and `CRYPT_FIRST` restarts an
    // exhausted walk, which is what makes a caller's repeated
    // `is_supported_algid`-style query independent of the walk before it.
    engine
        .mem_write(LENGTH, &0_u32.to_le_bytes())
        .expect("seed length");
    write_regs(&mut engine, h_prov, PP_ENUMALGS, 0, LENGTH);
    write_stack_arg(&mut engine, 4, CRYPT_FIRST);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptGetProvParam"),
        1
    );
    assert_eq!(read_u32_at(&mut engine, LENGTH), ENUMALGS_SIZE);
    engine
        .mem_write(LENGTH, &ENUMALGS_SIZE.to_le_bytes())
        .expect("seed length");
    write_regs(&mut engine, h_prov, PP_ENUMALGS, DATA, LENGTH);
    write_stack_arg(&mut engine, 4, CRYPT_FIRST);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptGetProvParam"),
        1
    );
    assert_eq!(
        read_u32_at(&mut engine, DATA) as u64,
        CALG_SHA1,
        "CRYPT_FIRST restarts the walk at the first entry"
    );
}

/// A `PP_*` this provider cannot answer stays `NTE_BAD_TYPE` rather than
/// returning a plausible-looking zero: a caller acts on the difference.
#[test]
fn test_crypt_get_prov_param_reports_bad_type_for_unmodelled_parameter() {
    const NTE_BAD_TYPE: u32 = 0x8009_000A;
    const PP_KEYEXCHANGE_ALG: u64 = 2;
    const PROV_OUT: u64 = 0x4000;
    const DATA: u64 = 0x3000;
    const LENGTH: u64 = 0x3100;

    let mut engine = test_engine();
    let mut state = default_winapi_state();
    engine
        .mem_write(LENGTH, &0_u32.to_le_bytes())
        .expect("write length");

    write_regs(&mut engine, PROV_OUT, 0, 0, 1);
    write_stack_args(&mut engine, 0, 0);
    assert_eq!(
        dispatch_advapi32_extra(
            &mut HandlerContext::new(&mut engine, test_env(), &mut state),
            "CryptAcquireContextW",
        )
        .expect("dispatch")
        .expect("handled")
        .return_value,
        1
    );
    let h_prov = read_guest_ptr(&mut engine, PROV_OUT);

    write_regs(&mut engine, h_prov, PP_KEYEXCHANGE_ALG, DATA, LENGTH);
    write_stack_arg(&mut engine, 4, 0);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptGetProvParam"),
        0
    );
    assert_eq!(state.process.last_error, NTE_BAD_TYPE);
}

/// `CryptEnumProviders*` walks the installed CSPs: the size probe answers the
/// bytes the name needs, the copy lands the ANSI (or wide) name with its NUL,
/// and an index past the end is `ERROR_NO_MORE_ITEMS`.
#[test]
fn test_crypt_enum_providers_walks_the_csp_list() {
    const ERROR_NO_MORE_ITEMS: u32 = 259;
    const PROV_RSA_FULL: u32 = 1;
    const FIRST_CSP: &str = "Microsoft Base Cryptographic Provider v1.0";
    const TYPE_OUT: u64 = 0x4000;
    const NAME_OUT: u64 = 0x5000;
    const LENGTH: u64 = 0x5100;

    let mut engine = test_engine();
    let mut state = default_winapi_state();

    // Size probe: a NULL name buffer answers the byte count, NUL included.
    engine
        .mem_write(LENGTH, &0_u32.to_le_bytes())
        .expect("seed length");
    write_regs(&mut engine, 0, 0, 0, TYPE_OUT);
    write_stack_args(&mut engine, 0, LENGTH);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptEnumProvidersA"),
        1
    );
    assert_eq!(read_u32_at(&mut engine, TYPE_OUT), PROV_RSA_FULL);
    assert_eq!(
        read_u32_at(&mut engine, LENGTH) as usize,
        FIRST_CSP.len() + 1
    );

    // The copy: the ANSI name and its NUL at the caller's buffer.
    engine
        .mem_write(LENGTH, &(FIRST_CSP.len() as u32 + 1).to_le_bytes())
        .expect("exact length");
    write_regs(&mut engine, 0, 0, 0, TYPE_OUT);
    write_stack_args(&mut engine, NAME_OUT, LENGTH);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptEnumProvidersA"),
        1
    );
    let mut expected = FIRST_CSP.as_bytes().to_vec();
    expected.push(0);
    assert_eq!(
        read_bytes_at(&mut engine, NAME_OUT, expected.len()),
        expected
    );

    // The wide form counts bytes, not characters: 2 × (chars + NUL).
    engine
        .mem_write(LENGTH, &0_u32.to_le_bytes())
        .expect("seed length");
    write_regs(&mut engine, 0, 0, 0, TYPE_OUT);
    write_stack_args(&mut engine, 0, LENGTH);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptEnumProvidersW"),
        1
    );
    assert_eq!(
        read_u32_at(&mut engine, LENGTH) as usize,
        (FIRST_CSP.chars().count() + 1) * 2
    );

    // Past the end of the list.
    write_regs(&mut engine, 64, 0, 0, TYPE_OUT);
    write_stack_args(&mut engine, NAME_OUT, LENGTH);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptEnumProvidersW"),
        0
    );
    assert_eq!(state.process.last_error, ERROR_NO_MORE_ITEMS);
}

/// `CryptEnumProviderTypes*` answers the types the provider list covers, each
/// with the name Windows prints for it.
#[test]
fn test_crypt_enum_provider_types_reports_the_distinct_types() {
    const ERROR_NO_MORE_ITEMS: u32 = 259;
    const PROV_RSA_FULL: u32 = 1;
    const RSA_FULL_NAME: &str = "RSA Full (Signature and Encryption)";
    const TYPE_OUT: u64 = 0x4000;
    const NAME_OUT: u64 = 0x5000;
    const LENGTH: u64 = 0x5100;

    let mut engine = test_engine();
    let mut state = default_winapi_state();

    engine
        .mem_write(LENGTH, &64_u32.to_le_bytes())
        .expect("seed length");
    write_regs(&mut engine, 0, 0, 0, TYPE_OUT);
    write_stack_args(&mut engine, NAME_OUT, LENGTH);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptEnumProviderTypesA"),
        1
    );
    assert_eq!(read_u32_at(&mut engine, TYPE_OUT), PROV_RSA_FULL);
    assert_eq!(
        read_u32_at(&mut engine, LENGTH) as usize,
        RSA_FULL_NAME.len() + 1
    );
    let mut expected = RSA_FULL_NAME.as_bytes().to_vec();
    expected.push(0);
    assert_eq!(
        read_bytes_at(&mut engine, NAME_OUT, expected.len()),
        expected
    );

    write_regs(&mut engine, 64, 0, 0, TYPE_OUT);
    write_stack_args(&mut engine, NAME_OUT, LENGTH);
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CryptEnumProviderTypesW"),
        0
    );
    assert_eq!(state.process.last_error, ERROR_NO_MORE_ITEMS);
}

/// `CreateProcessAsUserW` forwards to `CreateProcessW` one argument later: with
/// no `PROCESS_INFORMATION` the forwarded call must fail the same way.
#[test]
fn test_create_process_as_user_w_forwards_without_process_information() {
    const ERROR_INVALID_PARAMETER: u32 = 87;

    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0x7000_0001, 0, 0, 0);
    for index in 4..=10 {
        write_stack_arg(&mut engine, index, 0);
    }
    assert_eq!(
        dispatch_advapi32(&mut engine, &mut state, "CreateProcessAsUserW"),
        0
    );
    assert_eq!(state.process.last_error, ERROR_INVALID_PARAMETER);
}

/// Every GUID a guest makes comes from here: two alike break pipe names.
#[test]
fn rtl_gen_random_never_repeats_itself() {
    const BUFFER: u64 = 0x1000;
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let mut draw = || {
        engine.write_rcx(BUFFER).expect("rcx");
        engine.write_rdx(16).expect("rdx");
        let mut ctx = HandlerContext::new(
            &mut engine,
            crate::test_support::test_environment(),
            &mut state,
        );
        let result = super::handle_system_function036(&mut ctx).expect("SystemFunction036");
        assert_eq!(result.return_value, 1);
        let mut bytes = [0_u8; 16];
        engine.mem_read(BUFFER, &mut bytes).expect("read");
        bytes
    };
    assert_ne!(draw(), draw());
}

/// `LookupAccountNameW` asked twice: for the sizes, then for the user's SID.
#[test]
fn test_lookup_account_name_w_finds_the_user_alone() {
    const NAME: u64 = 0x3000;
    const SID: u64 = 0x3200;
    const SID_SIZE: u64 = 0x3300;
    const DOMAIN: u64 = 0x3400;
    const DOMAIN_SIZE: u64 = 0x3500;
    const USE: u64 = 0x3508;
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let mut ask = |name: &str| {
        let units: Vec<u8> = format!("{name}\0")
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        engine.mem_write(NAME, &units).expect("name");
        write_regs(&mut engine, 0, NAME, SID, SID_SIZE);
        let rsp = engine.read_rsp().expect("rsp");
        for (slot, value) in (0u64..).zip([DOMAIN, DOMAIN_SIZE, USE]) {
            engine
                .mem_write(rsp + 0x28 + slot * 8, &value.to_le_bytes())
                .expect("stack argument");
        }
        let result = lsa::handle_lookup_account_name_w(&mut HandlerContext::new(
            &mut engine,
            test_env(),
            &mut state,
        ))
        .expect("LookupAccountNameW handler")
        .return_value;
        let sid = read_bytes_at(&mut engine, SID, 12);
        (result, state.process.last_error, sid)
    };
    let user = crate::state::GUEST_USER_NAME;
    let (result, error, _) = ask(user);
    assert_eq!((result, error), (0, 122), "the sizes come first");
    let (result, _, sid) = ask(&format!(".\\{user}"));
    assert_eq!((result, sid), (1, lsa::USER_SID.to_vec()));
    let (result, error, _) = ask("nobody");
    assert_eq!((result, error), (0, 1332));
}
