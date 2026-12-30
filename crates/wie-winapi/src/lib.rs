//! WinAPI dispatcher model for WIE (generic PE64 userspace).

// Machine-checked gate for this crate's *production* code (CLAUDE.md "Lint
// policy", plan T1.2): no `unwrap`/`expect`/`panic`. A handler that panics kills
// the whole guest session, so "return an HRESULT" is the rule and this is what
// makes it a build failure rather than a review note. Test builds are exempt on
// purpose. `indexing_slicing`/`as_conversions` are NOT gated here — 1,021 and
// 689 measured sites, mostly guest-buffer reads after an explicit bounds check.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod advapi32;
pub mod audio;
/// The host audio output sink every audio DLL plays through, and the CoreAudio
/// device behind it on macOS (`winmm`, `dsound`, `mmdevapi`/WASAPI, `xaudio2`).
pub mod audio_out;
pub mod auth_packages;
pub mod bcrypt;
pub mod bottle;
// ADR-0005: the named capabilities a handler may ask for, and the narrowed
// contexts that carry them. Private module: a capability is an in-crate seam
// (`port`, ADR-0006, is the published surface), so the `pub` items below it are
// `pub`-but-unreachable by design — the same shape as `mod state`.
#[expect(
    unreachable_pub,
    reason = "capabilities are an in-crate seam; `port` is the published surface"
)]
mod capability;
pub mod clipboard;
// The .NET / CLR hosting DLLs (`mscoree.dll`, `mscorwks.dll`, `clr.dll`,
// `fusion.dll`) backed by `wie-clr`.
pub mod clr;
pub mod color;
pub mod console;
pub mod crt;
pub mod ctapi32;
pub(crate) mod icu;
// Direct3D 10 / 10.1 / 10core: a thin device facade over the D3D11 stack.
pub mod d3d10;
mod dark_mode;
mod desktop;
mod direct_manipulation;
mod dpi;
// Direct3D 11: device, resources and the immediate/deferred context, executed
// on `safe-metal` through `gpu::shader`'s DXBC/DXIL front end.
/// `d2d1.dll` — Direct2D 1.1: factories, geometries, brushes, render targets,
/// the effect graph and GPU-accelerated 2D rendering on `safe-metal`.
pub mod d2d1;
pub mod d3d11;
/// Direct3D 12 and `d3d12core.dll` on `safe-metal` + the DXBC/DXIL front ends.
pub mod d3d12;
pub mod d3d9;
pub mod d3d9_render;
pub mod d3d9_shader;
pub mod d3dcompiler;
pub mod dcomp;
pub mod device_stubs;
pub mod dinput;
pub mod dll_lifecycle;
pub mod dll_loader;
pub mod dnsapi;
mod dwmapi;
pub mod dwrite;
pub mod dxcore;
pub mod dxgi;
pub mod dynamic_apis;
pub mod graphicscapture;
mod host_com;
pub mod pthread;
mod stage_timer;
pub use dynamic_apis::{DYNAMIC_FAKE_APIS, PREPLANTED_SOFT_APIS, resolve_get_proc_address};
pub mod exception;
pub mod fake_va;
// The FTP data-transfer protocol behind `wininet`'s `INTERNET_SERVICE_FTP`
// surface: the RFC 959 control channel, passive data connections and the file
// verbs. Crate-internal, like `http_client`.
mod ftp_client;
pub mod gdi32;
mod gl;
/// The process-wide Metal device and the offscreen render targets guest
/// renderers draw into (D3D9 today, OpenGL next). Lazily created: a guest that
/// never renders on the GPU never creates a Metal device.
pub mod gpu;
mod guest_call;
pub mod guest_heap;
pub mod guest_io_host;
mod guest_layout;
mod guest_memory;
mod guest_string;
pub mod handle_table;
pub mod handles;
// The HTTP/1.1 client behind `wininet` and `winhttp`: the wire exchange, TLS
// (rustls + the RustCrypto provider, so no C dependency enters the tree),
// redirect following and proxy selection. Crate-internal: the two API layers
// are the surface, this is their shared implementation.
mod host_facts;
mod http_client; // Host-fact prefetch (fonts / UI language / host names) for session init.
mod httpapi;
pub mod idle;
mod image_file;
pub mod image_layout;
pub mod imm32;
pub mod ipc;
pub mod iphlpapi;
pub mod kernel32;
pub mod localspl;
pub mod lock_order;
/// `mapi32.dll` — Simple MAPI sessions and the extended-MAPI probes; a send is
/// composed into a `mailto:` URL for the host mail client.
pub mod mapi32;
pub mod mf;
pub mod mingw_dispatch;
mod monitors;
pub mod msimg32;
pub mod msvc_eh;
pub mod netapi32;
pub mod ntdll;
pub mod ole32;
pub mod opencl;
pub mod opengl32;
pub mod present;
pub mod qcap;
mod registry;
pub mod rpcrt4;
pub mod secur32;
pub mod seh;
pub mod setupapi;
mod shell32;
pub mod shlwapi;
mod signature;
pub mod vulkan;
/// `WebView2Loader.dll` — the Edge WebView2 loader exports and the
/// `ICoreWebView2*` object graph they create, over `safe-webkit`'s `WKWebView`.
pub mod webview2;
pub mod xaudio2;
// Guest-DLL export override mechanism (host handlers for a guest module's
// exports) and the SDL2 pixel movers it serves. Both are crate-internal: the
// only public surface stays `port` (ADR-0006).
mod host_exports;
mod sdl2;
// Host handlers for guest-module exports that must reach native host services
// (`comdlg32` open/save panels, `avicap32` camera enumeration, `crypt32` PFX).
mod avicap32;
mod comdlg32;
mod crypt32;
mod soft_dispatch;
pub mod sync_obj;
mod task_dialog;
pub mod thread;
pub mod tls;
pub mod user32;
pub mod version;
pub mod vfs;
pub mod wake;
// The NT syscall layer `user32`/`gdi32` sit on: a pure bridge onto their
// handlers, plus the D3DKMT adapter thunks (`crate::win32u`).
pub mod win32u;
mod win64_args;
pub mod winhttp;
pub mod wininet;
pub mod winmm;
pub mod winspool;
// The Windows Runtime host stack: `combase.dll` (`Ro*` activation, `HSTRING`,
// `IWinRT_*` vtable slots), the 10 companion DLLs and the 29 `windows.*.dll`
// servers (28 families plus `windows.ui.xaml.dll`, the pure-Rust retained UI
// engine).
pub mod winrt;
pub mod wpcap;
pub mod ws2_32;
// Cross-process `DuplicateHandle`: an object described without the handle table
// that holds it, so a second session can insert it (see the module docs for the
// kinds that can cross and the ones that refuse).
pub mod xproc;
// Cross-process memory: `VirtualAllocEx`, `ReadProcessMemory`,
// `WriteProcessMemory`, … as one operation type the runtime runs against the
// target session's memory with the caller's engine for the caller's half.
pub mod xproc_mem;
pub use bottle::{bottle_root_from_env, drive_d_from_env, guest_path_to_host};
pub use exception::{RuntimeFunction, lookup_function_entry};
pub use sync_obj::{
    CsWaitQueue, FileMappingObject, INFINITE, KernelHandle, KernelObject, MAXIMUM_WAIT_OBJECTS,
    MultiWaitRequest, PendingSpawn, STILL_ACTIVE, SemaphoreObject, SyncState, WAIT_FAILED,
    WAIT_OBJECT_0, WAIT_TIMEOUT, WaitTarget, wait_multiple_step,
};
pub use vfs::{
    VolumeConfig, effective_bottle_root, global_bottle_root, host_path_to_guest,
    seed_default_skeleton,
};
pub use wake::{ThreadInbox, WakeHub};
#[cfg(test)]
mod exception_helpers;
#[cfg(test)]
mod exception_tests;
#[cfg(test)]
pub(crate) mod test_support;
pub use fake_va::{
    ComIface, ComMethod, D3d9Iface, DInput8Iface, Device9Method, Direct3D9Method, FAKE_API_BASE,
    FAKE_API_SIZE, FakeVa, IndexBuffer9Method, PixelShader9Method, SPECIAL_CALLBACK_RETURN,
    SPECIAL_DLL_MAIN_RETURN, SPECIAL_SEH_CONTINUE, Surface9Method, Texture9Method,
    VertexBuffer9Method, VertexShader9Method, callback_return_trampoline_va,
    decode as decode_fake_va, dll_main_return_trampoline_va, encode_alias, encode_com,
    encode_export, encode_unresolved, seh_continue_trampoline_va,
};
pub use guest_heap::GuestHeap;
pub use idle::{IdleContext, IdlePolicy};
pub use kernel32::WinApiHandlerResult;
pub use thread::{
    FIRST_WORKER_TID, GuestThread, PRIMARY_THREAD_ID, ThreadState, session_primary_tid,
    session_tid_base,
};

// `state` is crate-private now (ADR-0006): its types reach other crates only
// through `port`. `pub` is still required on them for those re-exports, so
// anything `port` does NOT publish is `pub`-but-unreachable — which is exactly
// what this lint reports, and exactly the intended shape. Scoped `expect` (not
// `allow`) so it has to keep being true: if a later edit makes one of them
// reachable again, this fails to compile and the surface gets re-reviewed.
#[expect(
    unreachable_pub,
    reason = "`state` is crate-private; `port` is the published surface"
)]
mod state;
// The published surface (ADR-0006). Cross-crate consumers name `port::…`;
// the two re-export blocks below are the legacy flat surface, kept only for
// the names `wie-cli` still uses (`./scripts/check.sh --only winapi-port`
// keeps `wie-runtime` off both).
pub mod port;
// `wie-cli`'s remaining root-level needs. Everything else from `state` is
// crate-visible only; see `port`.
pub use state::{DisplayMetrics, MessageQueueIdlePolicy, PrintJobRequest};
// Crate-internal shorthand (`crate::WinApiState`, …). Not part of the published
// surface — `pub(crate)`, so a cross-crate name here fails to resolve. Only the
// names this crate's own modules reach through the root are listed; everything
// else `state` defines stays inside `state`.
pub(crate) use state::{
    DllId, FileByteLock, FindFileHandle, FindHandle, FlsSlot, GetProcAddressCacheEntry,
    GlobalAtomRecord, GuestCallbackRequest, GuestStdinMode, HandlerContext, HostFileMount,
    HostParkReason, InitOnceCallbackRequest, ModuleHandle, OpenGuestFile, OuterReturn,
    QueuedWindowMessage, RegistryKey, RegistryKeyHandle, ResourceHandle, ResourceRecord,
    TimerRecord, VirtualGuestFile, WinApiControlSignal, WinApiEnvironment, WinApiState,
    WindowClassRecord, WindowRecord, WindowsHookRecord, pthread_return_trampoline_va,
};
// Test-only: the shared fixtures below build a whole `WinApiState` by struct
// literal, so the in-crate `#[cfg(test)]` blocks name these. Test builds only —
// nothing here ships, and nothing outside the crate can see it.
#[cfg(test)]
pub(crate) use state::{
    DllStateMap, FileIoState, HeapState, KernelState, ModuleState, PrintJobBridge, ProcessState,
};

mod dispatch_table;
// `wie-cli` calls this one directly; `crate::port` publishes the rest.
pub use dispatch_table::is_winapi_implemented;
pub(crate) use dispatch_table::{WinApiId, resolve_winapi_id};
#[cfg(test)]
pub(crate) use dispatch_table::{dispatch_winapi, dispatch_winapi_id, is_winapi_library};
