# Missing WinAPI Handlers

Categorized by DLL. Based on the dispatch table and module structure in `crates/wie-winapi/`.

---

## Recently landed (notepad milestone, 2026-08)

The classic-Win32 depth-of-coverage work (worklog retired with the 2026-11 docs prune) landed a large batch of handlers that earlier sections of this file list as missing. The stale bullets are
superseded by this list:

- **Menus from resources**: `LoadMenuA/W` + `RT_MENU` parsing (wie-pe), `lpszMenuName` at
  RegisterClassEx/CreateWindowEx, menu state (`EnableMenuItem`/`CheckMenuItem`/`CheckMenuRadioItem`)
  mirrored into the macOS top bar (muda `MacMenuBar`), `Get/SetMenuItemInfo`, `ModifyMenu`,
  `RemoveMenu`, `DestroyMenu`, `GetSystemMenu`.
- **Accelerators**: `RT_ACCELERATOR` parsing, `LoadAcceleratorsW`, `TranslateAcceleratorA/W`,
  `DestroyAcceleratorTable` — wired into the guest message loop ahead of `TranslateMessage`.
- **String tables**: `LoadStringA/W` from `RT_STRING`; `RegisterWindowMessageA/W` (per-session
  atom cache, 0xC000+ range).
- **Multiline EDIT**: ES_MULTILINE + full EM_* family (LIMITTEXT/GETLINECOUNT/LINEFROMCHAR/
  LINEINDEX/LINELENGTH/GETLINE/REPLACESEL/SCROLLCARET/GETHANDLE/SETHANDLE/GETMODIFY/SETMODIFY/
  CANUNDO/UNDO/EMPTYUNDOBUFFER/SETTABSTOPS/SELECTIONTYPE/POSFROMCHAR), wrap, wheel + keyboard
  vertical scrolling, mouse click/drag/double-click selection, caret blink, typing-at-bottom
  auto-scroll, `WM_SETFONT`/`WM_GETFONT`, EN_CHANGE/EN_HSCROLL/EN_VSCROLL delivery.
- **EDIT clipboard**: `WM_CUT/COPY/PASTE/CLEAR/UNDO` + single-level undo buffer +
  `IsClipboardFormatAvailable(CF_TEXT)` (host `String` clipboard state; macOS NSPasteboard not
  bridged — YAGNI).
- **Status bar**: `STATUSCLASSNAMEW` built-in class, `CreateStatusWindowA/W`, `SB_SETPARTS`/
  `SB_SETTEXTW`/`SB_GETTEXTW`/`SB_GETTEXTLENGTHW` + ANSI legacy ids, WM_SIZE bottom-anchor,
  painted parts (BTNFACE raised edge, per-part clipped text).
- **Registry values**: `RegQueryValueExA/W`, `RegSetValueExA/W`, `RegDeleteValueA/W`,
  `RegOpenKeyA/W`, `RegCreateKeyExA/W` — with per-bottle hive persistence
  (`{root}/registry/hive.dat`, write-through, corrupt → fresh profile).
- **Drag & drop**: `DragAcceptFiles`, `DragQueryFileA/W`, `DragQueryPoint`, `DragFinish`,
  `WM_DROPFILES` from the winit file-drop event, `host_path_to_guest` bottle mapping.
- **Misc**: `ShellAboutW` (via the MessageBox bridge), `ShellExecuteW` ("open" → detached
  `wie-cli run <path>`), `GetTimeFormatW`/`GetDateFormatW` (full picture-string tokenizer),
  `LocalLock`/`LocalUnlock`, `SetDlgItemInt`/`GetDlgItemInt`/`SendDlgItemMessageW`, `COLOR_INFOBK`.
- **CRT/startup (UCRT)**: `_initialize_wide_environment`, `_configure_wide_argv`, `GetStartupInfoW`,
  `GetUserDefaultUILanguage`, `__p__wenviron`, `_vsnwprintf`/`_vsnprintf`, `__stdio_common_vfprintf`,
  and the notepad P0 chain (LoadStringW → RegOpenKeyW → CreateFontIndirectW → LoadIconW →
  LoadCursorW → DragAcceptFiles → CreateStatusWindowW → GetFileTitleW → GetWindowTextLengthW →
  GetWindowPlacement/SetWindowPlacement).
- **Not winapi handlers**: multi-window winit host + `run --console` are wie-cli/runtime plumbing;
  `SHUFPD` (SSE shuffle) is a wie-cpu iced/JIT instruction (commit b5952b3).

## Notepad trace triage (Task 6.2, 2026-08-04)

`./target/debug/wie trace --max-api 400 real_exes/notepad.exe` now runs the full startup +
first message-loop iterations to a clean `ExitProcess { code: 0 }` — the entire P0.3-era
first-failure chain is resolved. `inspect --winapi-map` still flags 25 imports as TODO; 23 are
genuinely unimplemented (2 are map artifacts: `RegCreateKeyExW` is soft-dispatched in advapi32,
`DialogBoxParamW` is an in-guest stub). Verified against the current dispatch table (2026-08),
the remaining notepad imports that would bail if called:

| Import | Status |
| --- | --- |
| `advapi32!IsTextUnicode` | encoding detect helper |
| `user32!WinHelpW`, `user32!wsprintfW` | minor/rare paths |
| `msvcrt!_wcmdln`, `fgetwc`, `getc`, `vfprintf` | legacy CRT exports not reached by notepad |

Previously-listed gaps that have since landed: the print-path GDI stubs (`AbortDoc`/`EndDoc`/
`EndPage`/`StartDocW`/`StartPage`), `GetTextMetricsW`, `Rectangle`, `SetMapMode`, `InflateRect`
and `SetProcessDefaultLayout`.

## Common dialogs

`comdlg32.dll` is not a WIE module: Wine 11.0's PE build runs in the guest, so
`ChooseFont`, `ChooseColor`, `FindText`, `ReplaceText`, `PrintDlg` and `PageSetupDlg`
are guest code, and their dialogs come from Wine's own embedded resources, which needs
the resource boundary listed below. `GetOpenFileName`/`GetSaveFileName` are the two
exceptions — host handlers open native macOS panels (see `docs/architecture/gui.md`).

What that boundary still wants, in the order a dialog hits it:

| OS-boundary piece | State |
| --- | --- |
| `kernel32!CreateActCtxW` / `ActivateActCtx` / `DeactivateActCtx` / `ReleaseActCtx` / `AddRefActCtx` / `GetCurrentActCtx` | implemented (`kernel32/actctx.rs`): one fake handle, cookie on activate |
| `ntdll!RtlCreateUnicodeStringFromAsciiz` / `RtlFreeUnicodeString` | implemented (`ntdll.rs`) |
| `kernel32!FindResource`/`LoadResource`/`LockResource`/`SizeofResource` | implemented from the module's own `.rsrc` tree (`kernel32/module.rs`, `wie-pe`'s `resources::find`), so `LockResource` hands back the real template bytes of the module that owns them |
| `user32!CreateDialogIndirectParamA/W`, `DialogBoxIndirectParamA/W` | implemented (`user32/dialog/`): the `lpTemplate` bytes are parsed with `wie_pe::resources::parse_dialog_template` (`DLGTEMPLATE` and `DLGTEMPLATEEX`) and fed to the same builder the id-based pair uses; `DialogBoxIndirectParamW` also runs the in-guest modal loop (`guest_stubs::DialogBoxParam`) |
| `user32!DlgDirListW`, `DlgDirListComboBoxW`, `MapDialogRect`, `SetParent`, `DrawEdge`, `DrawFocusRect`, `InsertMenuItemW`, `SetMenuInfo`, `BeginDeferWindowPos`/`DeferWindowPos`/`EndDeferWindowPos`, `CharLowerW`, `GetClassInfoW` | missing (small handlers). `CheckDlgButton`, `CheckRadioButton`, `IsDlgButtonChecked`, `SendDlgItemMessageA`, `GetWindowInfo` and `GetPropA`/`SetPropA`/`RemovePropA` have since landed (`user32/dialog/api.rs`, `user32/window/mod.rs`, `user32/stubs.rs`) |
| `gdi32!CreateICA`/`CreateICW`, `LineTo`, `MoveToEx`, `Polygon`, `SelectClipRgn`, `CreateRectRgnIndirect`, `GetNearestColor`, `GdiConvertToDevmodeW` | missing (small handlers) |
| `advapi32!RegGetValueW` | implemented (`advapi32/mod.rs`): `hkey`+sub-key resolve through the `RegOpenKeyEx` path, then the shared `RegQueryValueEx` body answers; the `RRF_RT_*` type filter is not enforced (the stored type is reported instead) |

---

## DLLs With Zero Coverage

Any call to these returns `bail!("unsupported WinAPI call: {library}!{name}")`:

| DLL | Purpose |
|-----|---------|
| *(none — WININET/URLMON landed in the Tier-3 wave; see below)* | |

**Recently landed (Tier-3 wave, release 0.2):**

- `WININET.dll` — host HTTP over `std::net` (no FFI): InternetOpen/CloseHandle,
  InternetConnect, InternetOpenUrl, HttpOpenRequest/HttpSendRequest (HTTP/1.1 with
  chunked decoding), InternetReadFile, InternetSetOption (accept-and-ignore),
  InternetGetConnectedState. HINTERNET tables in `DllId::Wininet` (`WininetState`).
  `wininet_http` micro fetches example.com and asserts HTTP 200. `https://` is
  rejected with ERROR_INTERNET_UNRECOGNIZED_SCHEME (documented).
- `URLMON.dll` — **Wine's PE DLL.** Wine 11.0's `urlmon.dll` is seeded into the
  bottle's `System32` and runs inside the VM (`DllLoadPolicy::NativeOnly`), so
  `CreateUri`/`IUri`, `CoInternetParseUrl`, `URLDownloadToFile` and the security
  manager are its code, not a host export list. WIE's builtin module is gone.
  Its `ole32`/`oleaut32`/`rpcrt4`/`shlwapi` imports are delay-loaded, and
  `kernel32!ResolveDelayLoadedAPI` — the host handler that resolves them — is
  what a Wine PE DLL needs at run time. **Open:** the `shlwapi` URL utilities
  `UrlCanonicalizeW`, `PathCreateFromUrlW` and `UrlGetPartW` are not
  implemented, so the `CoInternetParseUrl` actions that funnel into them
  (`PARSE_CANONICALIZE`, `PARSE_PATH_FROM_URL`, `PARSE_MIME`, …) still stop and
  name the missing API; `CreateUri` does not use them and works.
- `ntdll.dll` — the Nt*/Rtl* surface modern toolchains link: NtClose,
  NtQueryInformationProcess (basic info class), NtQuerySystemInformation (basic),
  NtDelayExecution, NtQueryPerformanceCounter, NtAllocateVirtualMemory/
  NtFreeVirtualMemory/NtProtectVirtualMemory/NtQueryVirtualMemory,
  NtQuerySystemTime, RtlCloseHandle, RtlAllocateHeap/RtlFreeHeap/RtlReAllocateHeap
  (NULL-heap → process heap), RtlMoveMemory/CopyMemory/ZeroMemory/CompareMemory,
  RtlInitUnicodeString, RtlEnter/Leave/Initialize/DeleteCriticalSection,
  RtlGetCurrentPeb/Thread, RtlCaptureContext/RtlUnwindEx (forwarded to kernel32).
  `tests/api_sets.rs` asserts the api-ms-win-crt-* families classify and the ntdll
  census stays honest; `api-ms-win-core-*` non-CRT sets remain a documented gap.
- `MSVCR100/110/120/140.dll` + `MSVCP100/110/120/140.dll` — legacy CRT forwarders
  added to `is_ucrt_library` (same dispatch as msvcrt), plus the secure-CRT `_s`
  family those versions call: memcpy_s/memmove_s/memset_s, strcpy_s/strncpy_s/
  strcat_s/strncat_s, strtok_s, qsort_s (real guest-comparator re-entry),
  sprintf_s/snprintf_s/_vsnprintf_s/_vsnwprintf_s (incl. the
  __stdio_common_vsprintf_s cores), fopen_s/freopen_s (NULL + errno — fopen has no
  VFS bridge). 13 focused unit tests.
- `opengl32.dll` — REAL GL 1.1 fixed-function software renderer + GL 1.5
  buffer objects + display lists + fixed-function lighting: WGL handle
  semantics (wglCreateContext/DeleteContext/MakeCurrent/GetCurrentContext/
  GetCurrentDC/GetProcAddress/ChoosePixelFormat/SetPixelFormat/
  DescribePixelFormat/GetPixelFormat/ShareLists), the legacy gl* core
  (matrix stacks with glOrtho/glFrustum/glTranslate/glRotate/glScale/
  glPushMatrix/glPopMatrix, immediate mode glBegin/glEnd with
  POINTS..POLYGON, glVertex*/glColor*/glTexCoord* incl. the fv/ub forms,
  scanline rasterization with barycentric color/uv/depth interpolation, the
  top-left fill rule, near-plane clipping, GL_LESS/LEQUAL/GEQUAL/GREATER/
  EQUAL/NOTEQUAL/NEVER/ALWAYS depth test, SRC_ALPHA/ONE_MINUS_SRC_ALPHA/
  ONE/ZERO/SRC_COLOR/DST_COLOR + one-minus blend factors,
  GL_MODULATE/GL_REPLACE texenv, glGenTextures/glBindTexture/
  glDeleteTextures/glTexImage2D (GL_RGBA/RGB/LUMINANCE/ALPHA ×
  GL_UNSIGNED_BYTE, bottom-up rows, GL_UNPACK_ALIGNMENT), nearest/linear
  filters, repeat/clamp wrap, glReadPixels (GL_RGBA/GL_UNSIGNED_BYTE),
  glClear/glClearColor/glClearDepth, glViewport/glDepthFunc/glDepthMask/
  glBlendFunc/glPixelStorei/glPolygonMode, glGetError/glGetString("1.1")/
  glGetIntegerv/glGetFloatv), vertex arrays (glEnable/DisableClientState,
  glVertexPointer/glColorPointer/glTexCoordPointer/glNormalPointer with
  GL_FLOAT/GL_DOUBLE/GL_SHORT components, glDrawArrays/glDrawElements with
  GL_UNSIGNED_BYTE/SHORT/INT indices — guest pointers read via
  soft-translate, current values fill gaps), GL 1.5 buffer objects
  (glGenBuffers/glDeleteBuffers/glIsBuffer/glBindBuffer for ARRAY_/
  ELEMENT_ARRAY_BUFFER, glBufferData/glBufferSubData — pointer args become
  VBO offsets when a buffer is bound), display lists (glGenLists/glIsList/
  glDeleteLists/glNewList GL_COMPILE|GL_COMPILE_AND_EXECUTE/glEndList/
  glCallList/glCallLists — the compiled command set is recorded and replayed
  through the same pipeline; nested calls bounded at depth 64), and
  fixed-function Gouraud lighting (glLightfv GL_AMBIENT/DIFFUSE/SPECULAR/
  POSITION/attenuation, glLightModelfv ambient + two-side accepted-ignored,
  glMaterialfv ambient/diffuse/specular/emission + glMaterialf shininess,
  glNormal3f/glNormalPointer, glShadeModel GL_SMOOTH|GL_FLAT — per-vertex
  N·L + N·H^shininess with the modelview inverse-transpose normal transform;
  see the documented approximations below). `wglGetProcAddress` returns a
  callable fake VA for every dispatch export (the preplanted soft table), so
  GL 1.5+ entry points resolve like real ICD functions. `wglSwapBuffers`
  publishes the rendered backbuffer through the present path (the same
  surface GDI/D3D9 use). The pipeline lives in the `opengl32_render/`
  submodule (arrays.rs / fragment.rs / light.rs / lists.rs / matrix.rs /
  sample.rs); the rasterizer reuses the D3D9 transform math
  (`d3d9_render` vertex helpers) with GL's own z convention (NDC z ∈ [-1, 1]
  mapped to the [0, 1] depth range).
  Documented deviations: GL_LIGHT_MODEL_TWO_SIDE accepted-and-ignored (back
  faces use the front material); the specular formula is best-effort (the
  standard N·H^shininess with the half-angle vector — no per-pixel terms);
  lighting positions are transformed by the modelview at glLightfv time per
  spec; list capture records commands that later error (the error flag is
  still raised); glCallList replays array draws against the array state
  current at CALL time while glDrawElements index pointers are captured at
  record time. **GLSL shaders landed (2026-08)**: a hand-written GLSL ES 1.00
  lexer/parser/interpreter drives `glCreateShader`/`glShaderSource`/
  `glCompileShader`/`glCreateProgram`/`glAttachShader`/`glLinkProgram`/
  `glUseProgram` (float/int/bool/vec2-4/mat2-4/sampler2D; attribute/varying/
  uniform; constructors incl. mixed arity; operators incl. swizzle + ternary;
  if/else/return/constant-bound for; user functions; built-ins gl_Position/
  gl_FragColor/gl_FragCoord/texture2D/gl_Vertex/gl_Color/gl_Normal/
  gl_MultiTexCoord0/gl_ModelViewProjectionMatrix), with varying interpolation
  per-pixel and uniform plumbing (glGetUniformLocation/glUniform*/glUniformMatrix4fv).
  Documented subset limits: dynamic loop bounds → link error, custom attribute
  names → link error, per-pixel FS execution is slow (tree-walker). Still
  stubbed (accepted no-ops, documented): stencil
  (glClearStencil), framebuffer objects, multisample, glColorMaterial,
  `wglShareLists` texture sharing, mipmaps (filter names accepted, base
  filter used). Unknown exports are still NOT silently succeeded. ~130
  exports via one OPENGL32_DISPATCH table; `gl_quad` micro renders a red
  quad, a checkerboard texture, a client-array triangle, a VBO triangle
  (with glBindBuffer resolved via wglGetProcAddress), a lit quad, and a
  display list drawn twice, self-verifying every frame with glReadPixels
  (exit 0 only when all pixel assertions hold).

**Recently landed (Tier-1 universal-DLL wave, release 0.2):**

- `WS2_32.dll` — real Winsock: TCP loopback sockets via host `std::net`
  (socket/bind/listen/accept/connect/send/recv/select/getaddrinfo/gethostbyname/…).
  SOCKET table lives in `DllId::Ws2` (`Ws2State`). `ws2_echo` micro round-trips
  "ping"→"pong" through the JIT and iced backends.
- `CRYPT32.dll` — **Wine's PE DLL** for the certificate and base64 layer:
  Wine 11.0's `crypt32.dll` is seeded into the bottle's `System32` and runs
  inside the VM (`DllLoadPolicy::NativeOnly`), so `CryptBinaryToStringA/W`,
  `CryptStringToBinaryA/W`, `CertOpenStore`/`CertCloseStore`, the ASN.1 codec
  and the certificate store machinery are its code. Its `DllMain` bootstraps a
  Wine Unix library, which WIE answers through
  `ntdll!NtQueryVirtualMemory(MemoryWineUnixFuncs)` plus `LdrGetDllHandle` /
  `RtlFindExportedRoutineByName`; the guest then installs its own
  `unix_call_fallback` stub, so a Unix-backed call (`CryptRetrieveObjectByUrl`,
  PKCS#12) reports `STATUS_DLL_NOT_FOUND` instead of failing the attach.
- `ADVAPI32.dll` — the CryptoAPI CSP surface, which is where Windows exports it
  (Wine's `crypt32.dll` only forwards `CryptAcquireContextU`): real hashing
  (SHA-1/SHA-256 via sha1/sha2 crates) + real entropy (`/dev/urandom`):
  `CryptAcquireContextA/W`, `CryptReleaseContext`, `CryptGenRandom`,
  `CryptCreateHash`/`CryptDestroyHash`, `CryptHashData`, `CryptGetHashParam`.
  `DllId::Advapi32` (`advapi32::crypt::CryptState`). `crypt_hash` micro links
  `advapi32` (as mingw does) and verifies both digest vectors.
- `MSIMG32.dll` — real DIB-to-DIB `AlphaBlend` (per-pixel straight alpha,
  AC_SRC_ALPHA-gated), `TransparentBlt` (color-keyed copy), `GradientFill`
  (H/V rect modes). `gdi_alpha` micro proves blending end-to-end.
- `IMM32.dll` — benign no-ops (IME is a non-goal): ImmGetContext→NULL,
  ImmGetOpenStatus→0, ImmReleaseContext→TRUE, ImmGetCompositionStringW→0.
- `UXTHEME.dll` — **Wine's PE DLL.** Wine 11.0's `uxtheme.dll` is seeded into the
  bottle's `System32` and runs inside the VM (`DllLoadPolicy::NativeOnly`), so
  `OpenThemeData`, `IsThemeActive`, `SetWindowTheme` and the theme-drawing entry
  points are its code, not a host export list. WIE's builtin stub module is
  gone; the OS-boundary imports the DLL needs (`GlobalAddAtomW`/`AddAtomW`/
  `GetAtomNameW`/`DeleteAtom*`, `lstrcmpW`/`lstrcmpiW`/`CompareStringOrdinal`,
  `RegisterUserApiHook`/`UnregisterUserApiHook`, `SetSysColors`,
  `GetDpiForSystem`, `SetThreadDpiAwarenessContext`, `MapWindowPoints`) are
  served by host handlers, and `SetPropW`/`GetPropW`/`RemovePropW` resolve a
  `MAKEINTATOM` name the way user32 does.
- `SETUPAPI.dll` + `CFGmgr32.dll` — empty device enumeration: GetClassDevs→fake
  HDEVINFO, EnumDeviceInfo→FALSE + ERROR_NO_MORE_ITEMS, DestroyDeviceInfoList→TRUE,
  CM_Get_Device_ID_List→CR_SUCCESS with empty buffer.
- `DBGHELP.dll` + `IMAGEHLP.dll` — no host stub any more: Wine 11.0's PE
  `dbghelp.dll` runs in the VM (`NativeOnly`) on the guest PEB, its
  `PEB_LDR_DATA` and the `ReadProcessMemory` / psapi / `RtlImage*` surface.
- `MSVCR71.dll` + `MSVCP71.dll` — legacy CRT forwarded into the existing
  `dispatch_ucrt` (added to `is_ucrt_library`); data imports (`_iob`, `_fmode`,
  `_acmdln`, `__initenv`) were already covered.

---

## SHELL32.dll — Wine's PE DLL

**Not implemented in WIE.** Wine 11.0's `shell32.dll` is seeded into the
bottle's `System32` and runs inside the VM (`DllLoadPolicy::NativeOnly`, the
same lane as `comctl32`, `uxtheme`, `urlmon`, `dbghelp`). WIE's builtin shell
module — `CommandLineToArgvW`, the CSIDL map, `SHGetFileInfo`, `ShellExecute`,
`ShellAboutW`, `DragAcceptFiles` — is gone; those are the PE DLL's own code
now, and `shell_folders` (micro-exes) plus a scratch probe run them end to end.

What the DLL needs from the host, all delivered as OS-boundary handlers:

- `kernel32!FindFirstFileW` / `GetFileAttributesW` / `GetPrivateProfileStringW`
  (`.ShellClassInfo` desktop.ini probes) and `Path*` from `shlwapi` — including
  `PathFindExtensionW`, added for `SHELL_FS_ProcessDisplayFilename`.
- `advapi32!RegQueryValueW` (legacy, default value, BYTES) for the explorer
  settings `shell32` reads next to the `RegQueryValueExW` it already had.
- `kernel32!GetVersion`: the packed DWORD's high bit marks the **Windows 9x**
  family, so it is clear now. Wine branches on it (`GetVersion() & 0x80000000`)
  in `shell32`'s display-name and `STRRET` code, and WIE was answering as
  Win9x on an NT profile.
- COM shell folders work without any `HKCR\CLSID\{…}\InprocServer32` seeding:
  `SHCoCreateInstance` resolves the builtin shell classes from an internal
  table, so `SHGetSpecialFolderPathW`, `SHGetFolderPathW` (out of the seeded
  `HKCU\…\Explorer\User Shell Folders`), `SHGetDesktopFolder`,
  `SHParseDisplayName` and `SHGetFileInfoW(SHGFI_DISPLAYNAME)` all work.
- `comctl32`'s delay-loaded MRU ordinals (`#151`–`#157`) now resolve: the PE
  export parser fills its ordinal map for **every** ordinal, not just the named
  ones, which is what `SHAddToRecentDocs` asks for.

**Open — the pidl walk recurses.** A *nested* path (`C:\Users\WIE\…\f.txt`,
i.e. anything below a drive root) and `SHGetFileInfoW(SHGFI_ATTRIBUTES)` never
return: `SHELL32_GetItemAttributes` / `SHELL32_GetDisplayNameOfChild` rebind the
desktop folder forever — the trace is `GetFileAttributesW(C:\Users\WIE\Desktop\)`
→ `GetPrivateProfileString(…\desktop.ini)` → `SHELL32_BindToChild` → repeat,
with the child folder inheriting its parent's `sPathTarget` because
`_ILSimpleGetTextW` returns no text for the item it was handed. `shell_folders`
therefore keeps its test file at the drive root and does not assert the
`SFGAO_*` half of the `SHFILEINFO` block.

**Open — `SHAddToRecentDocs`.** The MRU list persistence reaches
`ntdll!NtCreateKey` (comctl32 calls the native directly), which the host does
not serve yet; the call stops the session with that name.

**Open — drag & drop queries.** `DragQueryFileA/W`, `DragQueryPoint` and
`DragFinish` are Wine's exports now, so they read Wine's own `HDROP`, not the
host's `DragDropState`. The host still posts `WM_DROPFILES` with `FAKE_HDROP`,
which Wine cannot resolve. Serving those four from the host would need the
`host_exports` seam, with Wine's implementation as the fall-through.

---

## OLEAUT32.dll — Wine's PE DLL

**Not implemented in WIE.** `oleaut32.dll` is Wine's guest PE code: WIE seeds it
from the bottle's `System32` and runs it inside the VM, so the BSTR/Variant core,
the variant arithmetic family and every `SafeArray*` function come from that
binary rather than from a host export list.

---

## OLE32.dll — Wine's PE DLL

**Not implemented in WIE.** `ole32.dll` is Wine's guest PE code, run inside the
VM alongside `combase`/`coml2`/`rpcrt4`. COM class registration, `CoTaskMem*`,
the GUID string conversions and the OLE clipboard / drag-drop lane are all that
binary's own code.

The classic USER32 clipboard family (`RegisterClipboardFormatW/A`,
`Open/Close/EmptyClipboard`, `SetClipboardData/GetClipboardData`,
`EnumClipboardFormats`, `IsClipboardFormatAvailable`) stays WIE's own: it lives
in `crates/wie-winapi/src/clipboard.rs`, and its `ClipboardStore` is a field of
`ClipboardState`. Guest-side only — macOS NSPasteboard bridging is a documented
future lane.

---

## D3D9.dll — ~51 of 119 IDirect3DDevice9 methods (L1–L7 landed)

**Implemented** (all backed by the `d3d9_render/` software rasterizer — triangle/
line/point rasterization, VS/PS programs, texture sampling, depth/blend state,
region-limited present; 51 `IDirect3DDevice9` methods + the `IDirect3D9` core
(6) + texture/surface/vertex-buffer/index-buffer/shader objects (23)):

- `Direct3DCreate9`; `IDirect3D9`: `GetAdapterCount`, `GetAdapterMonitor`,
  `GetDeviceCaps`, `GetAdapterDisplayMode`, `CreateDevice`, `Release`
- Drawing: `DrawPrimitive`, `DrawIndexedPrimitive`, `DrawPrimitiveUP`,
  `DrawIndexedPrimitiveUP`; `BeginScene`/`EndScene`/`Present`/`Clear`
- Vertex/index buffers: `CreateVertexBuffer`, `CreateIndexBuffer`, `SetStreamSource`/
  `GetStreamSource`, `SetIndices`/`GetIndices`; `IDirect3DVertexBuffer9`/`IndexBuffer9`:
  `QueryInterface`, `AddRef`, `Release`, `Lock`, `Unlock`, `GetDesc`
- Textures: `CreateTexture`, `SetTexture`/`GetTexture`; `IDirect3DTexture9`:
  `GetLevelCount`, `GetSurfaceLevel`, `LockRect`, `UnlockRect`, `Release`
- Render targets / depth stencil: `CreateRenderTarget`, `SetRenderTarget`/
  `GetRenderTarget`, `CreateDepthStencilSurface`, `SetDepthStencilSurface`/
  `GetDepthStencilSurface`; `IDirect3DSurface9`: `LockRect`, `UnlockRect`,
  `GetDesc`, `Release`
- Shaders: `CreateVertexShader`/`GetVertexShader`/`SetVertexShader`,
  `CreatePixelShader`/`GetPixelShader`/`SetPixelShader`, the full
  `Set/GetVertexShaderConstant{F,I,B}` + `Set/GetPixelShaderConstantF` set,
  `IDirect3DVertexShader9`/`PixelShader9` `Release`
- State: `SetRenderState`/`GetRenderState`, `SetTextureStageState`/
  `GetTextureStageState`, `SetSamplerState`/`GetSamplerState`, `SetFVF`,
  `SetTransform`/`GetTransform`/`MultiplyTransform`, `SetViewport`/`GetViewport`,
  `SetScissorRect`

**Remaining gaps:**
- Cube/volume textures: `CreateCubeTexture`, `CreateVolumeTexture`
- Surfaces: `CreateOffscreenPlainSurface`, `GetBackBuffer`, `GetFrontBufferData`,
  `GetSurfaceFromRenderTarget`, `UpdateSurface`, `UpdateTexture`, `StretchRect`,
  `ColorFill`
- Shader lifecycle: `DeleteVertexShader`, `DeletePixelShader`
- Materials/lighting: `SetMaterial`/`GetMaterial`, `SetLight`/`GetLight`, `LightEnable`
- Clipping: `SetClipPlane`/`GetClipPlane`, `SetClipStatus`/`GetClipStatus`
- Queries: `CreateQuery`, `Issue`, `GetData`
- Swap chain / device lifecycle: `CreateAdditionalSwapChain`, `Reset`,
  `TestCooperativeLevel`, `DrawRectPatch`/`DrawTriPatch`
- Most remaining `Get*` state queries not listed above

---

## GDI32.dll — 38+ exports, real text/print/blit

**Implemented (real, not stubs):**
- **Text**: `TextOutA/W`, `ExtTextOutW`, `DrawTextA/W` — real glyph rasterization
  with macOS system fonts (glyph-coverage blending, OPAQUE/TRANSPARENT modes,
  fake-bold double-draw, strikeout/underline) into the DC backing store
  (`gdi32/text.rs`); `GetTextExtentPoint32A/W`, `GetTextMetricsA/W` (font metrics)
- **Print**: `CreateDCW`, `StartDocW`, `StartPage`, `EndPage`, `EndDoc`, `AbortDoc` —
  real print-DC jobs at 300 DPI; completed pages are written as
  `page-{n}.bmp` under `WIE_PRINT_TO` (`gdi32/print.rs`)
- **Blits**: `BitBlt` (real 32-bpp SRCCOPY blit to window surfaces),
  `PatBlt` (fills with the DC's selected brush color), `FillRect`
  (`gdi32/blit.rs` — `FillRect` is dispatched from the `user32.dll` name rows)
- **DIB round-trips** (Tier 2, `gdi32/dib.rs`): `GetDIBits`/`SetDIBits` — resolve
  the HBITMAP to its DIB-section buffer, size-query mode fills a full
  BITMAPINFOHEADER, scan-line copies honor top-down/bottom-up orientation
- **Regions** (Tier 2, `gdi32/regions.rs`): `CreateRectRgn`/`CreateEllipticRgn`/
  `CreatePolygonRgn`, `CombineRgn` (rect-list AND/OR/DIFF/XOR/COPY with
  NULL/SIMPLE/COMPLEX classification), `SetRectRgn`, `GetRgnBox`
- **Objects/state**: `CreateSolidBrush`, `CreatePen`, `CreateFontA/W`,
  `CreateFontIndirectA/W`, `CreateCompatibleBitmap`, `CreateCompatibleDC`,
  `CreateDIBSection` (allocates a pixel buffer selectable into DCs),
  `SelectObject`, `GetObjectA`, `GetStockObject` (7 brushes + 3 pens +
  SYSTEM_FONT + DEFAULT_PALETTE; unknown → 0), `SetBkColor`/`SetBkMode`/
  `SetTextColor`, `SetMapMode`, `Rectangle`, `DeleteDC` (drops print jobs),
  `DeleteObject`
- `GetDeviceCaps` — partial: ~30 screen indices + print-DC geometry, unknown → 0

**Stubs (accept input, return success, do nothing):**
- `StretchBlt` — returns 1, no scaling
- `GetPixel` — returns `FAKE_PIXEL_COLOR` (0)
- `SetPixel` — TRUE no-op (Tier 2)

**Font enumeration (landed, Tier 3):**
- `EnumFontFamiliesExW/A`, `EnumFontFamiliesW/A`, `EnumFontsW/A` — REAL enumeration
  over the host fontdb database (gdi32/enumerate.rs). Each family is written as
  ENUMLOGFONTEXW + TEXTMETRIC and delivered through the full-iteration guest-callback
  bridge (new `EnumerationCallbackRequested` signal; EnumWindows one-shot behavior
  preserved). `font_enum` micro counts 395 families.
- `GetGlyphOutlineW/A` — GGO_BITMAP (real monochrome rasterization + GLYPHMETRICS);
  GGO_NATIVE returns GDI_ERROR with a documented TODO.
- `AddFontResourceW/A` / `RemoveFontResourceW/A` — bottle-resolved fontdb
  load/unload (added fonts are enumerated from a separate database; documented
  limitation).

**Missing entirely:**
- `SetDIBitsToDevice`, `StretchDIBits`
- `FrameRgn`, `FillRgn`, `InvertRgn`, `PaintRgn`
- `GetRandomRgn`, `GetRegionData`
- `SetWorldTransform`, `GetWorldTransform`, `ModifyWorldTransform`
- `GetMapMode`, `SetGraphicsMode`, `GetGraphicsMode`
- `CreateEnhMetaFile`, `CloseEnhMetaFile`, `PlayEnhMetaFile`, `DeleteEnhMetaFile`
- `CreateHalftonePalette`, `CreatePalette`, `RealizePalette`, `SelectPalette`

---

## USER32.dll — ~80% coverage, windows are painted

**Partial / stub implementations:**
- `BeginPaint` / `EndPaint` — PAINTSTRUCT + surface-backed HDC, repaint loop drives WM_PAINT
- `ScrollWindowEx` / `ScrollDC` — return 1, no actual pixel scroll
- `DefWindowProcA/W` — returns 0 for unhandled messages
- `TrackMouseEvent` — returns 0
- `SetWindowsHookExW` — installs hook record, hooks never invoked
- `CallNextHookEx` — returns 0
- `SetTimer` / `KillTimer` — real deadline-tracked timer records, WM_TIMER delivered via the synthetic-message pump
- `SendMessageA/W` — synchronous dispatch into the target WndProc (WM_ERASEBKGND / WM_MDICREATE handled host-side)
- `LoadImageA/W` — returns fake handles, no image data loaded
- `SetWindowLongA/W` / `GetWindowLongA/W` — manages window data but may miss GWL_\* IDs
- `SetClassLongA/W` / `GetClassLongA/W` — partial
- `AdjustWindowRect` / `AdjustWindowRectEx` — partial
- `ScreenToClient` / `ClientToScreen` — functional for fake window rects
- `BringWindowToTop` — stub
- `SetParent` / `GetParent` — functional but no reparenting behavior
- `ShowWindow` / `ShowWindowAsync` — manages SW_\* flags, no real visibility
- `IsWindowVisible` / `IsWindowEnabled` — returns state from flags
- `InvalidateRect` / `ValidateRect` — real dirty-rect accumulation; invalidations bump the content revision so the idle reconcile republishes the window surface
- `GetDC` / `ReleaseDC` — surface-backed HDCs (getdc paints to the window surface)
- `GetWindowDC` — returns fake HDC for the whole window
- `BeginDeferWindowPos` / `DeferWindowPos` / `EndDeferWindowPos` — window-z-order tracking, no real reposition
- `CreateWindowExA/W` — registers window in hash map with client rect, styles, parent/child links
- `DestroyWindow` — cleans up window hash map entry
- `GetAsyncKeyState` — functional, reads real keyboard
- `PeekMessageA/W` / `GetMessageA/W` / `TranslateMessage` / `DispatchMessageA/W` — message pump works
- `RegisterClassA/W` / `UnregisterClassA/W` — functional class registration
- `MessageBoxA/W` — prints to stderr via tracing
- `GetSystemMetrics` — returns synthetic values (800x600 screen, etc.)

**Missing entirely (superseded items — accelerators, dialogs, focus/capture, menu APIs,
window placement, clipboard, SetTimer/WM_TIMER, drag-drop, SetWindowText-family, the
find/replace + Go To + font dialogs, status-bar paint, the EDIT caret + EM_SETHANDLE,
EnumWindows/EnumChildWindows, FindWindowA/W, caret family, DrawIcon —
are landed; see "Recently landed"):**
- `CreateAcceleratorTableA/W` (runtime-built tables; resource tables + TranslateAccelerator are landed)
- `MapDialogRect`
- `CheckDlgButton`, `CheckRadioButton`, `IsDlgButtonChecked`
- `GetUpdateRect`, `GetUpdateRgn`, `ExcludeUpdateRgn`
- `SetWindowRgn`, `GetWindowRgn`
- `ArrangeIconicWindows`
- `SetSysColors`, `SetSysColorsTemp`
- `DrawTextExA/W`, `TabbedTextOutA/W`
- `DrawEdge`, `DrawFrameControl`, `DrawCaption`
- `FrameRect`, `InvertRect`
- `WindowFromPoint`, `ChildWindowFromPoint`, `ChildWindowFromPointEx`
- `FindWindowExA/W`
- `EnumThreadWindows`
- `FlashWindow`, `FlashWindowEx`
- `OpenIcon`, `CloseWindow`
- `LockWindowUpdate`
- `SetCursorPos`, `ShowCursor`, `LoadCursorFromFileA/W`
  (`GetCursorPos`, `SetCursor`, `GetCursor`, `ClipCursor`, `GetClipCursor` landed)
- `CascadeWindows`, `TileWindows`

**Landed since this list was written** (now in the dense user32 table):
`RedrawWindow`, `GetDesktopWindow`, `SetForegroundWindow`/`GetForegroundWindow`,
`GetSysColorBrush`, `DrawMenuBar`, `FillRect` (gdi32 `handle_fill_rect`),
`GetCursorPos`, `SetCursor`, `GetCursor`, `ClipCursor`, `GetClipCursor`.

---

## ADVAPI32.dll — ~50% coverage, registry is minimal

**Registry missing (value/key storage landed — RegQueryValueExA/W, RegSetValueExA/W,
RegDeleteValueA/W, RegOpenKeyA/W, RegOpenKeyExA/W, RegCreateKeyExA/W, RegCloseKey +
per-bottle hive persistence; enumeration landed — RegEnumKeyExA/W, RegEnumValueA/W in
`dispatch_advapi32_extra`; key deletion + flush landed — RegDeleteKeyA/W, RegFlushKey
in `dispatch_advapi32_extra`; see "Recently landed"):**
- `RegLoadKeyA` / `RegLoadKeyW`
- `RegUnLoadKeyA` / `RegUnLoadKeyW`
- `RegConnectRegistryA` / `RegConnectRegistryW`
- `RegSaveKeyA` / `RegSaveKeyW` — documented no-op success (host per-bottle persistence covers it)
- `RegReplaceKeyA` / `RegReplaceKeyW`
- `RegSetKeySecurity` / `RegGetKeySecurity`
- `RegGetKeyName`
- `RegCopyTree`
- `RegDeleteTree`
- `RegDisablePredefinedCache`
- `RegFlushKey`

**Security missing:**
- `AccessCheck`
- `AllocateAndInitializeSid`
- `CheckTokenMembership`
- `CreatePrivateObjectSecurity`
- `DestroyPrivateObjectSecurity`
- `DuplicateToken` / `DuplicateTokenEx`
- `GetNamedSecurityInfoA` / `GetNamedSecurityInfoW`
- `SetNamedSecurityInfoA` / `SetNamedSecurityInfoW`
- `GetSecurityInfo` / `SetSecurityInfo`
- `ImpersonateSelf` / `RevertToSelf`
- `ImpersonateLoggedOnUser` / `RevertToSelf`
- `IsValidSid` / `EqualSid` / `CopySid` / `GetLengthSid`
- `LookupAccountNameA/W`, `LookupAccountSidA/W`
- `OpenThreadToken` (`OpenProcessToken` landed — fake token handle)
- `OpenProcessToken`, `AdjustTokenPrivileges`, `LookupPrivilegeValueA/W` (have implementations)

**Landed security/file-security:** `InitializeSecurityDescriptor`,
`SetSecurityDescriptorDacl`, `GetFileSecurityA/W`, `SetFileSecurityA/W`.

---

## KERNEL32.dll — ~90% coverage, mostly complete

**Landed since this list was written** (verified against `dispatch_kernel32_extra`
+ `kernel32/file_io/*`): `DuplicateHandle` (real handle duplication), `GetThreadPriority`
(validates the handle, returns THREAD_PRIORITY_NORMAL), `GetCompressedFileSizeA/W`,
`GetVolumeInformationA/W`, `GetDiskFreeSpaceW`/`GetDiskFreeSpaceExW`, `SetEndOfFile`,
`SetFileValidData`, `LockFile`/`UnlockFile`, `GetFileAttributesExA/W`, `BackupRead`/
`BackupSeek`/`BackupWrite`, `GetLongPathNameA/W`/`GetShortPathNameA/W`,
`GetTempPathA/W`/`GetTempFileNameA/W`, `GetWindowsDirectoryA/W`/`GetSystemDirectoryA/W`,
`GetComputerNameA/W`/`GetComputerNameExA/W`, `GetUserNameA/W`, `GetUserProfileDirectoryA/W`,
`OpenThread`, `CreateJobObjectA/W`/`AssignProcessToJobObject`, `CreateFileMappingW`/
`OpenFileMappingA/W`/`MapViewOfFile`/`UnmapViewOfFile`, `SetErrorMode`/`SetThreadErrorMode`,
`DebugBreak`/`IsDebuggerPresent`/`OutputDebugStringA/W`, `QueryFullProcessImageNameA/W`,
`GetProcessTimes`, `TerminateProcess`/`TerminateThread`, `SuspendThread`/`ResumeThread`,
`SignalObjectAndWait`, `SetThreadAffinityMask`, `CreateSemaphoreA/W`+`ReleaseSemaphore`
(see also `kernel32/misc/identity.rs`, `process_thread.rs`, `memory.rs`, `file_io/vol.rs`),
`FindFirstChangeNotificationW/A`, `FindNextChangeNotification`,
`FindCloseChangeNotification`, `ReadDirectoryChangesW` (synchronous form; backed by the
`notify` crate on kqueue — `DirectoryWatchObject` in sync_obj.rs, `CreateFileW(FILE_LIST_DIRECTORY)`
opens a directory as a watch anchor; overlapped/async → FALSE + ERROR_INVALID_PARAMETER),
`CreateProcessW/A` (in-process child `RuntimeSession` on a detached host thread —
`WinApiControlSignal::ChildProcessSpawnRequested`, `KernelObject::Process` in the parent
table, exit code delivered by the wrapper thread via `ProcessObject::finish`),
`GetExitCodeProcess` (STILL_ACTIVE until the child finishes), `OpenProcess`
(pid → handle map; self-pid pseudohandle). `spawn_child` micro verifies a child exits 42.

**Missing / stub:**
- `DeviceIoControl` — returns FALSE, `ERROR_INVALID_FUNCTION` (comment: "unsupported")
- `FindFirstStreamW` / `FindNextStreamW` — extra dispatch, basic (always `ERROR_HANDLE_EOF`)
- `GetDiskFreeSpaceA` / `GetDiskFreeSpaceExA` (W forms landed)
- `ReadFileScatter` / `WriteFileGather`
- `SetTempPathA`
- `GetSystemWindowsDirectoryA/W`
- `GetUserNameExA/W`
- `OpenProcess`
- `SetInformationJobObject` / `QueryInformationJobObject`
- `CreateNamedPipeA/W`, `ConnectNamedPipe`, `DisconnectNamedPipe`, `CallNamedPipe`, `WaitNamedPipe`
- `CreateFileMappingA` (W landed), `FlushViewOfFile`
- `GetThreadTimes`, `GetSystemTimes`
- `GetProcessIoCounters`
- `GetProcessMemoryInfo` (PSAPI), `EnumProcessModules` (PSAPI)
- `SetThreadIdealProcessor`
- `SetProcessPriorityBoost` / `GetProcessPriorityBoost`
- `SetThreadPriorityBoost` / `GetThreadPriorityBoost`
- `CreateSemaphoreExA/W` (base CreateSemaphoreA/W landed)
- `SHGetFolderPath` equivalents — may rely on SHELL32 (SHGetFolderPathW is implemented there)

---

## COMCTL32.dll — status bar + ImageList family + toolbar

**Implemented:**
- `DLLGetVersion`, `InitCommonControls` (ordinal 17), `InitCommonControlsEx`
- ImageList: `ImageList_Create`, `ImageList_AddMasked`, `ImageList_SetBkColor`, `ImageList_Destroy`,
  plus (Tier 2) `ImageList_Add`, `ImageList_GetImageCount`, `ImageList_GetIconSize`,
  `ImageList_SetIconSize`, `ImageList_Draw` (no-op), `ImageList_GetImageInfo` — a record
  table keeps the string-path and dense handlers in lockstep
- Status bar: `CreateStatusWindowA/W`, `STATUSCLASSNAMEW` class, `SB_SETPARTS`/`SB_SETTEXTW`/`SB_GETTEXTW`/`SB_GETTEXTLENGTHW` (see "Recently landed")
- Toolbar: `CreateToolbarEx` (Tier 2 — creates a real `ToolbarWindow32` child window record)

**Missing:**
- Rest of the ImageList family: `ImageList_ReplaceIcon`, `ImageList_Remove`,
  `ImageList_SetImageCount`, `ImageList_GetIcon`, `ImageList_SetOverlayImage`, `ImageList_BeginDrag`,
  `ImageList_EndDrag`, `ImageList_DragEnter`, `ImageList_DragLeave`, `ImageList_DragMove`,
  `ImageList_GetDragImage`, `ImageList_SetDragCursorImage`
- Toolbar messages: `Toolbar_Set*` (TB_* handled host-side only for the created window)
- All listview APIs: `ListView_Set*`, `ListView_Get*`, `ListView_InsertColumn`, `ListView_InsertItem`
- All treeview APIs: `TreeView_InsertItem`, `TreeView_DeleteItem`, `TreeView_Expand`, `TreeView_SelectItem`
- All tab control APIs: `TabCtrl_InsertItem`, `TabCtrl_DeleteItem`, `TabCtrl_SetCurSel`, `TabCtrl_GetCurSel`
- All up-down control APIs: `CreateUpDownControl`, `UDM_SetRange`, `UDM_GetRange`, `UDM_SetPos`, `UDM_GetPos`
- All progress bar APIs: `PBM_SetRange`, `PBM_SetPos`, `PBM_DeltaPos`, `PBM_SetMarquee`
- All trackbar APIs: `TBM_SetRange`, `TBM_SetPos`, `TBM_GetPos`, `TBM_SetTic`, `TBM_SetLineSize`, `TBM_SetPageSize`
- All header APIs: `Header_SetItem`, `Header_GetItem`, `Header_InsertItem`, `Header_DeleteItem`
- All rebar APIs
- All property sheet APIs: `PropertySheet`, `CreatePropertySheetPage`, `DestroyPropertySheetPage`
- All task dialog APIs: `TaskDialog`, `TaskDialogIndirect`

---

## WINMM.dll — timer + waveOut stubs

**Implemented:**
- `timeGetTime` — dense row, ms-since-session-epoch (guest clock table slot 2)
- `timeSetEvent` / `timeKillEvent` (Tier 2) — timer handle table in `WinmmState`
  (DllId::Winmm); store-only, callbacks fire on a future host stop
- `waveOutOpen` / `waveOutClose` / `waveOutPrepareHeader` / `waveOutUnprepareHeader` /
  `waveOutWrite` / `waveOutGetNumDevs` (Tier 2) — stub family, no host audio;
  a fake wave-out device exists

**Missing:**
- All other multimedia APIs: waveIn*, mixer*, midi*, aux*, joy*, PlaySound, mciSendString,
  timeGetSystemTime, timeBeginPeriod/timeEndPeriod

---

## UCRT.dll — ~80% coverage

**Landed since this list was written** (verified against `ucrt/mod.rs` dispatch):
`iswctype` (wide-char ctype mask test, `ucrt/string.rs` — RNotepad's whole-word Find
depends on it), `_set_app_type`/`__set_app_type`, `_time64`, `_localtime64`,
`_set_invalid_parameter_handler`, `__p__environ`/`__p__wenviron` (the environ
accessors; the `_environ`/`_wenviron` data symbols themselves are still not
exported), `_initterm`/`_initterm_e`.

**Likely missing (would be called by larger apps):**
- `_findfirst`, `_findnext`, `_findclose` (may use Win32 FindFirstFile instead)
- `_stat`, `_fstat`, `_wstat`
- `_access`, `_waccess`
- `_chdir`, `_wchdir`, `_mkdir`, `_wmkdir`, `_rmdir`, `_wrmdir`
- `_unlink`, `_wunlink`, `_remove`, `_wremove`
- `_rename`, `_wrename`
- `_getcwd`, `_wgetcwd`, `_getdcwd`, `_wgetdcwd`
- `_fullpath`, `_wfullpath`
- `_splitpath`, `_wsplitpath`, `_makepath`, `_wmakepath`
- `_dupenv_s`, `_wdupenv_s`, `_environ`, `_wenviron`
- `_localtime64_s`, `_gmtime64_s`, `_mktime64`, `_difftime64` (`_time64`/`_localtime64` landed)
- `_strftime_l`, `_wcsftime_l`, `_date`, `_strdate`, `_time`, `_strtime`, `_tzset`
- `_beginthread`, `_endthread` (`_beginthreadex`/`_endthreadex` have implementation)
- `_execute_onexit_table`, `_initialize_onexit_table`, `_register_onexit_function`
- `_CrtDbgReport` (debug CRT)
- `_controlfp`, `_control87`, `_statusfp`, `_clearfp`
- `_fpieee_flt`
- `_set_thread_local_invalid_parameter_handler` (`_set_invalid_parameter_handler` landed)
- `_seh_filter_dll`, `_seh_filter_exe`
- `_set_se_translator`

---

## GDI32.dll — additional specialty missing

Beyond the implemented set above (`TextOutA/W`, `ExtTextOutW`, `DrawTextA/W`,
`GetTextMetricsA/W`, `SetBkColor`/`SetBkMode`/`SetTextColor`, print path, `BitBlt`,
`PatBlt`, `FillRect`, object/state management):
- `GetDeviceCaps` — partial (only some indexes)
- `GetGlyphOutlineA/W` — GGO_BITMAP real (GGO_NATIVE TODO)
- `GetCharABCWidthsA/W`, `GetCharWidthA/W`, `GetCharWidth32A/W`
- `GetOutlineTextMetricsA/W`
- `GetKerningPairsA/W`
- `CreateScalableFontResourceA/W`
- `AddFontResourceA/W`, `AddFontMemResourceEx`, `RemoveFontResourceA/W` — the A/W
  file forms landed (fontdb load/unload); `AddFontMemResourceEx` missing
- `EnumFontsA/W`, `EnumFontFamiliesA/W`, `EnumFontFamiliesExA/W` — landed (real
  fontdb enumeration, see above)
- `GetFontLanguageInfo`, `GetFontUnicodeRanges`
- `GetGlyphIndicesA/W`
- `GetRasterizerCaps`
- `GetSystemPaletteEntries`, `GetSystemPaletteUse`, `SetSystemPaletteUse`
- `AnimatePalette`
- `ResizePalette`
- `SetTextAlign`, `SetTextCharacterExtra`, `SetTextJustification`
- `GetBkColor`, `GetBkMode`, `GetTextColor`, `GetTextAlign`, `GetTextCharacterExtra`
- `SetArcDirection`, `GetArcDirection`
- `SetMiterLimit`, `GetMiterLimit`
- `SetPolyFillMode`, `GetPolyFillMode`
- `SetROP2`, `GetROP2`
- `SetStretchBltMode`, `GetStretchBltMode`
- `SetBrushOrgEx`, `GetBrushOrgEx`
- `SetPixelFormat`, `DescribePixelFormat`, `ChoosePixelFormat`, `GetPixelFormat`, `SwapBuffers` (OpenGL interop)
