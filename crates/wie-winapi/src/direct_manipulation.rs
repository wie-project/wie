//! `directmanipulation.dll`: touchpad and touch gestures over a viewport.
//!
//! No gesture ever starts here. AppKit's scrolling reaches the guest as wheel
//! messages, so no pointer message exists that a program could hand to
//! `SetContact`. What is left is an object that accepts its configuration,
//! which gpui and Chromium insist on having.

use anyhow::Result;

use crate::fake_va::EXT_COM_DIRECT_MANIPULATION_BASE;
use crate::guest_memory::{read_bytes, write_u32, write_u64};
use crate::host_com::{
    IID_ICLASSFACTORY, IID_IUNKNOWN, alloc_ext_com_object, guid, parse_com_slot,
};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const S_OK: u64 = 0;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_OUTOFMEMORY: u64 = 0x8007_000E;
const CLASS_E_CLASSNOTAVAILABLE: u64 = 0x8004_0111;

const CLSID_MANAGER: [u8; 16] = guid(0x54E2_11B6, 0x3650, 0x4F75, 0x8334_FA35_9598_E1C5);

const IFACE_FACTORY: u16 = EXT_COM_DIRECT_MANIPULATION_BASE;
const IFACE_MANAGER: u16 = EXT_COM_DIRECT_MANIPULATION_BASE + 1;
const IFACE_UPDATE_MANAGER: u16 = EXT_COM_DIRECT_MANIPULATION_BASE + 2;
const IFACE_VIEWPORT: u16 = EXT_COM_DIRECT_MANIPULATION_BASE + 3;

/// `DIRECTMANIPULATION_READY`: enabled, with no contact.
const STATUS_READY: u32 = 5;
/// What `AddEventHandler` answers with; `RemoveEventHandler` takes any.
const HANDLER_COOKIE: u32 = 1;

/// The one interface each object has besides `IUnknown`, and its slot count.
fn interface(iface: u16) -> ([u8; 16], u8) {
    match iface {
        IFACE_FACTORY => (IID_ICLASSFACTORY, 5),
        IFACE_MANAGER => (guid(0xFBF5_D3B4, 0x70C7, 0x4163, 0x9322_5A6F_660D_6FBC), 10),
        IFACE_UPDATE_MANAGER => (guid(0xB0AE_62FD, 0xBE34, 0x46E7, 0x9CAA_D361_FACB_B9CC), 6),
        _ => (guid(0x28B8_5A3D, 0x60A0, 0x48BD, 0x9BA1_5CE8_D9EA_3A6D), 31),
    }
}

fn answers(ctx: &mut HandlerContext<'_>, iface: u16, iid: u64) -> Result<bool> {
    let mut bytes = [0; 16];
    if iid != 0 {
        read_bytes(ctx.engine, iid, &mut bytes)?;
    }
    Ok(bytes == IID_IUNKNOWN || bytes == interface(iface).0)
}

/// Store a new object of `iface` at `out`.
fn hand_out(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    iid: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(ctx.engine, out, 0)?;
    if !answers(ctx, iface, iid)? {
        return ctx.finish(E_NOINTERFACE);
    }
    let object = alloc_ext_com_object(ctx.engine, ctx.state, iface, interface(iface).1)?;
    write_u64(ctx.engine, out, object)?;
    ctx.finish(if object == 0 { E_OUTOFMEMORY } else { S_OK })
}

/// `DllGetClassObject` and the objects' methods; `Ok(None)` for other names.
pub(crate) fn dispatch(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    let this = ctx.engine.read_rcx()?;
    let second = ctx.engine.read_rdx()?;
    let third = ctx.engine.read_r8()?;
    if name.eq_ignore_ascii_case("DllGetClassObject") {
        let mut class = [0; 16];
        if this != 0 {
            read_bytes(ctx.engine, this, &mut class)?;
        }
        if class != CLSID_MANAGER {
            return ctx.finish(CLASS_E_CLASSNOTAVAILABLE).map(Some);
        }
        return hand_out(ctx, IFACE_FACTORY, second, third).map(Some);
    }
    let Some((prefix, slot)) = parse_com_slot(name) else {
        return Ok(None);
    };
    let Some(iface) = prefix
        .strip_prefix("IDirectManipulation_")
        .and_then(|hex| u16::from_str_radix(hex, 16).ok())
    else {
        return Ok(None);
    };
    let fourth = ctx.engine.read_r9()?;
    match (iface, slot) {
        // QueryInterface(this, iid, out)
        (_, 0) => {
            if third == 0 {
                return ctx.finish(E_POINTER).map(Some);
            }
            let known = answers(ctx, iface, second)?;
            write_u64(ctx.engine, third, if known { this } else { 0 })?;
            ctx.finish(if known { S_OK } else { E_NOINTERFACE })
        }
        // AddRef, Release.
        // shortcut: objects are never freed, a program makes three per window;
        // count references if one makes them in a loop.
        (_, 1 | 2) => ctx.finish(1),
        // IClassFactory::CreateInstance(this, outer, iid, out)
        (IFACE_FACTORY, 3) => hand_out(ctx, IFACE_MANAGER, third, fourth),
        // GetUpdateManager(this, iid, out)
        (IFACE_MANAGER, 7) => hand_out(ctx, IFACE_UPDATE_MANAGER, second, third),
        // CreateViewport(this, frameInfo, window, iid, out)
        (IFACE_MANAGER, 8) => {
            let out = arg(ctx.engine, 4)?;
            hand_out(ctx, IFACE_VIEWPORT, fourth, out)
        }
        // ProcessInput(this, message, handled): never a gesture.
        (IFACE_MANAGER, 6) => finish_u32(ctx, third, 0),
        // GetStatus(this, status)
        (IFACE_VIEWPORT, 8) => finish_u32(ctx, second, STATUS_READY),
        // AddEventHandler(this, window, handler, cookie)
        (IFACE_VIEWPORT, 25) => finish_u32(ctx, fourth, HANDLER_COOKIE),
        // Methods that answer with content, a tag or a rectangle:
        // CreateContent; RegisterWaitHandleCallback; GetTag, GetViewportRect,
        // GetPrimaryContent.
        (IFACE_MANAGER, 9) | (IFACE_UPDATE_MANAGER, 3) | (IFACE_VIEWPORT, 9 | 11 | 16) => {
            tracing::warn!(iface, slot, "Direct Manipulation method not implemented");
            ctx.finish(E_NOTIMPL)
        }
        // Everything else only configures gestures that never come.
        _ => ctx.finish(S_OK),
    }
    .map(Some)
}

fn finish_u32(ctx: &mut HandlerContext<'_>, out: u64, value: u32) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u32(ctx.engine, out, value)?;
    ctx.finish(S_OK)
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "a failed step is a failed test")]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use wie_cpu::CpuEngine;

    /// The class object leads to a manager, and asking it for something else
    /// fails instead of handing out the wrong vtable.
    #[test]
    fn the_class_factory_makes_a_manager() {
        const DATA: u64 = 0x1_0000;
        const OUT: u64 = DATA + 0x40;
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        engine
            .mem_write(0x2000, &0x2000_u64.to_le_bytes())
            .expect("seed the bump heap");
        let manager = interface(IFACE_MANAGER).0;
        for (at, bytes) in [
            (DATA, CLSID_MANAGER),
            (DATA + 0x10, IID_ICLASSFACTORY),
            (DATA + 0x20, manager),
        ] {
            engine.mem_write(at, &bytes).expect("write a GUID");
        }
        let mut call = |name: &str, args: [u64; 4]| {
            engine.write_rcx(args[0]).expect("rcx");
            engine.write_rdx(args[1]).expect("rdx");
            engine.write_r8(args[2]).expect("r8");
            engine.write_r9(args[3]).expect("r9");
            let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
            let result = dispatch(&mut ctx, name).expect("dispatch").expect("known");
            let made = crate::guest_memory::read_u64(ctx.engine, OUT).expect("read the object");
            (result.return_value, made)
        };
        let (code, factory) = call("DllGetClassObject", [DATA, DATA + 0x10, OUT, 0]);
        assert_eq!(code, S_OK);
        let create = "IDirectManipulation_0E00::Slot003";
        let (code, object) = call(create, [factory, 0, DATA + 0x20, OUT]);
        assert_eq!(code, S_OK);
        assert_ne!(object, factory);
        let (code, object) = call(create, [factory, 0, DATA + 0x10, OUT]);
        assert_eq!((code, object), (E_NOINTERFACE, 0));
    }
}
