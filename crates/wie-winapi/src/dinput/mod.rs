//! DirectInput 8 compatibility shim (`dinput8.dll`) — keyboard + mouse only.
//!
//! WIE has no DirectInput driver stack, no HID layer, and no force-feedback
//! engine. What it does have is **three synthetic devices** — a keyboard, a mouse
//! and a gamepad — whose state comes from WIE's own input seams: the
//! presenter-side `WindowMirror` (cursor position, mouse buttons, wheel notches),
//! the 256-byte `KeyboardState` the USER32 readers use, and the per-session
//! [`JoystickState`] a host gamepad would drive. Reports, capabilities, object
//! enumeration and the buffered `GetDeviceData` stream all describe those three
//! devices honestly; force feedback, action maps and control panels remain honest
//! failures.
//!
//! # What is real
//!
//! - `DirectInput8Create` hands back a real guest `IDirectInput8` COM object
//!   whose 11-slot vtable points at WIE's stop VAs (the same wiring shape as
//!   [`crate::d3d9`]).
//! - `EnumDevices` enumerates exactly three devices — a keyboard, a mouse, then a
//!   gamepad —
//!   through the guest's `DIDEVICEENUMCALLBACK`, using the full-iteration
//!   continuation bridge, so the guest really is called twice.
//! - `CreateDevice` returns a real `IDirectInputDevice8` COM object for those
//!   three device GUIDs; any other GUID fails honestly.
//! - `GetDeviceState` synthesizes the `DIDEVICEOBJECTDATA` array the guest's
//!   own `SetDataFormat` `DIDATAFORMAT` describes, sourced from the live
//!   keyboard/mouse state.
//! - `GetCapabilities` / `GetDeviceInfo` / `GetDeviceStatus` / `FindDevice`
//!   report those three devices honestly.
//! - `GetDeviceData` is a real buffered stream: the device diffs the report it
//!   publishes now against the one it published last, and hands back one
//!   `DIDEVICEOBJECTDATA` record per changed object.
//! - `EnumObjects` walks the device's axes, buttons and POVs through the guest's
//!   `DIDEVICEOBJECTENUMCALLBACK`, one `DIDEVICEOBJECTINSTANCEA` at a time.
//! - `SetDataFormat`, `SetCooperativeLevel`, `Acquire`, `Unacquire`, `Poll`
//!   are accepted and stored. Cooperative-level *semantics* (exclusive,
//!   foreground/background, `DISCL_NOWINKEY`) are **not** enforced: WIE has one
//!   global keyboard/mouse and every guest sees all of it.
//!
//! # What is an honest failure, never silence
//!
//! - No flight/driving controls, wheels, or `DIDEVTYPE_HID` devices exist.
//!   `CreateDevice` for such a GUID returns `DIERR_INVALIDPARAM`;
//!   `GetDeviceStatus` returns `DI_NOTATTACHED` (`S_FALSE`); `EnumDevices` never
//!   lists them.
//! - No force feedback. `CreateEffect` returns `DIERR_UNSUPPORTED`
//!   (`E_NOTIMPL`), `EnumEffects` returns `DI_NOEFFECT` (`S_FALSE`).
//! - No action maps. `EnumDevicesBySemantics` returns `DI_NOTATTACHED`
//!   (`S_FALSE`).
//! - `SendDeviceData` (injecting input into a device) returns
//!   `DIERR_UNSUPPORTED`: WIE's devices report what the host did, and there is no
//!   path for a guest to synthesize input.
//! - `RunControlPanel` succeeds without showing anything — there is no control
//!   panel in WIE to show.
//!
//! # Known gaps in the "real" set
//!
//! - The `DIDF_CDATAFORMAT` mouse report is sourced from the presenter-side
//!   window mirror, the same lock-free seam the keyboard and cursor use
//!   ([`crate::present::window_mirror`]): `lX`/`lY` are genuine per-report
//!   deltas (see [`DInputDeviceRecord::last_cursor`]), `rgbButtons` is the host's
//!   live `MK_*` mask, and `lZ` is the wheel notches accumulated since the last
//!   read (120 per notch, matching the `WM_MOUSEWHEEL` delta for the same host
//!   event). Buttons are level state and re-report on every read; `lX`/`lY`/`lZ`
//!   are relative and consumed on read.
//! - Button state is reported whether or not the guest captured the mouse
//!   (`SetCapture` routes *messages*; a DirectInput device reports the physical
//!   device state, which Windows reports the same way either way).
//! - `GetKeyState`/`GetAsyncKeyState`/`GetKeyboardState` read the same mirror:
//!   their `VK_LBUTTON`..`VK_XBUTTON2` rows are projected from this module's
//!   `MK_*` mask at read time, so the two APIs report one physical button
//!   identically. See `MOUSE_BUTTON_SLOTS` and `crate::user32::input`.
//! - `dwAxes` for the mouse is 3: `lX`, `lY` and the wheel as `lZ`, matching
//!   WIE's own `c_dfDIMouse` and a real DirectInput wheel mouse.
//! - A horizontal wheel notch is drained and dropped: `DIMOUSESTATE`/`2` has no
//!   horizontal axis. `WM_MOUSEHWHEEL` and `RAWMOUSE`'s `usButtonFlags` still
//!   carry it.
//!
//! # Locking
//!
//! Every handler runs on a guest thread already holding the big `WinApiState`
//! mutex and reads input through that same lock
//! (`WinApiState::drain_key_writes` / `keyboard_state` / `cursor_pos`). No host
//! thread ever takes the big lock, and this module never calls a host
//! callback, so the guest-big-then-channel / host-channel-only ordering in
//! [`crate::present`] is preserved.

use anyhow::Result;

use crate::{HandlerContext, WinApiHandlerResult};

mod device;
mod enumerate;
mod object;

pub(crate) use enumerate::advance_enumeration;
pub(crate) use object::dispatch_object_method;

use object::direct_input8_create;

#[cfg(test)]
pub(crate) use enumerate::{DIENUM_CONTINUE, DIENUM_STOP};

// ── HRESULT / status codes (dinput.h) ─────────────────────────────────────

/// `DI_OK` = `S_OK` (dinput.h:156).
pub(crate) const DI_OK: u64 = 0;
/// `DI_NOTATTACHED` = `S_FALSE` (dinput.h:157) — the honest "no such device /
/// no effects / no action-mapped devices" answer.
pub(crate) const DI_NOTATTACHED: u64 = 1;
/// `DIERR_UNSUPPORTED` = `E_NOTIMPL` (dinput.h:184) = `0x80004001`.
pub(crate) const DIERR_UNSUPPORTED: u64 = 0x8000_4001;
/// `DIERR_NOINTERFACE` = `E_NOINTERFACE` (dinput.h:181) = `0x80004002`.
pub(crate) const DIERR_NOINTERFACE: u64 = 0x8000_4002;
/// `DIERR_INVALIDPARAM` = `E_INVALIDARG` (dinput.h:180) = `0x80070057`.
pub(crate) const DIERR_INVALIDPARAM: u64 = 0x8007_0057;
/// `DIERR_NOTACQUIRED` (dinput.h:195-196) =
/// `MAKE_HRESULT(1, FACILITY_WIN32, ERROR_INVALID_ACCESS /* 5 */)` =
/// `0x80070005`.
pub(crate) const DIERR_NOTACQUIRED: u64 = 0x8007_0005;
/// `DIERR_OLDDIRECTINPUTVERSION` (dinput.h:169-170) =
/// `MAKE_HRESULT(1, FACILITY_WIN32, ERROR_OLD_WIN_VERSION /* 129 */)` =
/// `0x80070081`.
pub(crate) const DIERR_OLDDIRECTINPUTVERSION: u64 = 0x8007_0081;
/// `DIERR_BUFFEROVERFLOW` (dinput.h:199) =
/// `MAKE_HRESULT(1, FACILITY_WIN32, ERROR_MORE_DATA /* 234 */)` =
/// `0x800700EA`.
pub(crate) const DIERR_BUFFEROVERFLOW: u64 = 0x8007_00EA;
/// `DI_NOTATTACHED` as a *failure* for a device class WIE does not have
/// (`DIERR_NOTFOUND`, dinput.h:176-177 =
/// `MAKE_HRESULT(1, FACILITY_WIN32, ERROR_FILE_NOT_FOUND /* 2 */)` =
/// `0x80070002`).
pub(crate) const DIERR_NOTFOUND: u64 = 0x8007_0002;

// ── Device identity (dinput.h) ───────────────────────────────────────────

/// `DI8DEVTYPE_KEYBOARD` (dinput.h:239).
const DI8DEVTYPE_KEYBOARD: u32 = 0x13;
/// `DIDEVTYPE_KEYBOARD` (dinput.h:227).
const DIDEVTYPE_KEYBOARD: u32 = 3;
/// `DI8DEVTYPE_MOUSE` (dinput.h:238).
const DI8DEVTYPE_MOUSE: u32 = 0x12;
/// `DIDEVTYPE_MOUSE` (dinput.h:226).
const DIDEVTYPE_MOUSE: u32 = 2;

/// `dwDevType` for the synthetic keyboard:
/// `(DI8DEVTYPE_KEYBOARD << 8) | DIDEVTYPE_KEYBOARD` = `0x00001303`.
pub(crate) const DI_DEVTYPE_KEYBOARD: u32 = (DI8DEVTYPE_KEYBOARD << 8) | DIDEVTYPE_KEYBOARD;
/// `dwDevType` for the synthetic mouse:
/// `(DI8DEVTYPE_MOUSE << 8) | DIDEVTYPE_MOUSE` = `0x00001202`.
pub(crate) const DI_DEVTYPE_MOUSE: u32 = (DI8DEVTYPE_MOUSE << 8) | DIDEVTYPE_MOUSE;

/// `DI8DEVTYPE_GAMEPAD` (dinput.h:241) — the gamepad WIE publishes.
const DI8DEVTYPE_GAMEPAD: u32 = 0x15;
/// `DI8DEVTYPE_JOYSTICK` (dinput.h:240) — the legacy spelling of the same class.
const DI8DEVTYPE_JOYSTICK: u32 = 0x14;
/// `DIDEVTYPE_JOYSTICK` (dinput.h:228) — the low-byte type of a game controller.
const DIDEVTYPE_JOYSTICK: u32 = 4;
/// `DI8DEVCLASS_GAMECTRL` (dinput.h:234) — the class a gamepad belongs to.
pub(crate) const DI8DEVCLASS_GAMECTRL: u32 = 4;

/// The DirectInput 8 version `DirectInput8Create` requires (`0x0800`, the
/// header's own `DIRECTINPUT_VERSION` default, dinput.h:28).
pub(crate) const DIRECTINPUT_VERSION_8: u64 = 0x0800;

/// Guest allocation size for one `IDirectInput8` / `IDirectInputDevice8`
/// vtable + object pair. Comfortably above the 32-slot device vtable
/// (32 * 8 = 256 bytes) plus the object pointer.
const DINPUT_VTABLE_ALLOCATION_SIZE: u64 = 0x200;

/// Offset of the COM object after its vtable. Only needs to clear the vtable
/// with room to spare.
const DINPUT_OBJECT_OFFSET: u64 = 0x100;

/// The three devices WIE exposes, in `EnumDevices` order.
pub(crate) const DEVICES: [DInputDeviceClass; 3] = [
    DInputDeviceClass::Keyboard,
    DInputDeviceClass::Mouse,
    DInputDeviceClass::Joystick,
];

/// The device classes WIE implements. Each is one synthetic device; nothing else
/// exists (no flight controls, wheels, or HID collections).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DInputDeviceClass {
    /// One keyboard: 256 key slots, no axes, 256 pseudo-buttons.
    Keyboard,
    /// One mouse: 2 relative axes (X, Y), 4 buttons, no POV, and the wheel
    /// (`lZ`, a third relative axis in the data format).
    Mouse,
    /// One gamepad: six absolute axes (X, Y, Z, Rx, Ry, Rz), one POV hat and 32
    /// buttons, the shape `c_dfDIJoystick`/`c_dfDIJoystick2` describe.
    Joystick,
}

impl DInputDeviceClass {
    /// Every class WIE implements, in `EnumDevices` order.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) const ALL: [Self; 3] = DEVICES;

    /// The `dwDevType` WIE reports for this device.
    pub(crate) const fn dev_type(self) -> u32 {
        match self {
            Self::Keyboard => DI_DEVTYPE_KEYBOARD,
            Self::Mouse => DI_DEVTYPE_MOUSE,
            Self::Joystick => (DI8DEVTYPE_GAMEPAD << 8) | DIDEVTYPE_JOYSTICK,
        }
    }

    /// The `DI8DEVCLASS_*` this device belongs to (dinput.h:231-235).
    ///
    /// Exposed for diagnostics and tests: a guest that filters
    /// `EnumDevices` by class wants the *type*, not the class, so this is not
    /// used in the dispatch path — it is here so the mapping is written down
    /// once rather than re-derived by a reader.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) const fn dev_class(self) -> u32 {
        match self {
            Self::Keyboard => 3, // DI8DEVCLASS_KEYBOARD
            Self::Mouse => 2,    // DI8DEVCLASS_POINTER
            Self::Joystick => DI8DEVCLASS_GAMECTRL,
        }
    }

    /// Human-readable product name written into `DIDEVICEINSTANCEA`.
    pub(crate) const fn product_name(self) -> &'static str {
        match self {
            Self::Keyboard => "WIE Virtual Keyboard",
            Self::Mouse => "WIE Virtual Mouse",
            Self::Joystick => "WIE Virtual Gamepad",
        }
    }

    /// Human-readable instance name written into `DIDEVICEINSTANCEA`.
    pub(crate) const fn instance_name(self) -> &'static str {
        match self {
            Self::Keyboard => "WIE Virtual Keyboard",
            Self::Mouse => "WIE Virtual Mouse",
            Self::Joystick => "WIE Virtual Gamepad",
        }
    }

    /// The `DIDEVICEINSTANCEA::guidProduct` WIE synthesizes for this device.
    ///
    /// A deterministic, WIE-private value: real DirectInput product GUIDs are
    /// enumerated by the OS, and there is nothing to enumerate here. It only
    /// has to be stable across calls so a guest that looks the device up by
    /// product finds the same GUID.
    pub(crate) const fn product_guid(self) -> [u8; 16] {
        match self {
            // Data1 0xA426_D2D6, Data2 0xD016, Data3 0xC011 — version-4 UUID
            // shape, entirely made up but well-formed.
            Self::Keyboard => [
                0xd6, 0xd2, 0x26, 0xa4, 0x16, 0xd0, 0x11, 0xc0, 0x8a, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x01,
            ],
            Self::Mouse => [
                0xd7, 0xd2, 0x26, 0xa4, 0x16, 0xd0, 0x11, 0xc0, 0x8a, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x02,
            ],
            Self::Joystick => [
                0xd8, 0xd2, 0x26, 0xa4, 0x16, 0xd0, 0x11, 0xc0, 0x8a, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x03,
            ],
        }
    }

    /// The `DIDEVICEINSTANCEA::guidInstance` WIE synthesizes: the product GUID
    /// with its last byte replaced by the device ordinal, so keyboard and mouse
    /// instance GUIDs differ (a guest uses `guidInstance` for
    /// `CreateDevice`/`GetDeviceStatus`).
    pub(crate) fn instance_guid(self) -> [u8; 16] {
        let mut guid = self.product_guid();
        let ordinal = match self {
            Self::Keyboard => 0x11_u8,
            Self::Mouse => 0x22,
            Self::Joystick => 0x33,
        };
        if let Some(last) = guid.last_mut() {
            *last = ordinal;
        }
        guid
    }

    /// `DIDEVCAPS::dwAxes` WIE reports. The keyboard has no analog axes at
    /// all; the mouse reports X, Y and the wheel as Z.
    ///
    /// The third axis is real, not aspirational: `get_device_state` fills `lZ`
    /// from the host's wheel notches and WIE's own `c_dfDIMouse` object array
    /// declares a Z entry at `dwOfs` 0x08, so a guest that sizes or walks its
    /// report from this number now agrees with both. A real DirectInput wheel
    /// mouse reports 3 as well, so this also matches what a guest sees on
    /// Windows.
    pub(crate) const fn axes(self) -> u32 {
        match self {
            // A keyboard has no analog axes at all.
            Self::Keyboard => 0,
            // lX, lY, lZ (the wheel).
            Self::Mouse => 3,
            // lX, lY, lZ, lRx, lRy, lRz — the six `DIJOYSTATE` carries.
            Self::Joystick => 6,
        }
    }

    /// `DIDEVCAPS::dwPOVs` WIE reports: one hat on the gamepad, none elsewhere.
    pub(crate) const fn povs(self) -> u32 {
        match self {
            Self::Joystick => 1,
            Self::Keyboard | Self::Mouse => 0,
        }
    }

    /// `DIDEVCAPS::dwButtons` WIE reports. The keyboard's 256 keys are exposed
    /// as pseudo-buttons (that is what `c_dfDIKeyboard` does); the mouse
    /// reports the 4 buttons its `DIMOUSESTATE` carries.
    pub(crate) const fn buttons(self) -> u32 {
        match self {
            Self::Keyboard => 256,
            Self::Mouse => 4,
            Self::Joystick => 32,
        }
    }

    /// Whether an `EnumDevices` / `GetDeviceStatus` `dwDevType` filter selects
    /// this device.
    ///
    /// DirectInput accepts three spellings of the filter, and the
    /// `DI8DEVCLASS_*` / `DIDEVTYPE_*` values were deliberately chosen to
    /// coincide (dinput.h:225-235), so all of them are honoured:
    ///
    /// - `0` (`DI8DEVCLASS_ALL`) or `1` (`DI8DEVCLASS_DEVICE`) — every device.
    /// - A bare `DI8DEVCLASS_*` / `DIDEVTYPE_*` in `2..=4`: the low byte, which
    ///   for WIE's two devices is 2 (pointer/mouse) and 3 (keyboard).
    /// - A bare `DI8DEVTYPE_*` in `0x11..=0x1d`: the high byte.
    /// - A full `dwDevType` = `(DI8DEVTYPE_* << 8) | DIDEVTYPE_*`.
    ///
    /// `4` (`DI8DEVCLASS_GAMECTRL`), `DIDEVTYPE_JOYSTICK` and the
    /// `DI8DEVTYPE_GAMEPAD`/`JOYSTICK` spellings therefore match the gamepad and
    /// nothing else, and every `DIDEVTYPE_HID` spelling matches no device — which
    /// is what makes `EnumDevices` complete with no callback for a guest probing
    /// for a HID collection.
    pub(crate) fn matches_dev_type(self, dev_type: u64) -> bool {
        const DI8DEVCLASS_ALL: u64 = 0;
        const DI8DEVCLASS_DEVICE: u64 = 1;
        if dev_type == DI8DEVCLASS_ALL || dev_type == DI8DEVCLASS_DEVICE {
            return true;
        }
        let our_type = u64::from(self.dev_type());
        let value = u64::from(u32::try_from(dev_type).unwrap_or(u32::MAX));
        value == (our_type & 0xff) // DI8DEVCLASS_* / DIDEVTYPE_*
            || value == (our_type >> 8) // DI8DEVTYPE_*
            || value == our_type // full dwDevType
            // `DI8DEVTYPE_JOYSTICK` is the older spelling of the same class, and
            // DirectInput reports a device under both, so a guest filtering by
            // either one has to see the gamepad.
            || (self == Self::Joystick && value == u64::from(DI8DEVTYPE_JOYSTICK))
    }

    /// The device this instance GUID names, or `None` for a GUID WIE does not
    /// have (a real product GUID from a real machine, say).
    pub(crate) fn from_instance_guid(guid: &[u8]) -> Option<Self> {
        DEVICES
            .into_iter()
            .find(|class| class.instance_guid() == guid)
    }

    /// The device this product GUID names, or `None`.
    pub(crate) fn from_product_guid(guid: &[u8]) -> Option<Self> {
        DEVICES
            .into_iter()
            .find(|class| class.product_guid() == guid)
    }
}

/// The `DI8DEVTYPE_*` classes WIE deliberately has **no** device for, named here
/// so the not-implemented list in the module docs is a checked constant rather
/// than prose that can drift from the code.
///
/// `EnumDevices` filters every one of them out — the walk completes with no
/// callback — and `CreateDevice` cannot name them (no such GUID is synthesized),
/// so a guest probing for a wheel or a flight yoke gets "none" rather than
/// silence. [`DI8DEVTYPE_JOYSTICK`] is *not* in the list: the gamepad answers to
/// both spellings.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const UNSUPPORTED_DEVTYPES: [u32; 3] =
    [DI8DEVTYPE_FLIGHT, DI8DEVTYPE_HID, DI8DEVTYPE_DRIVING];

/// `DI8DEVTYPE_FLIGHT` (dinput.h:242).
const DI8DEVTYPE_FLIGHT: u32 = 0x16;
/// `DI8DEVTYPE_DRIVING` (dinput.h:244).
const DI8DEVTYPE_DRIVING: u32 = 0x18;
/// `DI8DEVTYPE_HID` (dinput.h:243) — a raw HID collection, which WIE has none of.
const DI8DEVTYPE_HID: u32 = 0x17;

/// The gamepad's live state — the seam a host controller would drive.
///
/// WIE has no host gamepad, so this starts neutral and stays there unless
/// something publishes a state through [`DInputState::set_joystick`]. A neutral
/// state is *not* all zeros: DirectInput axes are 0..=65535 with 32767 at centre,
/// and a centred POV is `0xFFFF`, so a guest sees an idle controller rather than
/// one stuck at its extremes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JoystickState {
    /// Six absolute axes: X, Y, Z, Rx, Ry, Rz (`DIJOYSTATE`'s order).
    pub axes: [i32; 6],
    /// The hat in hundredths of a degree, or `-1` for centred.
    pub pov: i32,
    /// One bit per button, bit 0 = button 1.
    pub buttons: u32,
}

impl Default for JoystickState {
    fn default() -> Self {
        Self {
            axes: [AXIS_CENTRE; 6],
            pov: -1,
            buttons: 0,
        }
    }
}

/// DirectInput's centre for an absolute axis (`DIPROPRANGE` 0..=65535).
pub(crate) const AXIS_CENTRE: i32 = 32_767;

/// `DIDFT_ABSAXIS`/`DIDFT_RELAXIS`/`DIDFT_BUTTON`/`DIDFT_POV` — the object-type
/// bits `EnumObjects` filters on and `DIDEVICEOBJECTINSTANCE::dwType` reports.
pub(crate) const DIDFT_AXIS: u32 = 0x0000_0003;
/// An absolute (positional) axis.
pub(crate) const DIDFT_ABSAXIS: u32 = 0x0000_0002;
/// A relative (movement) axis.
pub(crate) const DIDFT_RELAXIS: u32 = 0x0000_0001;
/// A button.
pub(crate) const DIDFT_BUTTON: u32 = 0x0000_000C;
/// A point-of-view hat.
pub(crate) const DIDFT_POV: u32 = 0x0000_0010;

impl DInputDeviceClass {
    /// The objects this device exposes to `EnumObjects`, in `DIDEVICEOBJECTDATA`
    /// offset order.
    ///
    /// The offsets are the ones the standard `c_dfDI*` formats declare, so a guest
    /// that enumerates and then reads `GetDeviceState` finds each object's value
    /// exactly where the enumeration said it was.
    pub(crate) fn objects(self) -> Vec<crate::dinput::enumerate::ObjectDescriptor> {
        use crate::dinput::enumerate::ObjectDescriptor;
        let mut objects = Vec::new();
        match self {
            Self::Keyboard => {
                for index in 0..256u32 {
                    objects.push(ObjectDescriptor {
                        offset: index.saturating_mul(4),
                        guid_type: GUID_BUTTON,
                        object_type: DIDFT_BUTTON,
                        flags: 0,
                        name: format!("Key 0x{index:02X}"),
                        usage_page: 0x07,
                        usage: u16::try_from(index).unwrap_or(0),
                    });
                }
            }
            Self::Mouse => {
                for (offset, guid, name) in [
                    (0u32, GUID_X_AXIS, "X Axis"),
                    (4, GUID_Y_AXIS, "Y Axis"),
                    (8, GUID_Z_AXIS, "Z Axis"),
                ] {
                    objects.push(ObjectDescriptor {
                        offset,
                        guid_type: guid,
                        object_type: DIDFT_AXIS | DIDFT_RELAXIS,
                        flags: 0,
                        name: name.to_string(),
                        usage_page: 0x01,
                        usage: u16::try_from(offset / 4).unwrap_or(0).saturating_add(0x30),
                    });
                }
                for index in 0..4u32 {
                    objects.push(ObjectDescriptor {
                        offset: 12,
                        guid_type: GUID_BUTTON,
                        object_type: DIDFT_BUTTON,
                        flags: 0,
                        name: format!("Button {}", index.saturating_add(1)),
                        usage_page: 0x09,
                        usage: u16::try_from(index).unwrap_or(0).saturating_add(1),
                    });
                }
            }
            Self::Joystick => {
                for (index, (offset, guid, name)) in [
                    (0u32, GUID_X_AXIS, "X Axis"),
                    (4, GUID_Y_AXIS, "Y Axis"),
                    (8, GUID_Z_AXIS, "Z Axis"),
                    (12, GUID_RX_AXIS, "X Rotation"),
                    (16, GUID_RY_AXIS, "Y Rotation"),
                    (20, GUID_RZ_AXIS, "Z Rotation"),
                ]
                .into_iter()
                .enumerate()
                {
                    objects.push(ObjectDescriptor {
                        offset,
                        guid_type: guid,
                        object_type: DIDFT_AXIS | DIDFT_ABSAXIS,
                        flags: 0,
                        name: name.to_string(),
                        usage_page: 0x01,
                        usage: u16::try_from(index).unwrap_or(0).saturating_add(0x30),
                    });
                }
                objects.push(ObjectDescriptor {
                    offset: 32,
                    guid_type: GUID_POV,
                    object_type: DIDFT_POV,
                    flags: 0,
                    name: "Hat Switch".to_string(),
                    usage_page: 0x01,
                    usage: 0x39,
                });
                for index in 0..32u32 {
                    objects.push(ObjectDescriptor {
                        offset: 48,
                        guid_type: GUID_BUTTON,
                        object_type: DIDFT_BUTTON,
                        flags: 0,
                        name: format!("Button {}", index.saturating_add(1)),
                        usage_page: 0x09,
                        usage: u16::try_from(index).unwrap_or(0).saturating_add(1),
                    });
                }
            }
        }
        objects
    }
}

/// `GUID_XAxis` = `{A36D02E0-C9F3-11CF-BFC7-444553540000}`, in Win64 `GUID`
/// memory layout.
const GUID_X_AXIS: [u8; 16] = [
    0xe0, 0x02, 0x6d, 0xa3, 0xf3, 0xc9, 0xcf, 0x11, 0xbf, 0xc7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00,
];
/// `GUID_YAxis` — `GUID_XAxis` with `Data1` incremented by one.
const GUID_Y_AXIS: [u8; 16] = [
    0xe1, 0x02, 0x6d, 0xa3, 0xf3, 0xc9, 0xcf, 0x11, 0xbf, 0xc7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00,
];
/// `GUID_ZAxis`.
const GUID_Z_AXIS: [u8; 16] = [
    0xe2, 0x02, 0x6d, 0xa3, 0xf3, 0xc9, 0xcf, 0x11, 0xbf, 0xc7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00,
];
/// `GUID_RxAxis`.
const GUID_RX_AXIS: [u8; 16] = [
    0xe3, 0x02, 0x6d, 0xa3, 0xf3, 0xc9, 0xcf, 0x11, 0xbf, 0xc7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00,
];
/// `GUID_RyAxis`.
const GUID_RY_AXIS: [u8; 16] = [
    0xe4, 0x02, 0x6d, 0xa3, 0xf3, 0xc9, 0xcf, 0x11, 0xbf, 0xc7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00,
];
/// `GUID_RzAxis`.
const GUID_RZ_AXIS: [u8; 16] = [
    0xe5, 0x02, 0x6d, 0xa3, 0xf3, 0xc9, 0xcf, 0x11, 0xbf, 0xc7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00,
];
/// `GUID_POV` = `{A36D02F0-C9F3-11CF-BFC7-444553540000}`.
const GUID_POV: [u8; 16] = [
    0xf0, 0x02, 0x6d, 0xa3, 0xf3, 0xc9, 0xcf, 0x11, 0xbf, 0xc7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00,
];
/// `GUID_Button` = `{A36D02F2-C9F3-11CF-BFC7-444553540000}`.
const GUID_BUTTON: [u8; 16] = [
    0xf2, 0x02, 0x6d, 0xa3, 0xf3, 0xc9, 0xcf, 0x11, 0xbf, 0xc7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00,
];

/// One live `IDirectInputDevice8` object.
#[derive(Debug)]
pub(crate) struct DInputDeviceRecord {
    /// Guest address of the COM object (what the guest passes as `this`).
    pub(crate) object_address: u64,
    /// Which synthetic device this is.
    pub(crate) class: DInputDeviceClass,
    /// `IUnknown` refcount.
    pub(crate) ref_count: u64,
    /// The `DIDATAFORMAT` the guest handed to `SetDataFormat`, copied out with
    /// its `DIOBJECTDATAFORMAT` array. `None` until `SetDataFormat` runs —
    /// `GetDeviceState` fails with `DIERR_NOTINITIALIZED` until then, which is
    /// exactly what a real DirectInput8 device does.
    pub(crate) data_format: Option<GuestDataFormat>,
    /// `SetCooperativeLevel`'s `HWND`.
    pub(crate) cooperative_hwnd: u64,
    /// `SetCooperativeLevel`'s `DISCL_*` flags, stored but not enforced.
    pub(crate) cooperative_flags: u32,
    /// `Acquire` / `Unacquire` bookkeeping. Not enforced either: WIE has one
    /// global keyboard/mouse, so a guest can read state whether or not it
    /// acquired.
    pub(crate) acquired: bool,
    /// Cursor position this device last reported, so the next `GetDeviceState`
    /// can turn the mirror's level-triggered absolute position into the
    /// relative `lX`/`lY` a `DIDF_CDATAFORMAT` mouse report wants. `None`
    /// until the first read (which therefore reports a 0 delta).
    pub(crate) last_cursor: Option<(i32, i32)>,
    /// Monotonic `DIDEVICEOBJECTDATA::dwSequence` counter.
    pub(crate) sequence: u32,
    /// The report this device handed out last, so `GetDeviceData` can diff the
    /// current one against it and report only what changed. Empty until the first
    /// read, which therefore reports every non-zero object.
    pub(crate) last_report: Vec<u8>,
}

impl DInputDeviceRecord {
    pub(crate) fn new(object_address: u64, class: DInputDeviceClass) -> Self {
        Self {
            object_address,
            class,
            ref_count: 1,
            data_format: None,
            cooperative_hwnd: 0,
            cooperative_flags: 0,
            acquired: false,
            last_cursor: None,
            sequence: 0,
            last_report: Vec::new(),
        }
    }
}

/// A guest `DIDATAFORMAT` copied out of guest memory, with its object array.
///
/// Only the three fields the read path needs survive the copy: `dwDataSize`
/// (how much report space the guest promised) and the object array. `dwSize`,
/// `dwObjSize`, `dwFlags`, and `dwNumObjs` are validated in
/// `set_data_format` against the same locals it read them into, and keeping
/// second copies of them here would be a struct that can disagree with itself.
#[derive(Debug, Clone)]
pub(crate) struct GuestDataFormat {
    /// `DIDATAFORMAT::dwDataSize` — total report size in bytes.
    pub(crate) data_size: u32,
    /// The `DIOBJECTDATAFORMAT` array, copied (never a guest pointer, so the
    /// guest may free it right after `SetDataFormat` returns).
    pub(crate) objects: Vec<crate::guest_layout::DiObjectDataFormat>,
}

/// DirectInput8 host state: the `IDirectInput8` object and its devices.
#[derive(Debug, Default)]
pub struct DInputState {
    /// Guest address of the live `IDirectInput8` object (0 before
    /// `DirectInput8Create` runs).
    pub(crate) direct_input_object: u64,
    /// Its `IUnknown` refcount.
    pub(crate) ref_count: u64,
    /// Every `CreateDevice`'d device, in creation order.
    pub(crate) devices: Vec<DInputDeviceRecord>,
    /// The gamepad's state, shared by every `CreateDevice`'d gamepad.
    pub(crate) joystick: JoystickState,
}

impl DInputState {
    /// The device record for guest object address `this`, if any.
    pub(crate) fn device(&self, this: u64) -> Option<&DInputDeviceRecord> {
        self.devices
            .iter()
            .find(|device| device.object_address == this)
    }

    /// The device record for guest object address `this`, mutably.
    pub(crate) fn device_mut(&mut self, this: u64) -> Option<&mut DInputDeviceRecord> {
        self.devices
            .iter_mut()
            .find(|device| device.object_address == this)
    }

    /// Publish a gamepad state: what a host controller would do on every input
    /// event. Every live gamepad reports it on its next read.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn set_joystick(&mut self, state: JoystickState) {
        self.joystick = state;
    }
}

crate::soft_dispatch::soft_exports! {
    ("directinput8create", direct_input8_create),
}

/// Dispatch one `dinput8.dll` export by name (case-insensitive).
///
/// `dinput8.dll` has exactly one real export, `DirectInput8Create` (also
/// ordinal 1, and also reachable through `GetProcAddress`). Every other
/// DirectInput entry point arrives as a `FakeVa::Com` vtable slot, routed by
/// [`crate::fake_va::ComIface::library`] to this same library name and then
/// dispatched by [`object::dispatch_object_method`] /
/// [`device::dispatch_device_method`] on the `IDirectInput*::Xxx` trace name.
pub fn dispatch_dinput8(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}
