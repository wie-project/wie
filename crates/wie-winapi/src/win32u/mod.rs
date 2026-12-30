//! `win32u.dll` — the NT user/GDI syscall surface, bridged onto the handlers
//! WIE already has.
//!
//! On Windows 10/11 `user32.dll` and `gdi32.dll` are thin wrappers: `GetMessageW`
//! marshals and calls `NtUserGetMessage`, `BitBlt` calls `NtGdiBitBlt`, and the
//! wheels live in `win32u`. WIE implements the *wrappers* as host handlers
//! ([`crate::user32`], [`crate::gdi32`]), which is the layer a guest app calls,
//! so this module has nothing of its own to add — every row here names the
//! handler that already implements the call and forwards to it.
//!
//! # Three ways to answer an export
//!
//! [`Route::User32`] / [`Route::Gdi32`] forward untouched: the win32u entry
//! point passes the same values in the same Win64 slots as the Win32 wrapper
//! over it, so no argument is read at all (`GetMessageW` is `NtUserGetMessage`
//! minus the wake mask it appends; `BitBlt` is `NtGdiBitBlt` minus the three
//! clip and escape words).
//!
//! [`Route::Adapter`] is for the entries whose ABIs genuinely disagree —
//! `NtGdiCreateDIBSection` puts the section and offset *before* the
//! `BITMAPINFO*`, `NtUserCreateWindowEx` takes the class and caption as
//! `UNICODE_STRING *`, `NtUserGetClassName` answers through one. Those read the
//! win32u layout, then [`set_args`] re-packs the Win32 layout into the same
//! registers and shadow space and lets the existing handler run. No window,
//! GDI, or text logic is reimplemented, which is the whole point of the module.
//!
//! Everything else in [`exports::EXPORTS`] lands on
//! [`exports::stub`](exports::stub), which traces the name and returns 0 or
//! `STATUS_NOT_IMPLEMENTED` per family.
//!
//! # Delegation goes through the dispatch tables
//!
//! [`forward`] resolves the target through the dense `WinApiId` table first and
//! the per-DLL soft dispatcher second — the same two paths `dispatch_winapi`
//! walks — so a name is either already implemented (and reached by its own
//! arm) or the bridge fails loudly instead of silently answering zero.

pub(crate) mod d3dkmt;
mod exports;
mod nt_gdi;
mod nt_user;

pub(crate) use exports::EXPORTS;
/// `DPI_AWARENESS_CONTEXT_SYSTEM_AWARE` — the one context WIE reports, shared
/// by the process-level `NtUser*` route and the user32 getters.
pub(crate) use nt_user::DPI_AWARENESS_CONTEXT_SYSTEM_AWARE;

use anyhow::{Context, Result, bail};

use crate::guest_memory::{checked_address, read_u32, read_u64, write_u64};
use crate::{HandlerContext, WinApiHandlerResult};

/// The `user32.dll` name [`forward`] resolves against.
const USER32: &str = "user32.dll";
/// The `gdi32.dll` name [`forward`] resolves against.
const GDI32: &str = "gdi32.dll";

/// Offset of Win64 argument 4 from `RSP` at handler entry: 0x20 of shadow space
/// plus the 8-byte return address.
///
/// The same value as `crate::win64_args` keeps private. It is repeated here
/// rather than published because the two have opposite jobs — that module only
/// reads a call's arguments, [`set_args`] rewrites them — and a shared constant
/// would suggest a shared operation.
const FIRST_STACK_ARG: u64 = 0x28;

/// Size of one spilled Win64 argument slot.
const STACK_ARG_SLOT: u64 = 8;

/// What answers one implemented `win32u` export.
pub(crate) enum Route {
    /// Forward untouched to this `user32.dll` export.
    User32(&'static str),
    /// Forward untouched to this `gdi32.dll` export.
    Gdi32(&'static str),
    /// Re-pack the arguments, then run this handler.
    Adapter(fn(&mut HandlerContext<'_>) -> Result<WinApiHandlerResult>),
}

/// Dispatch one `win32u.dll` export.
///
/// `Ok(None)` means this DLL does not serve the name at all, and is what
/// `dispatch_winapi` turns into the unsupported-API bail.
pub fn dispatch(ctx: &mut HandlerContext<'_>, name: &str) -> Result<Option<WinApiHandlerResult>> {
    let lower = name.to_ascii_lowercase();
    for table in [nt_user::DISPATCH, nt_gdi::DISPATCH, d3dkmt::DISPATCH] {
        let Some((_, route)) = table.iter().find(|(export, _)| *export == lower.as_str()) else {
            continue;
        };
        let result = match route {
            Route::User32(target) => forward(ctx, USER32, target)?,
            Route::Gdi32(target) => forward(ctx, GDI32, target)?,
            Route::Adapter(handler) => handler(ctx)?,
        };
        return Ok(Some(result));
    }
    if exports::is_export(&lower) {
        return Ok(Some(exports::stub(ctx, &lower)?));
    }
    Ok(None)
}

/// Run the `user32.dll` handler for `name`, as the dispatch table spells it.
pub(crate) fn forward_user32(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<WinApiHandlerResult> {
    forward(ctx, USER32, name)
}

/// Run the `gdi32.dll` handler for `name`, as the dispatch table spells it.
pub(crate) fn forward_gdi32(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<WinApiHandlerResult> {
    forward(ctx, GDI32, name)
}

/// Run the handler a `user32`/`gdi32` export resolves to.
///
/// Dense id first (that is where the hot APIs live), then the library's soft
/// dispatcher. A name neither path claims is a bug in the table above, not a
/// guest problem, so it fails with the name that went missing.
fn forward(ctx: &mut HandlerContext<'_>, library: &str, name: &str) -> Result<WinApiHandlerResult> {
    if let Some(id) = crate::resolve_winapi_id(library, name) {
        return crate::dispatch_table::dispatch_winapi_id(ctx, id);
    }
    let handled = if library == USER32 {
        crate::user32::dispatch_user32_extra(ctx, name)?
    } else {
        crate::gdi32::dispatch_gdi32_extra(ctx, name)?
    };
    match handled {
        Some(result) => Ok(result),
        None => bail!("win32u bridge target {library}!{name} has no handler"),
    }
}

/// Rewrite the current call's Win64 arguments.
///
/// The adapter rows read the win32u layout first, then overwrite the register
/// arguments and the spilled slots with the Win32 layout the delegated handler
/// reads. That is safe by construction: the slots belong to *this* call, the
/// win32u signature is never shorter than the Win32 one it adapts (so the
/// caller allocated at least the space written here), and the delegated handler
/// is the last thing that runs before `ctx.finish` pops the return address from
/// an `RSP` this function does not move.
pub(crate) fn set_args(ctx: &mut HandlerContext<'_>, args: &[u64]) -> Result<()> {
    let engine = &mut *ctx.engine;
    let mut spilled = args.iter().copied();
    if let Some(value) = spilled.next() {
        engine.write_rcx(value).context("failed to write RCX")?;
    }
    if let Some(value) = spilled.next() {
        engine.write_rdx(value).context("failed to write RDX")?;
    }
    if let Some(value) = spilled.next() {
        engine.write_r8(value).context("failed to write R8")?;
    }
    if let Some(value) = spilled.next() {
        engine.write_r9(value).context("failed to write R9")?;
    }
    if spilled.len() == 0 {
        return Ok(());
    }
    let stack_pointer = engine
        .read_rsp()
        .context("failed to read RSP for a stacked argument")?;
    for (index, value) in spilled.enumerate() {
        let slot = u64::try_from(index).context("argument index does not fit u64")?;
        let offset = FIRST_STACK_ARG
            .checked_add(slot.saturating_mul(STACK_ARG_SLOT))
            .context("stack argument offset overflow")?;
        write_u64(engine, stack_pointer.wrapping_add(offset), value)
            .context("failed to write a stacked argument")?;
    }
    Ok(())
}

/// The `Buffer` field of a guest `UNICODE_STRING *`.
///
/// `UNICODE_STRING` is `{ USHORT Length; USHORT MaximumLength; PWSTR Buffer; }`
/// on x64, so `Buffer` sits at offset 8. A null descriptor reads as a null
/// string, which is what every caller of these APIs means by it.
pub(crate) fn unicode_string_buffer(ctx: &mut HandlerContext<'_>, address: u64) -> Result<u64> {
    if address == 0 {
        return Ok(0);
    }
    let buffer_field = checked_address(address, 8, "UNICODE_STRING.Buffer");
    read_u64(&mut *ctx.engine, buffer_field).context("failed to read UNICODE_STRING::Buffer")
}

/// The `MaximumLength` field of a guest `UNICODE_STRING *` — the byte capacity
/// of the caller's buffer, at offset 2 of the descriptor.
pub(crate) fn unicode_string_maximum_length(
    ctx: &mut HandlerContext<'_>,
    address: u64,
) -> Result<u32> {
    let maximum = checked_address(address, 2, "UNICODE_STRING.MaximumLength");
    let raw = read_u32(&mut *ctx.engine, maximum)
        .context("failed to read UNICODE_STRING::MaximumLength")?;
    Ok(raw & 0xFFFF)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_state};
    use crate::win64_args::arg;
    use crate::{WinApiEnvironment, WinApiState};
    use wie_cpu::{CpuEngine, IcedCpu};

    /// A fresh engine + state pair, the shape `state::tests` builds.
    struct Fixture {
        engine: IcedCpu,
        state: WinApiState,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                engine: test_engine(),
                state: test_state(),
            }
        }

        /// Dispatch `name` with the four register arguments set.
        fn call(&mut self, name: &str, args: [u64; 4]) -> Option<WinApiHandlerResult> {
            self.engine.write_rcx(args[0]).ok();
            self.engine.write_rdx(args[1]).ok();
            self.engine.write_r8(args[2]).ok();
            self.engine.write_r9(args[3]).ok();
            dispatch(
                &mut HandlerContext::new(&mut self.engine, environment(), &mut self.state),
                name,
            )
            .expect("win32u handler")
        }
    }

    fn environment() -> WinApiEnvironment {
        WinApiEnvironment {
            image_base: 0,
            command_line_a_ptr: 0,
            command_line_w_ptr: 0,
            environment_strings_w_ptr: 0,
            module_file_name_a_ptr: 0,
            module_file_name_w_ptr: 0,
            process_heap_handle: 0,
        }
    }

    /// `NtUserGetSystemMetrics` must answer the same number its `user32`
    /// wrapper does — the bridge is only correct if it is invisible.
    #[test]
    fn nt_user_get_system_metrics_matches_user32() {
        let mut bridge = Fixture::new();
        let mut native = Fixture::new();
        let bridged = bridge.call("NtUserGetSystemMetrics", [0, 0, 0, 0]);
        let direct = crate::user32::handle_get_system_metrics(&mut HandlerContext::new(
            &mut native.engine,
            environment(),
            &mut native.state,
        ))
        .expect("user32 GetSystemMetrics");
        assert_eq!(
            bridged.map(|result| result.return_value),
            Some(direct.return_value)
        );
    }

    /// `NtGdiCreateCompatibleDC` allocates the same memory DC the `gdi32`
    /// export does, through the same allocator.
    #[test]
    fn nt_gdi_create_compatible_dc_allocates_a_dc() {
        let mut fixture = Fixture::new();
        let result = fixture
            .call("NtGdiCreateCompatibleDC", [0, 0, 0, 0])
            .expect("NtGdiCreateCompatibleDC is implemented");
        assert_ne!(result.return_value, 0, "a memory DC handle");
    }

    /// `NtGdiDdDDIEnumAdapters2` answers both phases of the real call: the
    /// count query (NULL array), then the fill, in the `D3DKMT_ENUMADAPTERS2`
    /// layout.
    #[test]
    fn nt_gdi_ddddi_enum_adapters2_reports_one_adapter() {
        const STRUCT_VA: u64 = 0x3000;
        const ADAPTERS_VA: u64 = 0x3100;
        let mut fixture = Fixture::new();
        // Phase one — `{ ULONG NumAdapters = 0; pAdapters = NULL; }` asks how
        // many adapters there are and is told one, without an entry written.
        write_u64(&mut fixture.engine, STRUCT_VA, 0).expect("NumAdapters");
        write_u64(&mut fixture.engine, STRUCT_VA + 8, 0).expect("pAdapters");
        let count = fixture
            .call("NtGdiDdDDIEnumAdapters2", [STRUCT_VA, 0, 0, 0])
            .expect("NtGdiDdDDIEnumAdapters2 is implemented");
        assert_eq!(count.return_value, 0, "STATUS_SUCCESS");
        assert_eq!(
            crate::guest_memory::read_u32(&mut fixture.engine, STRUCT_VA)
                .expect("read NumAdapters"),
            1
        );

        // Phase two — one slot offered, one `D3DKMT_ADAPTERINFO` written.
        write_u64(&mut fixture.engine, STRUCT_VA, 1).expect("NumAdapters");
        write_u64(&mut fixture.engine, STRUCT_VA + 8, ADAPTERS_VA).expect("pAdapters");
        let filled = fixture
            .call("NtGdiDdDDIEnumAdapters2", [STRUCT_VA, 0, 0, 0])
            .expect("NtGdiDdDDIEnumAdapters2 is implemented");
        assert_eq!(filled.return_value, 0, "STATUS_SUCCESS");
        assert_eq!(
            crate::guest_memory::read_u32(&mut fixture.engine, STRUCT_VA)
                .expect("read NumAdapters"),
            1
        );
        assert_eq!(
            crate::guest_memory::read_u32(&mut fixture.engine, ADAPTERS_VA).expect("read hAdapter"),
            1
        );
        assert_eq!(
            crate::guest_memory::read_u32(&mut fixture.engine, ADAPTERS_VA + 4)
                .expect("read LUID.LowPart"),
            0x0001_0001
        );
    }

    /// An unimplemented `NtUser*` export is advertised, and answers 0 rather
    /// than falling through to the unsupported-API stop.
    #[test]
    fn unimplemented_value_export_stubs_to_zero() {
        let mut fixture = Fixture::new();
        let result = fixture
            .call("NtUserYieldTask", [0, 0, 0, 0])
            .expect("advertised by the census");
        assert_eq!(result.return_value, 0);
    }

    /// A compositor export answers `STATUS_NOT_IMPLEMENTED`, the NTSTATUS its
    /// caller already checks for.
    #[test]
    fn unimplemented_compositor_export_reports_not_implemented() {
        let mut fixture = Fixture::new();
        let result = fixture
            .call("NtDCompositionCreateChannel", [0, 0, 0, 0])
            .expect("advertised by the census");
        assert_eq!(result.return_value, 0xC000_0002);
    }

    /// A name outside the surface is not this DLL's at all.
    #[test]
    fn unknown_export_is_not_claimed() {
        let mut fixture = Fixture::new();
        assert!(fixture.call("NtUserNotARealExport", [0, 0, 0, 0]).is_none());
        assert!(fixture.call("GetMessageW", [0, 0, 0, 0]).is_none());
    }

    /// Every routed name is advertised in the census, and every forwarding
    /// target is an export the library really implements — a typo in a table
    /// row would otherwise surface as a guest-side stop at runtime.
    #[test]
    fn every_route_is_advertised_and_targets_a_real_export() {
        for table in [nt_user::DISPATCH, nt_gdi::DISPATCH, d3dkmt::DISPATCH] {
            for (export, route) in table {
                assert!(
                    exports::is_export(export),
                    "win32u!{export} is routed but missing from EXPORTS"
                );
                match route {
                    Route::User32(target) => assert!(
                        crate::is_winapi_implemented(USER32, target),
                        "win32u!{export} forwards to an unimplemented {USER32}!{target}"
                    ),
                    Route::Gdi32(target) => assert!(
                        crate::is_winapi_implemented(GDI32, target),
                        "win32u!{export} forwards to an unimplemented {GDI32}!{target}"
                    ),
                    Route::Adapter(_) => {}
                }
            }
        }
    }

    /// `set_args` writes the four registers and spills the rest to the caller's
    /// home space, where [`arg`] reads them back.
    #[test]
    fn set_args_round_trips_through_the_win64_layout() {
        let mut fixture = Fixture::new();
        let mut ctx = HandlerContext::new(&mut fixture.engine, environment(), &mut fixture.state);
        let values = [1_u64, 2, 3, 4, 5, 6];
        set_args(&mut ctx, &values).expect("rewrite arguments");
        for (index, expected) in values.iter().enumerate() {
            assert_eq!(arg(&mut *ctx.engine, index).expect("read back"), *expected);
        }
    }
}
