//! Handles `QCAP.dll` — DirectShow Capture Filters & `CaptureGraphBuilder2`
//! (Tier 2).
//!
//! Pure Rust (zero `unsafe`) implementation of the four COM DLL exports
//! (`DllCanUnloadNow`, `DllGetClassObject`, `DllRegisterServer`,
//! `DllUnregisterServer`) plus `IClassFactory` and `ICaptureGraphBuilder2`
//! guest COM objects.

use anyhow::Result;
use foldhash::HashMap;

use crate::fake_va::HostComIface;
use crate::guest_memory::{read_bytes, write_u64};
use crate::host_com::{IID_ICLASSFACTORY, IID_IUNKNOWN, alloc_host_com_object, parse_com_slot};
use crate::{HandlerContext, WinApiHandlerResult};

const S_OK: u64 = 0;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_OUTOFMEMORY: u64 = 0x8007_000E;
const E_INVALIDARG: u64 = 0x8007_0057;
const CLASS_E_CLASSNOTAVAILABLE: u64 = 0x8004_0111;

/// `CLSID_CaptureGraphBuilder2` = `{BF87B6E1-8C27-11D0-B3F0-00AA003761C5}`.
const CLSID_CAPTURE_GRAPH_BUILDER2: [u8; 16] = [
    0xE1, 0xB6, 0x87, 0xBF, 0x27, 0x8C, 0xD0, 0x11, 0xB3, 0xF0, 0x00, 0xAA, 0x00, 0x37, 0x61, 0xC5,
];

/// `CLSID_CaptureGraphBuilder` = `{BF87B6E0-8C27-11D0-B3F0-00AA003761C5}`.
const CLSID_CAPTURE_GRAPH_BUILDER: [u8; 16] = [
    0xE0, 0xB6, 0x87, 0xBF, 0x27, 0x8C, 0xD0, 0x11, 0xB3, 0xF0, 0x00, 0xAA, 0x00, 0x37, 0x61, 0xC5,
];

/// `IID_ICaptureGraphBuilder2` = `{93E5A4E0-2D50-11D2-ABFA-00A0C9C6E38D}`.
const IID_ICAPTURE_GRAPH_BUILDER2: [u8; 16] = [
    0xE0, 0xA4, 0xE5, 0x93, 0x50, 0x2D, 0xD2, 0x11, 0xAB, 0xFA, 0x00, 0xA0, 0xC9, 0xC6, 0xE3, 0x8D,
];

/// Live COM object table for `qcap.dll`.
#[derive(Debug, Default)]
pub struct QcapState {
    refcounts: HashMap<u64, u32>,
    filter_graphs: HashMap<u64, u64>,
}

impl QcapState {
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
            self.filter_graphs.remove(&obj);
        }
        left
    }
}

crate::soft_dispatch::soft_exports! {
    ("dllcanunloadnow", handle_s_ok),
    ("dllgetclassobject", handle_dll_get_class_object),
    ("dllregisterserver", handle_s_ok),
    ("dllunregisterserver", handle_s_ok),
}

/// Dispatch a `QCAP.dll` export or COM vtable slot.
pub fn dispatch_qcap(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    if let Some((prefix, slot)) = parse_com_slot(name) {
        let res = match prefix {
            "IQcapClassFactory" => dispatch_class_factory(ctx, slot)?,
            "ICaptureGraphBuilder2" => dispatch_capture_graph_builder(ctx, slot)?,
            _ => return Ok(None),
        };
        return Ok(Some(res));
    }
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

fn handle_s_ok(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(S_OK)
}

fn handle_dll_get_class_object(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let clsid_ptr = ctx.engine.read_rcx()?;
    let riid_ptr = ctx.engine.read_rdx()?;
    let ppv = ctx.engine.read_r8()?;
    if ppv == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, ppv, 0)?;
    if clsid_ptr == 0 || riid_ptr == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let mut clsid = [0u8; 16];
    let mut riid = [0u8; 16];
    read_bytes(&mut *ctx.engine, clsid_ptr, &mut clsid)?;
    read_bytes(&mut *ctx.engine, riid_ptr, &mut riid)?;
    if clsid != CLSID_CAPTURE_GRAPH_BUILDER2 && clsid != CLSID_CAPTURE_GRAPH_BUILDER {
        return ctx.finish(CLASS_E_CLASSNOTAVAILABLE);
    }
    if riid != IID_ICLASSFACTORY && riid != IID_IUNKNOWN {
        return ctx.finish(E_NOINTERFACE);
    }
    let factory = alloc_host_com_object(
        &mut *ctx.engine,
        ctx.state,
        HostComIface::QcapClassFactory,
        5,
    )?;
    if factory == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    ctx.state.qcap().refcounts.insert(factory, 1);
    write_u64(&mut *ctx.engine, ppv, factory)?;
    ctx.finish(S_OK)
}

fn dispatch_class_factory(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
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
                if iid == IID_IUNKNOWN || iid == IID_ICLASSFACTORY {
                    ctx.state.qcap().add_ref(this);
                    write_u64(&mut *ctx.engine, ppv, this)?;
                    return ctx.finish(S_OK);
                }
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            ctx.finish(E_NOINTERFACE)
        }
        1 => {
            let rc = ctx.state.qcap().add_ref(this);
            ctx.finish(u64::from(rc))
        }
        2 => {
            let rc = ctx.state.qcap().release(this);
            ctx.finish(u64::from(rc))
        }
        // 3: CreateInstance(this, pUnkOuter, riid, ppvObject)
        3 => {
            let riid_ptr = ctx.engine.read_r8()?;
            let ppv = ctx.engine.read_r9()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            if riid_ptr != 0 {
                let mut iid = [0u8; 16];
                read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
                if iid != IID_ICAPTURE_GRAPH_BUILDER2 && iid != IID_IUNKNOWN {
                    return ctx.finish(E_NOINTERFACE);
                }
            }
            let obj = alloc_host_com_object(
                &mut *ctx.engine,
                ctx.state,
                HostComIface::CaptureGraphBuilder2,
                13,
            )?;
            if obj == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.qcap().refcounts.insert(obj, 1);
            write_u64(&mut *ctx.engine, ppv, obj)?;
            ctx.finish(S_OK)
        }
        // 4: LockServer
        4 => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `ICaptureGraphBuilder2` (13 slots).
fn dispatch_capture_graph_builder(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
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
                if iid == IID_IUNKNOWN || iid == IID_ICAPTURE_GRAPH_BUILDER2 {
                    ctx.state.qcap().add_ref(this);
                    write_u64(&mut *ctx.engine, ppv, this)?;
                    return ctx.finish(S_OK);
                }
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            ctx.finish(E_NOINTERFACE)
        }
        1 => {
            let rc = ctx.state.qcap().add_ref(this);
            ctx.finish(u64::from(rc))
        }
        2 => {
            let rc = ctx.state.qcap().release(this);
            ctx.finish(u64::from(rc))
        }
        // 3: SetFiltergraph(this, pfg)
        3 => {
            let pfg = ctx.engine.read_rdx()?;
            ctx.state.qcap().filter_graphs.insert(this, pfg);
            ctx.finish(S_OK)
        }
        // 4: GetFiltergraph(this, ppfg)
        4 => {
            let ppfg = ctx.engine.read_rdx()?;
            if ppfg == 0 {
                return ctx.finish(E_POINTER);
            }
            let pfg = ctx
                .state
                .qcap()
                .filter_graphs
                .get(&this)
                .copied()
                .unwrap_or(0);
            write_u64(&mut *ctx.engine, ppfg, pfg)?;
            ctx.finish(S_OK)
        }
        // Remaining graph-building methods return honest E_NOTIMPL (no hardware capture device).
        _ => ctx.finish(E_NOTIMPL),
    }
}
