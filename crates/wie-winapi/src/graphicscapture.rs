//! Handles `GRAPHICSCAPTURE.dll` — Windows.Graphics.Capture WinRT activation
//! server (Tier 2).
//!
//! Pure Rust (zero `unsafe`) implementation of `DllCanUnloadNow` and
//! `DllGetActivationFactory`, returning a guest WinRT `IActivationFactory` /
//! `IGraphicsCaptureSessionStatics` COM object that answers `IsSupported()`
//! cleanly.

use anyhow::Result;
use foldhash::HashMap;

use crate::fake_va::HostComIface;
use crate::guest_memory::{read_bytes, write_u8, write_u32, write_u64};
use crate::host_com::{IID_IUNKNOWN, alloc_host_com_object, parse_com_slot};
use crate::{HandlerContext, WinApiHandlerResult};

const S_OK: u64 = 0;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_OUTOFMEMORY: u64 = 0x8007_000E;

/// `IID_IInspectable` = `{AF86E2E0-B12D-4C6A-9C5A-D7AA65101E90}`.
const IID_IINSPECTABLE: [u8; 16] = [
    0xE0, 0xE2, 0x86, 0xAF, 0x2D, 0xB1, 0x6A, 0x4C, 0x9C, 0x5A, 0xD7, 0xAA, 0x65, 0x10, 0x1E, 0x90,
];

/// `IID_IActivationFactory` = `{00000035-0000-0000-C000-000000000046}`.
const IID_IACTIVATION_FACTORY: [u8; 16] = [
    0x35, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

/// `IID_IGraphicsCaptureSessionStatics` = `{2224A540-5974-49AA-B232-0882536F4CB5}`.
const IID_IGRAPHICS_CAPTURE_SESSION_STATICS: [u8; 16] = [
    0x40, 0xA5, 0x24, 0x22, 0x74, 0x59, 0xAA, 0x49, 0xB2, 0x32, 0x08, 0x82, 0x53, 0x6F, 0x4C, 0xB5,
];

/// Live activation-factory refcount table for `graphicscapture.dll`.
#[derive(Debug, Default)]
pub struct GraphicsCaptureState {
    refcounts: HashMap<u64, u32>,
}

impl GraphicsCaptureState {
    fn add_ref(&mut self, obj: u64) -> u32 {
        let rc = self.refcounts.entry(obj).or_insert(1);
        *rc = rc.saturating_add(1);
        *rc
    }

    fn release(&mut self, obj: u64) -> u32 {
        let Some(rc) = self.refcounts.get_mut(&obj) else {
            return 0;
        };
        *rc = rc.saturating_sub(1);
        let left = *rc;
        if left == 0 {
            self.refcounts.remove(&obj);
        }
        left
    }
}

crate::soft_dispatch::soft_exports! {
    ("dllcanunloadnow", handle_s_ok),
    ("dllgetactivationfactory", handle_dll_get_activation_factory),
}

/// Dispatch a `GRAPHICSCAPTURE.dll` export or WinRT COM vtable slot.
pub fn dispatch_graphicscapture(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    if let Some((prefix, slot)) = parse_com_slot(name)
        && prefix == "IGraphicsCaptureFactory"
    {
        return Ok(Some(dispatch_factory(ctx, slot)?));
    }
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

fn handle_s_ok(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(S_OK)
}

/// `HRESULT DllGetActivationFactory(HSTRING activatableClassId, IActivationFactory **factory)`
fn handle_dll_get_activation_factory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let pp_factory = ctx.engine.read_rdx()?;
    if pp_factory == 0 {
        return ctx.finish(E_POINTER);
    }
    let factory = alloc_host_com_object(
        &mut *ctx.engine,
        ctx.state,
        HostComIface::GraphicsCaptureFactory,
        8,
    )?;
    if factory == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    ctx.state.graphics_capture().refcounts.insert(factory, 1);
    write_u64(&mut *ctx.engine, pp_factory, factory)?;
    ctx.finish(S_OK)
}

/// `IActivationFactory` + `IGraphicsCaptureSessionStatics` (8 slots):
/// 0: QueryInterface, 1: AddRef, 2: Release,
/// 3: GetIids, 4: GetRuntimeClassName, 5: GetTrustLevel,
/// 6: ActivateInstance / IsSupported (slot 6 on both interfaces).
fn dispatch_factory(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    match slot {
        0 => {
            let riid_ptr = ctx.engine.read_rdx()?;
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            if riid_ptr != 0 {
                let mut iid = [0u8; 16];
                read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
                if iid == IID_IUNKNOWN
                    || iid == IID_IINSPECTABLE
                    || iid == IID_IACTIVATION_FACTORY
                    || iid == IID_IGRAPHICS_CAPTURE_SESSION_STATICS
                {
                    ctx.state.graphics_capture().add_ref(this);
                    write_u64(&mut *ctx.engine, ppv, this)?;
                    return ctx.finish(S_OK);
                }
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            ctx.finish(E_NOINTERFACE)
        }
        1 => {
            let rc = ctx.state.graphics_capture().add_ref(this);
            ctx.finish(u64::from(rc))
        }
        2 => {
            let rc = ctx.state.graphics_capture().release(this);
            ctx.finish(u64::from(rc))
        }
        // 3: GetIids(this, iidCount, iids)
        3 => {
            let count_ptr = ctx.engine.read_rdx()?;
            let iids_ptr = ctx.engine.read_r8()?;
            if count_ptr != 0 {
                write_u32(&mut *ctx.engine, count_ptr, 0)?;
            }
            if iids_ptr != 0 {
                write_u64(&mut *ctx.engine, iids_ptr, 0)?;
            }
            ctx.finish(S_OK)
        }
        // 4: GetRuntimeClassName(this, className)
        4 => {
            let out = ctx.engine.read_rdx()?;
            if out != 0 {
                write_u64(&mut *ctx.engine, out, 0)?;
            }
            ctx.finish(S_OK)
        }
        // 5: GetTrustLevel(this, trustLevel) -> BaseTrust (0)
        5 => {
            let out = ctx.engine.read_rdx()?;
            if out != 0 {
                write_u32(&mut *ctx.engine, out, 0)?;
            }
            ctx.finish(S_OK)
        }
        // 6: IGraphicsCaptureSessionStatics::IsSupported(this, boolean *result) -> FALSE (0)
        6 => {
            let out = ctx.engine.read_rdx()?;
            if out != 0 {
                write_u8(&mut *ctx.engine, out, 0)?;
            }
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}
