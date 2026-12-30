//! The 10 companion DLLs: the servers Windows splits the WinRT surface across
//! besides the `windows.*.dll` families.
//!
//! | DLL | what a guest asks it for |
//! |---|---|
//! | `coremessaging.dll` | `CreateDispatcherQueueController` (the flat entry the dispatcher queue is actually created through) and the `DispatcherQueue` / `DispatcherQueueController` classes |
//! | `twinapi.appcore.dll` | the application model's host half: `CoreApplication`, `CoreWindow`, `CoreApplicationView` |
//! | `threadpoolwinrt.dll` | `Windows.System.Threading.ThreadPool` and `ThreadPoolTimer` — no timers exist, so their statics report unsupported |
//! | `cryptowinrt.dll` | the WinRT crypto data-protection and CNG wrapper classes |
//! | `directmanipulation.dll` | `Windows.UI.Input.GestureRecognizer`; its COM class is in [`crate::direct_manipulation`] |
//! | `dataexchange.dll` | the clipboard and `DataPackage` classes |
//! | `bcp47langs.dll` | the BCP-47 flat API: `GetUserLanguages`, `Bcp47GetNeutralForm`, `Bcp47IsValidLanguageTag` |
//! | `geolocation.dll` | the legacy location bridge |
//! | `gamingtcui.dll` | the game-invite UI entry and its class |
//! | `appxdeploymentclient.dll` | the AppX deployment client class |
//!
//! Every one of them also carries `DllGetActivationFactory` and
//! `DllCanUnloadNow`, because that pair is how the loader reaches a WinRT
//! server at all. Only the DLLs whose flat surface WIE models get flat handlers
//! — `coremessaging`'s queue creation and the three BCP-47 helpers. The others'
//! module-level exports are not emulated, and a guest that imports one gets the
//! unsupported-API bail rather than a plausible-looking lie.

use anyhow::{Context as _, Result};
use wie_cpu::CpuEngine;

use crate::guest_memory::{read_bytes, write_u32, write_u64};
use crate::{HandlerContext, WinApiHandlerResult};

use super::registry;
use super::{E_INSUFFICIENT_BUFFER, E_POINTER, S_FALSE, S_OK};

/// The dispatcher-queue options struct the flat entry takes by pointer:
/// `{ INT32 size; INT32 threadType; BOOLEAN apartmentType; }` plus padding.
const DISPATCHER_QUEUE_OPTIONS_SIZE: usize = 12;

/// One companion DLL: its name and the exports WIE serves for it.
pub(crate) struct Companion {
    /// The library name, lowercase.
    pub(crate) library: &'static str,
    /// Its export names, lowercase, in table order.
    pub(crate) exports: &'static [&'static str],
}

/// The activation-server pair every companion carries.
const SERVER_PAIR: &[&str] = &["dllgetactivationfactory", "dllcanunloadnow"];

/// The activation-server triple, for the DLLs whose `DllGetClassObject` is
/// reachable too.
const SERVER_TRIPLE: &[&str] = &[
    "dllgetactivationfactory",
    "dllcanunloadnow",
    "dllgetclassobject",
];

/// `coremessaging.dll`'s exports: the server pair plus the flat queue creation.
const CORE_MESSAGING: &[&str] = &[
    "createdispatcherqueuecontroller",
    "coreuicreate",
    "dllgetactivationfactory",
    "dllcanunloadnow",
];

/// `bcp47langs.dll`'s exports: the BCP-47 helpers plus the server pair.
const BCP47_LANGS: &[&str] = &[
    "getuserlanguages",
    "getapplicationlanguages",
    "getfontfallbacklanguagelist",
    "languagelistasmuiform",
    "bcp47getneutralform",
    "bcp47isvalidlanguagetag",
    "dllgetactivationfactory",
    "dllcanunloadnow",
];

/// `gamingtcui.dll`'s exports.
const GAMING_TCUI: &[&str] = &[
    "showgameinviteui",
    "dllgetactivationfactory",
    "dllcanunloadnow",
];

/// Every companion DLL WIE serves.
pub(crate) const COMPANIONS: &[Companion] = &[
    Companion {
        library: "coremessaging.dll",
        exports: CORE_MESSAGING,
    },
    Companion {
        library: "twinapi.appcore.dll",
        exports: SERVER_TRIPLE,
    },
    Companion {
        library: "threadpoolwinrt.dll",
        exports: SERVER_PAIR,
    },
    Companion {
        library: "cryptowinrt.dll",
        exports: SERVER_PAIR,
    },
    Companion {
        library: "directmanipulation.dll",
        exports: SERVER_TRIPLE,
    },
    Companion {
        library: "dataexchange.dll",
        exports: SERVER_PAIR,
    },
    Companion {
        library: "bcp47langs.dll",
        exports: BCP47_LANGS,
    },
    Companion {
        library: "geolocation.dll",
        exports: SERVER_PAIR,
    },
    Companion {
        library: "gamingtcui.dll",
        exports: GAMING_TCUI,
    },
    Companion {
        library: "appxdeploymentclient.dll",
        exports: SERVER_PAIR,
    },
];

/// The companion row for `library`.
#[must_use]
pub(crate) fn companion(library: &str) -> Option<&'static Companion> {
    COMPANIONS
        .iter()
        .find(|companion| companion.library == library)
}

/// Dispatch a companion DLL export.
pub(crate) fn dispatch(
    ctx: &mut HandlerContext<'_>,
    library: &str,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    let lower = name.to_ascii_lowercase();
    let result = match lower.as_str() {
        "dllgetactivationfactory" => registry::dll_get_activation_factory(ctx, library)?,
        "dllcanunloadnow" => ctx.finish(S_FALSE)?,
        "dllgetclassobject" => {
            let out = ctx.engine.read_r8()?;
            if out != 0 {
                write_u64(&mut *ctx.engine, out, 0)?;
            }
            ctx.finish(super::CLASS_E_CLASSNOTAVAILABLE)?
        }
        "createdispatcherqueuecontroller" => handle_create_dispatcher_queue_controller(ctx)?,
        "coreuicreate" => ctx.finish(super::E_NOTIMPL)?,
        "getuserlanguages" | "getapplicationlanguages" => handle_get_user_languages(ctx)?,
        "getfontfallbacklanguagelist" | "languagelistasmuiform" => ctx.finish(super::E_NOTIMPL)?,
        "bcp47getneutralform" => handle_bcp47_neutral_form(ctx)?,
        "bcp47isvalidlanguagetag" => handle_bcp47_is_valid(ctx)?,
        // The game-invite UI is a native overlay WIE does not have; the call
        // reports E_NOTIMPL so a guest hides the entry instead of showing a
        // panel that never appears.
        "showgameinviteui" => ctx.finish(super::E_NOTIMPL)?,
        _ => return Ok(None),
    };
    Ok(Some(result))
}

/// `HRESULT CreateDispatcherQueueController(DISPATCHERQUEUEOPTIONS options,
/// IDispatcherQueueController **out)`.
///
/// The options struct is 12 bytes, so the Win64 ABI passes it by hidden
/// pointer in `rcx` and the out-pointer in `rdx`. WIE reads the struct for the
/// apartment hint only — the queue itself is the guest's own thread either way.
fn handle_create_dispatcher_queue_controller(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let options = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_rdx()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let mut apartment = 0_u32;
    if options != 0 {
        let mut bytes = [0_u8; DISPATCHER_QUEUE_OPTIONS_SIZE];
        read_bytes(&mut *ctx.engine, options, &mut bytes)?;
        // The third `INT32` (byte offset 8) is the apartment type: 0 STA, 1 MTA.
        if let Some(word) = bytes.get(8..12)
            && let [a, b, c, d] = *word
        {
            apartment = u32::from_le_bytes([a, b, c, d]);
        }
    }
    ctx.state.winrt().initialize(apartment);
    ctx.state.winrt().next_dispatcher_queue();
    let controller = super::alloc_object(
        &mut *ctx.engine,
        ctx.state,
        super::IFACE_DISPATCHER_QUEUE_CONTROLLER,
        "Windows.System.DispatcherQueueController",
        super::Payload::DispatcherQueueController,
    )?;
    if controller == 0 {
        return ctx.finish(super::E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, controller)?;
    ctx.finish(S_OK)
}

/// `HRESULT GetUserLanguages(UINT32 *count, LPWSTR **languages)`.
///
/// WIE's user profile has one language (`en-US`), so the answer is a
/// one-element array of pointers into the guest heap.
fn handle_get_user_languages(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let count_ptr = ctx.engine.read_rcx()?;
    let array_ptr = ctx.engine.read_rdx()?;
    if count_ptr == 0 || array_ptr == 0 {
        return ctx.finish(E_POINTER);
    }
    let text = allocate_wide(&mut *ctx.engine, ctx.state, "en-US")?;
    if text == 0 {
        return ctx.finish(super::E_OUTOFMEMORY);
    }
    let slot = allocate_bytes(&mut *ctx.engine, ctx.state, 8)?;
    if slot == 0 {
        return ctx.finish(super::E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, slot, text)?;
    write_u32(&mut *ctx.engine, count_ptr, 1)?;
    write_u64(&mut *ctx.engine, array_ptr, slot)?;
    ctx.finish(S_OK)
}

/// `HRESULT Bcp47GetNeutralForm(LPCWSTR tag, LPWSTR buffer, INT32 capacity)`.
///
/// The neutral form of a BCP-47 tag is its primary subtag: `en-US` → `en`.
fn handle_bcp47_neutral_form(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let tag_ptr = ctx.engine.read_rcx()?;
    let buffer = ctx.engine.read_rdx()?;
    let capacity = usize::try_from(u32::try_from(ctx.engine.read_r8()?).unwrap_or(0)).unwrap_or(0);
    let tag = crate::guest_string::read_utf16_lossy(&mut *ctx.engine, tag_ptr, 0x100)?;
    let neutral = neutral_form(&tag);
    let units: Vec<u16> = neutral.encode_utf16().chain(core::iter::once(0)).collect();
    if buffer == 0 || capacity < units.len() {
        return ctx.finish(E_INSUFFICIENT_BUFFER);
    }
    let mut bytes = Vec::with_capacity(units.len() * 2);
    for unit in &units {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    crate::guest_memory::write_bytes(&mut *ctx.engine, buffer, &bytes)?;
    ctx.finish(S_OK)
}

/// `HRESULT Bcp47IsValidLanguageTag(LPCWSTR tag, BOOL *valid)` — well, the
/// documented contract is a `BOOL` return, so this answers 1 or 0 in `rax`.
fn handle_bcp47_is_valid(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let tag_ptr = ctx.engine.read_rcx()?;
    let tag = crate::guest_string::read_utf16_lossy(&mut *ctx.engine, tag_ptr, 0x100)?;
    ctx.finish(u64::from(is_language_tag(&tag)))
}

/// The primary subtag of a BCP-47 tag.
#[must_use]
pub(crate) fn neutral_form(tag: &str) -> String {
    tag.split(['-', '_'])
        .next()
        .filter(|primary| !primary.is_empty())
        .map_or_else(|| "en".to_owned(), str::to_ascii_lowercase)
}

/// Whether `tag` has the shape of a BCP-47 language tag: a 2–8 letter primary
/// subtag followed by up to eight 1–8 character subtags.
#[must_use]
pub(crate) fn is_language_tag(tag: &str) -> bool {
    let mut parts = tag.split(['-', '_']);
    let Some(primary) = parts.next() else {
        return false;
    };
    let primary_len = primary.chars().count();
    if !(2..=8).contains(&primary_len) || !primary.chars().all(|ch| ch.is_ascii_alphabetic()) {
        return false;
    }
    parts.take(8).all(|part| {
        let length = part.chars().count();
        (1..=8).contains(&length) && part.chars().all(|ch| ch.is_ascii_alphanumeric())
    })
}

/// Allocate `text` as a NUL-terminated guest wide string.
fn allocate_wide(
    engine: &mut dyn CpuEngine,
    state: &mut crate::WinApiState,
    text: &str,
) -> Result<u64> {
    let units: Vec<u16> = text.encode_utf16().chain(core::iter::once(0)).collect();
    let mut bytes = Vec::with_capacity(units.len() * 2);
    for unit in &units {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let size = u64::try_from(bytes.len()).context("wide string fits u64")?;
    allocate_bytes(engine, state, size).and_then(|address| {
        if address != 0 {
            crate::guest_memory::write_bytes(engine, address, &bytes)?;
        }
        Ok(address)
    })
}

/// Allocate `size` bytes of guest heap (0 when the heap is exhausted).
fn allocate_bytes(
    engine: &mut dyn CpuEngine,
    state: &mut crate::WinApiState,
    size: u64,
) -> Result<u64> {
    Ok(state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .alloc_coherent(engine, size))
}
