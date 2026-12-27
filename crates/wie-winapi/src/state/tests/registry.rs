//! Advapi32 tests: SetSecurityDescriptorDacl, plus the registry hive (RegEnumKeyEx, RegEnumValue, RegOpenKeyA/W/Ex, RegCreateKeyExA/W).
use super::*;

// --- Advapi32 ---

#[test]
fn test_set_security_descriptor_dacl_null_fails() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0, 0, 0, 0, 0);
    assert_return_value!(
        advapi32::handle_set_security_descriptor_dacl(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        0
    );
}

#[test]
fn test_set_security_descriptor_dacl_valid_succeeds() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0x1000, 1, 0x2000, 1, 0);
    assert_return_value!(
        advapi32::handle_set_security_descriptor_dacl(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state
        )),
        1
    );
}

// ── ADVAPI32 ──────────────────────────────────────────────────────

#[test]
fn test_reg_enum_key_ex() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // Create a registry key with parent 0x7000_0001 (HKEY_CURRENT_USER)
    let parent = 0x7000_0001;
    state.process.registry_keys.push(crate::RegistryKey {
        handle: 0x100,
        parent,
        subkey: "Software\\test".into(),
    });
    state.process.registry_keys.push(crate::RegistryKey {
        handle: 0x101,
        parent: 0x100,
        subkey: "Nested".into(),
    });
    let name_va = 0x4000;
    let name_len_va = 0x5000;
    let name_char_count: u32 = 32;
    engine
        .mem_write(name_len_va, &name_char_count.to_le_bytes())
        .ok();
    // RegEnumKeyExW(hKey=0x100, dwIndex=0, lpName=name_va, lpcchName=name_len_va, ...)
    write_regs(&mut engine, 0x100, 0, name_va, name_len_va, STACK_TOP);
    let dispatch_result = {
        let mut ctx = HandlerContext::new(&mut engine, default_env(), &mut state);
        advapi32::dispatch_advapi32_extra(&mut ctx, "RegEnumKeyExW")
    }
    .expect("dispatch")
    .expect("handled");
    assert_eq!(dispatch_result.return_value, 0); // ERROR_SUCCESS
    let mut name_char_count_bytes = [0_u8; 4];
    engine
        .mem_read(name_len_va, &mut name_char_count_bytes)
        .ok();
    assert_eq!(u32::from_le_bytes(name_char_count_bytes), 6); // "Nested" length

    // The older call takes the size by value, and wants room for the NUL.
    for (capacity, status) in [(6, 234), (7, 0)] {
        write_regs(&mut engine, 0x100, 0, name_va, capacity, STACK_TOP);
        let mut ctx = HandlerContext::new(&mut engine, default_env(), &mut state);
        let answer = advapi32::dispatch_advapi32_extra(&mut ctx, "RegEnumKeyA")
            .expect("dispatch")
            .expect("handled");
        assert_eq!(answer.return_value, status, "capacity {capacity}");
    }
    let mut name = [0_u8; 7];
    engine.mem_read(name_va, &mut name).expect("the name");
    assert_eq!(&name, b"Nested\0");
}

/// `GetDateFormatA` with a buffer of `capacity` characters.
#[test]
fn date_format_counts_the_nul() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let (time_va, format_va, buffer_va) = (0x4000, 0x4100, 0x4200);
    let time: Vec<u8> = [2026_u16, 7, 4, 9, 14, 5, 3, 0]
        .iter()
        .flat_map(|field| field.to_le_bytes())
        .collect();
    engine.mem_write(time_va, &time).expect("a SYSTEMTIME");
    engine
        .mem_write(format_va, b"yyyy-MM-dd\0")
        .expect("a format");
    for (buffer, capacity, written) in [(0, 0, 11), (buffer_va, 10, 0), (buffer_va, 11, 11)] {
        write_regs(&mut engine, 0x409, 0, time_va, format_va, STACK_TOP);
        for (offset, value) in [(0x28, buffer), (0x30, capacity)] {
            engine
                .mem_write(STACK_TOP + offset, &u64::to_le_bytes(value))
                .expect("a stack argument");
        }
        let mut ctx = HandlerContext::new(&mut engine, default_env(), &mut state);
        let answer = crate::kernel32::dispatch_kernel32_extra(&mut ctx, "GetDateFormatA")
            .expect("dispatch")
            .expect("handled");
        assert_eq!(answer.return_value, written, "capacity {capacity}");
    }
    let mut text = [0_u8; 11];
    engine.mem_read(buffer_va, &mut text).expect("the date");
    assert_eq!(&text, b"2026-07-09\0");
}

/// Run `RegEnumValueW` on `hkey` at `index`, with `name_va`/`name_len_va` and
/// the stack arguments (`lpType`, `lpData`, `lpcbData`) already planted.
fn dispatch_enum_value(
    engine: &mut IcedCpu,
    state: &mut WinApiState,
    hkey: u64,
    index: u32,
    name_va: u64,
    name_len_va: u64,
) -> u64 {
    write_regs(
        engine,
        hkey,
        u64::from(index),
        name_va,
        name_len_va,
        STACK_TOP,
    );
    let dispatch_result = {
        let mut ctx = HandlerContext::new(engine, default_env(), state);
        advapi32::dispatch_advapi32_extra(&mut ctx, "RegEnumValueW")
    }
    .expect("dispatch")
    .expect("handled");
    dispatch_result.return_value
}

#[test]
fn test_reg_enum_value_walks_stored_values() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let path = r"HKCU\Software\Microsoft\Notepad";
    state.process.registry_keys.push(crate::RegistryKey {
        handle: 0x100,
        parent: HKEY_CURRENT_USER,
        subkey: "Software\\Microsoft\\Notepad".into(),
    });
    state.registry().set_value(
        path,
        crate::registry::RegistryValue::new("fWrap".into(), 4, 1_u32.to_le_bytes().to_vec()),
    );

    // Index 0 is the only value: name, type and data come back.
    let name_va = 0x4000;
    let name_len_va = 0x5000;
    let type_va = 0x6000;
    let data_va = 0x7000;
    let cb_va = 0x8000;
    engine
        .mem_write(name_len_va, &32_u32.to_le_bytes())
        .expect("name capacity");
    engine
        .mem_write(STACK_TOP + 0x30, &u64::to_le_bytes(type_va))
        .expect("lpType");
    engine
        .mem_write(STACK_TOP + 0x38, &u64::to_le_bytes(data_va))
        .expect("lpData");
    engine
        .mem_write(STACK_TOP + 0x40, &u64::to_le_bytes(cb_va))
        .expect("lpcbData");
    engine
        .mem_write(cb_va, &4_u32.to_le_bytes())
        .expect("data capacity");

    let status = dispatch_enum_value(&mut engine, &mut state, 0x100, 0, name_va, name_len_va);
    assert_eq!(status, 0); // ERROR_SUCCESS
    assert_eq!(read_guest_utf16_raw(&mut engine, name_va, 32), "fWrap");
    let mut word = [0_u8; 4];
    engine.mem_read(type_va, &mut word).expect("read type");
    assert_eq!(u32::from_le_bytes(word), 4); // REG_DWORD
    engine.mem_read(cb_va, &mut word).expect("read cbData");
    assert_eq!(u32::from_le_bytes(word), 4);
    let mut value = [0_u8; 4];
    engine.mem_read(data_va, &mut value).expect("read data");
    assert_eq!(u32::from_le_bytes(value), 1);

    // Past the end: ERROR_NO_MORE_ITEMS is how the caller's loop stops.
    let status = dispatch_enum_value(&mut engine, &mut state, 0x100, 1, name_va, name_len_va);
    assert_eq!(status, 259); // ERROR_NO_MORE_ITEMS
}

#[test]
fn test_reg_enum_value_reports_more_data_for_a_short_name_buffer() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.process.registry_keys.push(crate::RegistryKey {
        handle: 0x100,
        parent: HKEY_CURRENT_USER,
        subkey: "Software".into(),
    });
    state.registry().set_value(
        r"HKCU\Software",
        crate::registry::RegistryValue::new("LongValueName".into(), 1, vec![b'x', 0]),
    );
    let name_va = 0x4000;
    let name_len_va = 0x5000;
    engine
        .mem_write(name_len_va, &4_u32.to_le_bytes())
        .expect("short name capacity");
    let status = dispatch_enum_value(&mut engine, &mut state, 0x100, 0, name_va, name_len_va);
    assert_eq!(status, 234); // ERROR_MORE_DATA
    let mut required = [0_u8; 4];
    engine
        .mem_read(name_len_va, &mut required)
        .expect("required");
    assert_eq!(u32::from_le_bytes(required), 14); // 13 chars + NUL
}

#[test]
fn test_reg_open_key_ex_opens_the_seeded_drivers32_key() {
    // The ACM/ICM table is a virtual subtree: no handle for it exists until a
    // guest opens the key, which is exactly what Wine's `msacm32` does.
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.process.next_registry_key_handle = crate::RegistryKeyHandle::from(0x101);
    let subkey = r"software\microsoft\windows nt\currentversion\drivers32";
    let subkey_va = 0x5000;
    let phk_va = 0x3000;
    write_guest_utf16(&mut engine, subkey_va, subkey);
    engine
        .mem_write(STACK_TOP + 0x28, &u64::to_le_bytes(phk_va))
        .expect("write phkResult arg");
    write_regs(&mut engine, 0x8000_0002, subkey_va, 0, 0, 0); // HKLM
    let status = {
        let mut ctx = HandlerContext::new(&mut engine, default_env(), &mut state);
        advapi32::dispatch_advapi32_extra(&mut ctx, "RegOpenKeyExW")
    }
    .expect("dispatch")
    .expect("handled")
    .return_value;
    assert_eq!(status, 0); // ERROR_SUCCESS
    let hkey = read_guest_handle(&mut engine, phk_va);
    assert_ne!(hkey, 0, "the seeded key must open");

    // ...and enumerating it yields the pinned codec table in seed order.
    let name_va = 0x4000;
    let name_len_va = 0x5000;
    let type_va = 0x6000;
    let data_va = 0x7000;
    let cb_va = 0x8000;
    engine
        .mem_write(STACK_TOP + 0x30, &u64::to_le_bytes(type_va))
        .expect("lpType");
    engine
        .mem_write(STACK_TOP + 0x38, &u64::to_le_bytes(data_va))
        .expect("lpData");
    engine
        .mem_write(STACK_TOP + 0x40, &u64::to_le_bytes(cb_va))
        .expect("lpcbData");
    let mut names = Vec::new();
    for index in 0..32 {
        engine
            .mem_write(name_len_va, &64_u32.to_le_bytes())
            .expect("name capacity");
        engine
            .mem_write(cb_va, &64_u32.to_le_bytes())
            .expect("data capacity");
        let status =
            dispatch_enum_value(&mut engine, &mut state, hkey, index, name_va, name_len_va);
        if status != 0 {
            assert_eq!(status, 259, "enumeration ends with ERROR_NO_MORE_ITEMS");
            break;
        }
        names.push(read_guest_utf16_raw(&mut engine, name_va, 64));
        if index == 0 {
            // `msacm.l3acm`'s data is the module that implements it.
            assert_eq!(
                read_guest_utf16_raw(&mut engine, data_va, 64),
                "l3codeca.acm"
            );
        }
    }
    assert_eq!(
        names,
        vec![
            "msacm.l3acm",
            "msacm.msadpcm",
            "msacm.imaadpcm",
            "msacm.msg711",
            "msacm.msgsm610",
            "vidc.cvid",
            "vidc.mrle",
            "vidc.msvc",
            "vidc.iv50",
        ]
    );
}

/// The real `HKEY_CURRENT_USER` constant the guest bakes into its call site.
const HKEY_CURRENT_USER: u64 = 0x8000_0001;

/// Run `RegOpenKeyA/W` through the full dispatch path (names.rs → dense id → arm).
fn dispatch_reg_call(
    library: &str,
    name: &str,
    state: &mut WinApiState,
    engine: &mut IcedCpu,
) -> u64 {
    let id = crate::resolve_winapi_id(library, name).expect("must resolve to a WinApiId");
    let dispatch_result = crate::dispatch_winapi_id(
        &mut HandlerContext::new(engine, test_environment(), state),
        id,
    )
    .expect("RegOpenKey must dispatch");
    dispatch_result.return_value
}

/// Read an 8-byte guest value (the `phkResult` handle output).
fn read_guest_handle(engine: &mut IcedCpu, addr: u64) -> u64 {
    let mut handle_bytes = [0_u8; 8];
    engine
        .mem_read(addr, &mut handle_bytes)
        .expect("read guest handle");
    u64::from_le_bytes(handle_bytes)
}

#[test]
fn test_reg_open_key_w_opens_existing_key() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.process.registry_keys.push(crate::RegistryKey {
        handle: 0x100,
        parent: HKEY_CURRENT_USER,
        subkey: "Software\\Microsoft\\Notepad".into(),
    });
    let subkey_va = 0x5000;
    let phk_va = 0x3000;
    write_guest_utf16(&mut engine, subkey_va, "Software\\Microsoft\\Notepad");
    // Sentinel: a failed open must not leave stale data behind.
    engine
        .mem_write(phk_va, &0xDEAD_BEEF_u64.to_le_bytes())
        .expect("write sentinel phkResult");
    // RegOpenKeyW(hKey=HKCU, lpSubKey=subkey_va, phkResult=phk_va)
    write_regs(&mut engine, HKEY_CURRENT_USER, subkey_va, phk_va, 0, 0);
    let status = dispatch_reg_call("advapi32.dll", "RegOpenKeyW", &mut state, &mut engine);
    assert_eq!(status, 0); // ERROR_SUCCESS
    assert_eq!(read_guest_handle(&mut engine, phk_va), 0x100);
}

#[test]
fn test_reg_open_key_w_missing_returns_file_not_found() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let subkey_va = 0x5000;
    let phk_va = 0x3000;
    write_guest_utf16(&mut engine, subkey_va, "Software\\Microsoft\\Notepad");
    engine
        .mem_write(phk_va, &0xDEAD_BEEF_u64.to_le_bytes())
        .expect("write sentinel phkResult");
    write_regs(&mut engine, HKEY_CURRENT_USER, subkey_va, phk_va, 0, 0);
    let status = dispatch_reg_call("advapi32.dll", "RegOpenKeyW", &mut state, &mut engine);
    assert_eq!(status, 2); // ERROR_FILE_NOT_FOUND
    assert_eq!(read_guest_handle(&mut engine, phk_va), 0);
    // Open-only: the missing key must not be materialized by the legacy pair.
    assert!(state.process.registry_keys.is_empty());
}

#[test]
fn test_reg_open_key_a_matches_w() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.process.registry_keys.push(crate::RegistryKey {
        handle: 0x100,
        parent: HKEY_CURRENT_USER,
        subkey: "Software\\Microsoft\\Notepad".into(),
    });
    let subkey_va = 0x5000;
    let phk_va = 0x3000;
    write_guest_ansi(&mut engine, subkey_va, "Software\\Microsoft\\Notepad");
    engine
        .mem_write(phk_va, &0xDEAD_BEEF_u64.to_le_bytes())
        .expect("write sentinel phkResult");
    // RegOpenKeyA(hKey=HKCU, lpSubKey=subkey_va, phkResult=phk_va)
    write_regs(&mut engine, HKEY_CURRENT_USER, subkey_va, phk_va, 0, 0);
    let status = dispatch_reg_call("advapi32.dll", "RegOpenKeyA", &mut state, &mut engine);
    assert_eq!(status, 0); // ERROR_SUCCESS
    assert_eq!(read_guest_handle(&mut engine, phk_va), 0x100);
    // ANSI missing path mirrors the W variant.
    let missing_va = 0x5000;
    let missing_phk = 0x3100;
    write_guest_ansi(&mut engine, missing_va, "Software\\Missing");
    engine
        .mem_write(missing_phk, &0xDEAD_BEEF_u64.to_le_bytes())
        .expect("write sentinel phkResult");
    write_regs(
        &mut engine,
        HKEY_CURRENT_USER,
        missing_va,
        missing_phk,
        0,
        0,
    );
    let status = dispatch_reg_call("advapi32.dll", "RegOpenKeyA", &mut state, &mut engine);
    assert_eq!(status, 2); // ERROR_FILE_NOT_FOUND
    assert_eq!(read_guest_handle(&mut engine, missing_phk), 0);
}

/// `RegOpenKeyExA` is open-only: a missing key must report
/// `ERROR_FILE_NOT_FOUND` and write 0 to `*phkResult` WITHOUT creating the
/// key — only `RegCreateKeyEx*` may materialize a key.
#[test]
fn test_reg_open_key_ex_a_missing_returns_file_not_found_and_does_not_create() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let subkey_va = 0x5000;
    let phk_va = 0x3000;
    write_guest_ansi(&mut engine, subkey_va, "Software\\Missing\\Key");
    // RegOpenKeyExA passes phkResult in the 5th stack slot: [rsp+0x28].
    engine
        .mem_write(STACK_TOP + 0x28, &u64::to_le_bytes(phk_va))
        .expect("write phkResult arg");
    engine
        .mem_write(phk_va, &0xDEAD_BEEF_u64.to_le_bytes())
        .expect("write sentinel phkResult");
    // RegOpenKeyExA(hKey=HKCU, lpSubKey=subkey_va, ulOptions=0, samDesired=0, phkResult=[rsp+0x28])
    write_regs(&mut engine, HKEY_CURRENT_USER, subkey_va, 0, 0, 0);
    let status = dispatch_reg_call("advapi32.dll", "RegOpenKeyExA", &mut state, &mut engine);
    assert_eq!(status, 2); // ERROR_FILE_NOT_FOUND
    assert_eq!(read_guest_handle(&mut engine, phk_va), 0);
    // The key must not be materialized: a second open on the same path fails
    // identically (and again zeroes the output handle).
    assert!(state.process.registry_keys.is_empty());
    engine
        .mem_write(phk_va, &0xDEAD_BEEF_u64.to_le_bytes())
        .expect("write sentinel phkResult");
    // Re-arm the registers: the first dispatch clobbers them on return.
    write_regs(&mut engine, HKEY_CURRENT_USER, subkey_va, 0, 0, 0);
    let status = dispatch_reg_call("advapi32.dll", "RegOpenKeyExA", &mut state, &mut engine);
    assert_eq!(status, 2); // ERROR_FILE_NOT_FOUND
    assert_eq!(read_guest_handle(&mut engine, phk_va), 0);
    assert!(state.process.registry_keys.is_empty());
}

/// The W variant (soft-dispatch path) must match the A variant's open-only
/// semantics: ERROR_FILE_NOT_FOUND, *phkResult = 0, no creation.
#[test]
fn test_reg_open_key_ex_w_missing_returns_file_not_found() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let subkey_va = 0x5000;
    let phk_va = 0x3000;
    write_guest_utf16(&mut engine, subkey_va, "Software\\Missing\\Key");
    engine
        .mem_write(STACK_TOP + 0x28, &u64::to_le_bytes(phk_va))
        .expect("write phkResult arg");
    engine
        .mem_write(phk_va, &0xDEAD_BEEF_u64.to_le_bytes())
        .expect("write sentinel phkResult");
    write_regs(&mut engine, HKEY_CURRENT_USER, subkey_va, 0, 0, 0);
    let dispatch_result = {
        let mut ctx = HandlerContext::new(&mut engine, default_env(), &mut state);
        advapi32::dispatch_advapi32_extra(&mut ctx, "RegOpenKeyExW")
    }
    .expect("dispatch")
    .expect("handled");
    assert_eq!(dispatch_result.return_value, 2); // ERROR_FILE_NOT_FOUND
    assert_eq!(read_guest_handle(&mut engine, phk_va), 0);
    assert!(state.process.registry_keys.is_empty());
}

/// `RegOpenKeyExA` on an EXISTING key still returns the stored handle.
#[test]
fn test_reg_open_key_ex_a_opens_existing_key() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.process.registry_keys.push(crate::RegistryKey {
        handle: 0x100,
        parent: HKEY_CURRENT_USER,
        subkey: "Software\\Microsoft\\Notepad".into(),
    });
    let subkey_va = 0x5000;
    let phk_va = 0x3000;
    write_guest_ansi(&mut engine, subkey_va, "Software\\Microsoft\\Notepad");
    engine
        .mem_write(STACK_TOP + 0x28, &u64::to_le_bytes(phk_va))
        .expect("write phkResult arg");
    engine
        .mem_write(phk_va, &0xDEAD_BEEF_u64.to_le_bytes())
        .expect("write sentinel phkResult");
    write_regs(&mut engine, HKEY_CURRENT_USER, subkey_va, 0, 0, 0);
    let status = dispatch_reg_call("advapi32.dll", "RegOpenKeyExA", &mut state, &mut engine);
    assert_eq!(status, 0); // ERROR_SUCCESS
    assert_eq!(read_guest_handle(&mut engine, phk_va), 0x100);
}

/// Pins the Win64 stack-arg ABI for `RegOpenKeyExA`: with 4 register args,
/// `phkResult` is the 5th argument at `[rsp+0x28]`. The handler must read
/// that slot and never the `[rsp+0x30]` slot (an off-by-8 there made the
/// handler write the result to a caller local and fail in the guest).
#[test]
fn test_reg_open_key_ex_a_abi_offset_is_rsp_plus_0x28() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.process.registry_keys.push(crate::RegistryKey {
        handle: 0x100,
        parent: HKEY_CURRENT_USER,
        subkey: "Software\\Microsoft\\Notepad".into(),
    });
    let subkey_va = 0x5000;
    let phk_va = 0x3000;
    write_guest_ansi(&mut engine, subkey_va, "Software\\Microsoft\\Notepad");
    engine
        .mem_write(STACK_TOP + 0x28, &u64::to_le_bytes(phk_va))
        .expect("write phkResult arg at [rsp+0x28]");
    // A sentinel in the wrong-slot [rsp+0x30]: if the handler read it, the
    // write would target this unmapped address and error out.
    engine
        .mem_write(STACK_TOP + 0x30, &0x1000_0000_u64.to_le_bytes())
        .expect("write wrong-slot sentinel");
    engine
        .mem_write(phk_va, &0xDEAD_BEEF_u64.to_le_bytes())
        .expect("write sentinel phkResult");
    write_regs(&mut engine, HKEY_CURRENT_USER, subkey_va, 0, 0, 0);
    let status = dispatch_reg_call("advapi32.dll", "RegOpenKeyExA", &mut state, &mut engine);
    assert_eq!(status, 0); // ERROR_SUCCESS — read the correct [rsp+0x28] slot
    assert_eq!(read_guest_handle(&mut engine, phk_va), 0x100);
}

/// `RegCreateKeyExA` is the ONLY entry point allowed to create: the same
/// missing path that failed to open is materialized here, and a subsequent
/// open then succeeds with the created handle.
#[test]
fn test_reg_create_key_ex_a_creates_missing_key() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // Pre-existing key so the created handle is nonzero and distinguishable.
    state.process.registry_keys.push(crate::RegistryKey {
        handle: 0x100,
        parent: HKEY_CURRENT_USER,
        subkey: "Software\\Existing".into(),
    });
    state.process.next_registry_key_handle = crate::RegistryKeyHandle::from(0x101);
    let subkey_va = 0x5000;
    let phk_va = 0x3000;
    let disposition_va = 0x3100;
    write_guest_ansi(&mut engine, subkey_va, "Software\\Missing\\Key");
    // RegCreateKeyExA has 9 args (incl. lpClass): phkResult is the 8th arg at
    // [rsp+0x40] and lpdwDisposition the 9th at [rsp+0x48].
    engine
        .mem_write(STACK_TOP + 0x40, &u64::to_le_bytes(phk_va))
        .expect("write phkResult arg");
    engine
        .mem_write(STACK_TOP + 0x48, &u64::to_le_bytes(disposition_va))
        .expect("write lpdwDisposition arg");
    write_regs(&mut engine, HKEY_CURRENT_USER, subkey_va, 0, 0, 0);
    let status = dispatch_reg_call("advapi32.dll", "RegCreateKeyExA", &mut state, &mut engine);
    assert_eq!(status, 0); // ERROR_SUCCESS
    assert_eq!(read_guest_handle(&mut engine, phk_va), 0x101);
    let mut disposition_bytes = [0_u8; 4];
    engine
        .mem_read(disposition_va, &mut disposition_bytes)
        .expect("read disposition");
    assert_eq!(u32::from_le_bytes(disposition_bytes), 1); // REG_CREATED_NEW_KEY
    // The previously-missing path now opens with the created handle.
    let open_phk_va = 0x3200;
    engine
        .mem_write(STACK_TOP + 0x28, &u64::to_le_bytes(open_phk_va))
        .expect("write phkResult arg");
    engine
        .mem_write(open_phk_va, &0xDEAD_BEEF_u64.to_le_bytes())
        .expect("write sentinel phkResult");
    write_regs(&mut engine, HKEY_CURRENT_USER, subkey_va, 0, 0, 0);
    let status = dispatch_reg_call("advapi32.dll", "RegOpenKeyExA", &mut state, &mut engine);
    assert_eq!(status, 0); // ERROR_SUCCESS
    assert_eq!(read_guest_handle(&mut engine, open_phk_va), 0x101);
}

/// W-variant parity for the create path (soft dispatch, what notepad uses).
#[test]
fn test_reg_create_key_ex_w_creates_missing_key() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    state.process.registry_keys.push(crate::RegistryKey {
        handle: 0x100,
        parent: HKEY_CURRENT_USER,
        subkey: "Software\\Existing".into(),
    });
    state.process.next_registry_key_handle = crate::RegistryKeyHandle::from(0x101);
    let subkey_va = 0x5000;
    let phk_va = 0x3000;
    let disposition_va = 0x3100;
    write_guest_utf16(&mut engine, subkey_va, "Software\\Missing\\Key");
    engine
        .mem_write(STACK_TOP + 0x40, &u64::to_le_bytes(phk_va))
        .expect("write phkResult arg");
    engine
        .mem_write(STACK_TOP + 0x48, &u64::to_le_bytes(disposition_va))
        .expect("write lpdwDisposition arg");
    write_regs(&mut engine, HKEY_CURRENT_USER, subkey_va, 0, 0, 0);
    let dispatch_result = {
        let mut ctx = HandlerContext::new(&mut engine, default_env(), &mut state);
        advapi32::dispatch_advapi32_extra(&mut ctx, "RegCreateKeyExW")
    }
    .expect("dispatch")
    .expect("handled");
    assert_eq!(dispatch_result.return_value, 0); // ERROR_SUCCESS
    assert_eq!(read_guest_handle(&mut engine, phk_va), 0x101);
    let mut disposition_bytes = [0_u8; 4];
    engine
        .mem_read(disposition_va, &mut disposition_bytes)
        .expect("read disposition");
    assert_eq!(u32::from_le_bytes(disposition_bytes), 1); // REG_CREATED_NEW_KEY
}
