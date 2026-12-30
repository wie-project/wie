//! WinAPI state-type definitions, extracted from the crate root.
//!
//! These types historically lived directly in `wie-winapi/src/lib.rs`.
//! Per-domain submodules below hold the definitions; `lib.rs` re-exports
//! every name at the crate root so the public surface is unchanged.

use foldhash::HashMapExt as _;
use std::any::Any;
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, anyhow};
use wie_cpu::CpuEngine;
use wie_cpu::guest_layout::TEB_LAST_ERROR_OFFSET;

use crate::clipboard::ClipboardStore;
use crate::console;
use crate::gdi32;
use crate::present;
use crate::pthread;
use crate::seh;
use crate::sync_obj::SyncState;
use crate::thread::{GuestThread, ThreadState};
use crate::user32::dde::DdeState;
use crate::user32::dragdrop::DragDropState;

mod d3d9;
mod input;
mod process;
mod window;

// `pub(crate)` so the shared test fixtures (`winapi_state_default` and its
// heap-seeded variant) are reachable from the `#[cfg(test)]` blocks in
// non-test modules (version.rs, kernel32/file_io/path.rs,
// advapi32/tests.rs). Test-only, so it does not ship.
#[cfg(test)]
pub(crate) mod tests;

pub use d3d9::*;
pub use input::*;
pub use process::*;
pub use window::*;

/// Shared fake-handle newtype template (ADR-003): a zero-cost `u64` wrapper
/// with the conversion accessors used by the handle allocators. Handlers keep
/// raw `u64` registers; the typed store converts at the boundary.
///
/// One invocation declares one or more types, each an optional doc comment
/// followed by the type name.
macro_rules! handle_newtype {
    ($($(#[$doc:meta])* $name:ident)+) => {
        $(
            $(#[$doc])*
            #[repr(transparent)]
            #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
            pub struct $name(u64);

            impl $name {
                /// The `NULL` handle (`0`).
                pub const NULL: Self = Self(0);

                /// Escape point: the raw handle value (return values, …).
                #[must_use]
                pub const fn as_u64(self) -> u64 {
                    self.0
                }
            }

            impl From<u64> for $name {
                fn from(value: u64) -> Self {
                    Self(value)
                }
            }

            impl From<$name> for u64 {
                fn from(value: $name) -> Self {
                    value.0
                }
            }
        )+
    };
}
pub(crate) use handle_newtype;

/// The user every guest process runs as. The bottle's profile is
/// `C:\Users\WIE`, and Wine's shell32 builds the known-folder paths from the
/// user name, so the host's login name must not reach the guest.
pub(crate) const GUEST_USER_NAME: &str = "WIE";

/// Environment every guest process starts with.
///
/// Single source of truth: `wie-runtime` builds the in-guest UTF-16 block from
/// this same list, so the block and [`ProcessState::environment`] cannot drift.
pub const DEFAULT_ENVIRONMENT: &[(&str, &str)] = &[
    // Two entries, like Windows: `node-pty` only searches the entries that a
    // `;` follows.
    ("PATH", "C:\\Windows\\System32;C:\\Windows"),
    ("TEMP", "C:\\Users\\WIE\\AppData\\Local\\Temp"),
    ("TMP", "C:\\Users\\WIE\\AppData\\Local\\Temp"),
    // Profile variables real Windows always sets; libuv's `uv_os_homedir`
    // and Electron's userData lookup read these before any token API.
    ("USERPROFILE", "C:\\Users\\WIE"),
    ("HOMEDRIVE", "C:"),
    ("HOMEPATH", "\\Users\\WIE"),
    ("APPDATA", "C:\\Users\\WIE\\AppData\\Roaming"),
    ("LOCALAPPDATA", "C:\\Users\\WIE\\AppData\\Local"),
    ("ALLUSERSPROFILE", "C:\\ProgramData"),
    ("ProgramData", "C:\\ProgramData"),
    ("PUBLIC", "C:\\Users\\Public"),
    ("ProgramFiles", "C:\\Program Files"),
    ("ProgramFiles(x86)", "C:\\Program Files (x86)"),
    ("CommonProgramFiles", "C:\\Program Files\\Common Files"),
    ("SystemDrive", "C:"),
    ("SystemRoot", "C:\\Windows"),
    ("windir", "C:\\Windows"),
    // Node's `exec` and `spawn({shell: true})` find the shell and the
    // executable extensions through these two.
    ("ComSpec", "C:\\Windows\\System32\\cmd.exe"),
    ("PATHEXT", ".COM;.EXE;.BAT;.CMD"),
    ("USERNAME", GUEST_USER_NAME),
    ("OS", "Windows_NT"),
    ("PROCESSOR_ARCHITECTURE", "AMD64"),
];

/// Fake VA for the pthread return trampoline.
pub const PTHREAD_RETURN_TRAMPOLINE_VA: u64 = 0x7000_0000_0000_FF00;

/// Return the fake VA for the pthread return trampoline.
#[must_use]
pub fn pthread_return_trampoline_va() -> u64 {
    PTHREAD_RETURN_TRAMPOLINE_VA
}

/// Kernel execution state (threading, synchronisation, SEH).
#[derive(Debug, Clone)]
pub struct KernelState {
    pub threads: ThreadState,
    pub sync: SyncState,
    /// Per-thread pending SEH / MSVC-EH sequences, keyed by guest TID.
    ///
    /// Previously a single `Option<SehPending>` at process scope — that raced
    /// when two guest threads threw concurrently: whichever throw grabbed the
    /// shared WinAPI mutex second overwrote the first thread's payload, and
    /// the second thread later found nothing in the slot and unwound past its
    /// own catch (see `cpp_threads` micro). Per-TID storage isolates them.
    pub seh_pending: foldhash::HashMap<u32, seh::SehPending>,
    /// Per-thread `__wine_dbg_header` prefix awaiting its message body, keyed
    /// by guest TID.
    ///
    /// Wine emits one diagnostic as two host stops — the header (class,
    /// channel, function) and then the body — so the text has to survive
    /// between them. Keyed by TID for the same reason [`Self::seh_pending`]
    /// is: two guest threads logging at once would otherwise swap prefixes.
    pub wine_dbg_prefix: foldhash::HashMap<u32, String>,
    /// Guest vectored exception handlers (`AddVectoredExceptionHandler`).
    pub vectored_handlers: seh::VectoredHandlers,
}

/// Identifies a slot in [`DllStateMap`]. One variant per emulated DLL
/// that carries host-side state.
///
/// # Adding a new DLL
///
/// 1. Add a variant here.
/// 2. Add a match arm to [`dll_slot`].
/// 3. Add an accessor on [`WinApiState`].
///
/// That is the entire change. The slot array length derives from
/// [`DllId::COUNT`] (see the struct definition and `new()`), which derives
/// from the hand-kept [`DllId::ALL`]: append the new variant there too.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DllId {
    Console,
    Window,
    D3D9,
    Pthread,
    Gdi,
    Present,
    /// The process clipboard: its formats and who has it open.
    Clipboard,
    /// The host-side registry hive (HKCU value storage; Task 5.1).
    Registry,
    /// The shell drag-drop list behind `WM_DROPFILES` (Task 5.2).
    DragDrop,
    /// Winsock socket table (`WS2_32.dll` — guest `SOCKET` → host socket).
    Ws2,
    /// CryptoAPI provider/hash handles (`ADVAPI32.dll` CSP surface).
    Advapi32,
    /// Timer/audio handle tables (`WINMM.dll` — timeSetEvent, waveOut).
    Winmm,
    /// Internet/HTTP handle tables (`WININET.dll` — HINTERNET sessions).
    Wininet,
    /// WinHTTP handle table (`WINHTTP.dll` — SDL2 online-probe handles).
    Winhttp,
    /// DirectInput8 COM objects + per-device reports (`dinput8.dll`).
    DInput8,
    /// SSPI credential/context handle tables (`secur32.dll` / `sspicli.dll`).
    Secur32,
    /// CNG algorithm/hash handle tables (`bcrypt.dll` / `bcryptprimitives.dll`).
    Bcrypt,
    /// MMCSS / WASAPI / DirectSound handle tables (`avrt.dll` / `mmdevapi.dll` / `dsound.dll`).
    Audio,
    /// Host OS floor objects: IOCPs, named pipes, threadpool handles, and job objects.
    OsFloor,
    /// Hardware-probe / service handle tables (`wlanapi`, `bluetoothapis`, `winscard`, `odbc32`).
    DeviceStubs,
    /// Virtual print spooler handles and jobs (`winspool.drv`).
    Winspool,
    /// Smart-card terminal sessions (`ctapi32.dll`).
    CtApi,
    /// DXCore COM adapter objects (`dxcore.dll`).
    DxCore,
    /// DirectShow capture COM objects (`qcap.dll`).
    Qcap,
    /// Windows.Graphics.Capture WinRT activation factories (`graphicscapture.dll`).
    GraphicsCapture,
    /// Local print spooler provider (`localspl.dll`).
    LocalSpl,
    /// WinPcap capture handles (`wpcap.dll`).
    Wpcap,
    /// DirectComposition visual tree + Metal sync (`dcomp.dll`).
    DComp,
    /// OpenCL object tables (`opencl.dll` — contexts, queues, buffers, programs).
    OpenCl,
    /// Direct2D COM tables (`d2d1.dll` — factories, geometries, brushes, targets).
    D2D1,
    /// HLSL/DXBC compiler `ID3DBlob` tables (`d3dcompiler_*.dll`).
    D3DCompiler,
    /// DXGI factory/adapter/output/swapchain COM tables (`dxgi.dll`).
    Dxgi,
    /// DirectWrite font collection and text layout COM tables (`dwrite.dll`).
    DWrite,
    /// XAudio2/X3DAudio/XAPOFX voice graph and mixer (`xaudio2_*.dll`).
    XAudio2,
    /// Media Foundation / DMO / DXVA2 COM tables (`mfplat.dll`, `mfreadwrite.dll`, etc.).
    Mf,
    /// Vulkan 1.x runtime backed by `safe-metal` + `naga` (`vulkan-1.dll`, `winevulkan.dll`).
    Vulkan,
    /// OpenGL 3.3 on Metal (`opengl32.dll`, the contexts of its core profile).
    Gl,
    /// CLR hosting: runtime version, host objects and the `fusion` cache view
    /// (`mscoree.dll`, `mscorwks.dll`, `clr.dll`, `fusion.dll`).
    Clr,
    /// Windows Runtime objects: `HSTRING`-backed class instances, activation
    /// factories, async operations, and the XAML element tree
    /// (`combase.dll`, the 10 companion DLLs, the 28 `windows.*.dll`
    /// activation servers).
    Winrt,
    /// D3D12 objects, descriptors, pipelines and recorded command lists
    /// (`d3d12.dll`, `d3d12core.dll`).
    D3D12,
    /// Direct3D 11 device/resource/context COM tables (`d3d11.dll`).
    D3D11,
    /// Direct3D 10 / 10.1 device facade over D3D11 (`d3d10.dll`,
    /// `d3d10_1.dll`, `d3d10core.dll`).
    D3D10,
    /// Cross-process IPC handles: pipe ends, section handles and views, the
    /// `HANDLE_FLAG_INHERIT` set, and the `STARTF_USESTDHANDLES` overrides.
    ///
    /// The *objects* live in the process-wide registry (`crate::ipc`); this
    /// slot is the per-session handle table that points at them.
    Ipc,
    /// Service Control Manager handle table and the running service
    /// dispatcher (`advapi32.dll` service surface).
    Services,
    /// Simple MAPI sessions and the composed `mailto:` URLs (`mapi32.dll`).
    Mapi,
    /// DDEML instance, string/data handles and conversations (`user32.dll`
    /// `Dde*` surface — `mshtml`/`ieframe`/`hhctrl` import it at load time).
    Dde,
    /// COM file dialogs and their shell items (`comdlg32.dll`).
    ItemDialogs,
    /// Edge WebView2 object graph (`WebView2Loader.dll` — environments,
    /// controllers, web views and their settings).
    WebView2,
    /// In-flight `IPHLPAPI.dll` notifications (`NotifyAddrChange` requests a
    /// guest armed with an `OVERLAPPED`).
    Iphlpapi,
    /// Server sessions, URL groups and request queues (`httpapi.dll`).
    Httpapi,
}

impl DllId {
    /// Every variant, in declaration order (not slot order — see `dll_slot`).
    ///
    /// Hand-kept since `strum` was dropped: a new variant must be appended
    /// here too. The assertion after this impl catches a duplicate; a
    /// missing entry is not a compile error (its slot falls outside
    /// [`DllStateMap`] and `set`/`get` report it at runtime instead).
    pub const ALL: [Self; 50] = [
        Self::Console,
        Self::Window,
        Self::D3D9,
        Self::Pthread,
        Self::Gdi,
        Self::Present,
        Self::Clipboard,
        Self::Registry,
        Self::DragDrop,
        Self::Ws2,
        Self::Advapi32,
        Self::Winmm,
        Self::Wininet,
        Self::Winhttp,
        Self::DInput8,
        Self::Secur32,
        Self::Bcrypt,
        Self::Audio,
        Self::OsFloor,
        Self::DeviceStubs,
        Self::Winspool,
        Self::CtApi,
        Self::DxCore,
        Self::Qcap,
        Self::GraphicsCapture,
        Self::LocalSpl,
        Self::Wpcap,
        Self::DComp,
        Self::OpenCl,
        Self::D2D1,
        Self::D3DCompiler,
        Self::Dxgi,
        Self::DWrite,
        Self::XAudio2,
        Self::Mf,
        Self::Vulkan,
        Self::Gl,
        Self::Clr,
        Self::Winrt,
        Self::D3D12,
        Self::D3D11,
        Self::D3D10,
        Self::Ipc,
        Self::Services,
        Self::Mapi,
        Self::Dde,
        Self::ItemDialogs,
        Self::WebView2,
        Self::Iphlpapi,
        Self::Httpapi,
    ];

    /// Number of variants — the slot-array length.
    pub const COUNT: usize = Self::ALL.len();
}

/// Lazy DLL state storage. Fixed-size array, zero per-call overhead.
///
/// Each slot is `Option<Box<dyn Any + Send>>` — a nullable fat pointer
/// (16 bytes) when unloaded. Access is a direct array index + one `TypeId`
/// compare. No hash, no indirect dispatch.
///
/// `WinApiState` is shared behind `Arc<Mutex<>>` and is **never cloned**.
/// Do not add `Clone` to this type or to [`WinApiState`].
///
/// # Adding a new DLL (alongside [`DllId`])
///
/// Add a variant to [`DllId`] and a match arm to [`dll_slot`]. The slot array
/// length is `DllId::COUNT` in both the struct definition and `new()`, so a
/// missing slot is a compile error rather than a silent empty slot.
pub struct DllStateMap {
    slots: [Option<Box<dyn Any + Send>>; DllId::COUNT],
}

// The struct field `slots: [Option<Box<dyn Any + Send>>; DllId::COUNT]`
// and the `new()` initializer share `DllId::COUNT`, so the enum and the
// array can never drift.

impl Default for DllStateMap {
    fn default() -> Self {
        Self::new()
    }
}

// `DllId::ALL` must map onto every slot exactly once: catches a duplicated
// entry at compile time.
const _: () = {
    let mut seen = [false; DllId::COUNT];
    let mut i = 0;
    while i < DllId::COUNT {
        let slot = dll_slot(DllId::ALL[i]).0;
        assert!(slot < DllId::COUNT, "DllId slot outside DllId::ALL");
        assert!(!seen[slot], "DllId listed twice in DllId::ALL");
        seen[slot] = true;
        i += 1;
    }
};

/// Map a [`DllId`] to its slot: the index into [`DllStateMap::slots`] and the
/// debug label, both from one match arm so they can never disagree.
///
/// This is the single authoritative `DllId` ↔ slot mapping — it replaces the
/// old `dll_index` + `slot_of` pair, which drifted (slot 14, `Winhttp`, had no
/// label and fell into `slot_of`'s `_ => "?"` arm). The match is exhaustive,
/// so a new variant without an arm is a compile error; the slot-array length
/// is [`DllId::COUNT`] in both the struct definition and `new()`, so the enum
/// and the array cannot drift either.
const fn dll_slot(id: DllId) -> (usize, &'static str) {
    match id {
        DllId::Console => (0, "console"),
        DllId::Window => (1, "window"),
        DllId::D3D9 => (2, "d3d9"),
        DllId::Pthread => (3, "pthread"),
        DllId::Gdi => (4, "gdi"),
        DllId::Present => (5, "present"),
        DllId::Clipboard => (6, "clipboard"),
        DllId::Registry => (7, "registry"),
        DllId::DragDrop => (8, "dragdrop"),
        DllId::Ws2 => (9, "ws2"),
        DllId::Advapi32 => (10, "advapi32"),
        DllId::Winmm => (11, "winmm"),
        DllId::Wininet => (12, "wininet"),
        DllId::Winhttp => (13, "winhttp"),
        DllId::DInput8 => (14, "dinput8"),
        DllId::Secur32 => (15, "secur32"),
        DllId::Bcrypt => (16, "bcrypt"),
        DllId::Audio => (17, "audio"),
        DllId::OsFloor => (18, "os_floor"),
        DllId::DeviceStubs => (19, "device_stubs"),
        DllId::Winspool => (20, "winspool"),
        DllId::CtApi => (21, "ctapi32"),
        DllId::DxCore => (22, "dxcore"),
        DllId::Qcap => (23, "qcap"),
        DllId::GraphicsCapture => (24, "graphicscapture"),
        DllId::LocalSpl => (25, "localspl"),
        DllId::Wpcap => (26, "wpcap"),
        DllId::DComp => (27, "dcomp"),
        DllId::OpenCl => (28, "opencl"),
        DllId::D3DCompiler => (29, "d3dcompiler"),
        DllId::Dxgi => (30, "dxgi"),
        DllId::DWrite => (31, "dwrite"),
        DllId::XAudio2 => (32, "xaudio2"),
        DllId::Mf => (33, "mf"),
        DllId::Vulkan => (34, "vulkan"),
        DllId::Gl => (48, "gl"),
        DllId::Clr => (35, "clr"),
        DllId::Winrt => (36, "winrt"),
        DllId::D3D12 => (37, "d3d12"),
        DllId::D2D1 => (38, "d2d1"),
        DllId::D3D11 => (39, "d3d11"),
        DllId::D3D10 => (40, "d3d10"),
        DllId::Ipc => (41, "ipc"),
        DllId::Services => (42, "services"),
        DllId::Mapi => (43, "mapi32"),
        DllId::Dde => (44, "dde"),
        DllId::ItemDialogs => (47, "comdlg32"),
        DllId::WebView2 => (45, "webview2"),
        DllId::Iphlpapi => (46, "iphlpapi"),
        DllId::Httpapi => (49, "httpapi"),
    }
}

impl std::fmt::Debug for DllStateMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Iterate the enum (declaration order equals slot order) so every
        // loaded slot is labelled by its own `dll_slot` arm — one source of
        // truth for both index and name.
        let loaded: Vec<&str> = DllId::ALL
            .into_iter()
            .filter_map(|id| {
                let (index, label) = dll_slot(id);
                self.slots
                    .get(index)
                    .and_then(Option::as_ref)
                    .map(|_| label)
            })
            .collect();
        f.debug_struct("DllStateMap")
            .field("loaded", &loaded)
            .finish()
    }
}

impl DllStateMap {
    /// All slots start unloaded. `DllId::COUNT` drives the array length, so a
    /// variant added without a matching slot here is a compile error.
    pub fn new() -> Self {
        Self {
            slots: [const { None }; DllId::COUNT],
        }
    }

    /// Fallible core of [`DllStateMap::get_or_init`]: heap-allocates a
    /// default on first call, like `get_or_init`, but reports the two
    /// programming-error cases — a slot index outside the array, or a
    /// [`DllId`] reused for a different state type — as `Err` instead of
    /// terminating mid-call. Valid callers never see them: `dll_slot` is
    /// exhaustive over in-range indices and each slot holds exactly one type,
    /// invariants pinned by the `dll_slot_round_trip_covers_every_variant`
    /// test.
    fn try_get_or_init<T: Default + Send + 'static>(&mut self, id: DllId) -> Result<&mut T> {
        let (index, label) = dll_slot(id);
        let slot = self.slots.get_mut(index).ok_or_else(|| {
            anyhow!(
                "{id:?} ({label}) maps to slot index {index}, outside the {count}-slot array",
                count = DllId::COUNT
            )
        })?;
        let boxed = slot.get_or_insert_with(|| Box::new(T::default()));
        boxed
            .as_mut()
            .downcast_mut::<T>()
            .ok_or_else(|| anyhow!("{id:?} ({label}) slot {index} holds a different state type"))
    }

    /// Access the state for `id`, heap-allocating a default on first call.
    ///
    /// # Aborts
    /// On the two programming errors [`DllStateMap::try_get_or_init`]
    /// reports — a [`DllId`] variant mapped outside the slot array, or reused
    /// for a different state type. Both are impossible for a valid build; the
    /// infallible signature is what the [`WinApiState`] accessors need.
    pub fn get_or_init<T: Default + Send + 'static>(&mut self, id: DllId) -> &mut T {
        match self.try_get_or_init(id) {
            Ok(state) => state,
            Err(_) => std::process::abort(),
        }
    }

    /// Read-only access — returns `None` if the slot was never initialised.
    pub fn get<T: 'static>(&self, id: DllId) -> Option<&T> {
        let boxed = self.slots.get(dll_slot(id).0)?.as_ref()?;
        boxed.as_ref().downcast_ref::<T>()
    }

    /// Mutable read access — `None` if the state was never initialized.
    pub fn get_mut<T: 'static>(&mut self, id: DllId) -> Option<&mut T> {
        let boxed = self.slots.get_mut(dll_slot(id).0)?.as_mut()?;
        boxed.as_mut().downcast_mut::<T>()
    }
}

/// Guest-visible primary-display dimensions.
///
/// The host window is created by winit in LOGICAL points on macOS (Retina),
/// so the honest guest contract is the monitor's point size: a frame rendered
/// at these dimensions is GPU-upscaled by the presenter across the full
/// physical window surface, exactly like a native HiDPI game rendering at
/// backing-store resolution would be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayMetrics {
    /// Primary-monitor width in logical points.
    pub width: i32,
    /// Primary-monitor height in logical points.
    pub height: i32,
    /// `(left, top, right, bottom)` of the part of the monitor that a maximized
    /// window covers: all of it but the host's menu bar and Dock.
    pub work_area: (i32, i32, i32, i32),
    /// The displays next to the primary one, in [`crate::monitors`].
    pub others: [Option<crate::monitors::Monitor>; crate::monitors::MAX_OTHERS],
}

impl DisplayMetrics {
    /// The historical fake desktop (`write_monitor_info` reported this before
    /// real host metrics were plumbed). Headless/persistent runs keep it so
    /// the micro-suite stays deterministic.
    pub const DEFAULT: Self = Self::new(1920, 1080);

    pub const fn new(width: i32, height: i32) -> Self {
        Self {
            width,
            height,
            work_area: (0, 0, width, height),
            others: [None; crate::monitors::MAX_OTHERS],
        }
    }

    /// Screen width as the unsigned value the SM_*/caps tables return
    /// (`u64` because every metric arm returns `u64`; negative dimensions are
    /// impossible from winit, so the fallback of 0 matches Windows' behavior
    /// for degenerate metrics).
    pub fn width_metric(self) -> u64 {
        u64::try_from(self.width).unwrap_or(0)
    }

    /// Screen height as the unsigned value the SM_*/caps tables return.
    pub fn height_metric(self) -> u64 {
        u64::try_from(self.height).unwrap_or(0)
    }

    /// HORZSIZE: screen width in millimeters at the DPI of the session
    /// (`px * 25.4 / dpi`, rounded half-up so the default 1920 keeps 508).
    pub fn width_mm(self) -> u64 {
        millimeters(self.width)
    }

    /// VERTSIZE: screen height in millimeters at the DPI of the session
    /// (rounded half-up so the default 1080 keeps 286).
    pub fn height_mm(self) -> u64 {
        millimeters(self.height)
    }
}

fn millimeters(pixels: i32) -> u64 {
    let (product, divisor) = (i64::from(pixels) * 254, i64::from(crate::dpi::dpi()) * 10);
    u64::try_from((product + divisor / 2) / divisor).unwrap_or(0)
}

impl Default for DisplayMetrics {
    fn default() -> Self {
        Self::DEFAULT
    }
}

pub struct WinApiState {
    /// Heap + FLS state.
    pub heap_state: HeapState,
    /// File I/O, VFS, and console stdin state.
    pub file_io: FileIoState,
    /// DLL loading and export resolution cache.
    pub module_state: ModuleState,
    /// Process-level state (error, registry, identity, misc).
    pub process: ProcessState,
    /// Guest-visible primary display dimensions (logical points on Retina).
    ///
    /// Set once at session init from the winit primary monitor; every fake
    /// dimension source (monitor info, system metrics, device caps, DEVMODE,
    /// clip cursor) reads it so the whole surface reports one geometry.
    pub display: DisplayMetrics,
    /// Kernel execution state (threading, sync, SEH).
    pub kernel: KernelState,
    /// Host → guest calls in flight, one per guest thread.
    ///
    /// A handler that has to run guest code (a WIC bitmap's `Lock`, a pthread
    /// init routine) returns to the guest with its own fake VA planted as the
    /// callee's return address, and is dispatched again when the callee comes
    /// back; this is where the private frame it left behind lives. See
    /// [`crate::guest_call`].
    pub(crate) guest_calls: crate::guest_call::GuestCallStack,
    /// On-demand state for optional WIE-hosted DLLs.
    ///
    /// External crates construct this once (empty map) and then reach slots
    /// only through the typed accessors below (`console()`, `window_state()`,
    /// `d3d9()`, …).
    pub dll_states: DllStateMap,
    /// Guest message queue behind its OWN mutex.
    ///
    /// The host (winit thread) posts input through this queue without ever
    /// locking the big `WinApiState` mutex that the guest thread holds during
    /// API-handler execution, so input events never block on guest work.
    pub message_queue: Arc<Mutex<present::MessageQueue>>,
}

// NOTE: WinApiState is deliberately not Clone. It lives behind
// Arc<Mutex<>> in the MT runtime and is never copied per thread.

// Manual Debug impl: Box<dyn FnMut + Send> does not implement Debug.
impl std::fmt::Debug for WinApiState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WinApiState")
            .field("heap_state", &self.heap_state)
            .field("file_io", &self.file_io)
            .field("dll_states", &self.dll_states)
            .field("module_state", &self.module_state)
            .field("process", &self.process)
            .field("display", &self.display)
            .field("kernel", &self.kernel)
            .field("guest_calls", &self.guest_calls)
            .field("message_queue", &self.message_queue)
            .finish()
    }
}

// Manual Clone impl: Box<dyn FnMut + Send> does not implement Clone.
// ── DLL state accessors ─────────────────────────────────────────────────
//
// When adding a new DLL, add a pair of methods here (mut + try_)
// and a variant to [`DllId`]. That is the only change needed.
impl WinApiState {
    /// Absorb the ACTIVE engine's GS-relative TEB last-error slot into the
    /// ACTIVE thread's per-thread slot and refresh the `process.last_error`
    /// alias.
    ///
    /// Called before host API dispatch, under the WinAPI lock with `active`
    /// set to the thread that owns the engine: the in-guest `SetLastError`
    /// stub writes the engine's TEB slot directly (a pure guest memory store,
    /// no host stop), so the slot may hold a newer value than this thread last
    /// published. Host handlers that READ `process.last_error` as input
    /// (`WSAGetLastError`, `GetLastError` when not stubbed, …) must observe
    /// that guest-side value. The engine's GS base binds the read to the
    /// ACTIVE thread's own TEB page — the primary engine keeps the fixed
    /// `GS_BASE`, each worker engine is bound to its own `PerThreadTeb` page
    /// at spawn — so a peer thread's stub write can never race this read.
    pub fn absorb_guest_last_error(&mut self, engine: &mut dyn CpuEngine) {
        let teb_va = engine.gs_base();
        let mut last_error_bytes = [0_u8; 4];
        if engine
            .mem_read(teb_va + TEB_LAST_ERROR_OFFSET, &mut last_error_bytes)
            .is_err()
        {
            // Best-effort: the TEB page is always mapped for the real layout.
            return;
        }
        let guest_error = u32::from_le_bytes(last_error_bytes);
        self.kernel.threads.active.last_error = guest_error;
        self.process.last_error = guest_error;
    }

    /// Publish the ACTIVE thread's last-error into the ACTIVE engine's
    /// GS-relative TEB slot.
    ///
    /// Folds any `process.last_error` handler writes into the active thread's
    /// slot first, then writes the slot value into the TEB page the engine is
    /// bound to (`engine.gs_base() + TEB_LAST_ERROR_OFFSET`). Called after
    /// host API dispatch; at thread-activation boundaries callers first
    /// refresh the alias from the active slot (`process.last_error =
    /// threads.active.last_error`) because the alias still holds the PREVIOUS
    /// thread's value there and must not overwrite the newly active thread's
    /// slot. Every write lands in the ACTIVE thread's own TEB page: the
    /// primary engine writes the fixed `GS_BASE` page, each worker engine its
    /// own `PerThreadTeb` page — never one shared mirror.
    pub fn publish_last_error_to_guest(&mut self, engine: &mut dyn CpuEngine) {
        let threads = &mut self.kernel.threads;
        threads.active.last_error = self.process.last_error;
        let last_error = threads.active.last_error;
        let teb_va = engine.gs_base();
        let last_error_bytes = last_error.to_le_bytes();
        // Best-effort: the TEB page is always mapped for the real layout.
        drop(engine.mem_write(teb_va + TEB_LAST_ERROR_OFFSET, &last_error_bytes));
    }

    /// Flush buffered Stream-mode console output to the host terminal.
    /// Called at frame boundaries (Sleep, _getch, etc.) so multiple
    /// WriteConsole calls within one frame render atomically.
    pub fn flush_console(&mut self) {
        // get_or_init is fine — if the console state hasn't been allocated
        // yet there's nothing to flush, and allocating an empty state is cheap.
        self.console().flush_stream_output();
    }

    /// Drain file data the session still holds (mapped views, buffered
    /// handles never closed) to the host at process exit.
    pub fn flush_files_at_exit(&mut self, engine: &mut dyn CpuEngine) {
        crate::kernel32::file_io::coherence::flush_all_at_exit(engine, self);
    }

    /// Mutable access — lazy-initialises on first call.
    pub fn console(&mut self) -> &mut console::ConsoleState {
        self.dll_states
            .get_or_init::<console::ConsoleState>(DllId::Console)
    }
    /// Mutable access to window state (windows, focus/capture, menus).
    pub fn window_state(&mut self) -> &mut WindowState {
        self.dll_states.get_or_init::<WindowState>(DllId::Window)
    }

    pub(crate) fn desktop(&mut self) -> &mut crate::desktop::DesktopState {
        &mut self.window_state().desktop
    }

    /// Mutable read-only-fallback access — `None` if never initialized (the
    /// mirror sync's write-back path).
    pub fn try_window_state_mut(&mut self) -> Option<&mut WindowState> {
        self.dll_states.get_mut::<WindowState>(DllId::Window)
    }

    /// Lock the guest message queue, recovering from a poisoned mutex.
    ///
    /// Records the acquisition for the debug-only lock-order assertion
    /// ([`crate::lock_order`]). The guest-side route is always taken with the
    /// big `WinApiState` already held (`&self`), which is what makes
    /// `State → Queue` the order rather than a convention; the host-side post
    /// takes the bare `Arc` instead (`RuntimeSession::post_message`) and so
    /// records only `Queue`, which is legal.
    pub fn lock_message_queue(&self) -> crate::lock_order::Ordered<'_, present::MessageQueue> {
        let scope = crate::lock_order::enter(crate::lock_order::Lock::Queue);
        let guard = self
            .message_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::lock_order::Ordered::wrap(scope, guard, &self.message_queue)
    }

    /// Guest thread that owns `window_handle` — the queue its posted messages
    /// land in. `None` when the window is unknown or was created without a
    /// recorded owner (`WindowRecord::owner_tid == 0`), in which case posting
    /// falls back to the calling thread's own queue.
    #[must_use]
    pub fn window_owner_tid(&self, window_handle: crate::handles::Hwnd) -> Option<u32> {
        self.try_window_state()
            .and_then(|window_state| {
                window_state
                    .windows
                    .iter()
                    .find(|window| window.handle == window_handle)
            })
            .map(|window| window.owner_tid)
            .filter(|owner_tid| *owner_tid != 0)
    }

    /// Queue one message for the thread that owns `window_handle`, falling
    /// back to the calling thread's own queue.
    ///
    /// The single guest-side posting entry point: the owner tid comes from the
    /// window records (authoritative) and NOT from the queue's routing mirror,
    /// which exists only for host posts that cannot take this lock.
    pub fn post_message(
        &mut self,
        window_handle: crate::handles::Hwnd,
        message: u32,
        word_parameter: u64,
        long_parameter: u64,
    ) -> anyhow::Result<()> {
        let current_tid = self.kernel.threads.current_tid();
        let tid = self.window_owner_tid(window_handle).unwrap_or(current_tid);
        self.lock_message_queue().push_to(
            tid,
            window_handle,
            message,
            word_parameter,
            long_parameter,
        )
    }

    /// Point the message queue's wake hub at [`SyncState::wake_hub`].
    ///
    /// Called once at session init, before any guest thread runs.
    pub fn wire_wake_hub(&mut self) {
        let hub = self.kernel.sync.wake_hub.clone();
        hub.publish();
        self.lock_message_queue().wake = hub;
    }

    /// Mutable access to D3D9 state (devices, textures, surfaces).
    pub fn d3d9(&mut self) -> &mut D3D9State {
        self.dll_states.get_or_init::<D3D9State>(DllId::D3D9)
    }
    /// Mutable access to pthread state (condvars, wait queues).
    pub fn pthread(&mut self) -> &mut pthread::PthreadState {
        self.dll_states
            .get_or_init::<pthread::PthreadState>(DllId::Pthread)
    }

    /// Mutable access to GDI state (DC records, DIB sections).
    pub fn gdi_state(&mut self) -> &mut gdi32::GdiState {
        self.dll_states.get_or_init::<gdi32::GdiState>(DllId::Gdi)
    }

    /// Run `f` with the font engine taken out of GDI state, putting it back
    /// unconditionally when `f` returns — including on early `return`s inside
    /// `f`, which would silently drop the engine from `gdi_state` under the
    /// manual take/put idiom.
    ///
    /// The engine is taken out so the paint/measure/hit-test bodies can pass
    /// `&mut state` and `&mut FontEngine` side by side (a plain field cannot
    /// be split-borrowed alongside `state`); the helper makes the put-back
    /// structural. Safe under the single shared `WinApiState` mutex: every
    /// API handler — the caller and any concurrent one on another host
    /// thread — runs while holding it, so the take and the put cannot
    /// interleave.
    /// Borrow-split access to the font engine: hand out `&mut WinApiState` and
    /// `&mut FontEngine` at once, which the borrow checker cannot express
    /// directly, by taking the engine out and putting it back.
    ///
    /// Not unwind-safe, and deliberately so: the take/put has no RAII guard, so a
    /// panicking `f` would drop the engine's four caches and leave defaults
    /// behind. That cannot happen in a shipped binary — `[profile.release]` sets
    /// `panic = "abort"`, so a panic aborts the process rather than unwinding,
    /// and nothing in production wraps a handler in `catch_unwind`. The caches
    /// die with the process.
    ///
    /// Do not "fix" this with a drop guard without first removing
    /// `panic = "abort"`: that would trade a real property (a handler panic is
    /// never survivable) for one that is not needed.
    pub fn with_font_engine<T>(
        &mut self,
        f: impl FnOnce(&mut Self, &mut gdi32::FontEngine) -> T,
    ) -> T {
        let mut font_engine = std::mem::take(&mut self.gdi_state().font_engine);
        let result = f(self, &mut font_engine);
        self.gdi_state().font_engine = font_engine;
        result
    }

    /// Mutable access to present state (compositing surfaces, frame publishing).
    pub fn present(&mut self) -> &mut present::PresentState {
        self.dll_states
            .get_or_init::<present::PresentState>(DllId::Present)
    }

    /// Mutable access to the process clipboard.
    pub fn clipboard(&mut self) -> &mut ClipboardStore {
        self.dll_states
            .get_or_init::<ClipboardStore>(DllId::Clipboard)
    }

    /// Mutable access to the DDEML handle tables (`user32.dll` `Dde*`).
    pub fn dde(&mut self) -> &mut DdeState {
        self.dll_states.get_or_init::<DdeState>(DllId::Dde)
    }

    /// Mutable access to the registry hive state (values + persistence).
    pub fn registry(&mut self) -> &mut crate::registry::RegistryState {
        self.dll_states
            .get_or_init::<crate::registry::RegistryState>(DllId::Registry)
    }

    /// Mutable access to the shell drag-drop list (`WM_DROPFILES`).
    ///
    /// The host winit thread stores dropped paths here; the guest's
    /// `DragQueryFileA/W` / `DragQueryPoint` / `DragFinish` handlers read and
    /// clear it.
    pub fn drag_drop(&mut self) -> &mut DragDropState {
        self.dll_states
            .get_or_init::<DragDropState>(DllId::DragDrop)
    }

    /// Mutable access to the Winsock socket table (guest `SOCKET` → host
    /// socket). Lazy: allocated on first `WS2_32` call.
    pub fn ws2(&mut self) -> &mut crate::ws2_32::Ws2State {
        self.dll_states
            .get_or_init::<crate::ws2_32::Ws2State>(DllId::Ws2)
    }

    /// Mutable access to the CryptoAPI provider/hash handle tables. Lazy:
    /// allocated on the first `Crypt*` call.
    pub fn crypto(&mut self) -> &mut crate::advapi32::crypt::CryptState {
        self.dll_states
            .get_or_init::<crate::advapi32::crypt::CryptState>(DllId::Advapi32)
    }

    /// Mutable access to the WINMM timer/audio handle tables. Lazy:
    /// allocated on first `WINMM` call.
    pub fn winmm(&mut self) -> &mut crate::winmm::WinmmState {
        self.dll_states
            .get_or_init::<crate::winmm::WinmmState>(DllId::Winmm)
    }

    /// Pop due WINMM timers for `now_tick`.
    ///
    /// Delegates to [`crate::winmm::WinmmState::pop_due_timers`]. One-shot
    /// timers are removed, periodic timers are re-armed (`due += delay`).
    /// See `winmm::WinmmTimerRecord` for reentrancy notes.
    pub fn pop_due_timers(&mut self, now_tick: u32) -> Vec<crate::winmm::DueTimer> {
        self.winmm().pop_due_timers(now_tick)
    }

    /// Read-only WINMM state (timer wheel + period), `None` before the DLL
    /// state is initialized. The pump's park loops use this to bound their
    /// waits by the next due guest timer without taking `&mut`.
    #[must_use]
    pub fn winmm_ref(&self) -> Option<&crate::winmm::WinmmState> {
        self.dll_states
            .get::<crate::winmm::WinmmState>(crate::DllId::Winmm)
    }

    /// Pop the next due WINMM timer for `now_tick`, if any.
    ///
    /// The pump uses this to dispatch at most one timer per boundary while a
    /// guest callback is in flight.
    pub fn pop_next_due_timer(&mut self, now_tick: u32) -> Option<crate::winmm::DueTimer> {
        self.winmm().pop_next_due_timer(now_tick)
    }

    /// Mutable access to the Internet/HTTP handle tables. Lazy: allocated on
    /// first `WININET` call.
    pub fn wininet(&mut self) -> &mut crate::wininet::WininetState {
        self.dll_states
            .get_or_init::<crate::wininet::WininetState>(DllId::Wininet)
    }

    /// Mutable access to the WinHTTP handle table. Lazy: allocated on first
    /// `WINHTTP` call.
    pub fn winhttp(&mut self) -> &mut crate::winhttp::WinhttpState {
        self.dll_states
            .get_or_init::<crate::winhttp::WinhttpState>(DllId::Winhttp)
    }

    /// Mutable access to SSPI credential/context tables. Lazy: allocated on
    /// first `SECUR32`/`SSPICLI` call.
    pub fn secur32(&mut self) -> &mut crate::secur32::Secur32State {
        self.dll_states
            .get_or_init::<crate::secur32::Secur32State>(DllId::Secur32)
    }

    /// Mutable access to CNG algorithm/hash tables. Lazy: allocated on first
    /// `BCRYPT` call.
    pub fn bcrypt(&mut self) -> &mut crate::bcrypt::BcryptState {
        self.dll_states
            .get_or_init::<crate::bcrypt::BcryptState>(DllId::Bcrypt)
    }

    /// Mutable access to MMCSS/audio handle tables. Lazy: allocated on first
    /// `AVRT`/`MMDEVAPI`/`DSOUND` call.
    pub fn audio(&mut self) -> &mut crate::audio::AudioState {
        self.dll_states
            .get_or_init::<crate::audio::AudioState>(DllId::Audio)
    }

    /// Mutable access to IOCP, named pipe, threadpool, and job object tables.
    /// Lazy: allocated on first `KERNEL32` OS-floor call.
    pub fn os_floor(&mut self) -> &mut crate::kernel32::os_floor::OsFloorState {
        self.dll_states
            .get_or_init::<crate::kernel32::os_floor::OsFloorState>(DllId::OsFloor)
    }

    /// The session's cross-process IPC handle table (pipe ends, section
    /// views, the inherit set, std-handle overrides).
    pub fn ipc(&mut self) -> &mut crate::ipc::IpcState {
        self.dll_states
            .get_or_init::<crate::ipc::IpcState>(DllId::Ipc)
    }

    /// The session's Service Control Manager handles and dispatcher state.
    pub fn services(&mut self) -> &mut crate::advapi32::services::ServicesState {
        self.dll_states
            .get_or_init::<crate::advapi32::services::ServicesState>(DllId::Services)
    }

    /// Mutable access to WLAN/Bluetooth/SCard/ODBC handle tables.
    pub fn devices(&mut self) -> &mut crate::device_stubs::DeviceState {
        self.dll_states
            .get_or_init::<crate::device_stubs::DeviceState>(DllId::DeviceStubs)
    }

    /// OpenCL object tables (`opencl.dll` — contexts, command queues, memory
    /// objects, programs, kernels, samplers, and events).
    pub fn opencl(&mut self) -> &mut crate::opencl::OpenClState {
        self.dll_states
            .get_or_init::<crate::opencl::OpenClState>(DllId::OpenCl)
    }

    /// Mutable access to local print provider state (`localspl.dll`).
    pub fn localspl(&mut self) -> &mut crate::localspl::LocalSplState {
        self.dll_states
            .get_or_init::<crate::localspl::LocalSplState>(DllId::LocalSpl)
    }

    /// Mutable access to print spooler handles and jobs.
    pub fn winspool(&mut self) -> &mut crate::winspool::WinspoolState {
        self.dll_states
            .get_or_init::<crate::winspool::WinspoolState>(DllId::Winspool)
    }

    /// Mutable access to CT-API smart-card terminal sessions.
    pub fn ctapi(&mut self) -> &mut crate::ctapi32::CtApiState {
        self.dll_states
            .get_or_init::<crate::ctapi32::CtApiState>(DllId::CtApi)
    }

    /// Mutable access to Simple MAPI sessions and the composed `mailto:` URLs.
    pub fn mapi(&mut self) -> &mut crate::mapi32::MapiState {
        self.dll_states
            .get_or_init::<crate::mapi32::MapiState>(DllId::Mapi)
    }

    /// The Edge WebView2 object graph (`WebView2Loader.dll`).
    ///
    /// The objects live in guest memory and are addressed by their guest VA, so
    /// this state is the host-side half: reference counts, the controller
    /// geometry and the renderer handle of each view.
    pub fn webview2(&mut self) -> &mut crate::webview2::WebView2State {
        self.dll_states
            .get_or_init::<crate::webview2::WebView2State>(DllId::WebView2)
    }

    /// The HTTP server of this process (`httpapi.dll`).
    pub(crate) fn httpapi(&mut self) -> &mut crate::httpapi::HttpState {
        self.dll_states.get_or_init(DllId::Httpapi)
    }

    /// The `IPHLPAPI.dll` notification requests currently in flight — the ones
    /// `NotifyAddrChange` armed with a guest `OVERLAPPED` and
    /// `CancelIPChangeNotify` completes.
    pub fn iphlpapi(&mut self) -> &mut crate::iphlpapi::IphlpapiState {
        self.dll_states
            .get_or_init::<crate::iphlpapi::IphlpapiState>(DllId::Iphlpapi)
    }

    /// Mutable access to `d3dcompiler_*.dll` `ID3DBlob` state.
    pub fn d3dcompiler(&mut self) -> &mut crate::d3dcompiler::D3dCompilerState {
        self.dll_states
            .get_or_init::<crate::d3dcompiler::D3dCompilerState>(DllId::D3DCompiler)
    }

    /// Mutable access to Direct2D COM state (`d2d1.dll`).
    pub fn d2d1(&mut self) -> &mut crate::d2d1::D2D1State {
        self.dll_states
            .get_or_init::<crate::d2d1::D2D1State>(DllId::D2D1)
    }

    /// Mutable access to DXGI COM state (`dxgi.dll`).
    pub fn dxgi(&mut self) -> &mut crate::dxgi::DxgiState {
        self.dll_states
            .get_or_init::<crate::dxgi::DxgiState>(DllId::Dxgi)
    }

    /// Mutable access to DirectWrite COM state (`dwrite.dll`).
    pub fn dwrite(&mut self) -> &mut crate::dwrite::DWriteState {
        self.dll_states
            .get_or_init::<crate::dwrite::DWriteState>(DllId::DWrite)
    }

    /// Mutable access to XAudio2/X3DAudio voice graph and mixer state.
    pub fn xaudio2(&mut self) -> &mut crate::xaudio2::XAudio2State {
        self.dll_states
            .get_or_init::<crate::xaudio2::XAudio2State>(DllId::XAudio2)
    }

    /// Mutable access to Media Foundation / DMO / DXVA2 COM state.
    pub fn mf(&mut self) -> &mut crate::mf::MfState {
        self.dll_states.get_or_init::<crate::mf::MfState>(DllId::Mf)
    }

    /// Mutable access to Vulkan runtime state (`vulkan-1.dll`, `winevulkan.dll`).
    pub fn vulkan(&mut self) -> &mut crate::vulkan::VulkanState {
        self.dll_states
            .get_or_init::<crate::vulkan::VulkanState>(DllId::Vulkan)
    }

    /// The OpenGL contexts that draw with Metal.
    pub(crate) fn gl(&mut self) -> &mut crate::gl::GlState {
        self.dll_states.get_or_init::<crate::gl::GlState>(DllId::Gl)
    }

    /// Mutable access to CLR hosting state (`mscoree.dll`, `fusion.dll`).
    pub fn clr(&mut self) -> &mut crate::clr::ClrState {
        self.dll_states
            .get_or_init::<crate::clr::ClrState>(DllId::Clr)
    }

    /// Mutable access to D3D12 objects, descriptors and recorded command lists
    /// (`d3d12.dll`, `d3d12core.dll`). Lazy: allocated on the first D3D12 call.
    pub fn d3d12(&mut self) -> &mut crate::d3d12::D3D12State {
        self.dll_states
            .get_or_init::<crate::d3d12::D3D12State>(DllId::D3D12)
    }

    /// Mutable access to Windows Runtime objects and the XAML element tree
    /// (`combase.dll`, the companion DLLs, the `windows.*.dll` servers).
    pub fn winrt(&mut self) -> &mut crate::winrt::WinrtState {
        self.dll_states
            .get_or_init::<crate::winrt::WinrtState>(DllId::Winrt)
    }

    /// Mutable access to Direct3D 11 state (`d3d11.dll`).
    pub fn d3d11(&mut self) -> &mut crate::d3d11::D3d11State {
        self.dll_states
            .get_or_init::<crate::d3d11::D3d11State>(DllId::D3D11)
    }

    /// Direct3D 11 state when the guest already created a device, without
    /// creating the slot — the probe a boundary uses when it must not allocate.
    pub fn try_d3d11(&mut self) -> Option<&mut crate::d3d11::D3d11State> {
        self.dll_states
            .get_mut::<crate::d3d11::D3d11State>(DllId::D3D11)
    }

    /// Mutable access to Direct3D 10 state (`d3d10.dll` / `d3d10_1.dll` /
    /// `d3d10core.dll`).
    pub fn d3d10(&mut self) -> &mut crate::d3d10::D3d10State {
        self.dll_states
            .get_or_init::<crate::d3d10::D3d10State>(DllId::D3D10)
    }

    /// Mutable access to DirectComposition visual tree state (`dcomp.dll`).
    pub fn dcomp(&mut self) -> &mut crate::dcomp::DCompState {
        self.dll_states
            .get_or_init::<crate::dcomp::DCompState>(DllId::DComp)
    }

    /// Mutable access to DXCore COM adapter refcounts.
    pub fn dxcore(&mut self) -> &mut crate::dxcore::DxCoreState {
        self.dll_states
            .get_or_init::<crate::dxcore::DxCoreState>(DllId::DxCore)
    }

    /// Mutable access to the COM file dialogs of `comdlg32.dll`.
    pub(crate) fn item_dialogs(&mut self) -> &mut crate::comdlg32::item_dialog::ItemDialogState {
        self.dll_states
            .get_or_init::<crate::comdlg32::item_dialog::ItemDialogState>(DllId::ItemDialogs)
    }

    /// Mutable access to QCAP capture graph COM objects.
    pub fn qcap(&mut self) -> &mut crate::qcap::QcapState {
        self.dll_states
            .get_or_init::<crate::qcap::QcapState>(DllId::Qcap)
    }

    /// Mutable access to GraphicsCapture WinRT activation factories.
    pub fn graphics_capture(&mut self) -> &mut crate::graphicscapture::GraphicsCaptureState {
        self.dll_states
            .get_or_init::<crate::graphicscapture::GraphicsCaptureState>(DllId::GraphicsCapture)
    }

    /// Mutable access to the WinPcap capture handle tables.
    pub fn wpcap(&mut self) -> &mut crate::wpcap::WpcapState {
        self.dll_states
            .get_or_init::<crate::wpcap::WpcapState>(DllId::Wpcap)
    }

    /// Read-only access — returns `None` if the state was never initialised.
    /// Use when the caller only holds `&Self`.
    pub fn try_console(&self) -> Option<&console::ConsoleState> {
        self.dll_states.get::<console::ConsoleState>(DllId::Console)
    }
    /// Read-only access — returns `None` if the state was never initialised.
    pub fn try_window_state(&self) -> Option<&WindowState> {
        self.dll_states.get::<WindowState>(DllId::Window)
    }
    /// Read-only access — returns `None` if the state was never initialised.
    pub fn try_d3d9(&self) -> Option<&D3D9State> {
        self.dll_states.get::<D3D9State>(DllId::D3D9)
    }
    /// Read-only access — returns `None` if the state was never initialised.
    pub fn try_pthread(&self) -> Option<&pthread::PthreadState> {
        self.dll_states.get::<pthread::PthreadState>(DllId::Pthread)
    }
    /// Read-only access — returns `None` if the state was never initialised.
    pub fn try_gdi_state(&self) -> Option<&gdi32::GdiState> {
        self.dll_states.get::<gdi32::GdiState>(DllId::Gdi)
    }
    /// Read-only access — returns `None` if the state was never initialised.
    pub fn try_present(&self) -> Option<&present::PresentState> {
        self.dll_states.get::<present::PresentState>(DllId::Present)
    }

    /// Mutable access to the DirectInput8 COM objects, per-device data
    /// formats, and in-flight enumerations. Lazy: allocated on the first
    /// `dinput8.dll` call.
    pub fn dinput8(&mut self) -> &mut crate::dinput::DInputState {
        self.dll_states
            .get_or_init::<crate::dinput::DInputState>(DllId::DInput8)
    }

    /// Read-only DirectInput8 state — `None` before the DLL is initialised.
    #[must_use]
    pub fn try_dinput8(&self) -> Option<&crate::dinput::DInputState> {
        self.dll_states
            .get::<crate::dinput::DInputState>(DllId::DInput8)
    }

    /// Rebuild the presenter-side window mirror from the current window
    /// state — called from [`Self::sync_window_mirror_if_dirty`] (the
    /// `HandlerContext::finish` seam) and by host-side mutators that bypass
    /// the handler path (the GUI `resize_window`). See
    /// `present::window_mirror`.
    ///
    /// Mirrors only what the host reads: geometry/visibility/title/menu/
    /// tracking per record, focus, capture, and the menu-dirty gate. The
    /// projection rebuild runs only after a mutation site bumped the rev.
    pub fn sync_window_mirror_if_dirty(&mut self) {
        let mirror_dirty = self.try_window_state().is_some_and(|window_state| {
            window_state.window_mirror_rev != window_state.window_mirror_synced_rev
        });
        if !mirror_dirty {
            return;
        }
        self.sync_window_mirror();
    }

    /// Unconditionally rebuild the presenter-side window mirror from the
    /// current window state (see [`Self::sync_window_mirror_if_dirty`]).
    pub fn sync_window_mirror(&mut self) {
        let Some(window_state) = self.try_window_state() else {
            return;
        };
        let windows: Vec<present::MirrorWindow> = window_state
            .windows
            .iter()
            .map(|window| present::MirrorWindow {
                handle: window.handle,
                parent: window.parent_handle,
                x: window.x,
                y: window.y,
                width: window.width,
                height: window.height,
                visible: window.visible,
                title: window.title.clone(),
                menu_handle: window.menu_handle,
                mouse_tracking: window.mouse_tracking,
                style: window.style,
                guest_frame: window.flags.contains(window::WindowFlags::GUEST_FRAME),
                owned: window_state
                    .window_long_ptr_values
                    .iter()
                    .any(|&(handle, index, owner)| {
                        handle == window.handle.as_u64()
                            && index == crate::user32::GWLP_HWNDPARENT_INDEX
                            && owner != 0
                    }),
            })
            .collect();
        let (focus, capture, menu_dirty) = (
            window_state.focus_window_handle,
            window_state.capture_window_handle,
            window_state.menu_dirty,
        );
        let synced_rev = window_state.window_mirror_rev;
        // The pointer flag lives on the guest threads, not in the window
        // records — composed here so the presenter reads one plain bool.
        let cursor_hidden = self.cursor_hidden();
        let present = self.present();
        if present
            .channel
            .sync_window_mirror(windows, focus, capture, menu_dirty, cursor_hidden)
        {
            present.top_level_visibility_changed();
        }
        if let Some(window_state) = self.try_window_state_mut() {
            window_state.window_mirror_synced_rev = synced_rev;
        }
    }

    /// Drain the host's pending keyboard writes into the guest keyboard-state
    /// array — called by the guest keyboard-state readers (under the big
    /// lock they already hold) so host `set_key_state` writes reach the
    /// guest without ever taking that lock host-side.
    pub fn drain_key_writes(&mut self) {
        let writes = self.present().channel.drain_key_writes();
        if writes.is_empty() {
            return;
        }
        let window_state = self.window_state();
        // shortcut: a held Shift/Ctrl/Alt also reads as its left key, whichever
        // side it is; upgrade when a guest needs the right one.
        let writes = writes.into_iter().flat_map(|(vk, pressed)| {
            let left = match vk {
                0x10 => Some(0xA0), // VK_SHIFT, VK_LSHIFT
                0x11 => Some(0xA2), // VK_CONTROL, VK_LCONTROL
                0x12 => Some(0xA4), // VK_MENU, VK_LMENU
                _ => None,
            };
            [Some(vk), left]
                .into_iter()
                .flatten()
                .map(move |vk| (vk, pressed))
        });
        for (vk, pressed) in writes {
            if let Some(key) = window_state.keyboard_state.get_mut(usize::from(vk)) {
                if pressed {
                    *key |= 0x80;
                } else {
                    *key &= !0x80;
                }
            }
        }
    }

    /// Read the latest host-pushed cursor position in guest-logical screen
    /// pixels — called by the `GetCursorPos` reader under the big lock it
    /// already holds. A copy, NOT a drain (`None` until the first host
    /// push, which the handler reports as the legacy `(0, 0)`).
    pub fn cursor_pos(&mut self) -> Option<(i32, i32)> {
        self.present().channel.cursor_pos()
    }

    /// The calling thread's cursor handle (`SetCursor`/`GetCursor`), or `0`
    /// when the thread has never selected one.
    ///
    /// Per-thread, exactly like the Win32 thread cursor: `SetCursor` sets the
    /// shape for the CURRENT thread. The host projection composes across
    /// threads in [`Self::cursor_hidden`] instead of picking one, so a
    /// worker's `SetCursor(NULL)` cannot be lost when the scheduler switches.
    #[must_use]
    pub fn active_cursor(&self) -> u64 {
        self.kernel.threads.active.cursor.unwrap_or(0)
    }

    /// Record the calling thread's cursor handle (`SetCursor`) and return the
    /// PREVIOUS one, which is what the API returns.
    ///
    /// The handle is stored as `Some(cursor)` even when it is `NULL`: the
    /// guest's explicit `SetCursor(NULL)` is the documented hide, while
    /// `None` (never called) means the class cursor still applies.
    pub fn set_active_cursor(&mut self, cursor: u64) -> u64 {
        self.kernel
            .threads
            .active
            .cursor
            .replace(cursor)
            .unwrap_or(0)
    }

    /// `ShowCursor`: add `delta` to the calling thread's display counter and
    /// return the new value (`ShowCursor` returns the new count, and the
    /// pointer is displayed while it is `>= 0`).
    pub fn adjust_cursor_show_count(&mut self, delta: i32) -> i32 {
        let thread = &mut self.kernel.threads.active;
        thread.cursor_show_count = thread.cursor_show_count.saturating_add(delta);
        thread.cursor_show_count
    }

    /// Whether the guest has asked for the pointer to be hidden — the composed
    /// `SetCursor(NULL)` OR `ShowCursor` count `<` 0 answer the presenter
    /// mirrors.
    ///
    /// The cursor is one system object, so the answer is the union over the
    /// guest's threads rather than whatever the ACTIVE thread happens to hold:
    /// `active` is a single slot every thread's scheduler loop writes, and a
    /// projection that read only it would make the pointer flicker as
    /// scheduling moved between threads while one of them had hidden it. The
    /// running thread is *out* of `by_tid` while it runs, so the union has to go
    /// through `any_thread` — walking the table alone silently dropped it.
    #[must_use]
    pub fn cursor_hidden(&self) -> bool {
        self.kernel.threads.any_thread(GuestThread::cursor_hidden)
    }

    /// Read the host-pushed mouse-button mask (Win32 `MK_*` bits: `MK_LBUTTON`
    /// 0x0001, `MK_RBUTTON` 0x0002, `MK_MBUTTON` 0x0010, `MK_XBUTTON1`
    /// 0x0020, `MK_XBUTTON2` 0x0040) — called by the DirectInput mouse report
    /// path under the big lock it already holds.
    ///
    /// Level state: a copy, NOT a drain, so a held button reads down on every
    /// `GetDeviceState` until the host pushes a newer mask. `0` before the
    /// first host push is the truthful "nothing pressed", not "unknown".
    pub fn mouse_buttons(&mut self) -> u16 {
        self.present().channel.mouse_buttons()
    }

    /// Drain the host's pending wheel movement as whole notches,
    /// `(horizontal, vertical)` — called by the DirectInput mouse report path
    /// under the big lock it already holds.
    ///
    /// Relative state, so a drain: `lZ` is a relative axis, and a guest that
    /// polls `GetDeviceState` in a loop must see each notch once, not once per
    /// poll. Positive is away from the user, negative toward.
    pub fn drain_wheel_notches(&mut self) -> (i32, i32) {
        self.present().channel.drain_wheel_notches()
    }
}

// ── Cross-crate accessors (ADR-0006) ───────────────────────────────────────
//
// `wie-runtime` builds one `WinApiState` per session and then configures it.
// Before ADR-0006 that configuration was ~23 direct field writes
// (`state.file_io.volumes = …`, `state.process.main_module_dialogs = …`, …),
// which made every field of the five state structs part of the published
// surface whether or not anyone meant it. These methods are the replacement:
// one narrow verb per need, so a field can be renamed inside this module
// without touching another crate.
//
// Deliberately absent: a general `&mut FileIoState` / `&mut ProcessState`
// escape hatch. That is the shape that produced the problem. If a new need
// does not fit one of these verbs, add a verb — see `crate::port`'s table.
impl WinApiState {
    /// Adopt the main image's `SizeOfStackReserve` as the default worker stack
    /// size — what Windows gives a `CreateThread` whose `dwStackSize` is 0.
    ///
    /// Called once during session start, before the guest runs: a stack
    /// allocated earlier keeps the size it was granted.
    pub fn set_default_stack_size(&mut self, bytes: u64) {
        self.kernel.sync.stacks.set_default_size(bytes);
    }

    /// The session heap shard, cloned out of the state.
    ///
    /// The heap lives behind its own mutex so lock ordering is
    /// `global -> heap`, never the reverse; a caller that holds this must not
    /// take the `WinApiState` lock while holding it.
    #[must_use]
    pub fn heap_arc(&self) -> Arc<Mutex<crate::GuestHeap>> {
        Arc::clone(&self.heap_state.heap)
    }

    /// Install the guest VA of the FLS value table (`TlsAlloc`/`FlsAlloc` use it).
    /// Pin every loaded module against `FreeLibrary`: called once the exe's
    /// static dependencies are in, whose IAT slots point into them.
    pub fn pin_loaded_modules(&mut self) {
        for module in self.module_state.loaded_modules.values_mut() {
            module.static_dependency = true;
        }
    }

    /// Replace the session's volume table (guest drive → host root mapping).
    pub fn set_volumes(&mut self, volumes: crate::vfs::VolumeConfig) {
        self.file_io.volumes = volumes;
    }

    /// The session's volume table.
    #[must_use]
    pub fn volumes(&self) -> &crate::vfs::VolumeConfig {
        &self.file_io.volumes
    }

    /// Replace the legacy single C: bottle root.
    ///
    /// Predates [`Self::set_volumes`]; both are still written because VFS
    /// consumers refresh the shared view from it. Prefer `set_volumes` in new
    /// code.
    pub fn set_bottle_root(&mut self, root: Option<std::path::PathBuf>) {
        self.file_io.bottle_root = root;
    }

    /// Publish the guest I/O layout and the first free file-data arena slot.
    ///
    /// One call because the two are set together at session init and a
    /// half-configured pair would let the guest's handle table point into an
    /// arena the host had not placed yet.
    pub fn attach_guest_io(&mut self, config: GuestIoRuntimeConfig, file_data_next: u64) {
        self.file_io.guest_io = Some(config);
        self.file_io.guest_file_data_next = file_data_next;
    }

    /// Install the console stdin buffer and its source policy.
    ///
    /// Cursor starts at zero: this is the session-init entry point, not a
    /// mid-run refill.
    pub fn set_stdin(&mut self, bytes: Vec<u8>, mode: GuestStdinMode) {
        self.file_io.stdin_bytes = bytes;
        self.file_io.stdin_cursor = 0;
        self.file_io.stdin_mode = mode;
    }

    /// The guest-visible displays.
    #[must_use]
    pub fn display_metrics(&self) -> DisplayMetrics {
        self.display
    }

    /// Replace the guest-visible display geometry (logical points on Retina).
    pub fn set_display_metrics(&mut self, metrics: DisplayMetrics) {
        self.display = metrics;
        crate::monitors::note_display_change();
    }

    /// Install the main module's parsed resource tables.
    ///
    /// The main EXE does not go through `dll_loader::load_dll`, so its
    /// RT_DIALOG/RT_MENU/RT_STRING/RT_ACCELERATOR templates are parsed by the
    /// runtime at session init and handed over here. One call rather than four
    /// writes: `DialogBoxParam` can arrive between two of them in principle,
    /// and an empty-but-parsed table is indistinguishable from "not parsed yet".
    pub fn set_main_module_resources(
        &mut self,
        dialogs: Vec<wie_pe::resources::DialogTemplate>,
        menus: Vec<wie_pe::resources::MenuTemplate>,
        strings: Vec<wie_pe::resources::StringBlock>,
        accelerators: Vec<wie_pe::resources::AccelTemplate>,
    ) {
        self.process.main_module_dialogs = dialogs;
        self.process.main_module_menus = menus;
        self.process.main_module_strings = strings;
        self.process.main_module_accelerators = accelerators;
    }

    /// Set the host directory searched for the main module's DLL dependencies.
    pub fn set_main_module_host_dir(&mut self, dir: Option<std::path::PathBuf>) {
        self.process.main_module_host_dir = dir;
    }

    /// Connect the process to the host terminal: a console program does so
    /// unless its parent kept it off.
    pub fn attach_terminal(&mut self, console_program: bool, stdio: &crate::ipc::SpawnStdio) {
        self.process.console_program = console_program;
        let on_terminal = console_program && !stdio.off_terminal;
        self.process.ctrl.attach(on_terminal, stdio.ignores_ctrl_c);
        if on_terminal && let Some(console) = &stdio.pseudo_console {
            self.attach_pseudo_console(std::sync::Arc::clone(console));
        }
    }

    /// Make `console` the console of this process.
    pub(crate) fn attach_pseudo_console(
        &mut self,
        console: std::sync::Arc<console::PseudoConsole>,
    ) {
        self.process.ctrl.join_pseudo_console(&console);
        let client = console::pty::Client::attach(console, self.process.process_id);
        self.console().pty = Some(client);
        self.console().sync_window_size();
    }

    /// The language the texts of the process come in.
    pub(crate) fn ui_language(&self) -> u32 {
        crate::user32::lang::ui_language_of(self.process.console_program)
    }

    /// Record whether the main module's manifest asks for Common Controls 6.
    pub fn set_common_controls_v6(&mut self, wanted: bool) {
        self.process.common_controls_v6 = wanted;
    }

    /// Search the private assemblies among `names`: the folders beside the program
    /// that hold a manifest of their own name (Chrome keeps `chrome_elf.dll` in
    /// one).
    ///
    /// shortcut: every DLL of such a folder is found, not only those its manifest
    /// lists; read the list when a program has two versions of one DLL.
    pub fn add_private_assemblies(&mut self, names: &[String]) {
        let Some(app) = crate::vfs::guest_dir_of(&self.process.main_module_path) else {
            return;
        };
        for name in names {
            let folder = format!("{app}\\{name}");
            let manifest = format!("{folder}\\{name}.manifest");
            if crate::vfs::guest_path_to_host(&self.file_io.volumes, &manifest)
                .is_some_and(|map| map.host.is_file())
            {
                self.module_state.dll_directories.push(Some(folder));
            }
        }
    }

    /// Guest path of the main module, as the identity APIs report it.
    #[must_use]
    pub fn main_module_path(&self) -> &str {
        &self.process.main_module_path
    }

    /// The Win32 process environment block, as `(name, value)` in insertion order.
    pub fn environment_mut(&mut self) -> &mut Vec<(String, String)> {
        &mut self.process.environment
    }

    /// Overwrite the active thread's last-error value (and its process alias).
    pub fn set_last_error(&mut self, error: u32) {
        self.kernel.threads.active.last_error = error;
        self.process.last_error = error;
    }

    /// The last error the running handler has set, before it is published.
    #[must_use]
    pub fn pending_last_error(&self) -> u32 {
        self.process.last_error
    }

    /// Guest TID of the thread currently owning the engine.
    #[must_use]
    pub fn active_tid(&self) -> u32 {
        self.kernel.threads.active.tid
    }

    /// The active thread's own last-error slot (authoritative per-thread store).
    #[must_use]
    pub fn active_last_error(&self) -> u32 {
        self.kernel.threads.active.last_error
    }

    /// Overwrite the active thread's last-error slot only.
    ///
    /// Unlike [`Self::set_last_error`] this does not touch the process alias —
    /// for the activation seam, where the alias deliberately still holds the
    /// PREVIOUS thread's value.
    pub fn set_active_last_error(&mut self, error: u32) {
        self.kernel.threads.active.last_error = error;
    }

    /// Switch the active guest thread, saving the outgoing one's registers.
    pub fn activate_thread(&mut self, tid: u32) {
        self.kernel.threads.activate(tid);
    }

    /// Spill the active thread's registers back into its `by_tid` slot.
    pub fn save_active_thread(&mut self) {
        self.kernel.threads.save_active();
    }

    /// The active thread's TID as the guest sees it (`GetCurrentThreadId`).
    #[must_use]
    pub fn current_tid(&self) -> u32 {
        self.kernel.threads.current_tid()
    }

    /// The loaded module whose image contains `va`, as `(name, offset)`.
    ///
    /// Replaces iterating `module_state.loaded_modules` to answer "which
    /// module is this address in" — the runtime's only reason to look at the
    /// module table directly.
    #[must_use]
    pub fn module_for_va(&self, va: u64) -> Option<(&str, u64)> {
        self.module_state
            .loaded_modules
            .values()
            .find(|module| {
                va >= module.image_base
                    && va < module.image_base.saturating_add(module.image_size as u64)
            })
            .map(|module| (module.name.as_str(), va - module.image_base))
    }

    /// Install the guest IAT resolver used by dynamic `LoadLibrary` imports.
    pub fn install_import_resolver(&mut self, resolver: ImportResolver) {
        self.module_state.import_resolver = Some(resolver);
    }

    /// Replace the legacy D: root (both the volume table and its own field).
    pub fn set_drive_d_root(&mut self, root: Option<std::path::PathBuf>) {
        self.file_io.volumes.drive_d_root = root;
    }

    /// The open guest file for `handle`, if any.
    ///
    /// For the runtime's guest-file helpers (size / peek / cursor).
    #[must_use]
    pub fn open_guest_file(&self, handle: u64) -> Option<&OpenGuestFile> {
        self.kernel.sync.file(handle)
    }

    /// Every open guest file, for a diagnostic snapshot.
    pub fn open_guest_files(&self) -> impl Iterator<Item = (u64, &OpenGuestFile)> {
        self.kernel.sync.files()
    }

    /// The guest message queue shard, cloned out of the state.
    ///
    /// Its own mutex: the host posts input through this without ever taking
    /// the `WinApiState` lock the guest holds during a handler.
    #[must_use]
    pub fn message_queue_arc(&self) -> Arc<Mutex<present::MessageQueue>> {
        Arc::clone(&self.message_queue)
    }

    /// The guest current directory as UTF-16 code units (Windows form).
    #[must_use]
    pub fn current_directory_wide(&self) -> &[u16] {
        &self.file_io.current_directory_wide
    }

    /// The opaque scheduler handle (ADR-0006).
    ///
    /// `SyncState` is the one struct in this crate that a consumer drives
    /// rather than reads, and handing out `&mut SyncState` is what made its 14
    /// fields published surface. [`crate::port::Scheduler`] exposes the 15
    /// operations the session's scheduler and park loops actually perform;
    /// there is no way to get the struct back out of it.
    pub fn scheduler(&mut self) -> crate::port::Scheduler<'_> {
        crate::port::Scheduler::new(&mut self.kernel.sync)
    }

    /// Whether `tid` must stop because another thread is exiting the process.
    #[must_use]
    pub fn is_thread_stopping(&self, tid: u32) -> bool {
        self.kernel.sync.stops_thread(tid)
    }

    /// The exit code a worker passed to `ExitProcess`, if one did.
    #[must_use]
    pub fn worker_exit_code(&self) -> Option<u32> {
        self.kernel.sync.exit_code()
    }

    /// The process-wide signal every CPU engine polls to leave guest code.
    ///
    /// The runtime takes it once at session init and installs it on the primary
    /// and on every worker engine; `&self` because that is all init holds.
    #[must_use]
    pub fn stop_signal(&self) -> wie_cpu::StopSignal {
        self.kernel.sync.stop_signal()
    }

    /// Whether a `CreateThread` spawn is queued, readable without this state's
    /// lock.
    #[must_use]
    pub fn spawns_waiting(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.kernel.sync.spawns_waiting()
    }

    /// Whether `ExitProcess` has been requested, or another process terminated
    /// this one.
    ///
    /// On `WinApiState` rather than on the [`Self::scheduler`] handle because
    /// several park loops hold only `&WinApiState`.
    #[must_use]
    pub fn is_process_dying(&self) -> bool {
        self.kernel.sync.wake_hub.is_ending()
    }

    /// Resolve `handles` to live wait targets, or `None` if any is unknown.
    #[must_use]
    pub fn wait_targets(&self, handles: &[u64]) -> Option<Vec<crate::sync_obj::WaitTarget>> {
        self.kernel.sync.wait_targets(handles)
    }

    /// Whether `PeekMessage(PM_NOREMOVE)` on `tid` would return a message now.
    ///
    /// Read-only predicate for `MsgWaitForMultipleObjects(Ex)` wait loops: a
    /// posted message in the thread's sub-queue, a due `SetTimer` timer whose
    /// `WM_TIMER` synthesis would land in this thread's queue (a window the
    /// thread owns, or a thread timer — `SetTimer(NULL)` fires into whoever
    /// peeks), or a pending paint on a visible window the thread owns. It
    /// deliberately does not fire anything: the guest's next Peek/GetMessage
    /// does the synthesis, exactly as it would have without the wait.
    ///
    /// `QS_*` wake masks are not filtered — any input qualifies (documented
    /// simplification; Qt passes `QS_ALLINPUT` anyway).
    #[must_use]
    pub fn thread_has_pending_message(&self, tid: u32) -> bool {
        if !self.lock_message_queue().queues.messages(tid).is_empty() {
            return true;
        }
        let Some(window_state) = self.try_window_state() else {
            return false;
        };
        let now = std::time::Instant::now();
        let timer_fires_here = |window_handle: crate::handles::Hwnd| {
            window_handle == crate::handles::Hwnd::NULL
                || self.window_owner_tid(window_handle) == Some(tid)
        };
        window_state
            .timers
            .iter()
            .any(|timer| timer.next_fire <= now && timer_fires_here(timer.window_handle))
            || window_state.windows.iter().any(|window| {
                window.owner_tid == tid
                    && window.visible
                    && window.invalidated
                    && !crate::gdi32::is_hidden_child(&window_state.windows, window.handle)
            })
    }

    /// The earliest `SetTimer` deadline that can produce a message for `tid`
    /// (same visibility rule as [`Self::thread_has_pending_message`]), if any.
    ///
    /// Read under the state lock to bound a MsgWait park slice; never held
    /// across the park itself.
    #[must_use]
    pub fn next_message_timer_deadline(&self, tid: u32) -> Option<std::time::Instant> {
        let window_state = self.try_window_state()?;
        window_state
            .timers
            .iter()
            .filter(|timer| {
                timer.window_handle == crate::handles::Hwnd::NULL
                    || self.window_owner_tid(timer.window_handle) == Some(tid)
            })
            .map(|timer| timer.next_fire)
            .min()
    }

    /// When a thread whose message queue gave it nothing has to look again.
    ///
    /// A timer that is already due was kept back by the message filter of the
    /// call; it does not get to turn the wait into a busy loop.
    #[must_use]
    pub fn idle_message_deadline(&self, tid: u32) -> Option<std::time::Instant> {
        const FILTERED_TIMER_RETRY: std::time::Duration = std::time::Duration::from_millis(10);
        let next = self.next_message_timer_deadline(tid)?;
        let now = std::time::Instant::now();
        Some(if next <= now {
            now + FILTERED_TIMER_RETRY
        } else {
            next
        })
    }

    /// The saved CPU context for `tid`, while it is not running on the engine.
    #[must_use]
    pub fn saved_thread_context(&self, tid: u32) -> Option<wie_cpu::ThreadContext> {
        self.kernel.sync.saved_thread_context(tid)
    }

    /// Finish the guest thread object whose TID is `tid`, waking joiners.
    ///
    /// `&self`: the exit code lives in an `Arc`'d atomic on the object, so this
    /// reads the table and signals, it does not restructure it.
    pub fn finish_thread_object(&self, tid: u32, code: u32) {
        self.kernel.sync.finish_thread_object(tid, code);
        // A threadpool callback thread returning is the completion event the
        // `WaitFor…Callbacks` waits observe. The runtime reports every thread
        // death here, so the threadpool runtime filters for the TIDs it owns.
        if let Some(os_floor) = self
            .dll_states
            .get::<crate::kernel32::os_floor::OsFloorState>(DllId::OsFloor)
        {
            os_floor.complete_callback_thread(tid);
        }
        if self.process.ctrl.runs_on(tid) {
            // The primary asks the next handler.
            let primary = self.lock_message_queue().primary_tid;
            self.wake_hub().inbox_for(primary).send();
        }
        // `pthread_join` also waits for a thread that never came back to the
        // trampoline.
        if let Some(pthread) = self.dll_states.get::<pthread::PthreadState>(DllId::Pthread) {
            pthread.wake_joiners(tid);
        }
    }

    /// Give this process its own range of window handles.
    ///
    /// Handles are system-wide on Windows, and guest processes pass them to each
    /// other. 256 processes of 4096 windows fill the range below the menus'.
    pub fn set_window_handle_base(&mut self, process_id: u32) {
        const WINDOWS_PER_PROCESS: u64 = 0x1000;
        let index = process_id.wrapping_sub(wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID) & 0xFF;
        let first = 0x6610_0000 + u64::from(index) * WINDOWS_PER_PROCESS;
        self.window_state().next_window_handle = crate::handles::Hwnd::from(first);
    }

    /// The session's wake hub (clone of the `Arc`-backed registry).
    #[must_use]
    pub fn wake_hub(&self) -> crate::wake::WakeHub {
        self.kernel.sync.wake_hub.clone()
    }

    /// The session's CS/SRW wait queues (clone of the detached handle).
    ///
    /// Handed to the lock-free SRW fast path in [`crate::sync_obj`]: a releasing
    /// thread wakes the peer parked on its address, which would otherwise have
    /// to be reached through `shared_winapi` — the one mutex every acquisition
    /// is already serialised on, so waking through it rebuilds the convoy the
    /// atomic word removed.
    #[must_use]
    pub fn srw_waiters_handle(&self) -> crate::sync_obj::SrwWaitersHandle {
        self.kernel.sync.cs_waiters.clone()
    }
}

// ── Session construction (ADR-0006) ────────────────────────────────────────
//
// `wie-runtime` used to build a `WinApiState` with a 44-field struct literal.
// That literal is why these five state structs could not be opaque: a literal
// names every field, so every field was published surface whether or not
// anybody meant it.
//
// The replacement is not a builder. A builder with one setter per field would
// be the same surface in method syntax — the honest objection, and it is
// correct. What the runtime actually has is *session inputs*: a heap range, the
// mapped exe, the module identity, three guest VAs (FLS table, file mirror,
// static-TLS arena), an environment, and two bottle roots. [`SessionInit`] is
// that list (13 values), and every remaining
// field of the state is a constant or a derivative that belongs here rather
// than in the caller. [`WinApiState::empty`] is the same idea for the bare
// fixture state a handler-level test needs.

/// The session inputs [`WinApiState::for_session`] needs.
///
/// Everything here is a value the session genuinely varies; everything else in
/// the state is a fixed default or derived from one of these.
#[derive(Debug, Clone)]
pub struct SessionInit {
    /// Guest VA the process heap starts at.
    pub heap_base: u64,
    /// Size of the process heap in bytes.
    pub heap_size: u64,
    /// Raw main-module file bytes, shared (`Arc`) — readers only slice them.
    pub executable_file_bytes: Arc<crate::image_file::ImageFile>,
    /// Main module's base file name (`GetModuleFileName` short form).
    pub module_file_name: String,
    /// Main module's full guest path.
    pub module_path: String,
    /// Guest current directory (Windows form, not yet UTF-16).
    pub current_directory: String,
    /// Guest VA of the file-content mirror arena.
    pub guest_file_data_va: u64,
    /// Guest VA the per-thread static-TLS blocks are carved from.
    pub tls_arena_base: u64,
    /// Size of that arena in bytes.
    pub tls_arena_size: usize,
    /// Win32 process environment, `(name, value)` in insertion order.
    pub environment: Vec<(String, String)>,
    /// Legacy single C: bottle root.
    pub bottle_root: Option<std::path::PathBuf>,
    /// Host bridge root for guest `D:`.
    pub drive_d_root: Option<std::path::PathBuf>,
    /// This process's pid (`ProcessState::process_id`); the root session passes
    /// `ROOT_GUEST_PROCESS_ID`, a spawned child the pid its parent allocated.
    pub process_id: u32,
    /// The spawning process's pid, 0 for the root session.
    pub parent_process_id: u32,
}

impl WinApiState {
    /// Build the state for one session.
    ///
    /// Seeds the C: folder skeleton as a side effect (idempotent mkdirs), exactly
    /// where the old literal did, so the on-disk result of a session start is
    /// unchanged.
    pub fn for_session(init: SessionInit) -> Result<Self> {
        let heap_end = init
            .heap_base
            .checked_add(init.heap_size)
            .context("heap end overflow")?;
        let executable_file_size = u64::try_from(init.executable_file_bytes.len())
            .context("executable file size does not fit u64")?;
        let volumes = {
            let drive_d = init.drive_d_root.clone();
            if let Some(ref root) = init.bottle_root {
                drop(crate::vfs::seed_default_skeleton(root));
            }
            crate::vfs::VolumeConfig::from_parts(init.bottle_root.clone(), drive_d)
        };
        // This process's TID block: the root session's is 0, so its primary and
        // worker ids are the documented constants; a child's is offset, because
        // guest TIDs are a system-wide namespace and two sessions numbering from
        // the same base would report one `GetCurrentThreadId` for two threads.
        let tid_base = crate::session_tid_base(init.process_id);
        Ok(Self {
            display: DisplayMetrics::default(),
            heap_state: HeapState {
                heap: Arc::new(Mutex::new(crate::guest_heap::GuestHeap::new(
                    init.heap_base,
                    heap_end,
                ))),
                next_fls_index: 1,
                fls_slots: Vec::new(),
            },
            process: ProcessState {
                process_id: init.process_id,
                parent_process_id: init.parent_process_id,
                last_error: 0,
                next_registry_key_handle: RegistryKeyHandle::from(0x0000_0000_7000_0000),
                registry_keys: Vec::new(),
                main_module_file_name: init.module_file_name,
                main_module_path: init.module_path,
                main_module_host_dir: None,
                common_controls_v6: false,
                console_program: false,
                error_mode: 0,
                ctrl: crate::console::ctrl::CtrlState::default(),
                environment: init.environment,
                main_module_dialogs: Vec::new(),
                main_module_menus: Vec::new(),
                main_module_strings: Vec::new(),
                main_module_accelerators: Vec::new(),
            },
            kernel: KernelState {
                threads: ThreadState::with_tid_base(tid_base),
                sync: SyncState::new(),
                seh_pending: foldhash::HashMap::new(),
                wine_dbg_prefix: foldhash::HashMap::new(),
                vectored_handlers: seh::VectoredHandlers::default(),
            },
            file_io: FileIoState {
                executable_file_size,
                executable_file_bytes: init.executable_file_bytes,
                version_blocks: foldhash::HashMap::default(),
                executable_file_cursor: 0,
                next_find_handle: FindFileHandle::from(0x0000_0000_6200_0000),
                find_handles: Vec::new(),
                host_file_mounts: Vec::new(),
                virtual_files: Vec::new(),
                file_locks: Vec::new(),
                next_resource_handle: ResourceHandle::from(0x0000_0000_6300_0000),
                resources: Vec::new(),
                current_directory_wide: init.current_directory.encode_utf16().collect(),
                bottle_root: init.bottle_root,
                volumes,
                guest_file_data_next: init.guest_file_data_va,
                guest_io: None,
                stdin_bytes: Vec::new(),
                stdin_cursor: 0,
                stdin_mode: GuestStdinMode::InjectOnly,
                file_views: foldhash::HashMap::new(),
            },
            dll_states: DllStateMap::new(),
            guest_calls: crate::guest_call::GuestCallStack::default(),
            message_queue: Arc::new(Mutex::new(present::MessageQueue::with_primary_tid(
                crate::session_primary_tid(init.process_id),
            ))),
            module_state: ModuleState {
                loaded_modules: foldhash::HashMap::new(),
                import_resolver: None,
                get_proc_address_cache: foldhash::HashMap::with_capacity(64),
                next_module_handle: ModuleHandle::from(crate::dll_loader::REAL_MODULE_HANDLE_BASE),
                host_exports: foldhash::HashMap::new(),
                lifecycle: Default::default(),
                tls: crate::tls::TlsRegistry::new(init.tls_arena_base, init.tls_arena_size),
                dll_directories: Vec::new(),
                dll_directory: None,
            },
        })
    }

    /// The bare state a handler-level test starts from.
    ///
    /// Every counter and every collection is at its zero value: no volumes, no
    /// environment, no volume skeleton on disk, and handle bases of `0`. That is
    /// deliberately *not* what a session gets — [`Self::for_session`] is — so a
    /// test that needs the production seeding should call that instead. Provided
    /// because the alternative was a 44-field literal in an integration test,
    /// which is what kept these structs un-opaque.
    #[must_use]
    pub fn empty(heap_base: u64, heap_end: u64) -> Self {
        Self {
            display: DisplayMetrics::default(),
            heap_state: HeapState {
                heap: Arc::new(Mutex::new(crate::guest_heap::GuestHeap::new(
                    heap_base, heap_end,
                ))),
                next_fls_index: 0,
                fls_slots: Vec::new(),
            },
            process: ProcessState {
                process_id: wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID,
                parent_process_id: 0,
                last_error: 0,
                next_registry_key_handle: RegistryKeyHandle::from(0),
                registry_keys: Vec::new(),
                main_module_file_name: String::new(),
                main_module_path: String::new(),
                main_module_host_dir: None,
                common_controls_v6: false,
                console_program: false,
                error_mode: 0,
                ctrl: crate::console::ctrl::CtrlState::default(),
                environment: Vec::new(),
                main_module_dialogs: Vec::new(),
                main_module_menus: Vec::new(),
                main_module_strings: Vec::new(),
                main_module_accelerators: Vec::new(),
            },
            kernel: KernelState {
                threads: ThreadState::primary(),
                sync: SyncState::new(),
                seh_pending: foldhash::HashMap::new(),
                wine_dbg_prefix: foldhash::HashMap::new(),
                vectored_handlers: seh::VectoredHandlers::default(),
            },
            file_io: FileIoState {
                executable_file_size: 0,
                executable_file_bytes: Arc::default(),
                version_blocks: foldhash::HashMap::default(),
                executable_file_cursor: 0,
                next_find_handle: FindFileHandle::from(0),
                find_handles: Vec::new(),
                host_file_mounts: Vec::new(),
                virtual_files: Vec::new(),
                file_locks: Vec::new(),
                next_resource_handle: ResourceHandle::from(0),
                resources: Vec::new(),
                current_directory_wide: Vec::new(),
                bottle_root: None,
                volumes: crate::vfs::VolumeConfig::default(),
                guest_file_data_next: 0,
                guest_io: None,
                stdin_bytes: Vec::new(),
                stdin_cursor: 0,
                stdin_mode: GuestStdinMode::InjectOnly,
                file_views: foldhash::HashMap::new(),
            },
            dll_states: DllStateMap::new(),
            guest_calls: crate::guest_call::GuestCallStack::default(),
            message_queue: Arc::new(Mutex::new(present::MessageQueue::default())),
            module_state: ModuleState {
                loaded_modules: foldhash::HashMap::new(),
                import_resolver: None,
                get_proc_address_cache: foldhash::HashMap::new(),
                next_module_handle: ModuleHandle::from(crate::dll_loader::REAL_MODULE_HANDLE_BASE),
                host_exports: foldhash::HashMap::new(),
                lifecycle: Default::default(),
                tls: Default::default(),
                dll_directories: Vec::new(),
                dll_directory: None,
            },
        }
    }
}

/// Bundle of everything a WinAPI handler may need.
///
/// Passed as `HandlerContext` to every handler so adding new context
/// fields doesn't touch handler signatures and the dispatch table is uniform.
///
/// The heap lives in a dedicated `Arc<Mutex<GuestHeap>>` shard at the
/// session level, next to the `Mutex<WinApiState>`; handlers that need the
/// heap lock it via `ctx.heap` (order `global -> heap` when both are taken).
pub struct HandlerContext<'a> {
    /// CPU engine (mem_read / mem_write / register access).
    pub engine: &'a mut dyn CpuEngine,
    /// Session environment (image base, command line, heap handle, …).
    pub environment: WinApiEnvironment,
    /// Full emulator state.
    pub state: &'a mut WinApiState,
    /// Session-level heap shard (`Arc<Mutex<GuestHeap>>` in `wie-runtime`).
    pub heap: Arc<Mutex<crate::GuestHeap>>,
    /// Whether the caller runs what [`Self::unlocked`] leaves behind.
    may_unlock: bool,
    unlocked: Option<UnlockedWork>,
}

/// What a [`FreeHandler`] answers: the return value, and the last error when the
/// call sets it.
#[derive(Debug, Clone, Copy)]
pub struct Answer {
    pub value: u64,
    pub last_error: Option<u32>,
}

/// A handler that needs nothing of the session's state: the runtime calls it
/// without the state lock.
pub type FreeHandler = fn(&mut dyn CpuEngine) -> Result<Answer>;

/// The part of a handler that runs without the state lock; it answers with the
/// part that ends the call once the lock is held again.
pub type UnlockedWork = Box<dyn FnOnce(&mut dyn CpuEngine) -> LockedWork>;
/// See [`UnlockedWork`].
pub type LockedWork =
    Box<dyn FnOnce(&mut HandlerContext<'_>) -> Result<crate::WinApiHandlerResult>>;

impl<'a> HandlerContext<'a> {
    pub fn new(
        engine: &'a mut dyn CpuEngine,
        environment: WinApiEnvironment,
        state: &'a mut WinApiState,
    ) -> Self {
        let heap = std::sync::Arc::clone(&state.heap_state.heap);
        Self {
            engine,
            environment,
            state,
            heap,
            may_unlock: false,
            unlocked: None,
        }
    }

    /// Let handlers give the state lock back: the caller takes
    /// [`Self::take_unlocked`] after each call and runs it.
    #[must_use]
    pub fn allow_unlock(mut self) -> Self {
        self.may_unlock = true;
        self
    }

    /// What the handler left to do without the state lock. When there is
    /// something, the result it returned means nothing.
    pub fn take_unlocked(&mut self) -> Option<UnlockedWork> {
        self.unlocked.take()
    }

    /// End the handler with `work`, which runs without the state lock, and then
    /// `finish`, which runs with it. For host calls that can take long: files,
    /// names, codecs.
    ///
    /// Only for the last step of a handler nothing calls but the dispatcher,
    /// because the result returned here is a placeholder. Other threads change
    /// the state while `work` runs, so `finish` looks everything up again; the
    /// registers, the thread and its last error are still the caller's.
    pub fn unlocked<T: 'static>(
        &mut self,
        work: impl FnOnce(&mut dyn CpuEngine) -> T + 'static,
        finish: impl FnOnce(&mut HandlerContext<'_>, T) -> Result<crate::WinApiHandlerResult> + 'static,
    ) -> Result<crate::WinApiHandlerResult> {
        if !self.may_unlock {
            let done = work(self.engine);
            return finish(self, done);
        }
        self.unlocked = Some(Box::new(move |engine| {
            let done = work(engine);
            Box::new(move |ctx| finish(ctx, done))
        }));
        Ok(crate::WinApiHandlerResult {
            return_address: 0,
            return_value: 0,
        })
    }

    /// End the call with what a [`FreeHandler`] answered.
    pub fn answer(&mut self, answer: Answer) -> Result<crate::WinApiHandlerResult> {
        if let Some(error) = answer.last_error {
            self.state.process.last_error = error;
        }
        self.finish(answer.value)
    }

    /// The console capability: the console's own state, its stdin buffer, and
    /// the CPU port — and nothing else (ADR-0005).
    ///
    /// Returned with the engine attached rather than as a bare `&mut dyn
    /// ConsoleAccess` because a console handler reads its arguments from
    /// registers; keeping the two as separate fields of the returned struct is
    /// what lets `cx.engine.read_rcx()?` and `cx.state.console()` coexist under
    /// the borrow checker, exactly as `ctx.engine` / `ctx.state` did.
    ///
    /// This is the seam the console handlers are type-checked against: inside
    /// [`crate::console`] there is no `HandlerContext`, so
    /// `cx.state.window_state()` or `cx.state.process` is a compile error
    /// rather than a review comment.
    pub fn console(&mut self) -> crate::capability::ConsoleCall<'_> {
        crate::capability::ConsoleCall {
            engine: &mut *self.engine,
            state: &mut *self.state,
        }
    }

    /// The last-error capability: read and write the process last-error alias,
    /// and nothing else (ADR-0005 stage 3).
    ///
    /// A plain `&mut dyn` like [`Self::dialogs`], not a context struct like
    /// [`Self::console`]: the capability has no struct to hand back — two verbs
    /// over one `u32` — so there is nothing for the CPU port to sit beside. A
    /// handler that reads its arguments *and* reports an error therefore takes
    /// the capability per call (`ctx.last_error()`) instead of holding it across
    /// the register reads, which is also what keeps `&mut *ctx.engine` reborrows
    /// legal between the two.
    ///
    /// The alias-only shape is the point: `publish_last_error_to_guest` folds it
    /// into the active thread's slot and the guest TEB page at the dispatch
    /// boundary, so a handler never needs the thread slot. See
    /// [`LastErrorAccess`](crate::capability::LastErrorAccess).
    pub fn last_error(&mut self) -> &mut dyn crate::capability::LastErrorAccess {
        self.state
    }

    /// Canonical handler tail: pop the guest return address, write `value`
    /// into RAX, and package the result.
    ///
    /// Replaces the two-step `engine.return_from_win64_api(v)?;` +
    /// `Ok(WinApiHandlerResult { return_address, return_value })` idiom.
    /// Errors need no per-API context here — the dispatcher already wraps
    /// handler failures as `{lib}!{name}: {error}`.
    pub fn finish(&mut self, value: u64) -> Result<crate::WinApiHandlerResult> {
        // Wave 2 Step 2: refresh the presenter-side window mirror after every
        // handler dispatch. Rev-gated: the common case (no window mutation)
        // is two integer compares — the projection rebuild only runs after a
        // site bumped `window_mirror_rev`. Handlers that bail with a control
        // signal before `finish` sync on their next successful dispatch.
        self.state.sync_window_mirror_if_dirty();
        let return_address = self.engine.return_from_win64_api(value)?;
        Ok(crate::WinApiHandlerResult {
            return_address,
            return_value: value,
        })
    }
}

#[cfg(test)]
mod display_metrics_tests {
    use super::DisplayMetrics;

    #[test]
    fn mm_sizes_match_the_96_dpi_logical_baseline() {
        // Defaults preserve the historical table (1920→508, 1080→286).
        let default = DisplayMetrics::default();
        assert_eq!(default.width_metric(), 1920);
        assert_eq!(default.height_metric(), 1080);
        assert_eq!(default.width_mm(), 508);
        assert_eq!(default.height_mm(), 286);
        // A 1728×1117 point monitor scales proportionally (rounded half-up).
        let custom = DisplayMetrics::new(1728, 1117);
        assert_eq!(custom.width_metric(), 1728);
        assert_eq!(custom.height_metric(), 1117);
        assert_eq!(custom.width_mm(), 457);
        assert_eq!(custom.height_mm(), 296);
    }
}
