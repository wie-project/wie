//! `IDirectInput8::EnumDevices` and `IDirectInputDevice8::EnumObjects` — the
//! device walk and the per-device object walk, both driven by the runtime's
//! full-iteration guest-callback bridge
//! ([`WinApiControlSignal::EnumerationCallbackRequested`]).
//!
//! # Why the enumeration bridge and not the WndProc bridge
//!
//! `DIDEVICEENUMCALLBACK` is `BOOL(LPCDIDEVICEINSTANCEA, LPVOID)` and
//! `DIDEVICEOBJECTINSTANCECALLBACK` is `BOOL(LPCDIDEVICEOBJECTINSTANCEA, LPVOID)`
//! — both put a **64-bit** `pvRef` in RDX. `GuestCallbackRequest`'s WndProc encoding puts a
//! 32-bit message in RDX, which would truncate the guest's context pointer.
//! The enumeration frame writer keeps RDX full-width, so this lane uses the
//! enumeration signal with the same argument packing the GDI font lane uses:
//! `window_handle` (RCX) = `lpddi`/`lpddoi`, `word_parameter` (RDX) = `pvRef`,
//! `light` (R8) = the caller's `dwFlags` for a trace. Carrying `pvRef` in
//! `word_parameter` and not in `long_parameter` is load-bearing: RDX is the
//! register both callbacks actually read their second argument from.
//!
//! # Why `gdi32::enumerate` hosts the router
//!
//! The runtime's continuation path names exactly one advance function
//! (`session::pump` → `gdi32::enumerate::advance_enumeration`). Rather than
//! teach the run loop about a second lane, `gdi32::enumerate` gained a
//! three-line router that offers the id to this module first. The layering
//! compromise is documented at the router.

use std::sync::Mutex;

use anyhow::{Context, Result};

use crate::guest_memory::{write_bytes as write_guest_bytes, write_u32 as write_guest_u32};
use crate::kernel32::low_u32;
use crate::win64_args::{ArgReg, arg, read_arg};
use crate::{
    GuestCallbackRequest, HandlerContext, OuterReturn, WinApiControlSignal, WinApiHandlerResult,
    WinApiState,
};

use super::device::write_device_instance;
use super::{DEVICES, DI_OK, DInputDeviceClass};

/// `DIENUM_STOP` (dinput.h:215) — the callback returned FALSE, stop
/// enumerating.
///
/// The runtime's generic continuation test is "the callback's return value is
/// non-zero", which coincides exactly with the documented contract: a guest
/// returns `DIENUM_CONTINUE` (1) to keep going and `DIENUM_STOP` (0) to stop.
/// A guest returning neither is outside the contract; the runtime's
/// non-zero test then continues, which is why the two constants are pinned by
/// a test rather than checked here (this function has no access to the
/// callback's return value — the runtime tests it before calling in).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const DIENUM_STOP: u32 = 0;
/// `DIENUM_CONTINUE` (dinput.h:216) — the callback returned TRUE, keep
/// enumerating. See [`DIENUM_STOP`].
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const DIENUM_CONTINUE: u32 = 1;

/// `sizeof(DIDEVICEINSTANCEA)` on Win64 (dinput.h:443-455).
const DEVICE_INSTANCE_SIZE: u32 = 580;

/// `sizeof(DIDEVICEOBJECTINSTANCEA)` on Win64 (dinput.h:511-531): `dwSize`,
/// `guidType`, `dwOfs`, `dwType`, `dwFlags`, `tszName[260]`, three force-feedback
/// words, `wUsagePage`, `wUsage`, `dwDimension`, `wExponent`, `wReportId`, with
/// the record padded to a multiple of 8.
const OBJECT_INSTANCE_SIZE: u32 = 320;

/// One object a device exposes to `EnumObjects`.
///
/// `offset` is the object's byte offset inside the standard `c_dfDI*` data
/// format, so a guest that enumerates objects and then reads `GetDeviceState`
/// finds each value where the enumeration said it would be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObjectDescriptor {
    /// `dwOfs` — byte offset in the device's data format.
    pub(crate) offset: u32,
    /// `guidType` — `GUID_XAxis`, `GUID_POV`, `GUID_Button`, …
    pub(crate) guid_type: [u8; 16],
    /// `dwType` — `DIDFT_*`, including the object's instance bits.
    pub(crate) object_type: u32,
    /// `dwFlags` — `DIDOI_*`.
    pub(crate) flags: u32,
    /// `tszName`, truncated to the record's 259 usable bytes.
    pub(crate) name: String,
    /// `wUsagePage` — HID usage page (`0x01` generic desktop, `0x07` keyboard,
    /// `0x09` button).
    pub(crate) usage_page: u16,
    /// `wUsage` — HID usage id within `usage_page`.
    pub(crate) usage: u16,
}

/// What one enumeration walks.
enum Items {
    /// `EnumDevices`: the class list, each reported as a `DIDEVICEINSTANCEA`.
    Devices(Vec<DInputDeviceClass>),
    /// `EnumObjects`: the class's object list, each reported as a
    /// `DIDEVICEOBJECTINSTANCEA`.
    Objects(Vec<ObjectDescriptor>),
}

impl Items {
    /// Number of items still to visit.
    fn len(&self) -> usize {
        match self {
            Self::Devices(devices) => devices.len(),
            Self::Objects(objects) => objects.len(),
        }
    }
}

/// One in-flight `EnumDevices`.
///
/// Owns the single `DIDEVICEINSTANCEA` the guest callback sees: the bridge is
/// one record per enumeration, rewritten in place between items, so the pointer
/// the guest received for item *n* is the same pointer it gets for item *n+1* —
/// which is what real DirectInput does, the record only being valid for the
/// duration of the callback.
struct EnumerationState {
    /// The items to visit, already filtered by the caller's `dwDevType`
    /// (`EnumDevices`) or `dwFlags` (`EnumObjects`).
    items: Items,
    /// Index of the item the *next* callback reports.
    index: usize,
    /// Guest address of the record the callback points at (`DIDEVICEINSTANCEA`
    /// or `DIDEVICEOBJECTINSTANCEA`, sized by [`EnumerationState::items`]).
    buffer_va: u64,
    /// The guest `DIDEVICEENUMCALLBACK`.
    callback_va: u64,
    /// The guest's `pvRef`, forwarded verbatim.
    context: u64,
    /// `dwFlags` the caller passed (`DIEDFL_*`).
    flags: u32,
}

/// Active enumerations keyed by the `enumeration_id` the signal carries. The
/// runtime advances the index on each non-zero callback return.
static ENUMERATIONS: Mutex<Vec<(u64, EnumerationState)>> = Mutex::new(Vec::new());
static NEXT_ENUM_ID: Mutex<u64> = Mutex::new(1);

/// Register a new enumeration and return its id.
fn register(state: EnumerationState) -> u64 {
    let id = {
        let mut next = NEXT_ENUM_ID
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = *next;
        *next = next.wrapping_add(1);
        id
    };
    ENUMERATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((id, state));
    id
}

/// `HRESULT EnumDevices(DWORD dwDevType, LPDIENUMDEVICESCALLBACK, LPVOID pvRef,
/// DWORD dwFlags)` — dinput.h:2410.
///
/// Win64: `rcx = this`, `rdx = dwDevType`, `r8 = lpCallback`, `r9 = pvRef`,
/// `[rsp+0x28] = dwFlags`.
///
/// A `dwDevType` filter that matches neither of WIE's two devices (a joystick
/// or gamepad class, say) completes **without ever calling back** and still
/// returns `DI_OK` — the same "no matching device" outcome real DirectInput
/// gives, and the honest one: a guest probing for a joystick is told there is
/// none, not handed silence.
pub(crate) fn dispatch_enumerate_device(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let dev_type = read_arg(engine, ArgReg::Rdx, "EnumDevices")?;
    let callback = read_arg(engine, ArgReg::R8, "EnumDevices")?;
    let context = read_arg(engine, ArgReg::R9, "EnumDevices")?;
    let flags = low_u32(arg(engine, 4)?, "EnumDevices dwFlags")
        .context("failed to read EnumDevices dwFlags")?;

    // A NULL callback is invalid per the Win32 contract; fail soft with
    // success rather than bridging into a null pointer.
    if callback == 0 {
        return ctx.finish(DI_OK);
    }

    let items: Vec<DInputDeviceClass> = DEVICES
        .into_iter()
        .filter(|class| class.matches_dev_type(dev_type))
        .collect();
    let Some(first) = items.first().copied() else {
        return ctx.finish(DI_OK);
    };

    let id = start(ctx, Items::Devices(items), callback, context, flags)?;
    let Some(id) = id else {
        return ctx.finish(DI_OK);
    };
    // Pre-fill the record for item 0 so the first callback sees a valid one.
    republish(ctx.engine, buffer_of(id), &Items::Devices(vec![first]))?;
    Err(WinApiControlSignal::EnumerationCallbackRequested {
        request: make_request(buffer_of(id), callback, context, flags),
        enumeration_id: id,
    }
    .into())
}

/// `HRESULT EnumObjects(LPDIENUMDEVICEOBJECTSCALLBACK, LPVOID pvRef, DWORD
/// dwFlags)` — dinput.h:2000.
///
/// Same bridge as [`dispatch_enumerate_device`], with a
/// `DIDEVICEOBJECTINSTANCEA` record per object. The caller has already applied
/// the `dwFlags` (`DIDFT_*`) filter, so this only owns the walk.
pub(crate) fn dispatch_enumerate_objects(
    ctx: &mut HandlerContext<'_>,
    objects: Vec<ObjectDescriptor>,
    callback: u64,
    context: u64,
) -> Result<WinApiHandlerResult> {
    if callback == 0 || objects.is_empty() {
        return ctx.finish(DI_OK);
    }
    let Some(first) = objects.first().cloned() else {
        return ctx.finish(DI_OK);
    };
    let id = start(ctx, Items::Objects(objects), callback, context, 0)?;
    let Some(id) = id else {
        return ctx.finish(DI_OK);
    };
    republish(ctx.engine, buffer_of(id), &Items::Objects(vec![first]))?;
    Err(WinApiControlSignal::EnumerationCallbackRequested {
        request: make_request(buffer_of(id), callback, context, 0),
        enumeration_id: id,
    }
    .into())
}

/// Allocate the record buffer, register the walk and return its id.
///
/// `None` means the guest heap refused the allocation; the caller then answers
/// `DI_OK` with no callback rather than pointing the guest at address zero.
fn start(
    ctx: &mut HandlerContext<'_>,
    items: Items,
    callback: u64,
    context: u64,
    flags: u32,
) -> Result<Option<u64>> {
    let size = match &items {
        Items::Devices(_) => DEVICE_INSTANCE_SIZE,
        Items::Objects(_) => OBJECT_INSTANCE_SIZE,
    };
    let engine = &mut *ctx.engine;
    let buffer_va = {
        let state = &mut *ctx.state;
        state
            .heap_state
            .heap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .alloc_coherent(engine, u64::from(size))
    };
    if buffer_va == 0 {
        return Ok(None);
    }
    // The record's `dwSize` is written up front because every consumer
    // (including WIE's own writers) reads it back to echo it.
    write_guest_u32(engine, buffer_va, size).context("failed to size the enumeration record")?;
    Ok(Some(register(EnumerationState {
        items,
        index: 0,
        buffer_va,
        callback_va: callback,
        context,
        flags,
    })))
}

/// The record buffer of a live enumeration.
///
/// The id was just returned by [`start`], so a miss here is a caller bug, not a
/// guest-visible condition: address zero makes the subsequent guest write fail
/// loudly instead of being silently dropped.
fn buffer_of(enumeration_id: u64) -> u64 {
    ENUMERATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(id, _)| *id == enumeration_id)
        .map_or(0, |(_, state)| state.buffer_va)
}

/// Write the record for the walk's single item into the guest buffer.
fn republish(engine: &mut dyn wie_cpu::CpuEngine, buffer_va: u64, items: &Items) -> Result<()> {
    match items {
        Items::Devices(devices) => match devices.first() {
            Some(class) => write_device_instance(engine, buffer_va, *class),
            None => Ok(()),
        },
        Items::Objects(objects) => match objects.first() {
            Some(object) => write_object_instance(engine, buffer_va, object),
            None => Ok(()),
        },
    }
}

/// Write one `DIDEVICEOBJECTINSTANCEA` (dinput.h:511-531) into the guest.
///
/// Laid out byte by byte instead of through a `#[repr(C)]` struct: only `dwSize`,
/// `guidType`, `dwOfs`, `dwType`, `dwFlags`, `tszName`, `wUsagePage` and
/// `wUsage` are ever non-zero, and a hand-built buffer keeps the Win64 padding
/// of the force-feedback block explicit.
fn write_object_instance(
    engine: &mut dyn wie_cpu::CpuEngine,
    buffer_va: u64,
    object: &ObjectDescriptor,
) -> Result<()> {
    let mut record = [0_u8; OBJECT_INSTANCE_SIZE as usize];
    let put_u32 = |record: &mut [u8; 320], offset: usize, value: u32| {
        record[offset..offset.saturating_add(4)].copy_from_slice(&value.to_le_bytes());
    };
    put_u32(&mut record, 0, OBJECT_INSTANCE_SIZE);
    record[4..20].copy_from_slice(&object.guid_type);
    put_u32(&mut record, 20, object.offset);
    put_u32(&mut record, 24, object.object_type);
    put_u32(&mut record, 28, object.flags);
    // `tszName[260]` at 32: the ANSI name, capped one byte short of the field so
    // a 260-byte name still leaves its terminator room.
    let name = object.name.as_bytes();
    let name_len = name.len().min(259);
    record[32..32 + name_len].copy_from_slice(&name[..name_len]);
    record[304..306].copy_from_slice(&object.usage_page.to_le_bytes());
    record[306..308].copy_from_slice(&object.usage.to_le_bytes());
    write_guest_bytes(engine, buffer_va, &record).context("failed to write DIDEVICEOBJECTINSTANCEA")
}

/// The `GuestCallbackRequest` for one enumeration callback invocation.
///
/// Argument packing for the enumeration frame writer: `window_handle` becomes
/// RCX, `word_parameter` becomes RDX, `message` becomes R8 (32-bit truncating)
/// and `long_parameter` becomes R9. Both `DIDEVICEENUMCALLBACK` and
/// `DIDEVICEOBJECTINSTANCECALLBACK` read `(record, pvRef)`, so `pvRef` has to be
/// in RDX: a 64-bit guest context pointer parked in R9 would reach the callback
/// with the wrong argument, and parking it in `message` would truncate it to 32
/// bits. R8 carries the caller's `dwFlags` so a trace can explain the walk.
fn make_request(buffer_va: u64, callback: u64, context: u64, flags: u32) -> GuestCallbackRequest {
    GuestCallbackRequest {
        callback_address: callback,
        window_handle: buffer_va,
        message: flags,
        word_parameter: context,
        long_parameter: u64::from(flags),
        unicode: false,
        // Both enumerations return DI_OK once the walk completes — never the
        // callback's BOOL, which only means "keep going / stop".
        outer_return: OuterReturn::Fixed(DI_OK),
    }
}

/// Advance a DirectInput enumeration to its next item.
///
/// Called by the runtime (via the `gdi32::enumerate` router) on each non-zero
/// callback return. Returns `Some(next_request)` to re-enter the callback, or
/// `None` when the enumeration is complete — at which point the state is
/// dropped, so a finished enumeration leaves nothing behind.
pub(crate) fn advance_enumeration(
    engine: &mut dyn wie_cpu::CpuEngine,
    _state: &mut WinApiState,
    enumeration_id: u64,
) -> Result<Option<GuestCallbackRequest>> {
    let mut enums = ENUMERATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((_, entry)) = enums.iter_mut().find(|(id, _)| *id == enumeration_id) else {
        return Ok(None);
    };

    let next_index = entry.index.saturating_add(1);
    let buffer_va = entry.buffer_va;
    let callback_va = entry.callback_va;
    let context = entry.context;
    let flags = entry.flags;
    if next_index >= entry.items.len() {
        // Enumeration complete: drop the state.
        let _ = entry;
        enums.retain(|(id, _)| *id != enumeration_id);
        return Ok(None);
    }
    entry.index = next_index;
    let next = match &entry.items {
        Items::Devices(devices) => devices
            .get(next_index)
            .map(|class| Items::Devices(vec![*class])),
        Items::Objects(objects) => objects
            .get(next_index)
            .map(|object| Items::Objects(vec![object.clone()])),
    };
    drop(enums);

    // Republish the record in place for the next item before re-entering, so
    // the callback the guest is about to run sees the *next* item.
    if let Some(next) = next.as_ref() {
        republish(engine, buffer_va, next)?;
    }
    Ok(Some(make_request(buffer_va, callback_va, context, flags)))
}
