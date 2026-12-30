//! The 29 `windows.*.dll` activation servers.
//!
//! Every one of them exports the same three entry points and owns a set of
//! runtime classes:
//!
//! | export | what it answers |
//! |---|---|
//! | `DllGetActivationFactory` | the `IActivationFactory` for a class **this** DLL owns |
//! | `DllCanUnloadNow` | `S_FALSE`: the host objects live in `WinApiState`, not in the module |
//! | `DllGetClassObject` | `CLASS_E_CLASSNOTAVAILABLE`: WIE models runtime classes, not their CLSIDs |
//!
//! The per-DLL difference is data, not code: [`CLASSES`](super::registry::CLASSES)
//! names the owning library for every class, so
//! `windows.storage.dll!DllGetActivationFactory("Windows.Gaming.Input.Gamepad")`
//! answers `CLASS_E_CLASSNOTAVAILABLE` exactly as Windows does without a single
//! per-DLL match arm.
//!
//! # Why `DllCanUnloadNow` never says yes
//!
//! A Windows activation server returns `S_OK` when nothing is outstanding so
//! the loader may drop it. WIE's objects are `WinApiState` records that outlive
//! any module, and unloading the "DLL" would leave a guest holding vtable
//! addresses that still dispatch — the honest answer is that there is always
//! something to keep alive.

use anyhow::Result;

use crate::{HandlerContext, WinApiHandlerResult};

use super::registry;
use super::{CLASS_E_CLASSNOTAVAILABLE, S_FALSE};

/// The exports every `windows.*.dll` activation server carries.
pub(crate) const EXPORTS: &[&str] = &[
    "dllgetactivationfactory",
    "dllcanunloadnow",
    "dllgetclassobject",
];

/// The 28 `windows.*.dll` families plus `windows.ui.xaml.dll` — the servers
/// this module answers for.
pub(crate) const DLLS: &[&str] = &[
    "windows.foundation.dll",
    "windows.storage.dll",
    "windows.storage.streams.dll",
    "windows.storage.applicationdata.dll",
    "windows.system.dll",
    "windows.system.profile.systemid.dll",
    "windows.gaming.input.dll",
    "windows.gaming.ui.dll",
    "windows.globalization.dll",
    "windows.graphics.dll",
    "windows.networking.dll",
    "windows.networking.connectivity.dll",
    "windows.web.http.dll",
    "windows.media.dll",
    "windows.media.speech.dll",
    "windows.media.devices.dll",
    "windows.devices.enumeration.dll",
    "windows.devices.bluetooth.dll",
    "windows.devices.usb.dll",
    "windows.devices.sensors.dll",
    "windows.devices.geolocation.dll",
    "windows.security.credentials.dll",
    "windows.security.cryptography.dll",
    "windows.applicationmodel.dll",
    "windows.data.json.dll",
    "windows.data.xml.dom.dll",
    "windows.ui.dll",
    "windows.ui.notifications.dll",
    "windows.ui.viewmanagement.dll",
    "windows.ui.composition.dll",
    "windows.ui.xaml.dll",
];

/// Whether `library` (lowercase) is one of the `windows.*.dll` servers.
#[must_use]
pub(crate) fn is_core(library: &str) -> bool {
    DLLS.contains(&library)
}

/// Dispatch a `windows.*.dll` export.
pub(crate) fn dispatch(
    ctx: &mut HandlerContext<'_>,
    library: &str,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    let lower = name.to_ascii_lowercase();
    let result = match lower.as_str() {
        "dllgetactivationfactory" => registry::dll_get_activation_factory(ctx, library)?,
        "dllcanunloadnow" => ctx.finish(S_FALSE)?,
        // 0: DllGetClassObject(rclsid, riid, void **ppv).
        //
        // A WinRT class is activated by name, not by CLSID; WIE has no CLSID
        // table to resolve, and answering with a factory for a guessed CLSID
        // would hand a caller an object of the wrong type.
        "dllgetclassobject" => {
            let out = ctx.engine.read_r8()?;
            if out != 0 {
                crate::guest_memory::write_u64(&mut *ctx.engine, out, 0)?;
            }
            ctx.finish(CLASS_E_CLASSNOTAVAILABLE)?
        }
        _ => return Ok(None),
    };
    Ok(Some(result))
}
