//! Handles `DXCORE.dll` — DirectX Core GPU Adapter Enumeration (Tier 1).
//!
//! Pure Rust (zero `unsafe`) implementation of `DXCoreCreateAdapterFactory`
//! and the three DXCore COM interfaces: `IDXCoreAdapterFactory`,
//! `IDXCoreAdapterList`, and `IDXCoreAdapter`. Reports a single hardware
//! graphics/compute adapter (`"WIE Apple Silicon Metal Adapter"`).

use anyhow::Result;
use foldhash::HashMap;

use crate::fake_va::HostComIface;
use crate::guest_memory::{read_bytes, write_bytes, write_u8, write_u32, write_u64};
use crate::host_com::{IID_IUNKNOWN, alloc_host_com_object, parse_com_slot};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const S_OK: u64 = 0;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_OUTOFMEMORY: u64 = 0x8007_000E;
const E_INVALIDARG: u64 = 0x8007_0057;
const DXGI_ERROR_NOT_FOUND: u64 = 0x887A_0002;

/// `IID_IDXCoreAdapterFactory` = `{78EE5945-C36E-4B13-A669-005DD11C0F06}`.
const IID_IDXCORE_ADAPTER_FACTORY: [u8; 16] = [
    0x45, 0x59, 0xEE, 0x78, 0x6E, 0xC3, 0x13, 0x4B, 0xA6, 0x69, 0x00, 0x5D, 0xD1, 0x1C, 0x0F, 0x06,
];

/// `IID_IDXCoreAdapterList` = `{526C7776-40E9-459B-B711-F32AD76DFC28}`.
const IID_IDXCORE_ADAPTER_LIST: [u8; 16] = [
    0x76, 0x77, 0x6C, 0x52, 0xE9, 0x40, 0x9B, 0x45, 0xB7, 0x11, 0xF3, 0x2A, 0xD7, 0x6D, 0xFC, 0x28,
];

/// `IID_IDXCoreAdapter` = `{F0DB4C7F-FE5A-42A2-BD62-F2A6CF6FC83E}`.
const IID_IDXCORE_ADAPTER: [u8; 16] = [
    0x7F, 0x4C, 0xDB, 0xF0, 0x5A, 0xFE, 0xA2, 0x42, 0xBD, 0x62, 0xF2, 0xA6, 0xCF, 0x6F, 0xC8, 0x3E,
];

const ADAPTER_LUID_LOW: u32 = 0x0001_0001;
const ADAPTER_LUID_HIGH: i32 = 0;
const FALLBACK_ADAPTER_DESC: &str = "WIE Apple Silicon Metal Adapter";

/// Query live Metal adapter metadata via `safe-metal` (`crate::gpu::shared_gpu`)
/// on macOS, falling back to sensible defaults when headless or non-macOS.
fn metal_adapter_info() -> (String, u64, bool) {
    #[cfg(target_os = "macos")]
    if let Some(gpu) = crate::gpu::shared_gpu() {
        let dev = gpu.device();
        let name = format!("{} (WIE Metal)", dev.name());
        let mem = dev.max_buffer_length();
        let integrated = dev.has_unified_memory();
        return (name, mem, integrated);
    }
    (
        FALLBACK_ADAPTER_DESC.to_owned(),
        4 * 1024 * 1024 * 1024,
        true,
    )
}

/// COM object refcount table for `dxcore.dll`.
#[derive(Debug, Default)]
pub struct DxCoreState {
    refcounts: HashMap<u64, u32>,
    next_cookie: u32,
}

impl DxCoreState {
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
    ("dxcorecreateadapterfactory", handle_dxcore_create_adapter_factory),
}

/// Dispatch a `DXCORE.dll` export or COM vtable slot.
pub fn dispatch_dxcore(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    if let Some((prefix, slot)) = parse_com_slot(name) {
        let res = match prefix {
            "IDXCoreAdapterFactory" => dispatch_factory(ctx, slot)?,
            "IDXCoreAdapterList" => dispatch_list(ctx, slot)?,
            "IDXCoreAdapter" => dispatch_adapter(ctx, slot)?,
            _ => return Ok(None),
        };
        return Ok(Some(res));
    }
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

/// `HRESULT DXCoreCreateAdapterFactory(REFIID riid, void **ppvFactory)`
fn handle_dxcore_create_adapter_factory(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let riid_ptr = ctx.engine.read_rcx()?;
    let ppv = ctx.engine.read_rdx()?;
    if ppv == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, ppv, 0)?;
    if riid_ptr != 0 {
        let mut iid = [0u8; 16];
        read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
        if iid != IID_IDXCORE_ADAPTER_FACTORY && iid != IID_IUNKNOWN {
            return ctx.finish(E_NOINTERFACE);
        }
    }
    let factory = alloc_host_com_object(
        &mut *ctx.engine,
        ctx.state,
        HostComIface::DxCoreAdapterFactory,
        8,
    )?;
    if factory == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    ctx.state.dxcore().refcounts.insert(factory, 1);
    write_u64(&mut *ctx.engine, ppv, factory)?;
    ctx.finish(S_OK)
}

fn handle_dxcore_iunknown(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
    primary_iid: &[u8; 16],
) -> Result<Option<WinApiHandlerResult>> {
    match slot {
        0 => {
            let riid_ptr = ctx.engine.read_rdx()?;
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            if riid_ptr != 0 {
                let mut iid = [0u8; 16];
                read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
                if iid == IID_IUNKNOWN || iid == *primary_iid {
                    ctx.state.dxcore().add_ref(this);
                    write_u64(&mut *ctx.engine, ppv, this)?;
                    return Ok(Some(ctx.finish(S_OK)?));
                }
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            Ok(Some(ctx.finish(E_NOINTERFACE)?))
        }
        1 => {
            let rc = ctx.state.dxcore().add_ref(this);
            Ok(Some(ctx.finish(u64::from(rc))?))
        }
        2 => {
            let rc = ctx.state.dxcore().release(this);
            Ok(Some(ctx.finish(u64::from(rc))?))
        }
        _ => Ok(None),
    }
}

/// `IDXCoreAdapterFactory` (8 slots).
fn dispatch_factory(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(r) = handle_dxcore_iunknown(ctx, this, slot, &IID_IDXCORE_ADAPTER_FACTORY)? {
        return Ok(r);
    }
    match slot {
        // 3: CreateAdapterList(this, numAttributes, filterAttributes, riid, ppvAdapterList)
        3 => {
            let ppv = arg(&mut *ctx.engine, 4)?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            let list = alloc_host_com_object(
                &mut *ctx.engine,
                ctx.state,
                HostComIface::DxCoreAdapterList,
                9,
            )?;
            if list == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.dxcore().refcounts.insert(list, 1);
            write_u64(&mut *ctx.engine, ppv, list)?;
            ctx.finish(S_OK)
        }
        // 4: GetAdapterByLuid(this, adapterLUID, riid, ppvAdapter)
        4 => {
            let ppv = ctx.engine.read_r9()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            let adapter = alloc_host_com_object(
                &mut *ctx.engine,
                ctx.state,
                HostComIface::DxCoreAdapter,
                13,
            )?;
            if adapter == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.dxcore().refcounts.insert(adapter, 1);
            write_u64(&mut *ctx.engine, ppv, adapter)?;
            ctx.finish(S_OK)
        }
        // 5: IsNotificationTypeSupported -> true
        5 => ctx.finish(1),
        // 6: RegisterEventNotification(this, dxCoreObject, notificationType, callback, ctx, eventCookie)
        6 => {
            let cookie_out = arg(&mut *ctx.engine, 5)?;
            let c = ctx.state.dxcore().next_cookie.wrapping_add(1).max(1);
            ctx.state.dxcore().next_cookie = c;
            if cookie_out != 0 {
                write_u32(&mut *ctx.engine, cookie_out, c)?;
            }
            ctx.finish(S_OK)
        }
        // 7: UnregisterEventNotification
        7 => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IDXCoreAdapterList` (9 slots).
fn dispatch_list(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(r) = handle_dxcore_iunknown(ctx, this, slot, &IID_IDXCORE_ADAPTER_LIST)? {
        return Ok(r);
    }
    match slot {
        // 3: GetAdapter(this, index, riid, ppvAdapter)
        3 => {
            let index = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "GetAdapter")?;
            let ppv = ctx.engine.read_r9()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            if index != 0 {
                write_u64(&mut *ctx.engine, ppv, 0)?;
                return ctx.finish(DXGI_ERROR_NOT_FOUND);
            }
            let adapter = alloc_host_com_object(
                &mut *ctx.engine,
                ctx.state,
                HostComIface::DxCoreAdapter,
                13,
            )?;
            if adapter == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.dxcore().refcounts.insert(adapter, 1);
            write_u64(&mut *ctx.engine, ppv, adapter)?;
            ctx.finish(S_OK)
        }
        // 4: GetAdapterCount
        4 => ctx.finish(1),
        // 5: IsStale -> false
        5 => ctx.finish(0),
        // 6: GetFactory(this, riid, ppvFactory)
        6 => {
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            let factory = alloc_host_com_object(
                &mut *ctx.engine,
                ctx.state,
                HostComIface::DxCoreAdapterFactory,
                8,
            )?;
            if factory == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.dxcore().refcounts.insert(factory, 1);
            write_u64(&mut *ctx.engine, ppv, factory)?;
            ctx.finish(S_OK)
        }
        // 7: Sort -> S_OK
        7 => ctx.finish(S_OK),
        // 8: IsAdapterPreferenceSupported -> true
        8 => ctx.finish(1),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IDXCoreAdapter` (13 slots).
fn dispatch_adapter(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(r) = handle_dxcore_iunknown(ctx, this, slot, &IID_IDXCORE_ADAPTER)? {
        return Ok(r);
    }
    match slot {
        // 3: IsValid -> true
        3 => ctx.finish(1),
        // 4: IsAttributeSupported -> true
        4 => ctx.finish(1),
        // 5: IsPropertySupported(this, property)
        5 => {
            let prop = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "IsPropertySupported")?;
            ctx.finish(u64::from(prop <= 11))
        }
        // 6: GetProperty(this, property, bufferSize, propertyData)
        6 => {
            let prop = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "GetProperty")?;
            let buf_sz = ctx.engine.read_r8()? as usize;
            let data_ptr = ctx.engine.read_r9()?;
            if data_ptr == 0 {
                return ctx.finish(E_INVALIDARG);
            }
            match prop {
                0 => {
                    // InstanceLuid (8 bytes)
                    if buf_sz < 8 {
                        return ctx.finish(E_INVALIDARG);
                    }
                    write_u32(&mut *ctx.engine, data_ptr, ADAPTER_LUID_LOW)?;
                    write_u32(&mut *ctx.engine, data_ptr + 4, ADAPTER_LUID_HIGH as u32)?;
                }
                1 => {
                    // DriverVersion (u64)
                    if buf_sz < 8 {
                        return ctx.finish(E_INVALIDARG);
                    }
                    write_u64(&mut *ctx.engine, data_ptr, 0x0001_0000_0000_0001)?;
                }
                2 => {
                    // DriverDescription (UTF-8 / ASCII string from live Metal device)
                    let (mut desc, _, _) = metal_adapter_info();
                    desc.push('\0');
                    let bytes = desc.as_bytes();
                    if buf_sz < bytes.len() {
                        return ctx.finish(E_INVALIDARG);
                    }
                    write_bytes(&mut *ctx.engine, data_ptr, bytes)?;
                }
                3 => {
                    // HardwareID (16 bytes: vendorID, deviceID, subSysID, revision)
                    if buf_sz < 16 {
                        return ctx.finish(E_INVALIDARG);
                    }
                    write_u32(&mut *ctx.engine, data_ptr, 0x106B)?; // Apple vendor ID
                    write_u32(&mut *ctx.engine, data_ptr + 4, 0x0001)?;
                    write_u32(&mut *ctx.engine, data_ptr + 8, 0)?;
                    write_u32(&mut *ctx.engine, data_ptr + 12, 1)?;
                }
                5..=7 => {
                    // DedicatedAdapterMemory / DedicatedSystemMemory / SharedSystemMemory (u64)
                    if buf_sz < 8 {
                        return ctx.finish(E_INVALIDARG);
                    }
                    let (_, max_mem, _) = metal_adapter_info();
                    let mem: u64 = if prop == 5 { max_mem } else { max_mem / 2 };
                    write_u64(&mut *ctx.engine, data_ptr, mem)?;
                }
                8..=10 => {
                    // AcgCompatible / IsHardware / IsIntegrated (bool)
                    if buf_sz < 1 {
                        return ctx.finish(E_INVALIDARG);
                    }
                    let (_, _, integrated) = metal_adapter_info();
                    let flag = if prop == 10 { u8::from(integrated) } else { 1 };
                    write_u8(&mut *ctx.engine, data_ptr, flag)?;
                }
                _ => return ctx.finish(E_INVALIDARG),
            }
            ctx.finish(S_OK)
        }
        // 7: GetPropertySize(this, property, bufferSize)
        7 => {
            let prop = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "GetPropertySize")?;
            let out = ctx.engine.read_r8()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let sz: u64 = match prop {
                0 | 1 | 5 | 6 | 7 => 8,
                2 => (metal_adapter_info().0.len() + 1) as u64,
                3 => 16,
                8..=10 => 1,
                _ => return ctx.finish(E_INVALIDARG),
            };
            write_u64(&mut *ctx.engine, out, sz)?;
            ctx.finish(S_OK)
        }
        // 8: IsQueryStateSupported -> true
        8 => ctx.finish(1),
        // 9: QueryState -> S_OK (zero-fill output buffer)
        9 => {
            let out_sz = arg(&mut *ctx.engine, 4)? as usize;
            let out_ptr = arg(&mut *ctx.engine, 5)?;
            if out_ptr != 0 && out_sz > 0 {
                let zeros = vec![0u8; out_sz.min(256)];
                write_bytes(&mut *ctx.engine, out_ptr, &zeros)?;
            }
            ctx.finish(S_OK)
        }
        // 10: IsSetStateSupported -> false
        10 => ctx.finish(0),
        // 11: SetState -> E_NOTIMPL
        11 => ctx.finish(E_NOTIMPL),
        // 12: GetFactory
        12 => {
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            let factory = alloc_host_com_object(
                &mut *ctx.engine,
                ctx.state,
                HostComIface::DxCoreAdapterFactory,
                8,
            )?;
            if factory == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.dxcore().refcounts.insert(factory, 1);
            write_u64(&mut *ctx.engine, ppv, factory)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}
