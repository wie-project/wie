//! SEH hardware-fault dispatch test: an unhandled fault returns the emulation error.
//!
//! Plus the DLL half of the unwind tables: a guest DLL's own `.pdata` has to
//! reach the unwinder, or the frames it owns are unwound as leaves.
use super::*;

// ── SEH hardware fault dispatch ──────────────────────────────────

#[test]
fn test_dispatch_hardware_fault_unhandled_returns_error() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // No function tables registered → no handler found → should error.
    let result = crate::seh::dispatch_hardware_fault(
        &mut engine,
        &mut state,
        wie_cpu::exception_code::ACCESS_VIOLATION,
        0x0, // fault at address 0
    );
    assert!(
        result.is_err(),
        "unhandled hardware fault should return error"
    );
}

// ── Loaded DLL unwind tables ─────────────────────────────────────

/// The RVA of `_CxxThrowException`'s `RaiseException` call site in the pinned
/// `msvcrt.dll` — the frame 7-Zip's command-line errors throw from.
const MSVCRT_THROW_SITE_RVA: u64 = 0xc115;

/// Loading a guest DLL registers its `.pdata` table.
///
/// A C++ throw raised inside the CRT (`_CxxThrowException` in `msvcrt.dll`)
/// unwinds through the DLL's own frames before it can reach the guest's
/// `catch`. Without the DLL's table, `RtlLookupFunctionEntry` finds nothing,
/// the search pass treats the frame as a leaf, pops a stack slot that is not a
/// return address, and the whole chain is lost — the session stops with
/// `RaiseException: no handler found`.
#[test]
fn test_loaded_dll_registers_unwind_table() {
    let Some(path) = std::env::var_os("WIE_GUEST_DLLS")
        .map(std::path::PathBuf::from)
        .map(|dir| dir.join("msvcrt.dll"))
        .filter(|path| path.is_file())
    else {
        eprintln!("skipping: WIE_GUEST_DLLS holds no msvcrt.dll");
        return;
    };
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let module = dll_loader::load_dll(
        &mut engine,
        &mut state,
        &path,
        "C:\\windows\\system32\\msvcrt.dll",
        &mut |_, _, _| Ok(0x1000),
    )
    .expect("the pinned msvcrt.dll loads")
    .module;

    let throw_site = module.image_base + MSVCRT_THROW_SITE_RVA;
    let entry = crate::exception::lookup_function_entry(&state.kernel.sync, throw_site)
        .expect("the CRT's throw site resolves to a RUNTIME_FUNCTION");
    assert_eq!(entry.image_base, module.image_base);
    assert!(entry.entry.covers(throw_site, module.image_base));
}
