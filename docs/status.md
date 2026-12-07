# Status — what works today, performance, roadmap

The capability matrix, performance numbers, and the roadmap — the long-form companion to the README.

## What works today

| Capability | Status | Proof |
| --- | --- | --- |
| **Real-world GUI app** | ✅ | **Windows Notepad** (katahiromz/RNotepad): menus, Find/Replace, Go To, Time/Date, Save/Open, Print |
| **Real-world PE** | ✅ | Windows **7-Zip console** — create / list / extract `.7z` |
| **Console apps** | ✅ | `crt_hello`, heap matrix, argv/stdin, file I/O |
| **Terminal games** | ✅ | 2048, Snake (mingw-w64 builds) |
| **C++ / SEH** | ✅ | MSVC-style exceptions, hardware-fault handlers |
| **DLL loading** | ✅ | Import resolution, fake-VA hooking |
| **Multithreading** | ✅ | 1:1 threads, critical sections, events, semaphores, Interlocked, TLS |
| **GUI windows** | ✅ | Real macOS windows, WM_SIZE/PAINT/COMMAND, focus, capture |
| **Controls** | ✅ | BUTTON / STATIC / EDIT (caret, selection, row-level repaints) / LISTBOX / COMBOBOX / status bar |
| **Dialogs** | ✅ | RT_DIALOG parsing; the Find/Font/Color/Print/Page Setup dialogs are Wine's `comdlg32.dll` running in the guest, while the Open/Save panels and confirmations are native macOS panels |
| **Menus** | ✅ | Guest menu bars mirrored into the **macOS top bar** |
| **Printing** | ✅ | File→Print ends in the **macOS print panel** (printer or Save as PDF) |
| **File access** | ✅ | Global app-data bottle by default; Open/Save dialogs read and write **anywhere on your Mac** |
| **Text** | ✅ | Real macOS system fonts (Unicode, proportional, bold/italic) |
| **Graphics (D3D9)** | 🟡 | Software renderer: Clear, triangles, textures with **full mip chains**, alpha blend, depth, **VS 2.0 + PS 2.0** (flow control, predication, relative addressing), point/line primitives, near-plane clipping. 51 of 119 `IDirect3DDevice9` methods landed (~43%) |
| **Present** | ✅ | wgpu (Metal) with dirty-region uploads |

The WinAPI surface is intentionally incomplete — many handlers are stubs sufficient for the micro-suite and engine bring-up. See [`docs/missing-winapi-handlers.md`](missing-winapi-handlers.md) for the gap list.

### App identity — the guest's own name and icon, and the one remaining gap

Under `wie run --gui` the app presents itself as its binary describes it: the window title is `FileDescription` → `ProductName` → exe-stem prefixed onto the guest caption, and the Dock tile comes from the first `RT_GROUP_ICON` (1/4/8/24/32-bpp DIBs decoded to RGBA8, 256 px PNG payloads handed to AppKit's decoder), set with `-[NSApplication setApplicationIconImage:]` — code in `crates/wie-pe/src/identity.rs`, `crates/wie-pe/src/resources/icon.rs`, `crates/wie-cli/src/gui/identity.rs` and `crates/wie-cli/src/gui/app.rs`, record in `docs/architecture/continuation.md` §1(b). **The menu-bar application name is not controllable** for an unbundled CLI (AppKit takes it from `CFBundleName` / the process name; `NSProcessInfo` has no setter), and the remaining functional gap is that a guest `SetWindowTextW`/`WM_SETTEXT` *after* the window exists never reaches the macOS title bar: `crates/wie-winapi/src/user32/window/text.rs` writes the guest's `window.title` and requests a paint, but `PresentState`'s `windows_rev` does not move, so the host's `reconcile_windows` never re-reads it and the title keeps the caption the window was created with. Closing it takes one of two shapes: **(a) host-only polling** — `crates/wie-cli/src/gui/app.rs` takes a per-frame or throttled `GuestHandle::guest_top_level_windows()` snapshot, keeps the last caption per `hwnd` and calls `Window::set_title` when one changes; it touches `app.rs` alone but pays a state lock plus a `Vec<(u64, String, i32, i32)>` allocation on the present path. **(b) A revision hook** — a caption revision bumped by `SetWindowText`/the `WM_SETTEXT` dispatch arm in `crates/wie-winapi/src/user32/window/text.rs`, published through the present state and surfaced on `GuestHandle` in `crates/wie-runtime/src/session/window/mod.rs` (with `crates/wie-runtime/src/session/mod.rs`), so `app.rs` reacts only when the revision moves; cheaper per frame, but it edits `wie-winapi` and `wie-runtime`, which the app-identity lane does not own.

## Performance

Headline numbers on Apple Silicon release builds (re-measure with `WIE_RUNTIME_PROFILE=1`):

| Workload | Wall time | Notes |
| --- | ---: | --- |
| `long_loop` (100M) | ~0.11 s | VM, default. `check.sh --only perf` budget: 0.55 s |
| Micro guests (`crt_hello`, …) | 8–13 ms | VM start-up included |
| `7za h -scrcsha256`, 32 MiB | 0.13 s | JIT: 1.5 s |
| `7za a -mx1`, 36 MiB, threaded | 2.3 s | JIT: 58–67 s |

Measured 2026-11-29 on an Apple M3, release build.

## Roadmap — the feature list for running "everything"

The CPU and verification work that comes first is in [next.md](next.md).

The destination: Qt-class desktop apps, games, and anything linking the wider system-DLL
surface. Each pillar lists what it takes, why real apps need it, and the current state
(✅ landed · 🟡 partial · ⬜ missing). The per-DLL gap inventory lives in
[`docs/missing-winapi-handlers.md`](missing-winapi-handlers.md).

### 1. CPU / ABI fidelity — everything else sits on this

| Feature | Why apps need it | State |
| --- | --- | --- |
| SIMD breadth (SSE4.1/4.2, AVX, AVX2, BMI1/2, FMA, POPCNT, CRC32, RDRAND, AES-NI) | Modern Qt builds and game engines compile with `/arch:AVX2` and dispatch on CPUID feature bits | 🟡 SSE/SSE2-era covered; AVX+ missing |
| CPUID fidelity | Binaries branch on reported features; lying breaks the chosen code path | 🟡 |
| RDTSC / RDTSCP semantics; QPC/QPF coherence | Frame pacing, profilers, game timers | ✅ QPC/GetTickCount landed |
| x87 / MMX for older binaries | Legacy 32-bit-era PE32 payloads (32-bit apps are a non-goal, but DLL payloads appear) | 🟡 iced covers; JIT limited |
| JIT unwind metadata (`unwind_info = false` today) | C++ exceptions thrown *through* JIT-compiled frames need .pdata-equivalent info | ⬜ deliberate gap (JIT only) |

### 2. Win32 surface — zero-coverage DLLs ("all kinds of system DLLs")

| DLL | What real apps use it for | State |
| --- | --- | --- |
| `WS2_32` | **QtNetwork**, game multiplayer, updaters, any TCP/UDP | ✅ real loopback TCP (Tier-1 wave) |
| `WININET` | HTTP/update checks, web content | ✅ host HTTP (Tier-3 wave) |
| `URLMON` | URL parsing, downloads | ✅ Wine's PE DLL (`CreateUri`, `URLDownloadToFile`) |
| `CRYPT32` | Certificates, code signing, hash APIs | ✅ Wine 11.0 PE DLL (native, `NativeOnly`); the CryptoAPI CSP calls (`CryptAcquireContext`, `CryptGenRandom`, hashing) are `advapi32` host exports with real SHA-1/SHA-256 + urandom |
| `MSIMG32` | AlphaBlend/TransparentBlt (GDI-era UI polish) | ✅ real (Tier-1 wave) |
| `IMM32` | IME text input (CJK apps, Qt text fields) | ✅ benign no-ops (IME is a non-goal) |
| `SETUPAPI` / `CFGMGR32` | Installers, device queries | ✅ empty device enumeration (Tier-1 wave) |
| `UXTHEME` | Visual styles — Qt apps call `SetWindowTheme` | ✅ Wine 11.0 PE DLL (native, `NativeOnly`) |
| `SHELL32` | CSIDL/known folders, `SHGetDesktopFolder`, `SHParseDisplayName`, `SHGetFileInfo`, `ShellExecute`, `CommandLineToArgvW` | ✅ Wine 11.0 PE DLL (native, `NativeOnly`). CSIDL answers come out of the seeded `User Shell Folders` hive, so `SHGetFolderPathW`/`SHGetSpecialFolderPathW` work; the pidl walk still spins on a nested path or `SHGFI_ATTRIBUTES` (`docs/missing-winapi-handlers.md`) |
| `MSVCR71` / `MSVCP71` + `MSVCR100/110/120/140` | Legacy CRT binaries | ✅ forwarded into ucrt + `_s` family (Tier-1/3 waves) |
| `DBGHELP` / `IMAGEHLP` | Crash handlers, stack walking | ✅ Wine 11.0 PE DLLs (native, `NativeOnly`): `SymInitializeW(...,fInvadeProcess=TRUE)` walks the guest PEB and module list |
| `ntdll` | Nt*/Rtl* surface modern toolchains link | ✅ Nt* + Rtl* dispatch + api-set check (Tier-3 wave) |
| `opengl32` | Qt GL contexts (WGL), legacy gl* | ✅ real GL 1.1 fixed-function software renderer + GL 1.5 buffer objects + display lists + Gouraud lighting — matrices, immediate mode, client arrays, VBOs, display lists, depth + blend, GL_RGBA textures, swap publishes the rendered frame, wglGetProcAddress resolves dispatch exports (GLSL/stencil/FBO stubs remain) |

### 3. Qt-class apps (Qt5/Qt6, Electron-class)

- **OpenGL (WGL/`opengl32`)** — Qt Quick and the Qt OpenGL backend render through it; the biggest single blocker for real Qt apps. ✅ real GL 1.1 fixed-function software renderer + GL 1.5 buffer objects + display lists + Gouraud lighting + **GLSL ES 1.00 shaders** (hand-written lexer/parser/interpreter: attribute/varying/uniform, constructors, swizzles, ternary, constant-bounded for, user functions, built-ins gl_Position/gl_FragColor/gl_FragCoord/texture2D/gl_ModelViewProjectionMatrix; per-pixel varying interpolation; glGetUniformLocation/glUniform*/glUniformMatrix4fv). `gl_quad` micro renders a red quad, checkerboard texture, client-array + VBO triangles, a lit quad, a display list, a v_uv-gradient shader quad, and a texture2D shader quad — all self-verified via glReadPixels. Still stubbed: stencil, FBOs/multisample, mipmaps, dynamic loop bounds (link error), custom attribute names (link error)
- **API-set forwarding** (`api-ms-win-*`) — modern Qt6 links these names; forwarding exists (7 sites); `tests/api_sets.rs` asserts the crt-* families classify. ✅
- **OLE clipboard + drag-drop** (`IDropTarget`, OLE formats) — Qt's clipboard and DnD are OLE-based, not CF_* based. 🟡 guest-side landed (OleSet/OleGetClipboard + IDataObject + classic clipboard family); NSPasteboard host bridge + real DnD are future lanes
- **COM registration lookup** — `CoCreateInstance` returns `REGDB_E_CLASSNOTREG`; Qt ActiveX/QAxWidget and many frameworks need real COM servers. ⬜
- **Registry breadth** — QSettings reads/writes the hive; per-bottle persistence exists; the `RegDelete*`/security family is still missing. 🟡
- **Fonts** — `EnumFontFamiliesEx`, `AddFontResource`, font linking; Qt enumerates system fonts for its font dialogs. 🟡 EnumFontFamiliesExW/A + EnumFonts + AddFontResource/RemoveFontResource landed (real fontdb enumeration, full-iteration callback bridge); GetGlyphOutline GGO_BITMAP; font linking ⬜
- **`ReadDirectoryChangesW`** — `QFileSystemWatcher`. ✅ landed (notify/kqueue-backed, sync form; FindFirstChangeNotification family too)
- **`CreateProcess`** — `QProcess` and every app that spawns a child. ✅ landed (in-process child session: CreateProcessW/A, GetExitCodeProcess, OpenProcess, WaitForSingleObject on process handles; `spawn_child` micro verifies exit code 42)
- **Locales** — `CompareString`, `LCMapString`, `GetLocaleInfo` for collation and string mapping. ⬜
- **Console APIs** — full `ReadConsoleInput` etc. for interactive CLIs. 🟡

### 4. Games

- **D3D9 completion** — cube/volume textures, materials/lighting, clip planes, queries, swap chains, `Reset`, `TestCooperativeLevel`, VS 3.0/PS 3.0 (51 of 119 device methods today, ≈43%). 🟡
- **D3D11 / DXGI** — modern titles. ⬜
- **GPU offload** — move rasterization to Metal compute, software renderer stays the correctness oracle. ⬜ decision open; gated on measured frame-budget headroom.
- **Audio** — XAudio2 and DirectSound remain absent; `waveOut`/winmm now has a bounded playback sink, timed `WOM_DONE` delivery, and window/event callback routing, but still has no host audio output. 🟡
- **Input** — XInput (controllers), DirectInput, raw input. ⬜
- **Fullscreen** — exclusive mode, `ChangeDisplaySettings`, monitor enumeration. 🟡
- **Timing/perf** — QPC present; SIMD JIT quality and frame pacing are the perf levers. 🟡

### 5. Process model & inter-process plumbing

- **`CreateProcess` + child processes** — exit codes, stdio pipes, console inheritance. ⬜
- **Named pipes / mailslots** — IPC between a parent and its children. ⬜
- **Job objects** — full `Set/QueryInformationJobObject` (create/assign landed). 🟡
- **Thread pools / fibers** — `QueueUserWorkItem`, `SwitchToFiber`. 🟡

### 6. User-facing completeness

- **Clipboard** — all formats incl. OLE (EDIT cut/copy/paste landed). 🟡
- **IME** (IMM32) — CJK input. ⬜
- **Fonts** — enumeration, `AddFontResource`, `GetGlyphOutline`. 🟡
- **Time zones / DST** — `GetTimeZoneInformation` correctness. 🟡

### 7. Ecosystem & tooling

- **Installers** (Inno Setup / NSIS) — registry, shell links, `ShellExecuteEx`, COM. 🟡
- **Manifests / SxS activation contexts** — modern apps ship manifests; resolution may matter. 🟡
- **`version.dll`** — landed (RNotepad dependency). ✅

- **DirectInput8** (`dinput8.dll`, landed 2026-09-26): keyboard + mouse compatibility shim over the existing input state. Two devices, real guest COM vtables (11-slot `IDirectInput8`, 32-slot `IDirectInputDevice8`), `GetDeviceState` honouring the offsets the guest declared in its own `DIDATAFORMAT`. Joysticks, force feedback, HID, action maps and buffered event calls fail with a specific `HRESULT`. **Mouse buttons and the wheel are real, from one source of truth.** `GetDeviceState` reports `rgbButtons[0..4]` from the host's live `MK_*` mask and `lZ` from accumulated wheel notches (120 per notch, consumed on read like `lX`/`lY`), carried by the presenter-side window mirror — the same lock-free seam as `set_key_state`/`set_cursor_pos`, so no input event takes the big guest lock. `GetKeyState`, `GetAsyncKeyState` and `GetKeyboardState` project the five mouse rows from that same mask at read time rather than reading `KeyboardState`, which the host never wrote for mouse VKs and could therefore only ever be a permanently-wrong second source. The VK↔MK mapping lives in exactly one place (`state::MOUSE_BUTTON_SLOTS`: VK code, `MK_*` bit, `rgbButtons` index) because Win32 has two spellings of "is the left button down" and they must not drift. `DIDEVCAPS::dwAxes` reports 3 for the mouse, since the wheel is a real third relative axis. Buttons are level state; the wheel is relative; button state is reported regardless of `SetCapture`, matching Windows (capture routes messages, not device state). `SDL_DIRECTINPUT_ENABLED=0` stays.
- **RawInput** (landed 2026-09-26): real API surface plus `WM_INPUT` delivery, replacing four fake stubs. Two views of one buffered input — a fake-`HRAWINPUT` map that is never consumed, and a FIFO that `GetRawInputBuffer` drains — so a drain cannot invalidate an `lParam` a guest still holds. Payloads are synthesized (macOS exposes no raw HID stream), and `GetRawInputBuffer` is process-wide rather than per-thread. Both deviations are documented at the module.

The immediate next milestone is **Qt-class apps**: OpenGL, `CreateProcess`, winsock, and the
OLE clipboard/drag-drop stack unlock real Qt5 GUI apps; audio + D3D9 completion + GPU offload
then unlock games.

## Run modes

`wie run <exe>` has two shapes, and the shape is chosen by the flags, never by the
host: **micro** is the default and everything else, **console** is `--console`, and
`--persistent`, `--gui` and `--screenshot` are their own entries.

- **micro** — one shot, bounded by a fixed budget of host API stops. That bound is
  the wall that keeps a hung micro test from hanging the suite, and CI relies on it
  (`run-micro-suite.sh` passes no `--max-api`). Hitting it now says so — the budget,
  that it is a CI wall, and the two ways to move it — instead of "did not reach
  ExitProcess", which read as a crash printed over a board the guest had just drawn.
  It stays the default on a terminal too: a run that decides its mode from `isatty`
  made `WIE_RUNTIME_PROFILE=1 wie run long_loop.exe` take the interactive entry,
  which never exits and prints no report, so profiling a micro from a terminal
  stopped working. Explicit flag, explicit mode.
- **console** (`--console`) — raw mode that is restored on every exit path, live
  host stdin, the runtime re-entered per quantum until the guest calls
  `ExitProcess`. This is the mode that plays a game that reads the keyboard.

**Open trap (console only):** a pty whose input has closed leaves the guest polling
forever, because the live-stdin path reports "no input" rather than EOF. A human's
terminal never reaches EOF, so this only bites scripted pty runs; the fix is an EOF
stop in the live-stdin read path, next to the existing Ctrl+C stop. Not done yet.

## History

Early work targeted an alternate way to run FuSoYa's Lunar Magic and used Unicorn Engine. After full init sequences proved feasible, Unicorn-specific paths were removed in favour of iced-x86 + Cranelift. The 2026 roadmap then landed the memory backend (mmap-only, soft-translate), the JIT fast paths (multi sticky, region pins, super path, SIMD, bulk strings), the GUI program (windows → controls → dialogs → menus → fonts → wgpu present), the D3D9 software renderer, the Hypervisor.framework backend, a type-system-driven architecture cleanup, and the 2026-08 wave: **native macOS dialogs**, **real printing**, the **global-bottle policy** (no setup — apps just work, exes installed to `C:\Program Files\{name}\`, the Windows folder skeleton seeded), a zero-copy struct-read layer, VS 2.0 + PS 2.0 shader execution with flow control, and the pull-based repaint system.

This project uses code generated by artificial intelligence for implementation, tests, and architecture drafts — reviewed and steered by the author.
