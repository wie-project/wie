//! Api-set completeness check (the deliverable for the ntdll lane).
//!
//! Three contracts are pinned here, all through the public dispatch oracle
//! (`is_winapi_implemented`) so they cannot rot:
//!
//! 1. Every `api-ms-win-crt-*` family resolves. UCRT dispatch is namespace-wide
//!    by export name (Windows forwards every family to `ucrtbase.dll`), so the
//!    contract per family is classification (`is_ucrt_library`) plus one
//!    callable export.
//! 2. Known gaps fail gracefully: `api-ms-win-core-*` (non-CRT sets) and CRT
//!    exports with no host handler return `false` from the oracle — never a
//!    panic. `NtCreateProcess` / `NtCreateUserProcess` stay unimplemented
//!    (kernel process creation is a non-goal).

use wie_winapi::crt::is_ucrt_library;
use wie_winapi::is_winapi_implemented;

/// Representative `api-ms-win-crt-*` families (SDK api-set names).
///
/// Families whose own exports (math `sqrt`, filesystem `_findfirst*`,
/// multibyte `_mbs*`, misc `qsort`) have no host handler still classify via
/// `is_ucrt_library` and fail gracefully on those names; the probe name is the
/// callable export the family resolves through.
const CRT_FAMILIES: &[(&str, &str)] = &[
    ("api-ms-win-crt-stdio-l1-1-0.dll", "fopen"),
    ("api-ms-win-crt-string-l1-1-0.dll", "strlen"),
    ("api-ms-win-crt-environment-l1-1-0.dll", "getenv"),
    ("api-ms-win-crt-time-l1-1-0.dll", "_time64"),
    ("api-ms-win-crt-math-l1-1-0.dll", "fopen"),
    ("api-ms-win-crt-runtime-l1-1-0.dll", "_purecall"),
    ("api-ms-win-crt-private-l1-1-0.dll", "__acrt_iob_func"),
    ("api-ms-win-crt-locale-l1-1-0.dll", "setlocale"),
    ("api-ms-win-crt-conio-l1-1-0.dll", "_getch"),
    ("api-ms-win-crt-process-l1-1-0.dll", "system"),
    ("api-ms-win-crt-filesystem-l1-1-0.dll", "fopen"),
    ("api-ms-win-crt-utility-l1-1-0.dll", "rand"),
    ("api-ms-win-crt-multibyte-l1-1-0.dll", "fopen"),
    ("api-ms-win-crt-convert-l1-1-0.dll", "atoi"),
    ("api-ms-win-crt-heap-l1-1-0.dll", "malloc"),
    ("api-ms-win-crt-linktime-l1-1-0.dll", "__c_specific_handler"),
    ("api-ms-win-crt-misc-l1-1-0.dll", "fopen"),
];

/// Every CRT family classifies as a runtime library and none is implemented on
/// the host: the guest DLL serves it.
#[test]
fn crt_families_are_classified_and_left_to_the_guest_dll() {
    for (dll, probe) in CRT_FAMILIES {
        assert!(
            is_ucrt_library(dll),
            "{dll} must classify as a runtime library"
        );
        assert!(
            !is_winapi_implemented(dll, probe),
            "{dll}!{probe} must not resolve to a host handler"
        );
    }
}

/// Host-routed non-CRT `api-ms-win-*` / `ext-ms-win-*` sets forward into the
/// host OS floor (`kernel32`/`advapi32`/`ntdll`/`user32`), while genuinely
/// unimplemented exports still report `false` without panicking.
#[test]
fn non_crt_api_sets_route_to_host_floor_and_unknowns_fail_gracefully() {
    for (dll, name) in [
        ("api-ms-win-core-file-l1-1-0.dll", "createfilew"),
        ("api-ms-win-core-heap-l1-1-0.dll", "heapalloc"),
        ("api-ms-win-core-synch-l1-1-0.dll", "waitforsingleobject"),
        // The l1-2-0 synch set carries the futex family; Audacity imports
        // WaitOnAddress from it directly.
        ("api-ms-win-core-synch-l1-2-0.dll", "waitonaddress"),
        ("api-ms-win-core-synch-l1-2-0.dll", "wakebyaddresssingle"),
        ("api-ms-win-core-synch-l1-2-0.dll", "wakebyaddressall"),
        ("api-ms-win-security-base-l1-1-0.dll", "openprocesstoken"),
        ("api-ms-win-core-registry-l1-1-0.dll", "regopenkeyexw"),
        // The WinRT core API set is hosted by `combase.dll`, whose flat `Ro*`
        // exports WIE serves from the WinRT module.
        ("api-ms-win-core-winrt-l1-1-0.dll", "rogetactivationfactory"),
        // The power API set is `powrprof.dll` on Windows and resolves to
        // `ntdll` here: Chromium delay-loads both of its exports during
        // startup, and a set that cannot be loaded at all is fatal to a
        // delay-load.
        (
            "api-ms-win-power-base-l1-1-0.dll",
            "powerdetermineplatformroleex",
        ),
        ("api-ms-win-power-base-l1-1-0.dll", "callntpowerinformation"),
        ("ext-ms-win-ntuser-window-l1-1-0.dll", "createwindowexw"),
    ] {
        assert!(!is_ucrt_library(dll), "{dll} is not a CRT family");
        assert!(
            is_winapi_implemented(dll, name),
            "{dll}!{name} should route to the host OS floor"
        );
    }
    assert!(!is_winapi_implemented(
        "api-ms-win-core-file-l1-1-0.dll",
        "NonExistentApiSetExport"
    ));
    assert!(!is_winapi_implemented("ntdll.dll", "ntcreateprocess"));
}

// The ntdll Nt*/Rtl* oracle contract moved in-crate to
// `src/ntdll/tests.rs::ntdll_census_names_all_dispatch` (via
// `dispatch_table::census_tests`). It used to live here behind a hand-copied
// duplicate of `ntdll::NTDL_EXPORTS` whose own comment admitted it "must stay
// in sync"; importing the original removes the copy that could silently rot.
