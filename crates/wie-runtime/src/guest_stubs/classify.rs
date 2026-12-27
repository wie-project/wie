//! Library/export → [`GuestStubKind`] classification under Microsoft Learn.

use super::config::{
    CLOCK_TABLE_SLOT_FILETIME, CLOCK_TABLE_SLOT_QPC, CLOCK_TABLE_SLOT_QPC_FREQ,
    CLOCK_TABLE_SLOT_TICK, CLOCK_TABLE_SLOT_TICK64, CLOCK_TABLE_SLOT_TIME, COLOR_COUNT,
    FAKE_DESKTOP_WINDOW, FAKE_SYSCOLOR_BRUSH_BASE, GuestStubConfig, LANG_EN_US, METRICS_COUNT,
};
use super::kind::{FastPath, GuestStubKind};

/// The monotonic-clock stub: `GetTickCount`/`timeGetTime`/`GetTickCount64`.
///
/// Reads the hardware counter in guest code, so the guest's clock advances
/// without a host stop — see the comment at its call sites for why that
/// matters. `WIE_FIXED_CLOCK=1` keeps the frozen table reading at `slot`.
fn clock_ms_stub(cfg: &GuestStubConfig, slot: u64, wide: bool) -> GuestStubKind {
    let slot_va = cfg.clock_table_va.saturating_add(slot);
    if wie_winapi::port::clock_is_fixed() {
        return if wide {
            GuestStubKind::LoadZx64FromVa(slot_va)
        } else {
            GuestStubKind::LoadZx32FromVa(slot_va)
        };
    }
    GuestStubKind::ClockMsFromCounter {
        multiplier: wie_cpu::counter_scale(1000).0,
        wide,
    }
}

/// `fast` in the guest and the rest on the host; the fallback address is the
/// entry's own, so it is filled in at plant time.
const fn or_host(fast: FastPath) -> GuestStubKind {
    GuestStubKind::OrHost {
        fast,
        fallback_va: 0,
    }
}

/// Guest FLS table slot count (index 0..N-1 accelerated).
pub(super) const GUEST_FLS_SLOT_COUNT: u32 = 256;

/// Marker library for the KERNEL32/ntdll group, whose names match either
/// library (case-insensitively).
const NT_LIBRARY: &str = "<kernel-or-ntdll>";

/// Guest-stub payload builder: several kinds embed per-session guest VAs
/// (clock/metrics tables, command-line buffers), so the static table stores a
/// non-capturing constructor instead of a concrete [`GuestStubKind`].
type StubKindBuilder = fn(&GuestStubConfig) -> GuestStubKind;

/// Static library/export → [`GuestStubKind`] table, scanned first-match-wins
/// in table order.
///
/// Mirrors the original `eq_ignore_ascii_case` chain exactly: every name keeps
/// case-insensitive comparison, the library groups are exclusive (markers
/// above stand in for the predicate-based `is_ucrt_library` and the
/// KERNEL32-OR-ntdll guard), and the table order preserves the chain's
/// precedence.
static CLASSIFY_TABLE: &[(&str, &str, StubKindBuilder)] = &[
    // ── USER32 pure queries (fixed guest desktop environment) ──
    ("USER32.dll", "GetSystemMetrics", |cfg| {
        GuestStubKind::LoadU32FromTable {
            table_va: cfg.metrics_table_va,
            max_index: METRICS_COUNT as u32,
        }
    }),
    ("USER32.dll", "GetSysColor", |cfg| {
        GuestStubKind::LoadU32FromTable {
            table_va: cfg.colors_table_va,
            max_index: COLOR_COUNT as u32,
        }
    }),
    // Microsoft: returns a handle to the logical brush; we use a stable
    // fake HBRUSH space base+index (same as host user32 handler).
    ("USER32.dll", "GetSysColorBrush", |_| {
        GuestStubKind::SysColorBrush {
            base: FAKE_SYSCOLOR_BRUSH_BASE,
        }
    }),
    // Microsoft: handle to the desktop window — single fake desktop HWND.
    ("USER32.dll", "GetDesktopWindow", |_| {
        GuestStubKind::ReturnImm64(FAKE_DESKTOP_WINDOW)
    }),
    ("USER32.dll", "DialogBoxParamA", |cfg| {
        GuestStubKind::DialogBoxParam {
            create_dialog_va: cfg.create_dialog_param_a_va,
            get_message_va: cfg.get_message_a_va,
            is_dialog_message_va: cfg.is_dialog_message_a_va,
            dispatch_message_va: cfg.dispatch_message_a_va,
            dialog_result_va: cfg.dialog_result_va,
        }
    }),
    ("USER32.dll", "DialogBoxParamW", |cfg| {
        GuestStubKind::DialogBoxParam {
            create_dialog_va: cfg.create_dialog_param_w_va,
            get_message_va: cfg.get_message_a_va,
            is_dialog_message_va: cfg.is_dialog_message_a_va,
            dispatch_message_va: cfg.dispatch_message_a_va,
            dialog_result_va: cfg.dialog_result_va,
        }
    }),
    // Wine's common dialogs (ChooseColor/ChooseFont/GetOpenFileName) build
    // their template with FindResource/LoadResource/LockResource and hand the
    // locked POINTER to DialogBoxIndirectParamW: same five arguments, same
    // modal loop, only the create callee differs.
    ("USER32.dll", "DialogBoxIndirectParamW", |cfg| {
        GuestStubKind::DialogBoxParam {
            create_dialog_va: cfg.create_dialog_indirect_param_w_va,
            get_message_va: cfg.get_message_a_va,
            is_dialog_message_va: cfg.is_dialog_message_a_va,
            dispatch_message_va: cfg.dispatch_message_a_va,
            dialog_result_va: cfg.dialog_result_va,
        }
    }),
    ("USER32.dll", "CharUpperW", |_| {
        or_host(FastPath::CharCase { upper: true })
    }),
    ("USER32.dll", "CharLowerW", |_| {
        or_host(FastPath::CharCase { upper: false })
    }),
    // ── WINMM ──
    ("WINMM.dll", "timeGetTime", |cfg| {
        clock_ms_stub(cfg, CLOCK_TABLE_SLOT_TIME, false)
    }),
    // ── KERNEL32 / ntdll ──
    (NT_LIBRARY, "EncodePointer", |_| {
        GuestStubKind::IdentityRcxToRax
    }),
    (NT_LIBRARY, "DecodePointer", |_| {
        GuestStubKind::IdentityRcxToRax
    }),
    (NT_LIBRARY, "EnterCriticalSection", |_| {
        or_host(FastPath::CsEnter)
    }),
    (NT_LIBRARY, "RtlEnterCriticalSection", |_| {
        or_host(FastPath::CsEnter)
    }),
    (NT_LIBRARY, "TryEnterCriticalSection", |_| {
        or_host(FastPath::CsTryEnter)
    }),
    (NT_LIBRARY, "LeaveCriticalSection", |_| {
        or_host(FastPath::CsLeave)
    }),
    (NT_LIBRARY, "RtlLeaveCriticalSection", |_| {
        or_host(FastPath::CsLeave)
    }),
    (NT_LIBRARY, "InitOnceExecuteOnce", |_| {
        or_host(FastPath::InitOnceExecute)
    }),
    (NT_LIBRARY, "InitOnceBeginInitialize", |_| {
        or_host(FastPath::InitOnceBegin)
    }),
    // GetLastError/SetLastError plant GS-relative stubs: the GS base resolves
    // per engine, so every thread reads/writes ITS own TEB last-error slot.
    (NT_LIBRARY, "GetLastError", |_| GuestStubKind::LoadLastError),
    (NT_LIBRARY, "SetLastError", |_| {
        GuestStubKind::StoreLastError
    }),
    ("KERNEL32.dll", "TlsGetValue", |_| {
        GuestStubKind::TlsGetValue {
            fallback_va: wie_winapi::port::encode_alias(
                wie_winapi::port::WinApiId::Kernel32Tlsgetvalue,
            ),
        }
    }),
    ("KERNEL32.dll", "AcquireSRWLockExclusive", |_| {
        or_host(FastPath::SrwAcquire)
    }),
    ("KERNEL32.dll", "TryAcquireSRWLockExclusive", |_| {
        or_host(FastPath::SrwTryAcquire)
    }),
    ("KERNEL32.dll", "ReleaseSRWLockExclusive", |_| {
        or_host(FastPath::SrwRelease)
    }),
    ("KERNEL32.dll", "AcquireSRWLockShared", |_| {
        or_host(FastPath::SrwAcquireShared)
    }),
    ("KERNEL32.dll", "TryAcquireSRWLockShared", |_| {
        or_host(FastPath::SrwTryAcquireShared)
    }),
    ("KERNEL32.dll", "ReleaseSRWLockShared", |_| {
        or_host(FastPath::SrwReleaseShared)
    }),
    (NT_LIBRARY, "FlsGetValue", |_| GuestStubKind::FlsGetValue {
        max_slots: GUEST_FLS_SLOT_COUNT,
    }),
    (NT_LIBRARY, "FlsSetValue", |_| GuestStubKind::FlsSetValue {
        max_slots: GUEST_FLS_SLOT_COUNT,
    }),
    (NT_LIBRARY, "SetHandleCount", |_| GuestStubKind::VoidRet),
    // OutputDebugString* deliberately NOT stubbed: the guest's debug output
    // must reach the host trace (the kernel32 handler logs it), so a live run
    // shows WHY a guest failed — not just a bare exit code. A VoidRet stub
    // would swallow the message silently.
    // (NT_LIBRARY, "OutputDebugStringA", |_| GuestStubKind::VoidRet),
    // (NT_LIBRARY, "OutputDebugStringW", |_| GuestStubKind::VoidRet),
    // The monotonic clock APIs return `rdtsc` scaled to their own units, so the
    // value advances inside the guest with no host stop at all. The
    // host-refreshed table these used to read only moved at a leg boundary: a
    // guest polling `GetTickCount` in its frame limiter could not see time pass
    // until the leg ended, and each wait cost a whole preemption slice (DOOM
    // Retro: 6.5 fps at a 50 ms slice, 26 at 10 ms). A constant stub is still
    // deliberately NOT planted — a guest frame loop computing `dt = now - last`
    // would busy-wait on `dt == 0` forever (the frozen-clock trap).
    // `WIE_FIXED_CLOCK=1` keeps the frozen table, which is what pins that.
    (NT_LIBRARY, "GetTickCount", |cfg| {
        clock_ms_stub(cfg, CLOCK_TABLE_SLOT_TICK, false)
    }),
    (NT_LIBRARY, "GetTickCount64", |cfg| {
        clock_ms_stub(cfg, CLOCK_TABLE_SLOT_TICK64, true)
    }),
    (NT_LIBRARY, "GetSystemTimeAsFileTime", |cfg| {
        GuestStubKind::CopyU64FromVaToRcxPtr {
            slot_va: cfg.clock_table_va.saturating_add(CLOCK_TABLE_SLOT_FILETIME),
        }
    }),
    (NT_LIBRARY, "QueryPerformanceCounter", |cfg| {
        if wie_winapi::port::clock_is_fixed() {
            GuestStubKind::CopyU64FromVaToRcxPtrRetOne {
                slot_va: cfg.clock_table_va.saturating_add(CLOCK_TABLE_SLOT_QPC),
            }
        } else {
            GuestStubKind::ClockQpcFromCounter {
                multiplier: wie_cpu::counter_scale(wie_winapi::port::QPC_HZ).0,
            }
        }
    }),
    (NT_LIBRARY, "QueryPerformanceFrequency", |cfg| {
        GuestStubKind::CopyU64FromVaToRcxPtrRetOne {
            slot_va: cfg.clock_table_va.saturating_add(CLOCK_TABLE_SLOT_QPC_FREQ),
        }
    }),
    // The pid comes from the running process's own TEB, so a guest child's
    // `GetCurrentProcessId` answers with ITS pid rather than the root's.
    (NT_LIBRARY, "GetCurrentProcessId", |_| {
        GuestStubKind::LoadCurrentProcessId
    }),
    // The id comes from the running thread's own TEB, so workers report
    // themselves rather than the primary thread.
    (NT_LIBRARY, "GetCurrentThreadId", |_| {
        GuestStubKind::LoadCurrentThreadId
    }),
    (NT_LIBRARY, "IsDebuggerPresent", |_| {
        GuestStubKind::ReturnZero
    }),
    // Sleep is never planted: the host idle policy must see every call.
    (NT_LIBRARY, "GetACP", |_| GuestStubKind::ReturnImm32(1252)),
    (NT_LIBRARY, "GetOEMCP", |_| GuestStubKind::ReturnImm32(437)),
    // Microsoft Learn: LANGID en-US = 0x0409 for both when guest is fixed en-US.
    (NT_LIBRARY, "GetSystemDefaultLangID", |_| {
        GuestStubKind::ReturnImm32(LANG_EN_US)
    }),
    (NT_LIBRARY, "GetUserDefaultLangID", |_| {
        GuestStubKind::ReturnImm32(LANG_EN_US)
    }),
    // Microsoft: (HANDLE)(LONG_PTR)-1 process pseudohandle.
    (NT_LIBRARY, "GetCurrentProcess", |_| {
        GuestStubKind::ReturnImm64(u64::MAX)
    }),
    (NT_LIBRARY, "GetProcessHeap", |_| {
        GuestStubKind::ReturnImm64(crate::memory::PROCESS_HEAP_HANDLE)
    }),
    // Microsoft: returns pointer to the command-line string for the process.
    (NT_LIBRARY, "GetCommandLineA", |cfg| {
        GuestStubKind::ReturnImm64(cfg.command_line_a_va)
    }),
    (NT_LIBRARY, "GetCommandLineW", |cfg| {
        GuestStubKind::ReturnImm64(cfg.command_line_w_va)
    }),
];

/// Every library/export with an in-guest stub.
pub(crate) fn stubbed_exports() -> impl Iterator<Item = (&'static str, &'static str)> {
    CLASSIFY_TABLE.iter().flat_map(|&(library, name, _)| {
        let (first, second) = match library {
            NT_LIBRARY => ("KERNEL32.dll", Some("ntdll.dll")),
            _ => (library, None),
        };
        std::iter::once(first)
            .chain(second)
            .map(move |library| (library, name))
    })
}

/// Classify a library/export as an in-guest stub when safe under Microsoft Learn.
#[must_use]
pub(crate) fn classify_guest_stub(
    library: &str,
    name: &str,
    cfg: &GuestStubConfig,
) -> Option<GuestStubKind> {
    let is_nt =
        library.eq_ignore_ascii_case("KERNEL32.dll") || library.eq_ignore_ascii_case("ntdll.dll");

    for &(lib, export, builder) in CLASSIFY_TABLE {
        let lib_matches = match lib {
            NT_LIBRARY => is_nt,
            _ => library.eq_ignore_ascii_case(lib),
        };
        if lib_matches && name.eq_ignore_ascii_case(export) {
            return Some(builder(cfg));
        }
    }

    // Intentionally NOT stubbed (would damage apps if simplified):
    // - VirtualProtect: NULL lpflOldProtect must fail (Learn); real protect stays host-side
    // - VirtualQuery: must describe real VA regions (RegionTable)
    // - LocalAlloc/GlobalAlloc: LMEM_MOVEABLE / lock / size-0 discard semantics
    // - SetUnhandledExceptionFilter: must return previous filter for chaining

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every table entry must classify to its own builder's kind, and no
    /// `(library, name)` pair may appear twice — otherwise first-match-wins
    /// would depend on table order and drift silently.
    #[test]
    fn classify_table_is_consistent() {
        let cfg = GuestStubConfig::CLASSIFY_ONLY;
        let mut seen = std::collections::HashSet::new();
        for &(lib, name, builder) in CLASSIFY_TABLE {
            let key = (lib, name);
            assert!(
                seen.insert(key),
                "duplicate CLASSIFY_TABLE entry for {lib}!{name}"
            );
            let expected = builder(&cfg);
            // Marker libraries stand in for predicate-based groups, so
            // classify with a representative real library name.
            let classify_lib = match lib {
                NT_LIBRARY => "KERNEL32.dll",
                _ => lib,
            };
            assert_eq!(
                classify_guest_stub(classify_lib, name, &cfg),
                Some(expected),
                "{lib}!{name} must classify to its table kind"
            );
        }
    }

    /// Library groups stay exclusive: a name that only lives in one group
    /// must never classify under another (the original chain's early returns),
    /// the NT group covers both KERNEL32.dll and ntdll.dll, and name matching
    /// stays case-insensitive.
    #[test]
    fn classify_table_groups_are_exclusive() {
        let cfg = GuestStubConfig::CLASSIFY_ONLY;
        // A USER32 name never classifies under the NT group.
        assert!(classify_guest_stub("KERNEL32.dll", "GetSysColor", &cfg).is_none());
        // The NT group matches ntdll.dll too.
        assert_eq!(
            classify_guest_stub("ntdll.dll", "EncodePointer", &cfg),
            Some(GuestStubKind::IdentityRcxToRax)
        );
        // Case-insensitive library and name matching is preserved.
        assert_eq!(
            classify_guest_stub("kernel32.dll", "gettickcount", &cfg),
            classify_guest_stub("KERNEL32.dll", "GetTickCount", &cfg)
        );
    }
}
