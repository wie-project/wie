use super::config::{
    CLOCK_TABLE_SLOT_FILETIME, CLOCK_TABLE_SLOT_QPC, CLOCK_TABLE_SLOT_QPC_FREQ,
    CLOCK_TABLE_SLOT_TICK64,
};
use super::*;

/// GetLastError/SetLastError plant GS-relative stubs so every thread reads
/// or writes ITS OWN TEB last-error slot (the GS base resolves per engine).
/// The body embeds `TEB_LAST_ERROR_OFFSET` as a disp32 — ModRM 04 + SIB 25
/// forces the base-less form (mod=00 rm=101 would be RIP-relative in x86-64).
#[test]
fn last_error_stubs_are_gs_relative_per_thread() {
    let cfg = GuestStubConfig::CLASSIFY_ONLY;

    let get =
        classify_guest_stub("KERNEL32.dll", "GetLastError", &cfg).expect("GetLastError classifies");
    assert_eq!(get, GuestStubKind::LoadLastError);
    let body = get.encode(&cfg);
    assert_eq!(
        body,
        vec![0x65, 0x8b, 0x04, 0x25, 0x68, 0x00, 0x00, 0x00, 0xc3],
        "GetLastError must be mov eax, [gs:0x68]; ret"
    );

    let set =
        classify_guest_stub("KERNEL32.dll", "SetLastError", &cfg).expect("SetLastError classifies");
    assert_eq!(set, GuestStubKind::StoreLastError);
    let body = set.encode(&cfg);
    assert_eq!(
        body,
        vec![0x65, 0x89, 0x0c, 0x25, 0x68, 0x00, 0x00, 0x00, 0xc3],
        "SetLastError must be mov [gs:0x68], ecx; ret"
    );

    // No embedded guest VA: the body is config-independent and fits the IAT stride.
    assert!(!get.needs_real_guest_addresses());
    assert!(!set.needs_real_guest_addresses());
    assert!(!get.needs_out_of_line_helper());
    assert!(!set.needs_out_of_line_helper());
    // The displacement matches the shared guest-layout constant.
    assert_eq!(
        u32::try_from(wie_cpu::guest_layout::TEB_LAST_ERROR_OFFSET).unwrap_or(0),
        0x68
    );
}

/// `GetCurrentThreadId` reads `TEB.ClientId.UniqueThread` from the running
/// thread's own TEB, so a worker reports itself instead of the primary thread.
/// A constant body would tell every thread it is `PRIMARY_THREAD_ID`, and V8's
/// `PerIsolateThreadData` / Chromium's `ThreadIdNameManager` would then hand
/// one thread another thread's data.
#[test]
fn get_current_thread_id_stub_reads_the_running_threads_teb() {
    let cfg = GuestStubConfig::CLASSIFY_ONLY;
    let kind = classify_guest_stub("KERNEL32.dll", "GetCurrentThreadId", &cfg)
        .expect("GetCurrentThreadId classifies");
    assert_eq!(kind, GuestStubKind::LoadCurrentThreadId);
    let body = kind.encode(&cfg);
    assert_eq!(
        body,
        vec![0x65, 0x8b, 0x04, 0x25, 0x48, 0x00, 0x00, 0x00, 0xc3],
        "GetCurrentThreadId must be mov eax, [gs:0x48]; ret"
    );
    assert!(!kind.needs_real_guest_addresses());
    assert!(!kind.needs_out_of_line_helper());
    assert_eq!(
        u32::try_from(wie_cpu::guest_layout::TEB_CLIENT_ID_THREAD_OFFSET).unwrap_or(0),
        0x48
    );
}

/// `GetCurrentProcessId` reads `TEB.ClientId.UniqueProcess`, so a guest child
/// process reports ITS pid.
///
/// A constant body (0x1234 for every session) is what a multi-process guest
/// cannot survive: Chromium and Electron name mojo channels and shared memory by
/// pid, and a child that answers its parent's pid never finds the channel the
/// parent created for it.
#[test]
fn get_current_process_id_stub_reads_the_running_processes_teb() {
    let cfg = GuestStubConfig::CLASSIFY_ONLY;
    let kind = classify_guest_stub("KERNEL32.dll", "GetCurrentProcessId", &cfg)
        .expect("GetCurrentProcessId classifies");
    assert_eq!(kind, GuestStubKind::LoadCurrentProcessId);
    let body = kind.encode(&cfg);
    assert_eq!(
        body,
        vec![0x65, 0x8b, 0x04, 0x25, 0x40, 0x00, 0x00, 0x00, 0xc3],
        "GetCurrentProcessId must be mov eax, [gs:0x40]; ret"
    );
    assert!(!kind.needs_real_guest_addresses());
    assert!(!kind.needs_out_of_line_helper());
    assert_eq!(
        u32::try_from(wie_cpu::guest_layout::TEB_CLIENT_ID_PROCESS_OFFSET).unwrap_or(0),
        0x40
    );
}

/// FLS is per thread: both stubs address the running thread's own TEB array
/// through GS, never one process-wide table.
#[test]
fn fls_stubs_are_gs_relative_per_thread() {
    use wie_cpu::guest_layout::TEB_FLS_SLOTS_OFFSET;
    let cfg = GuestStubConfig::CLASSIFY_ONLY;
    let offset = u32::try_from(TEB_FLS_SLOTS_OFFSET)
        .unwrap_or(0)
        .to_le_bytes();
    let slots = super::classify::GUEST_FLS_SLOT_COUNT.to_le_bytes();

    // cmp rcx, slots ; jae .zero ; mov rax, gs:[rcx*8 + FLS] ; ret ; .zero:
    // xor eax, eax ; ret
    let mut get_expected = vec![0x48, 0x81, 0xf9];
    get_expected.extend_from_slice(&slots);
    get_expected.extend_from_slice(&[0x73, 0x00, 0x65, 0x48, 0x8b, 0x04, 0xcd]);
    get_expected.extend_from_slice(&offset);
    get_expected.push(0xc3);
    let zero_at = get_expected.len();
    get_expected[8] = u8::try_from(zero_at - 9).unwrap_or(0);
    get_expected.extend_from_slice(&[0x31, 0xc0, 0xc3]);

    let get = classify_guest_stub("ntdll.dll", "FlsGetValue", &cfg).expect("FlsGetValue");
    assert_eq!(
        get.encode(&cfg),
        get_expected,
        "FlsGetValue must read gs:[rcx*8 + FLS]"
    );
    assert!(!get.needs_real_guest_addresses());

    // ... and the same shape with `mov gs:[rcx*8 + FLS], rdx ; return TRUE`.
    let mut set_expected = vec![0x48, 0x81, 0xf9];
    set_expected.extend_from_slice(&slots);
    set_expected.extend_from_slice(&[0x73, 0x00, 0x65, 0x48, 0x89, 0x14, 0xcd]);
    set_expected.extend_from_slice(&offset);
    set_expected.extend_from_slice(&[0xb8, 0x01, 0x00, 0x00, 0x00, 0xc3]);
    let fail_at = set_expected.len();
    set_expected[8] = u8::try_from(fail_at - 9).unwrap_or(0);
    set_expected.extend_from_slice(&[0x31, 0xc0, 0xc3]);

    let set = classify_guest_stub("ntdll.dll", "FlsSetValue", &cfg).expect("FlsSetValue");
    assert_eq!(
        set.encode(&cfg),
        set_expected,
        "FlsSetValue must write gs:[rcx*8 + FLS]"
    );
    assert!(!set.needs_real_guest_addresses());
}

#[test]
fn dialog_box_stub_encodes_modal_loop() {
    let cfg = GuestStubConfig::from_layout(&crate::memory::DEFAULT_LAYOUT);
    let body = GuestStubKind::DialogBoxParam {
        create_dialog_va: cfg.create_dialog_param_a_va,
        get_message_va: cfg.get_message_a_va,
        is_dialog_message_va: cfg.is_dialog_message_a_va,
        dispatch_message_va: cfg.dispatch_message_a_va,
        dialog_result_va: cfg.dialog_result_va,
    }
    .encode(&cfg);
    // ~120 bytes of modal loop; must end in `ret`.
    assert!(body.len() > 80, "dialog stub too short: {}", body.len());
    assert!(body.len() < 200, "dialog stub too long: {}", body.len());
    assert_eq!(*body.last().unwrap(), 0xc3);
    // The failure path (CreateDialogParam → 0) must return -1 in RAX
    // (0x48 0xc7 0xc0 0xff.. = `mov rax, -1`) and skip the result load.
    let neg1 = [0x48, 0xc7, 0xc0, 0xff, 0xff, 0xff, 0xff];
    assert!(
        body.windows(neg1.len()).any(|w| w == neg1),
        "dialog stub must materialize -1 on CreateDialogParam failure"
    );
    // The result must be loaded via `mov eax, [rax]` after a `mov rax, imm`.
    let load = [0x8b, 0x00, 0xc3];
    assert!(
        body.windows(load.len()).any(|w| w == load) || body.windows(2).any(|w| w == [0x8b, 0x00]),
        "dialog stub must end with the dialog-result load"
    );
}

#[test]
fn dialog_box_stub_forwards_init_param_at_the_callee_read_offset() {
    // The stub forwards DialogBoxParam's 5th arg (dwInitParam) as
    // CreateDialogParam's 5th arg. The CALLER places arg5 at [rsp+0x20] so
    // the callee reads it at [rsp+0x28] after the call pushes the return
    // address. A store at [rsp+0x28] (as originally written) put the value 8
    // bytes too high — the guest dialog proc then read garbage lParam and
    // faulted on `s_pGotoData->iLine` in WM_INITDIALOG.
    let cfg = GuestStubConfig::from_layout(&crate::memory::DEFAULT_LAYOUT);
    let body = GuestStubKind::DialogBoxParam {
        create_dialog_va: cfg.create_dialog_param_a_va,
        get_message_va: cfg.get_message_a_va,
        is_dialog_message_va: cfg.is_dialog_message_a_va,
        dispatch_message_va: cfg.dispatch_message_a_va,
        dialog_result_va: cfg.dialog_result_va,
    }
    .encode(&cfg);
    // `mov rax, [rsp+0x90]` (load the caller's 5th arg) immediately followed
    // by `mov [rsp+0x20], rax` (store it in CreateDialogParam's arg5 slot).
    let forward = [
        0x48, 0x8b, 0x84, 0x24, 0x90, 0x00, 0x00, 0x00, // mov rax, [rsp+0x90]
        0x48, 0x89, 0x44, 0x24, 0x20, // mov [rsp+0x20], rax
    ];
    assert!(
        body.windows(forward.len()).any(|w| w == forward),
        "dialog stub must place dwInitParam at [rsp+0x20] (callee reads \
         [rsp+0x28] after the call pushes the return address)"
    );
    // And it must NOT store at [rsp+0x28] (the old 8-bytes-too-high offset).
    let wrong = [
        0x48, 0x8b, 0x84, 0x24, 0x90, 0x00, 0x00, 0x00, 0x48, 0x89, 0x44, 0x24, 0x28,
    ];
    assert!(
        !body.windows(wrong.len()).any(|w| w == wrong),
        "dialog stub must not store dwInitParam at [rsp+0x28] (off by 8)"
    );
}

#[test]
fn dialog_callee_vas_resolve_without_imports() {
    // A guest that imports ONLY DialogBoxParamA never imports the modal
    // loop's callees; their fake VAs must still decode to the right
    // WinApiIds (deterministic encode_export, stop-bit default host-stop).
    let cfg = GuestStubConfig::from_layout(&crate::memory::DEFAULT_LAYOUT);
    let expect_export = |va: u64, id: wie_winapi::port::WinApiId| {
        assert!(
            va >= wie_winapi::port::FAKE_API_BASE,
            "callee VA {va:#x} outside fake-API window"
        );
        assert_eq!(
            wie_winapi::port::decode_fake_va(va),
            Some(wie_winapi::port::FakeVa::Export(id)),
            "callee VA {va:#x} does not decode to {id:?}"
        );
    };
    expect_export(
        cfg.create_dialog_param_a_va,
        wie_winapi::port::WinApiId::User32Createdialogparama,
    );
    expect_export(
        cfg.create_dialog_param_w_va,
        wie_winapi::port::WinApiId::User32Createdialogparamw,
    );
    expect_export(
        cfg.get_message_a_va,
        wie_winapi::port::WinApiId::User32Getmessagea,
    );
    expect_export(
        cfg.is_dialog_message_a_va,
        wie_winapi::port::WinApiId::User32Isdialogmessagea,
    );
    expect_export(
        cfg.dispatch_message_a_va,
        wie_winapi::port::WinApiId::User32Dispatchmessagea,
    );
    // The dialog-result slot lives inside the mapped stub data page.
    assert!(
        cfg.dialog_result_va >= crate::memory::DEFAULT_LAYOUT.guest_stub_data.base
            && cfg.dialog_result_va
                < crate::memory::DEFAULT_LAYOUT.guest_stub_data.base
                    + crate::memory::DEFAULT_LAYOUT.guest_stub_data.size as u64
    );
    // CLASSIFY_ONLY must differ from the real config (forces the
    // needs_real_guest_addresses re-classification path).
    let classify_only = GuestStubConfig::CLASSIFY_ONLY;
    assert_ne!(classify_only.dialog_result_va, cfg.dialog_result_va);
}

#[test]
fn metrics_table_matches_known_sm() {
    let page = build_stub_data_page(wie_winapi::port::DisplayMetrics::default());
    // SM_CXSCREEN = 0 → default width
    assert_eq!(&page[0..4], &1920_u32.to_le_bytes());
    // SM_CYSCREEN = 1 → default height
    assert_eq!(&page[4..8], &1080_u32.to_le_bytes());
    // SM_CXICON and SM_CXVIRTUALSCREEN, which a table of its own once lacked.
    assert_eq!(&page[11 * 4..12 * 4], &32_u32.to_le_bytes());
    assert_eq!(&page[78 * 4..79 * 4], &1920_u32.to_le_bytes());
    // Non-default metrics flow through: a 1728×1117 monitor is reported as-is.
    let page = build_stub_data_page(wie_winapi::port::DisplayMetrics::new(1728, 1117));
    assert_eq!(&page[0..4], &1728_u32.to_le_bytes());
    assert_eq!(&page[4..8], &1117_u32.to_le_bytes());
}

#[test]
fn classify_langid_and_not_virtual_protect() {
    let cfg = GuestStubConfig::CLASSIFY_ONLY;
    assert!(matches!(
        classify_guest_stub("KERNEL32.dll", "GetSystemDefaultLangID", &cfg),
        Some(GuestStubKind::ReturnImm32(0x0409))
    ));
    assert!(classify_guest_stub("KERNEL32.dll", "VirtualProtect", &cfg).is_none());
    assert!(classify_guest_stub("KERNEL32.dll", "VirtualQuery", &cfg).is_none());
    assert!(classify_guest_stub("KERNEL32.dll", "LocalAlloc", &cfg).is_none());
    assert!(classify_guest_stub("KERNEL32.dll", "DeleteCriticalSection", &cfg).is_none());
}

/// A name resolved after the stubs are planted has to find a slot that has one:
/// what a session interns up front covers the name in every library it stubs.
#[test]
fn a_late_lookup_of_a_stubbed_name_finds_a_planted_slot() {
    let mut soft = crate::hooks::SoftApiTable::default();
    let stubbed: Vec<_> = stubbed_exports()
        .map(|(library, name)| {
            crate::hooks::resolve_import_fake_va(library, name, 0, &mut soft)
                .expect("intern")
                .1
        })
        .collect();
    let planted = crate::hooks::collect_stub_entries(&[], stubbed, &soft);
    for (library, name) in [
        ("user32.dll", "CharUpperW"),
        ("ntdll.dll", "RtlEnterCriticalSection"),
        ("kernel32.dll", "InitOnceExecuteOnce"),
    ] {
        let (va, _) =
            crate::hooks::resolve_import_fake_va(library, name, 0, &mut soft).expect("resolve");
        assert!(
            planted
                .iter()
                .any(|entry| entry.fake_target_va == va && entry.stub_kind.is_some()),
            "{library}!{name} would stop the guest"
        );
    }
}

/// The monotonic clock APIs classify to counter-reading stubs; the wall-clock
/// one keeps the host-written table.
///
/// The split is the whole point of the counter stubs: a table slot only moves
/// when the host refreshes it at a leg boundary, so a guest polling it cannot
/// see time pass. `GetSystemTimeAsFileTime` has no `rdtsc` equivalent (a
/// monotonic counter says nothing about wall time) and stays on the table.
#[test]
fn clock_stubs_classify_to_counter_and_table_slots() {
    let cfg = GuestStubConfig::from_layout(&crate::memory::DEFAULT_LAYOUT);
    let base = cfg.clock_table_va;
    assert_ne!(base, 0, "clock table must live at a real guest VA");
    let ms_multiplier = wie_cpu::counter_scale(1000).0;

    let tick =
        classify_guest_stub("KERNEL32.dll", "GetTickCount", &cfg).expect("GetTickCount classifies");
    assert_eq!(
        tick,
        GuestStubKind::ClockMsFromCounter {
            multiplier: ms_multiplier,
            wide: false,
        }
    );

    let tick64 = classify_guest_stub("KERNEL32.dll", "GetTickCount64", &cfg)
        .expect("GetTickCount64 classifies");
    assert_eq!(
        tick64,
        GuestStubKind::ClockMsFromCounter {
            multiplier: ms_multiplier,
            wide: true,
        }
    );

    let time =
        classify_guest_stub("winmm.dll", "timeGetTime", &cfg).expect("timeGetTime classifies");
    assert_eq!(
        time,
        GuestStubKind::ClockMsFromCounter {
            multiplier: ms_multiplier,
            wide: false,
        }
    );

    let qpc = classify_guest_stub("KERNEL32.dll", "QueryPerformanceCounter", &cfg)
        .expect("QueryPerformanceCounter classifies");
    assert_eq!(
        qpc,
        GuestStubKind::ClockQpcFromCounter {
            multiplier: wie_cpu::counter_scale(wie_winapi::port::QPC_HZ).0,
        }
    );

    for kind in [tick, tick64, time, qpc] {
        let body = kind.encode(&cfg);
        assert_eq!(body.last(), Some(&0xc3), "{kind:?} must end in ret");
        assert_eq!(
            &body[..2],
            &[0x0f, 0x31],
            "{kind:?} must start by reading the counter"
        );
    }

    let filetime_stub = classify_guest_stub("KERNEL32.dll", "GetSystemTimeAsFileTime", &cfg)
        .expect("GetSystemTimeAsFileTime classifies");
    assert_eq!(
        filetime_stub,
        GuestStubKind::CopyU64FromVaToRcxPtr {
            slot_va: base.saturating_add(CLOCK_TABLE_SLOT_FILETIME),
        }
    );

    let qpf = classify_guest_stub("KERNEL32.dll", "QueryPerformanceFrequency", &cfg)
        .expect("QueryPerformanceFrequency classifies");
    assert_eq!(
        qpf,
        GuestStubKind::CopyU64FromVaToRcxPtrRetOne {
            slot_va: base.saturating_add(CLOCK_TABLE_SLOT_QPC_FREQ),
        }
    );

    for kind in [filetime_stub, qpf] {
        assert!(
            kind.needs_real_guest_addresses(),
            "{kind:?} embeds the table VA and must be re-derived at plant time"
        );
        let body = kind.encode(&cfg);
        assert_eq!(body.last(), Some(&0xc3), "{kind:?} must end in ret");
    }
}

/// End-to-end refresh: the 6×u64 table lands in guest memory at the layout
/// VA, advances across a 10 ms sleep, and never moves backwards.
#[test]
fn refresh_clock_table_writes_advancing_slots() {
    use wie_cpu::CpuBackend;
    let backend = wie_cpu::open_cpu().expect("cpu backend opens");
    let (mut engine, _guest_mem) = match backend {
        CpuBackend::Iced { engine, guest_mem } => (engine, Some(guest_mem)),
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        CpuBackend::Vm {
            engine, guest_mem, ..
        } => (engine, Some(guest_mem)),
    };
    let layout = crate::memory::DEFAULT_LAYOUT;
    engine
        .mem_map(
            layout.clock_table.base,
            layout.clock_table.size,
            wie_cpu::RwxPerms::READ_WRITE,
        )
        .expect("map clock table");

    let read_slot = |engine: &mut dyn wie_cpu::CpuEngine, slot: u64| -> u64 {
        let mut buf = [0_u8; 8];
        drop(engine.mem_read(layout.clock_table.base.saturating_add(slot), &mut buf));
        u64::from_le_bytes(buf)
    };

    refresh_clock_table(&mut *engine, layout.clock_table.base).expect("first refresh");
    let first_tick = read_slot(&mut *engine, CLOCK_TABLE_SLOT_TICK64);
    let first_qpc = read_slot(&mut *engine, CLOCK_TABLE_SLOT_QPC);
    assert_eq!(
        read_slot(&mut *engine, CLOCK_TABLE_SLOT_QPC_FREQ),
        10_000_000,
        "QPC frequency slot must be the fixed 10 MHz base"
    );

    std::thread::sleep(std::time::Duration::from_millis(10));
    refresh_clock_table(&mut *engine, layout.clock_table.base).expect("second refresh");
    let second_tick = read_slot(&mut *engine, CLOCK_TABLE_SLOT_TICK64);
    let second_qpc = read_slot(&mut *engine, CLOCK_TABLE_SLOT_QPC);

    assert!(
        second_tick >= first_tick.saturating_add(8),
        "tick_count_64 slot did not advance: {first_tick} -> {second_tick}"
    );
    assert!(
        second_qpc >= first_qpc,
        "qpc slot went backwards: {second_qpc} < {first_qpc}"
    );
}

/// Every known guest-stub classification: if the `CLASSIFY_ONLY` body differs
/// from the real-config body, the kind **must** declare that it needs
/// re-classification via [`GuestStubKind::needs_real_guest_addresses`].
///
/// This catches cases where a new stub kind embeds a config-dependent guest
/// address but the author forgets to add the variant to the `matches!` list
/// in `needs_real_guest_addresses`. Without this guard the stub would be
/// planted with address zero for all cfg-derived addresses.
#[test]
fn every_stub_needing_real_addresses_is_listed() {
    // Every (library, name) pair that `classify_guest_stub` can return `Some` for.
    // When a new stub is added to `classify_guest_stub`, add it here too.
    let stubs: &[(&str, &str)] = &[
        // USER32
        ("USER32.dll", "GetSystemMetrics"),
        ("USER32.dll", "GetSysColor"),
        ("USER32.dll", "GetSysColorBrush"),
        ("USER32.dll", "GetDesktopWindow"),
        ("USER32.dll", "DialogBoxParamA"),
        ("USER32.dll", "DialogBoxParamW"),
        ("USER32.dll", "DialogBoxIndirectParamW"),
        // KERNEL32 / ntdll
        ("KERNEL32.dll", "EncodePointer"),
        ("KERNEL32.dll", "DecodePointer"),
        ("KERNEL32.dll", "GetLastError"),
        ("KERNEL32.dll", "SetLastError"),
        ("KERNEL32.dll", "FlsGetValue"),
        ("KERNEL32.dll", "FlsSetValue"),
        ("KERNEL32.dll", "SetHandleCount"),
        ("KERNEL32.dll", "GetCurrentProcessId"),
        ("KERNEL32.dll", "GetCurrentThreadId"),
        ("KERNEL32.dll", "IsDebuggerPresent"),
        ("KERNEL32.dll", "GetACP"),
        ("KERNEL32.dll", "GetOEMCP"),
        ("KERNEL32.dll", "GetSystemDefaultLangID"),
        ("KERNEL32.dll", "GetUserDefaultLangID"),
        ("KERNEL32.dll", "GetCurrentProcess"),
        ("KERNEL32.dll", "GetProcessHeap"),
        ("KERNEL32.dll", "GetCommandLineA"),
        ("KERNEL32.dll", "GetCommandLineW"),
        // Clock stubs read the host-written guest clock table.
        ("KERNEL32.dll", "GetTickCount"),
        ("KERNEL32.dll", "GetTickCount64"),
        ("KERNEL32.dll", "GetSystemTimeAsFileTime"),
        ("KERNEL32.dll", "QueryPerformanceCounter"),
        ("KERNEL32.dll", "QueryPerformanceFrequency"),
        ("winmm.dll", "timeGetTime"),
    ];

    let real_cfg = GuestStubConfig::from_layout(&crate::memory::DEFAULT_LAYOUT);

    for &(library, name) in stubs {
        let kind0 = classify_guest_stub(library, name, &GuestStubConfig::CLASSIFY_ONLY);
        let kind1 = classify_guest_stub(library, name, &real_cfg);

        match (kind0, kind1) {
            (Some(k0), Some(k1)) => {
                let body0 = k0.encode(&GuestStubConfig::CLASSIFY_ONLY);
                let body1 = k1.encode(&real_cfg);
                if body0 != body1 {
                    assert!(
                        k0.needs_real_guest_addresses(),
                        "GuestStubKind variant for {library}!{name} produces \
                         different machine code with CLASSIFY_ONLY vs real config \
                         (k0={k0:?}, k1={k1:?}). \
                         Add this variant to `needs_real_guest_addresses()`.",
                    );
                }
            }
            (Some(_), None) => {
                panic!("{library}!{name}: classifies with CLASSIFY_ONLY but not with real cfg");
            }
            (None, Some(_)) => {
                panic!("{library}!{name}: classifies with real cfg but not with CLASSIFY_ONLY");
            }
            (None, None) => {
                panic!("{library}!{name}: no longer classifies as a guest stub; remove from test");
            }
        }
    }
}

/// An uncontended exclusive SRW lock is the guest's own compare-and-swap; every
/// other state goes to the alias of the entry the stub is planted over.
#[test]
fn srw_stubs_fall_back_to_their_own_entry() {
    use wie_winapi::port::{FakeVa, encode_unresolved};
    let cfg = GuestStubConfig::CLASSIFY_ONLY;
    let alias = FakeVa::UnresolvedAlias(7).encode();
    let body = |name: &str| {
        classify_guest_stub("KERNEL32.dll", name, &cfg)
            .expect("classifies")
            .at(encode_unresolved(7))
            .encode(&cfg)
    };
    let fallback = |code: &mut Vec<u8>| {
        code.extend_from_slice(&[0x48, 0xb8]);
        code.extend_from_slice(&alias.to_le_bytes());
        code.extend_from_slice(&[0xff, 0xe0]);
    };

    let mut acquire = vec![
        0x48, 0x85, 0xc9, 0x74, 18, // test rcx, rcx ; jz .host
        0x65, 0x8b, 0x14, 0x25, 0x48, 0, 0, 0, // mov edx, gs:[0x48]
        0x31, 0xc0, 0xf0, 0x48, 0x0f, 0xb1, 0x11, // xor eax, eax ; lock cmpxchg [rcx], rdx
        0x75, 1, 0xc3, // jne .host ; ret
    ];
    fallback(&mut acquire);
    assert_eq!(body("AcquireSRWLockExclusive"), acquire);

    let mut release = vec![
        0x48, 0x85, 0xc9, 0x74, 18, // test rcx, rcx ; jz .host
        0x65, 0x8b, 0x04, 0x25, 0x48, 0, 0, 0, // mov eax, gs:[0x48]
        0x31, 0xd2, 0xf0, 0x48, 0x0f, 0xb1, 0x11, // xor edx, edx ; lock cmpxchg [rcx], rdx
        0x75, 1, 0xc3, // jne .host ; ret
    ];
    fallback(&mut release);
    assert_eq!(body("ReleaseSRWLockExclusive"), release);

    let attempt = body("TryAcquireSRWLockExclusive");
    assert_eq!(attempt[20..28], [0x75, 6, 0xb8, 1, 0, 0, 0, 0xc3]);
}

/// Readers count themselves in and out in guest code; an owner or a waiter is
/// the host's business.
#[test]
fn shared_srw_stubs_count_readers() {
    use wie_cpu::CpuEngine as _;
    use wie_winapi::port::encode_unresolved;
    const CODE: u64 = 0x10_0000;
    const LOCK: u64 = 0x20_0000;
    const WAITED: u64 = 1 << 63;
    let run = |name: &str, word: u64| {
        let cfg = GuestStubConfig::CLASSIFY_ONLY;
        let body = classify_guest_stub("KERNEL32.dll", name, &cfg)
            .expect("classifies")
            .at(encode_unresolved(7))
            .encode(&cfg);
        let mut engine = wie_cpu::IcedCpu::open_x86_64();
        for at in [CODE, LOCK] {
            engine
                .mem_map(at, 0x1000, wie_cpu::RwxPerms::ALL)
                .expect("map");
        }
        let stop = CODE + 0x800;
        engine.mem_write(CODE, &body).expect("code");
        engine.mem_write(LOCK, &word.to_le_bytes()).expect("lock");
        engine
            .mem_write(LOCK + 0x800, &stop.to_le_bytes())
            .expect("return address");
        engine.write_rsp(LOCK + 0x800).expect("rsp");
        engine.write_rcx(LOCK).expect("rcx");
        let mut at = CODE;
        while (CODE..stop).contains(&at) {
            let _stop = engine.run_until_stop(at, stop, 0, 1, 0, 0);
            at = engine.read_rip().expect("rip");
        }
        let mut after = [0; 8];
        engine.mem_read(LOCK, &mut after).expect("lock");
        (at == stop).then_some(u64::from_le_bytes(after))
    };
    for (word, taken) in [
        (0, Some(3)),
        (3, Some(5)),
        (0x1000, None),
        (WAITED | 3, None),
    ] {
        assert_eq!(run("AcquireSRWLockShared", word), taken, "{word:#x}");
        assert_eq!(run("TryAcquireSRWLockShared", word), taken, "{word:#x}");
    }
    for (word, left) in [
        (3, Some(0)),
        (5, Some(3)),
        (0x1000, None),
        (WAITED | 3, None),
    ] {
        assert_eq!(run("ReleaseSRWLockShared", word), left, "{word:#x}");
    }
}
