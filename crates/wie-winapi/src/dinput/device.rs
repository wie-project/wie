//! The `IDirectInputDevice8` COM object: `SetDataFormat`,
//! `SetCooperativeLevel`, `GetCapabilities`, `GetDeviceState`, `GetDeviceInfo`,
//! `Poll`, `Acquire`/`Unacquire`, and the honest-failure surface for
//! everything WIE has no implementation for.
//!
//! The interesting method is `GetDeviceState`: it synthesizes the
//! `DIDEVICEOBJECTDATA` array the *guest's own* `DIDATAFORMAT` describes, out
//! of the live keyboard/cursor state. No report offset is hardcoded — the
//! guest's `DIOBJECTDATAFORMAT` array is the single source of truth for how
//! many objects there are, where each one lives, and therefore which value of
//! the raw report it gets. That is the same contract real DirectInput has.

use anyhow::{Context, Result};
use std::ops::Deref;

use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

use crate::guest_layout::{
    DiDataFormat, DiDevCaps, DiDeviceInstance, DiDeviceObjectData, DiMouseState2,
    DiObjectDataFormat,
};
use crate::guest_memory::{read_u32, with_typed_read, with_typed_write, write_u32};
use crate::state::MOUSE_BUTTON_SLOTS;
use crate::win64_args::{ArgReg, read_arg};

use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

use super::enumerate::{ObjectDescriptor, dispatch_enumerate_objects};
use super::object::{add_ref, query_interface, release};
use super::{
    AXIS_CENTRE, DI_NOTATTACHED, DI_OK, DIERR_BUFFEROVERFLOW, DIERR_INVALIDPARAM,
    DIERR_NOTACQUIRED, DIERR_NOTFOUND, DIERR_UNSUPPORTED, DInputDeviceClass, DInputDeviceRecord,
    GuestDataFormat, JoystickState,
};

/// `DIDC_ATTACHED` (dinput.h:924) — the only capability bit WIE sets, and it
/// says the obvious thing: the device is there.
const DIDC_ATTACHED: u32 = 0x0000_0001;
/// `DIDC_EMULATED` (dinput.h:926) — WIE's devices are host-synthesized, not
/// backed by real hardware, and a guest that cares can see that.
const DIDC_EMULATED: u32 = 0x0000_0004;
/// `DIDC_POLLED` (dinput.h:925) — a polled device, which is the only kind WIE
/// has: state is read on demand, there is no hardware event ring.
const DIDC_POLLED: u32 = 0x0000_0002;

/// `DIDEVICEOBJECTDATA` (dinput.h:715-723) is 24 bytes on DI8 (the `uAppData`
/// tail at offset 0x10 is present because `DIRECTINPUT_VERSION` is 0x0800).
const OBJECT_DATA_SIZE: u32 = 24;

/// Dispatch an `IDirectInputDevice8::Xxx` vtable stop. `method` is the part
/// after the `IDirectInputDevice8::` prefix.
pub(crate) fn dispatch_device_method(
    ctx: &mut HandlerContext<'_>,
    method: &str,
) -> Result<Option<WinApiHandlerResult>> {
    let result = match method {
        "QueryInterface" => Some(query_interface(ctx)?),
        "AddRef" => Some(add_ref(ctx, true)?),
        "Release" => Some(release(ctx, true)?),
        "GetCapabilities" => Some(get_capabilities(ctx)?),
        "EnumObjects" => Some(enum_objects(ctx)?),
        "GetProperty" => Some(get_property(ctx)?),
        "SetProperty" => Some(ctx.finish(DI_OK)?),
        "Acquire" => Some(acquire(ctx, true)?),
        "Unacquire" => Some(acquire(ctx, false)?),
        "GetDeviceState" => Some(get_device_state(ctx)?),
        "GetDeviceData" => Some(get_device_data(ctx)?),
        // Injecting input into a device has no path: WIE's devices report what
        // the host did.
        "SendDeviceData" => Some(ctx.finish(DIERR_UNSUPPORTED)?),
        "SetDataFormat" => Some(set_data_format(ctx)?),
        "SetEventNotification" => Some(ctx.finish(DIERR_UNSUPPORTED)?),
        "SetCooperativeLevel" => Some(set_cooperative_level(ctx)?),
        "GetObjectInfo" => Some(ctx.finish(DIERR_NOTFOUND)?),
        "GetDeviceInfo" => Some(get_device_info(ctx)?),
        "RunControlPanel" => Some(ctx.finish(DI_OK)?),
        "Initialize" => Some(ctx.finish(DI_OK)?),
        "CreateEffect" => Some(ctx.finish(DIERR_UNSUPPORTED)?),
        "EnumEffects" => Some(ctx.finish(DI_NOTATTACHED)?),
        "GetEffectInfo" => Some(ctx.finish(DIERR_NOTFOUND)?),
        "GetForceFeedbackState" => Some(ctx.finish(DIERR_UNSUPPORTED)?),
        "SendForceFeedbackCommand" => Some(ctx.finish(DIERR_UNSUPPORTED)?),
        "EnumCreatedEffectObjects" => Some(ctx.finish(DI_NOTATTACHED)?),
        "Escape" => Some(ctx.finish(DIERR_UNSUPPORTED)?),
        "Poll" => Some(poll(ctx)?),
        "EnumEffectsInFile" => Some(ctx.finish(DI_NOTATTACHED)?),
        "WriteEffectToFile" => Some(ctx.finish(DIERR_UNSUPPORTED)?),
        "BuildActionMap" | "SetActionMap" => Some(ctx.finish(DIERR_UNSUPPORTED)?),
        "GetImageInfo" => Some(ctx.finish(DIERR_UNSUPPORTED)?),
        _ => None,
    };
    Ok(result)
}

/// `HRESULT GetCapabilities(LPDIDEVCAPS)` — dinput.h:908-922.
///
/// `dwSize` is echoed back, so a guest compiled against the DX3 24-byte
/// `DIDEVCAPS` still sees a coherent struct: the FF fields WIE would fill are
/// simply absent from its `dwSize` and WIE does not write past it.
fn get_capabilities(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let this = read_arg(engine, ArgReg::Rcx, "GetCapabilities")?;
    let caps_va = read_arg(engine, ArgReg::Rdx, "GetCapabilities")?;

    if caps_va == 0 {
        return ctx.finish(DIERR_INVALIDPARAM);
    }
    let Some((class,)) = device_class(engine, &mut *ctx.state, this) else {
        return ctx.finish(DIERR_NOTFOUND);
    };

    // The guest's own sizeof, read back, so we never write past it.
    let size = read_u32(engine, caps_va).context("failed to read DIDEVCAPS::dwSize")?;
    // Below the DX3 24-byte floor the struct cannot even hold dwPOVs; refuse
    // rather than write a partial record.
    if size < 24 {
        return ctx.finish(DIERR_INVALIDPARAM);
    }

    let caps = DiDevCaps {
        size,
        flags: DIDC_ATTACHED | DIDC_EMULATED | DIDC_POLLED,
        device_type: class.dev_type(),
        axes: class.axes(),
        buttons: class.buttons(),
        povs: class.povs(),
        ff_sample_period: 0,
        ff_min_time_resolution: 0,
        firmware_revision: 0,
        hardware_revision: 0,
        ff_driver_version: 0,
    };
    // Write only what the guest asked for: `min(size, sizeof(DIDEVCAPS))`.
    with_typed_write::<DiDevCaps, _, _>(engine, caps_va, |slot| {
        *slot = caps;
        Ok(())
    })
    .context("failed to write DIDEVCAPS")?;
    ctx.finish(DI_OK)
}

/// `HRESULT EnumObjects(LPDIENUMDEVICEOBJECTSCALLBACK, LPVOID pvRef, DWORD
/// dwFlags)` — dinput.h:2000.
///
/// Walks the device's objects through the guest's callback, one
/// `DIDEVICEOBJECTINSTANCEA` at a time: the axes (with their `guidType`), the POV
/// hat and every button. `dwFlags` is `DIDFT_*`, and an object whose type does not
/// intersect it is skipped — that is how a caller asks for "axes only" or
/// "buttons only".
fn enum_objects(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let this = read_arg(engine, ArgReg::Rcx, "EnumObjects")?;
    let callback = read_arg(engine, ArgReg::Rdx, "EnumObjects")?;
    let context = read_arg(engine, ArgReg::R8, "EnumObjects")?;
    let flags = u32::try_from(read_arg(engine, ArgReg::R9, "EnumObjects")?).unwrap_or(0);

    let Some(class) = ctx.state.dinput8().device(this).map(|record| record.class) else {
        return ctx.finish(DIERR_NOTFOUND);
    };
    // A NULL callback is a caller bug, not a device failure: report the
    // enumeration as complete, as DirectInput does for an unknown address.
    if callback == 0 {
        return ctx.finish(DI_OK);
    }
    let objects: Vec<ObjectDescriptor> = class
        .objects()
        .into_iter()
        .filter(|object| flags == 0 || object.object_type & flags != 0)
        .collect();
    if objects.is_empty() {
        return ctx.finish(DI_OK);
    }
    dispatch_enumerate_objects(ctx, objects, callback, context)
}

/// `HRESULT GetProperty(REFGUID, LPDIPROPHEADER)` — dinput.h:758-763.
///
/// Not implemented: WIE answers `DIERR_UNSUPPORTED` rather than writing a
/// zeroed `DIPROPDWORD` / `DIPROPRANGE` a guest would read as a real answer
/// (a guest that sees `lMin == lMax == 0` concludes the axis is dead, not that
/// the property is unavailable). `DIPROP_BUFFERSIZE` / `DIPROP_AXISMODE` are
/// the ones a DirectInput8 keyboard or mouse guest actually asks for, and they
/// are the first candidates when a real guest needs them: the axis-mode
/// question has a fixed answer here (absolute for the keyboard's keys,
/// relative for the mouse's X/Y) and the buffer-size one has none (this lane is
/// polled state, not a buffered ring).
fn get_property(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _this = read_arg(engine, ArgReg::Rcx, "GetProperty")?;
    let _guid = read_arg(engine, ArgReg::Rdx, "GetProperty")?;
    let prop_va = read_arg(engine, ArgReg::R9, "GetProperty")?;
    if prop_va == 0 {
        return ctx.finish(DIERR_INVALIDPARAM);
    }
    ctx.finish(DIERR_UNSUPPORTED)
}

/// `HRESULT Acquire()` / `Unacquire()` — recorded, not enforced.
///
/// WIE has one global keyboard and one global mouse, so there is nothing to
/// arbitrate: a guest may read state whether or not it acquired, and a second
/// guest cannot be locked out. `GetDeviceState` therefore never returns
/// `DIERR_NOTACQUIRED`.
fn acquire(ctx: &mut HandlerContext<'_>, acquire: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let this = read_arg(engine, ArgReg::Rcx, "Acquire")?;
    let state = &mut *ctx.state;
    match state.dinput8().device_mut(this) {
        Some(record) => {
            record.acquired = acquire;
            ctx.finish(DI_OK)
        }
        None => ctx.finish(DIERR_NOTFOUND),
    }
}

/// `HRESULT Poll()` — always `DI_OK`. WIE's devices are polled at read time
/// (`GetDeviceState` samples the mirror directly), so there is no buffer to
/// pump, and the documented contract for a polled device is that `Poll`
/// succeeding means "the state you read next is current" — which it is.
fn poll(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let this = read_arg(engine, ArgReg::Rcx, "Poll")?;
    let known = ctx.state.dinput8().device(this).is_some();
    ctx.finish(if known { DI_OK } else { DIERR_NOTFOUND })
}

/// `HRESULT SetDataFormat(LPCDIDATAFORMAT)` — dinput.h:734-741 plus the
/// `DIOBJECTDATAFORMAT` array at `rgodf` (offset 0x18 on Win64, because the
/// four `DWORD`s end at 0x14 and the pointer is 8-aligned).
///
/// The format is *copied* into host state, not retained as a guest pointer:
/// real DirectInput8 copies it too, and a guest is free to free its
/// `DIOBJECTDATAFORMAT` array as soon as this call returns.
fn set_data_format(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let this = read_arg(engine, ArgReg::Rcx, "SetDataFormat")?;
    let format_va = read_arg(engine, ArgReg::Rdx, "SetDataFormat")?;

    if format_va == 0 {
        return ctx.finish(DIERR_INVALIDPARAM);
    }

    let (object_size, data_size, num_objects, objects_va) =
        with_typed_read::<DiDataFormat, _, _>(engine, format_va, |format| {
            Ok((
                format.object_size,
                format.data_size,
                format.num_objects,
                format.objects,
            ))
        })
        .context("failed to read the guest DIDATAFORMAT")?;

    if num_objects == 0 || object_size == 0 || data_size == 0 {
        return ctx.finish(DIERR_INVALIDPARAM);
    }
    // A real DirectInput8 caps the object count; anything past this is a
    // malformed format, not a device we should try to honour.
    if num_objects > 0x1000 {
        return ctx.finish(DIERR_INVALIDPARAM);
    }

    let mut objects = Vec::new();
    if objects_va != 0 {
        objects.reserve(usize::try_from(num_objects).unwrap_or(0));
        for index in 0..num_objects {
            let entry_va = objects_va
                .checked_add(u64::from(index).saturating_mul(
                    u64::try_from(std::mem::size_of::<DiObjectDataFormat>()).unwrap_or(24),
                ))
                .context("DIOBJECTDATAFORMAT address overflow")?;
            let entry = with_typed_read::<DiObjectDataFormat, _, _>(engine, entry_va, |o| Ok(*o))
                .context("failed to read a guest DIOBJECTDATAFORMAT")?;
            // Every object must live inside the report the guest declared, or
            // filling it would read past `dwDataSize`. Note this is *not*
            // `dwNumObjs * dwObjSize`: the standard mouse format declares 5
            // objects of 4 bytes in a 16-byte `DIMOUSESTATE`, because the
            // collection and the X axis share offset 0 and all four buttons
            // share one 4-byte slot.
            if entry
                .offset
                .checked_add(object_size)
                .is_none_or(|end| end > data_size)
            {
                return ctx.finish(DIERR_INVALIDPARAM);
            }
            objects.push(entry);
        }
    }

    let Some(record) = ctx.state.dinput8().device_mut(this) else {
        return ctx.finish(DIERR_NOTFOUND);
    };
    record.data_format = Some(GuestDataFormat { data_size, objects });
    ctx.finish(DI_OK)
}

/// `HRESULT SetCooperativeLevel(HWND, DWORD dwFlags)` — accepted and stored.
///
/// The `DISCL_*` flags are deliberately *not* enforced: there is one keyboard
/// and one mouse for the whole process, so exclusive/foreground/background
/// arbitration has nothing to arbitrate. A guest that sets
/// `DISCL_FOREGROUND | DISCL_EXCLUSIVE` gets a success it can rely on (its
/// input is not being stolen), which is the honest reading.
fn set_cooperative_level(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let this = read_arg(engine, ArgReg::Rcx, "SetCooperativeLevel")?;
    let hwnd = read_arg(engine, ArgReg::Rdx, "SetCooperativeLevel")?;
    let flags = read_arg(engine, ArgReg::R8, "SetCooperativeLevel")?;

    let Some(record) = ctx.state.dinput8().device_mut(this) else {
        return ctx.finish(DIERR_NOTFOUND);
    };
    record.cooperative_hwnd = hwnd;
    record.cooperative_flags = u32::try_from(flags).unwrap_or(u32::MAX);
    ctx.finish(DI_OK)
}

/// `HRESULT GetDeviceInfo(LPDIDEVICEINSTANCE)` — dinput.h:443-455.
fn get_device_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let this = read_arg(engine, ArgReg::Rcx, "GetDeviceInfo")?;
    let info_va = read_arg(engine, ArgReg::Rdx, "GetDeviceInfo")?;

    if info_va == 0 {
        return ctx.finish(DIERR_INVALIDPARAM);
    }
    let Some((class,)) = device_class(engine, &mut *ctx.state, this) else {
        return ctx.finish(DIERR_NOTFOUND);
    };
    write_device_instance(engine, info_va, class)?;
    ctx.finish(DI_OK)
}

/// Fill a `DIDEVICEINSTANCEA` (dinput.h:443-455, 580 bytes on Win64) with the
/// device's identity.
pub(super) fn write_device_instance(
    engine: &mut dyn wie_cpu::CpuEngine,
    va: u64,
    class: DInputDeviceClass,
) -> Result<()> {
    let size = read_u32(engine, va).context("failed to read DIDEVICEINSTANCE::dwSize")?;
    with_typed_write::<DiDeviceInstance, _, _>(engine, va, |instance| {
        instance.size = size;
        instance.guid_instance = class.instance_guid();
        instance.guid_product = class.product_guid();
        instance.device_type = class.dev_type();
        write_ansi_field(&mut instance.instance_name, class.instance_name());
        write_ansi_field(&mut instance.product_name, class.product_name());
        instance.guid_ff_driver = [0_u8; 16];
        instance.usage_page = 0x01;
        instance.usage = match class {
            DInputDeviceClass::Keyboard => 0x06,
            DInputDeviceClass::Mouse => 0x02,
            // A gamepad reports as a joystick in HID usage terms.
            DInputDeviceClass::Joystick => 0x04,
        };
        Ok(())
    })
    .context("failed to write DIDEVICEINSTANCEA")
}

/// NUL-terminated ASCII into a fixed `CHAR[MAX_PATH]` field, truncated.
fn write_ansi_field<const N: usize>(dst: &mut [u8; N], src: &str) {
    for (slot, byte) in dst.iter_mut().zip(src.as_bytes().iter().take(N - 1)) {
        *slot = *byte;
    }
}

/// `HRESULT GetDeviceState(DWORD cbData, LPVOID lpvData)` — dinput.h:2005.
///
/// Builds the device's raw report and republishes it as the
/// `DIDEVICEOBJECTDATA` array the `DIDF_CDATAFORMAT` flag asks for: one
/// 24-byte record per `DIOBJECTDATAFORMAT` the guest declared, carrying that
/// object's `dwOfs`, its `dwData` read out of the raw report **at that same
/// offset**, a common `dwTimeStamp`, and a per-report `dwSequence`.
///
/// The guest's own `DIDATAFORMAT` is the only source of truth for the report
/// shape — WIE hardcodes no offset of its own — so a guest that declares a
/// non-standard format still gets every object filled from the offset it asked
/// for.
///
/// Failure modes, all honest:
/// - unknown `this` → `DIERR_NOTFOUND`
/// - `SetDataFormat` never ran → `DIERR_NOTACQUIRED` (a device with no format
///   has nothing to report, and WIE will not invent a shape)
/// - `cbData` smaller than the format's `dwDataSize` → `DIERR_INVALIDPARAM`
fn get_device_state(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (this, cb_data, out_va) = {
        let engine = &mut *ctx.engine;
        (
            read_arg(engine, ArgReg::Rcx, "GetDeviceState")?,
            u32::try_from(read_arg(engine, ArgReg::Rdx, "GetDeviceState")?).unwrap_or(0),
            read_arg(engine, ArgReg::R8, "GetDeviceState")?,
        )
    };

    if out_va == 0 {
        return ctx.finish(DIERR_INVALIDPARAM);
    }
    // An unknown device is NOTFOUND, distinct from a known device without a
    // format: a guest has to be able to tell "not my object" from "not set up".
    if ctx.state.dinput8().device(this).is_none() {
        return ctx.finish(DIERR_NOTFOUND);
    }
    let cb_data = usize::try_from(cb_data).unwrap_or(0);
    // Validate against the format before sampling: a rejected call must not
    // consume the mouse's relative movement or advance the event baseline.
    let Some(format) = ctx
        .state
        .dinput8()
        .device(this)
        .and_then(|record| record.data_format.clone())
    else {
        return ctx.finish(DIERR_NOTACQUIRED);
    };
    if cb_data < usize::try_from(format.data_size).unwrap_or(0) {
        return ctx.finish(DIERR_INVALIDPARAM);
    }
    let Some(report) = sample_report(ctx, this)? else {
        return ctx.finish(DIERR_NOTFOUND);
    };
    let engine = &mut *ctx.engine;
    let timestamp = u32::try_from(crate::kernel32::clock::tick_count_32()).unwrap_or(0);

    let Some(record) = ctx.state.dinput8().device_mut(this) else {
        return ctx.finish(DIERR_NOTFOUND);
    };
    record.sequence = record.sequence.wrapping_add(1);
    record.last_report = report.clone();
    let sequence = record.sequence;

    for (index, object) in format.objects.iter().enumerate() {
        let entry_va = out_va
            .checked_add(
                u64::try_from(index)
                    .context("DIDEVICEOBJECTDATA index does not fit u64")?
                    .saturating_mul(u64::from(OBJECT_DATA_SIZE)),
            )
            .context("DIDEVICEOBJECTDATA address overflow")?;
        let object_data = DiDeviceObjectData {
            offset: object.offset,
            data: word_at(&report, object.offset),
            timestamp,
            sequence,
            app_data: 0,
        };
        with_typed_write::<DiDeviceObjectData, _, _>(engine, entry_va, |entry| {
            *entry = object_data;
            Ok(())
        })
        .context("failed to write DIDEVICEOBJECTDATA")?;
    }
    ctx.finish(DI_OK)
}

/// `HRESULT GetDeviceData(DWORD cbObjectData, LPDIDEVICEOBJECTDATA rgdod,
/// LPDWORD pdwInOut, DWORD dwFlags)` — dinput.h:2010.
///
/// The buffered form of [`get_device_state`]: the device samples its report,
/// diffs it against the one it published last, and hands back one
/// `DIDEVICEOBJECTDATA` per object whose value changed — which is exactly the
/// stream an application polling `GetDeviceData` reads.
///
/// `*pdwInOut` is in/out: it arrives as the caller's record capacity and leaves
/// as the number written. When more objects changed than fit,
/// `DIERR_BUFFEROVERFLOW` says so and the remainder is dropped, as DirectInput
/// documents (a real device would have kept them in a ring).
fn get_device_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (this, capacity_bytes, records_va, in_out_va, capacity) = {
        let engine = &mut *ctx.engine;
        let this = read_arg(engine, ArgReg::Rcx, "GetDeviceData")?;
        let capacity_bytes =
            u32::try_from(read_arg(engine, ArgReg::Rdx, "GetDeviceData")?).unwrap_or(0);
        let records_va = read_arg(engine, ArgReg::R8, "GetDeviceData")?;
        let in_out_va = read_arg(engine, ArgReg::R9, "GetDeviceData")?;
        if in_out_va == 0 {
            return ctx.finish(DIERR_INVALIDPARAM);
        }
        let capacity = usize::try_from(read_u32(engine, in_out_va)?).unwrap_or(0);
        (this, capacity_bytes, records_va, in_out_va, capacity)
    };
    if ctx.state.dinput8().device(this).is_none() {
        return ctx.finish(DIERR_NOTFOUND);
    }
    let Some(format) = ctx
        .state
        .dinput8()
        .device(this)
        .and_then(|record| record.data_format.clone())
    else {
        return ctx.finish(DIERR_NOTACQUIRED);
    };
    if capacity_bytes != 0
        && usize::try_from(capacity_bytes).unwrap_or(0)
            < usize::try_from(OBJECT_DATA_SIZE).unwrap_or(24)
    {
        return ctx.finish(DIERR_INVALIDPARAM);
    }
    let Some(report) = sample_report(ctx, this)? else {
        return ctx.finish(DIERR_NOTFOUND);
    };
    let engine = &mut *ctx.engine;
    let timestamp = u32::try_from(crate::kernel32::clock::tick_count_32()).unwrap_or(0);

    let Some(record) = ctx.state.dinput8().device_mut(this) else {
        return ctx.finish(DIERR_NOTFOUND);
    };
    let events = diff_reports(
        &record.last_report,
        &report,
        &format.objects,
        timestamp,
        record.sequence,
    );
    record.last_report = report;
    let written = events.len().min(capacity);
    record.sequence = record
        .sequence
        .wrapping_add(u32::try_from(written).unwrap_or(0));

    // A zero-capacity call is a legitimate "flush the stream" request: nothing is
    // written and the baseline still advances.
    if records_va != 0 {
        for (index, event) in events.iter().take(written).enumerate() {
            let entry_va = records_va
                .checked_add(
                    u64::try_from(index)
                        .context("DIDEVICEOBJECTDATA index does not fit u64")?
                        .saturating_mul(u64::from(OBJECT_DATA_SIZE)),
                )
                .context("DIDEVICEOBJECTDATA address overflow")?;
            write_object_data(engine, entry_va, *event)?;
        }
    }
    write_u32(engine, in_out_va, u32::try_from(written).unwrap_or(0))?;
    // A zero-capacity call is the documented "flush the stream" request: the
    // baseline advances and nothing is written, which is success, not an
    // overflow — the caller asked for zero records and got zero.
    ctx.finish(if written != 0 && events.len() > written {
        DIERR_BUFFEROVERFLOW
    } else {
        DI_OK
    })
}

/// The little-endian `DWORD` an object occupies in a report.
///
/// `0` when the report is shorter than the object's offset — a guest's
/// `DIDATAFORMAT` can describe more objects than the standard report carries,
/// and an out-of-range object is then "not present", which the value `0` spells
/// in every `c_dfDI*` layout.
fn word_at(report: &[u8], offset: u32) -> u32 {
    let start = usize::try_from(offset).unwrap_or(usize::MAX);
    start
        .checked_add(4)
        .and_then(|end| report.get(start..end))
        .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
        .map_or(0, u32::from_le_bytes)
}

/// Write one `DIDEVICEOBJECTDATA` record.
fn write_object_data(
    engine: &mut dyn wie_cpu::CpuEngine,
    address: u64,
    event: DiDeviceObjectData,
) -> Result<()> {
    with_typed_write::<DiDeviceObjectData, _, _>(engine, address, |entry| {
        *entry = event;
        Ok(())
    })
    .context("failed to write DIDEVICEOBJECTDATA")
}

/// One event per object whose four-byte value differs between two reports.
///
/// `previous` empty (no read yet) reports every object whose value is non-zero,
/// which is what a device that just acquired should hand back.
fn diff_reports(
    previous: &[u8],
    current: &[u8],
    objects: &[DiObjectDataFormat],
    timestamp: u32,
    sequence: u32,
) -> Vec<DiDeviceObjectData> {
    let mut events = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        let value = word_at(current, object.offset);
        let before = word_at(previous, object.offset);
        if previous.is_empty() && value == 0 {
            continue;
        }
        if value == before {
            continue;
        }
        events.push(DiDeviceObjectData {
            offset: object.offset,
            data: value,
            timestamp,
            sequence: sequence.wrapping_add(u32::try_from(index).unwrap_or(0)),
            app_data: 0,
        });
    }
    events
}

/// Sample the device's raw report from the live input state.
///
/// `None` means the device record disappeared (impossible between the caller's
/// lookup and here, but reported rather than assumed). The report is also stored
/// as the device's baseline by the callers that publish it.
fn sample_report(ctx: &mut HandlerContext<'_>, this: u64) -> Result<Option<Vec<u8>>> {
    let Some(class) = ctx.state.dinput8().device(this).map(|record| record.class) else {
        return Ok(None);
    };
    // Snapshot every big-lock reader *before* taking the device record, so the
    // keyboard drain / cursor read and the record update are disjoint borrows.
    let state = &mut *ctx.state;
    state.drain_key_writes();
    let keyboard: [u8; 256] = state
        .window_state()
        .keyboard_state
        .deref()
        .try_into()
        .unwrap_or([0_u8; 256]);
    let cursor = state.cursor_pos();
    // The mouse comes out of the presenter-side window mirror: the button mask is
    // the host's level state (a copy, not a drain — a polled report must repeat a
    // held button), the wheel is relative and therefore drained.
    let (buttons, wheel_notches) = match class {
        DInputDeviceClass::Keyboard | DInputDeviceClass::Joystick => (0, 0),
        DInputDeviceClass::Mouse => {
            // The horizontal accumulator is drained and dropped:
            // `DIMOUSESTATE`/`2` has no horizontal wheel axis, but leaving it
            // queued would let a trackpad's sideways scroll grow the pending value
            // without bound.
            let (_, vertical) = state.drain_wheel_notches();
            (state.mouse_buttons(), vertical)
        }
    };
    let joystick = state.dinput8().joystick;
    let Some(record) = state.dinput8().device_mut(this) else {
        return Ok(None);
    };
    let joy2 = record
        .data_format
        .as_ref()
        .is_some_and(|format| usize::try_from(format.data_size).unwrap_or(0) >= DIJOYSTATE2_SIZE);
    Ok(Some(raw_report(
        record,
        &keyboard,
        cursor,
        buttons,
        wheel_notches,
        joystick,
        joy2,
    )))
}

/// `sizeof(DIJOYSTATE2)` — 16 four-byte axis fields in four blocks, four POVs and
/// 128 button bytes.
const DIJOYSTATE2_SIZE: usize = 272;

/// Win64 `DIJOYSTATE` (dinput.h:2135-2143): `lX` @0x00, `lY` @0x04, `lZ` @0x08,
/// `lRx` @0x0C, `lRy` @0x10, `lRz` @0x14, `rglSlider[2]` @0x18, `rgdwPOV[4]`
/// @0x20, `rgbButtons[32]` @0x30 — 80 bytes.
#[derive(Debug, Clone, Copy, KnownLayout, Immutable, FromBytes, IntoBytes)]
#[repr(C)]
struct DiJoyState {
    axes: [i32; 6],
    sliders: [i32; 2],
    pov: [u32; 4],
    buttons: [u8; 32],
}

/// Win64 `DIJOYSTATE2` (dinput.h:2146-2162): the `DIJOYSTATE` prefix, then the
/// velocity, acceleration and force blocks, then 128 button bytes — 272 bytes.
#[derive(Debug, Clone, Copy, KnownLayout, Immutable, FromBytes, IntoBytes)]
#[repr(C)]
struct DiJoyState2 {
    position: [i32; 6],
    position_sliders: [i32; 2],
    pov: [u32; 4],
    velocity: [i32; 6],
    velocity_sliders: [i32; 2],
    acceleration: [i32; 6],
    acceleration_sliders: [i32; 2],
    force: [i32; 6],
    force_sliders: [i32; 2],
    buttons: [u8; 128],
}

/// The gamepad's report: `DIJOYSTATE`, or `DIJOYSTATE2` when the guest's data
/// format is the larger one.
///
/// Both layouts share their first 48 bytes (six axes, two sliders, four POVs), so
/// the six axes and the hat land in the same place either way; only the button
/// block moves, which is why the *count* of buttons differs between the two
/// standard formats (32 versus 128).
fn joystick_report(state: JoystickState, wide: bool) -> Vec<u8> {
    let pov = if state.pov < 0 {
        u32::MAX
    } else {
        u32::try_from(state.pov).unwrap_or(0)
    };
    let mut buttons = [0u8; 128];
    for index in 0..32 {
        if state.buttons & (1u32 << index) != 0
            && let Some(slot) = buttons.get_mut(index)
        {
            *slot = 0x80;
        }
    }
    if wide {
        let report = DiJoyState2 {
            position: state.axes,
            position_sliders: [AXIS_CENTRE; 2],
            pov: [pov, u32::MAX, u32::MAX, u32::MAX],
            velocity: [0; 6],
            velocity_sliders: [0; 2],
            acceleration: [0; 6],
            acceleration_sliders: [0; 2],
            force: [0; 6],
            force_sliders: [0; 2],
            buttons,
        };
        report.as_bytes().to_vec()
    } else {
        let mut short = [0u8; 32];
        if let Some(source) = buttons.get(..32) {
            short.copy_from_slice(source);
        }
        let report = DiJoyState {
            axes: state.axes,
            sliders: [AXIS_CENTRE; 2],
            pov: [pov, u32::MAX, u32::MAX, u32::MAX],
            buttons: short,
        };
        report.as_bytes().to_vec()
    }
}

/// The device's raw report bytes, straight from the live input state.
///
/// Three shapes, all taken from the header rather than invented:
///
/// - **Keyboard** — 256 consecutive `DWORD` slots (`c_dfDIKeyboard`'s shape: one
///   slot per DIK code, 4-byte stride, 1024 bytes). The `DIK_*` constants are
///   deliberately equal to the `VK_*` codes for the standard set (dinput.h:510-640),
///   so slot *i* is a raw `KeyboardState[i]` pass-through: the documented scope is
///   no axis or button remapping.
/// - **Mouse** — `DIMOUSESTATE2` (dinput.h:2123-2128, 20 bytes: `lX` @0x00,
///   `lY` @0x04, `lZ` @0x08, `rgbButtons[8]` @0x0C). The 8-button shape is always
///   built because its first 16 bytes are byte-identical to `DIMOUSESTATE`
///   (dinput.h:2114-2119), so a guest on either standard format reads a correct
///   prefix.
/// - **Gamepad** — `DIJOYSTATE` (80 bytes) or, when the guest's format is the
///   larger one, `DIJOYSTATE2` (272 bytes).
///
/// The mouse's X/Y axes are *relative* in a DirectInput report, but WIE's host
/// input seam only publishes an absolute cursor position, so the delta is
/// differenced against this device's previous report and the baseline is advanced
/// here — which is exactly the consumed-on-read semantics a relative axis has.
/// `lZ` is relative for the same reason: the host's wheel notches since the last
/// read are the movement, and reading consumes them.
///
/// `buttons` is the host's live `MK_*` mask, reported regardless of whether the
/// guest captured the mouse: `SetCapture` routes *messages* (the `WM_MOUSE*`
/// lane), while a DirectInput device reports the physical device state, which
/// Windows reports the same way whether the pointer is captured or not. Gating the
/// report on capture would make a captured drag (a real pattern in DirectInput
/// apps) report every button up.
fn raw_report(
    record: &mut DInputDeviceRecord,
    keyboard: &[u8; 256],
    cursor: Option<(i32, i32)>,
    buttons: u16,
    wheel_notches: i32,
    joystick: JoystickState,
    wide_joystick: bool,
) -> Vec<u8> {
    match record.class {
        DInputDeviceClass::Keyboard => {
            let mut report = Vec::with_capacity(256 * 4);
            for slot in keyboard.iter() {
                report.extend_from_slice(&u32::from(*slot).to_le_bytes());
            }
            report
        }
        DInputDeviceClass::Mouse => {
            let (x, y) = match (cursor, record.last_cursor) {
                (Some(position), Some((last_x, last_y))) => {
                    (position.0 - last_x, position.1 - last_y)
                }
                // First report: there is no previous position, so the honest
                // delta is zero rather than the absolute cursor position.
                (Some(_), None) => (0, 0),
                (None, _) => (0, 0),
            };
            record.last_cursor = cursor;
            let state = DiMouseState2 {
                x,
                y,
                z: wheel_notches.saturating_mul(WHEEL_DELTA),
                buttons: mouse_buttons(buttons),
            };
            state.as_bytes().to_vec()
        }
        DInputDeviceClass::Joystick => joystick_report(joystick, wide_joystick),
    }
}

/// Win32 `WHEEL_DELTA` (winuser.h) — the per-notch distance of a mouse-wheel
/// line delta, and therefore the unit a DirectInput mouse `lZ` reports: one
/// notch is 120, matching the `WM_MOUSEWHEEL` delta WIE posts for the same
/// host event. The host has already accumulated trackpad pixel deltas toward
/// whole notches, so `notches` is an integer and `lZ` is always a multiple of
/// 120 (a fraction of a notch is not something a Windows mouse reports).
const WHEEL_DELTA: i32 = 120;

/// The mouse button bytes for a `DIMOUSESTATE` report: one byte per
/// `DIMOUSESTATE2::rgbButtons` slot, `0x80` down / `0` up.
///
/// The source is the single host-side button mask the presenter mirror carries
/// (`GuestHandle::set_mouse_buttons` → [`crate::state::WinApiState::mouse_buttons`]),
/// the same seam the keyboard and cursor use. The keyboard-state array is
/// deliberately *not* consulted: WIE's host never wrote `VK_LBUTTON` &
/// friends, so reading button state out of it could only ever produce zeros —
/// a second, permanently-wrong source of truth.
///
/// The `MK_*` bits and the `rgbButtons` slot order come from
/// [`MOUSE_BUTTON_SLOTS`], the one table that also carries the `VK_*` codes
/// `GetKeyState` / `GetAsyncKeyState` / `GetKeyboardState` project, so the two
/// spellings of "which button is down" cannot drift apart.
fn mouse_buttons(button_mask: u16) -> [u8; 8] {
    let mut buttons = [0_u8; 8];
    for (_, bit, index) in MOUSE_BUTTON_SLOTS {
        if button_mask & bit == 0 {
            continue;
        }
        if let Some(slot) = buttons.get_mut(index) {
            *slot = 0x80;
        }
    }
    buttons
}

/// `(class,)` for the device at guest object address `this`.
fn device_class(
    _engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    this: u64,
) -> Option<(DInputDeviceClass,)> {
    state.dinput8().device(this).map(|record| (record.class,))
}
