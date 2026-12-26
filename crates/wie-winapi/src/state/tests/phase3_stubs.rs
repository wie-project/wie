//! Phase-3 stub-wave tests: the winmm/gdi32/imm32/setupapi/winhttp handlers
//! added for the DOOM Retro boot (pixel-format delegation, no-device paths,
//! fake WinHTTP handles).
use super::*;

/// Guest scratch for a NUL-terminated wide string argument.
const WIDE_ARG: u64 = 0x9000;

/// Write a NUL-terminated UTF-16 string into guest memory.
fn write_wide(engine: &mut IcedCpu, va: u64, text: &str) {
    let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let mut bytes = Vec::with_capacity(units.len() * 2);
    for unit in units {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    engine.mem_write(va, &bytes).ok();
}

/// Dispatch one API through a module's string-dispatch table.
macro_rules! dispatch_named {
    ($fn:expr, $engine:expr, $state:expr, $name:expr) => {{
        let mut ctx = HandlerContext::new($engine, default_env(), $state);
        $fn(&mut ctx, $name)
            .expect("dispatch must succeed")
            .expect("handled")
            .return_value
    }};
}

#[test]
fn test_winmm_no_device_paths() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0, 0, 0, 0, 0);
    // One fake wave-out device, zero capture devices.
    assert_eq!(
        dispatch_named!(
            winmm::dispatch_winmm_extra,
            &mut engine,
            &mut state,
            "waveOutGetNumDevs"
        ),
        1
    );
    assert_eq!(
        dispatch_named!(
            winmm::dispatch_winmm_extra,
            &mut engine,
            &mut state,
            "waveInGetNumDevs"
        ),
        0
    );
    // MIDI has no driver: every operation fails with MMSYSERR_NODRIVER (6).
    assert_eq!(
        dispatch_named!(
            winmm::dispatch_winmm_extra,
            &mut engine,
            &mut state,
            "midiOutGetDevCapsA"
        ),
        6
    );
    assert_eq!(
        dispatch_named!(
            winmm::dispatch_winmm_extra,
            &mut engine,
            &mut state,
            "midiStreamOpen"
        ),
        6
    );
    assert_eq!(
        dispatch_named!(
            winmm::dispatch_winmm_extra,
            &mut engine,
            &mut state,
            "waveInOpen"
        ),
        6
    );
    // Timer period toggles are accepted no-ops.
    assert_eq!(
        dispatch_named!(
            winmm::dispatch_winmm_extra,
            &mut engine,
            &mut state,
            "timeBeginPeriod"
        ),
        0
    );
    assert_eq!(
        dispatch_named!(
            winmm::dispatch_winmm_extra,
            &mut engine,
            &mut state,
            "timeEndPeriod"
        ),
        0
    );
}

#[test]
fn test_winmm_wave_out_get_dev_caps_w_writes_struct() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let caps_va = 0x3000_u64;
    write_regs(&mut engine, 0, caps_va, 84, 0, 0);
    assert_eq!(
        dispatch_named!(
            winmm::dispatch_winmm_extra,
            &mut engine,
            &mut state,
            "waveOutGetDevCapsW"
        ),
        0
    );
    let mut caps_bytes = [0_u8; 84];
    engine.mem_read(caps_va, &mut caps_bytes).expect("caps");
    let channels = u16::from_le_bytes([caps_bytes[12], caps_bytes[13]]);
    assert_eq!(channels, 2, "stereo fake device");
    let name = String::from_utf16_lossy(
        caps_bytes[20..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes(*chunk))
            .take_while(|&code_unit| code_unit != 0)
            .collect::<Vec<u16>>()
            .as_slice(),
    );
    assert!(
        name.contains("WIE"),
        "device name identifies the fake: {name}"
    );
}

#[test]
fn test_gdi32_pixel_format_delegation_round_trip() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // SetPixelFormat(1) then GetPixelFormat → 1 (same state as wgl*).
    write_regs(&mut engine, 0x1234, 1, 0, 0, 0);
    assert_eq!(
        dispatch_named!(
            gdi32::dispatch_gdi32_extra,
            &mut engine,
            &mut state,
            "SetPixelFormat"
        ),
        1
    );
    write_regs(&mut engine, 0x1234, 0, 0, 0, 0);
    assert_eq!(
        dispatch_named!(
            gdi32::dispatch_gdi32_extra,
            &mut engine,
            &mut state,
            "GetPixelFormat"
        ),
        1
    );
    // ChoosePixelFormat returns the stub format id (1).
    write_regs(&mut engine, 0x1234, 0, 0, 0, 0);
    assert_eq!(
        dispatch_named!(
            gdi32::dispatch_gdi32_extra,
            &mut engine,
            &mut state,
            "ChoosePixelFormat"
        ),
        1
    );
}

#[test]
fn test_gdi32_bitmap_and_gamma_stubs() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 64, 32, 1, 32, 0);
    let bitmap = dispatch_named!(
        gdi32::dispatch_gdi32_extra,
        &mut engine,
        &mut state,
        "CreateBitmap"
    );
    assert_ne!(bitmap, 0, "valid dimensions produce an HBITMAP");
    write_regs(&mut engine, 0, 0, 1, 32, 0);
    assert_eq!(
        dispatch_named!(
            gdi32::dispatch_gdi32_extra,
            &mut engine,
            &mut state,
            "CreateBitmap"
        ),
        0,
        "zero dimensions return NULL"
    );
    write_regs(&mut engine, 0x1234, 0, 0, 0, 0);
    assert_eq!(
        dispatch_named!(
            gdi32::dispatch_gdi32_extra,
            &mut engine,
            &mut state,
            "SetDeviceGammaRamp"
        ),
        1
    );
    assert_eq!(
        dispatch_named!(
            gdi32::dispatch_gdi32_extra,
            &mut engine,
            &mut state,
            "GetDeviceGammaRamp"
        ),
        0,
        "no gamma state is kept"
    );
}

#[test]
fn test_imm32_no_ime() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0, 0, 0, 0, 0);
    // The window's previous context: every window starts with the default one.
    assert_ne!(
        dispatch_named!(
            imm32::dispatch_imm32,
            &mut engine,
            &mut state,
            "ImmAssociateContext"
        ),
        0
    );
    assert_eq!(
        dispatch_named!(
            imm32::dispatch_imm32,
            &mut engine,
            &mut state,
            "ImmGetCandidateListW"
        ),
        0
    );
    assert_eq!(
        dispatch_named!(
            imm32::dispatch_imm32,
            &mut engine,
            &mut state,
            "ImmGetIMEFileNameA"
        ),
        0
    );
    assert_eq!(
        dispatch_named!(
            imm32::dispatch_imm32,
            &mut engine,
            &mut state,
            "ImmNotifyIME"
        ),
        0
    );
    assert_eq!(
        dispatch_named!(
            imm32::dispatch_imm32,
            &mut engine,
            &mut state,
            "ImmSetCompositionWindow"
        ),
        0
    );
}

#[test]
fn test_setupapi_no_devices() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0, 0, 0, 0, 0);
    // CM_* devnode queries: CR_NO_SUCH_DEVNODE (0x0E).
    assert_eq!(
        dispatch_named!(
            setupapi::dispatch_setupapi,
            &mut engine,
            &mut state,
            "CM_Get_Device_IDA"
        ),
        0x0E
    );
    assert_eq!(
        dispatch_named!(
            setupapi::dispatch_setupapi,
            &mut engine,
            &mut state,
            "CM_Locate_DevNodeA"
        ),
        0x0E
    );
    // SetupDi* enumeration: FALSE + ERROR_NO_MORE_ITEMS (259).
    assert_eq!(
        dispatch_named!(
            setupapi::dispatch_setupapi,
            &mut engine,
            &mut state,
            "SetupDiEnumDeviceInterfaces"
        ),
        0
    );
    assert_eq!(state.process.last_error, 259);
    assert_eq!(
        dispatch_named!(
            setupapi::dispatch_setupapi,
            &mut engine,
            &mut state,
            "SetupDiGetDeviceInterfaceDetailA"
        ),
        0
    );
}

#[test]
fn test_winhttp_handle_lifecycle() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // WINHTTP_ACCESS_TYPE_NO_PROXY, so a proxy in the host environment cannot
    // decide this test's outcome.
    write_regs(&mut engine, 0, 1, 0, 0, 0);
    let session = dispatch_named!(
        winhttp::dispatch_winhttp,
        &mut engine,
        &mut state,
        "WinHttpOpen"
    );
    assert_ne!(session, 0, "fake session handle");

    // `WinHttpOpenRequest` needs a connection: `WinHttpConnect` is what creates
    // one, and a request on an unknown connection is an invalid handle. Port 1
    // on loopback has no listener, which is the failure the send below asserts.
    write_wide(&mut engine, WIDE_ARG, "127.0.0.1");
    write_regs(&mut engine, session, WIDE_ARG, 1, 0, 0);
    let connection = dispatch_named!(
        winhttp::dispatch_winhttp,
        &mut engine,
        &mut state,
        "WinHttpConnect"
    );
    assert_ne!(connection, 0, "fake connection handle");
    write_regs(&mut engine, connection, 0, 0, 0, 0);
    let request = dispatch_named!(
        winhttp::dispatch_winhttp,
        &mut engine,
        &mut state,
        "WinHttpOpenRequest"
    );
    assert_ne!(request, 0, "fake request handle");
    // Request I/O fails cleanly with ERROR_WINHTTP_CANNOT_CONNECT.
    write_regs(&mut engine, request, 0, 0, 0, 0);
    assert_eq!(
        dispatch_named!(
            winhttp::dispatch_winhttp,
            &mut engine,
            &mut state,
            "WinHttpSendRequest"
        ),
        0
    );
    assert_eq!(state.process.last_error, 12029);
    // Closing a live handle succeeds; closing it again fails.
    write_regs(&mut engine, session, 0, 0, 0, 0);
    assert_eq!(
        dispatch_named!(
            winhttp::dispatch_winhttp,
            &mut engine,
            &mut state,
            "WinHttpCloseHandle"
        ),
        1
    );
    write_regs(&mut engine, session, 0, 0, 0, 0);
    assert_eq!(
        dispatch_named!(
            winhttp::dispatch_winhttp,
            &mut engine,
            &mut state,
            "WinHttpCloseHandle"
        ),
        0
    );
}

/// Each `Add…Ace` call writes its own type, and the one without flags reads the
/// mask one argument earlier.
#[test]
fn access_aces_are_written_with_their_type_and_mask() {
    const ACL_VA: u64 = 0x5000;
    const SID_VA: u64 = 0x5100;
    const MASK: u64 = 0x1F_01FF;
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // S-1-1-0, everyone.
    engine
        .mem_write(SID_VA, &[1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0])
        .expect("SID");
    write_regs(&mut engine, ACL_VA, 128, 2, 0, 0);
    assert_eq!(
        dispatch_named!(
            advapi32::dispatch_advapi32_extra,
            &mut engine,
            &mut state,
            "InitializeAcl"
        ),
        1
    );
    engine
        .mem_write(STACK_TOP + 0x28, &SID_VA.to_le_bytes())
        .expect("fifth argument");
    // ACL header, then ACEs of 8 + 12 bytes.
    let cases = [
        ("AddAccessAllowedAce", [MASK, SID_VA], [0, 0]),
        ("AddAccessAllowedAceEx", [3, MASK], [0, 3]),
        ("AddAccessDeniedAceEx", [3, MASK], [1, 3]),
    ];
    for (index, (name, [third, fourth], header)) in (0_u64..).zip(cases) {
        write_regs(&mut engine, ACL_VA, 2, third, fourth, 0);
        assert_eq!(
            dispatch_named!(
                advapi32::dispatch_advapi32_extra,
                &mut engine,
                &mut state,
                name
            ),
            1,
            "{name}"
        );
        let mut ace = [0_u8; 8];
        engine
            .mem_read(ACL_VA + 8 + index * 20, &mut ace)
            .expect("ACE");
        assert_eq!(ace[..2], header, "{name}");
        assert_eq!(ace[4..], (MASK as u32).to_le_bytes(), "{name}");
    }
}

/// A dialog of a Qt program ended the session on the first of these.
#[test]
fn imm32_answers_that_no_ime_is_there() {
    const VK_PROCESSKEY: u64 = 0xE5;
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    for (name, expected) in [
        ("ImmAssociateContextEx", 1),
        ("ImmDisableIME", 1),
        ("ImmGetDefaultIMEWnd", 0),
        ("ImmGetVirtualKey", VK_PROCESSKEY),
    ] {
        write_regs(&mut engine, 0, 0, 0, 0, 0);
        assert_eq!(
            dispatch_named!(imm32::dispatch_imm32, &mut engine, &mut state, name),
            expected,
            "{name}"
        );
    }
}
