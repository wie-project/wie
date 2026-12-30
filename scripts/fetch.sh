#!/usr/bin/env bash
# Fetch a real Windows app into real_exes/ for testing (the apps are
# gitignored — run this once per app, or pass --force to re-fetch).
#
# Usage:
#   ./scripts/fetch.sh <app> [--force]
#   ./scripts/fetch.sh --list | --help
#
# Apps:
#   7za       — 7-Zip Extra x64 console PE        [curl + p7zip]
#   2048      — mevdschee/2048.c terminal game    [curl + mingw-w64]
#   notepad   — katahiromz/RNotepad               [git + cmake + mingw-w64]
#   doomretro — DOOM Retro win64 build (SDL2/GL)  [curl + unzip]
#   freedoom  — FreeDoom IWADs for it             [curl + unzip]
#   vscodium  — VSCodium win64 (Electron/Chromium)[curl + unzip]
#   audacity  — Audacity win64 (WASAPI/DSound)    [curl + p7zip]
#   godot     — Godot win64 (Vulkan/D3D12/GL3)    [curl + unzip]
#   ppsspp    — PPSSPP win64 (D3D11/Vulkan/GL)    [curl + unzip]
#   ilspy     — ILSpy win64 (.NET/WPF/D3D9/DWrite)[curl + unzip]
#   firefox   — Mozilla Firefox win64 installer   [curl]
#   chrome    — Google Chrome win64 MSI           [curl]
#   vlc       — VLC win64 portable (DirectShow)   [curl + unzip]
#   handbrake — HandBrake win64 portable (.NET)   [curl + unzip]
#   pot       — pot win64 installer (WebView2)    [curl]
#   localsend — LocalSend win64 portable (Flutter)[curl + unzip]
#   github-desktop — GitHub Desktop win64 setup   [curl]
#   keepassxc — KeePassXC win64 portable (Qt)     [curl + unzip]
#   notepadpp — Notepad++ win64 portable (Win32)  [curl + unzip]
#   winrar    — WinRAR win64 installer            [curl]
#   tightvnc  — TightVNC win64 MSI                [curl]
#   python    — Python win64 installer            [curl]
#   kyty      — Kyty PS4/PS5 emulator win64       [curl + unzip]
#   obs       — OBS Studio win64 portable (Qt/D3D11/MF) [curl + unzip]
#   pcsx2     — PCSX2 PS2 emulator win64 (Qt/D3D12/Vk)  [curl + p7zip]
#   sharex    — ShareX win64 portable (.NET/WinForms)   [curl + unzip]
#   shotcut   — Shotcut video editor win64 (Qt/MLT)     [curl + unzip]
#   wezterm   — WezTerm win64 portable (ConPTY/GL/EGL)  [curl + unzip]
#   x64dbg    — x64dbg debugger win64 (Win32/DbgHelp)   [curl + unzip]
#   wine      — Wine's CRT DLLs into guest-dlls/  [curl + mingw-w64]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DEST="$ROOT/real_exes"

# Pinned release versions, used by the release downloads below. Nothing here
# asks for "latest": a fixture that changes under the tests is not a fixture,
# which is the same reason the micro-exes are tracked in git and these are not.
DOOMRETRO_VERSION=6.3
FREEDOOM_VERSION=0.13.0
VSCODIUM_VERSION=1.143.17232
AUDACITY_VERSION=4.0.2
GODOT_VERSION=4.7.2-stable
PPSSPP_VERSION=1.20.4
ILSPY_TAG=v11.2
ILSPY_VERSION=11.2.0.10050
FIREFOX_VERSION=162.0.2
VLC_VERSION=3.0.21
HANDBRAKE_VERSION=1.12.0
POT_VERSION=3.0.7
LOCALSEND_VERSION=1.19.1
GITHUB_DESKTOP_RELEASE=4.0.1-53be01da
KEEPASSXC_VERSION=2.8.0
NOTEPADPP_VERSION=8.9.9.1
WINRAR_VERSION=711
TIGHTVNC_VERSION=2.8.85
PYTHON_VERSION=3.14.0
KYTY_VERSION=0.2.0
OBS_VERSION=33.1.0
PCSX2_VERSION=2.8.2
SHAREX_VERSION=22.5.0
SHOTCUT_VERSION=26.11.15
WEZTERM_VERSION=20240203-110809-5046fc22
X64DBG_TAG=2026.05.27
X64DBG_ASSET=snapshot_2026-05-27_12-11.zip

# Wine's PE builds of the C and C++ runtimes, from WineHQ's Debian package. The
# test gates run guests on them (`wie` itself downloads the published copies,
# pinned in crates/wie-winapi/src/vfs/guest_dlls.rs); they are gitignored. LGPL-2.1-or-later, see
# THIRD_PARTY.md. The strip below is not byte-reproducible, so a re-fetch
# changes the files and invalidates every pin: re-run
# ./scripts/guest-dll-pins.sh after it and upload those bytes.
WINE_VERSION=11.0.0.0~bookworm-1
WINE_SHA256=e9c3d15171cd8d3bb164d742cdab7af43c0159dd8a91cd7ef237c7e5c8259675
WINE_DLLS=(ucrtbase msvcrt vcruntime140 vcruntime140_1 msvcp140
  concrt140 msvcp140_1 msvcp140_2 msvcp140_atomic_wait msvcp140_codecvt_ids
  vcomp140 vcomp vcomp100 vcomp110 vcomp120
  msimg32 hid cabinet version bcrypt bcryptprimitives dwmapi
  shcore shlwapi
  rpcrt4 coml2 combase propsys oleaut32 ole32
  comctl32 comdlg32
  urlmon uxtheme shell32
  dbghelp imagehlp
  crypt32 wintrust ncrypt rsaenh cryptnet cryptui
  psapi userenv wtsapi32 powrprof rstrtmgr mpr pdh wevtapi credui normaliz lz32
  setupapi
  gdiplus windowscodecs usp10 riched20 msftedit mlang t2embed fontsub
  d3dcompiler_47
  oleacc oledlg olepro32 hlink xmllite msxml3 msxml6
  xinput1_3 xinput1_4 xinput9_1_0
  atl atl80 atl90 atl100 atl110
  msacm32 msvfw32 avifil32
  scrrun jscript vbscript
  msvcr71 msvcp71 msvcr80 msvcp80 msvcr90 msvcp90 msvcr100 msvcp100 msvcr110 msvcp110 msvcr120 msvcp120 msvcp60
  wsock32 mswsock dhcpcsvc httpapi fwpuclnt sensapi netprofm
  rasapi32 rasdlg tapi32 jsproxy
  cryptsp cryptdll dssenh authz aclui samlib srvcli netutils cryptext
  wbemprox wbemdisp
  msi mspatcha sxs sfc sfc_os wer faultrep ktmw32 fltlib
  taskschd tdh winsta apphelp slc virtdisk vssapi wevtsvc
  clusapi resutils spoolss wuapi winbrand
  shfolder riched32 msls31 dispex activeds adsldpc msdmo dbgeng
  odbccp32 oledb32 msdaps msctf uiautomationcore compstui sti wiaservc
  msxml msxml2 msxml4
  devenum avicap32 ksuser
  sechost cryptbase security profapi msasn1 mscat32 softpub mssign32 mssip32 msisip ntdsapi
  msvcp_win vcomp90 vccorlib140 wintypes rtworkq msvcr70 msvcp70 msvcrt20 msvcrt40 crtdll
  dhcpcsvc6 wldap32 websocket hnetcfg iertutil url advpack comcat actxprxy wmi wmiutils
  esent sppc srclient tzres xinput1_1 xinput1_2 xinputuap gameinput
  comctl32_v6 amsi wldp tbs winbio winusb wimgapi msdelta mscms cryptxml
  webservices wsdapi sapi uianimation uiribbon magnification ninput
  printui prntvpt xpsprint xpssvcs glu32)

# Wine 11.0's PE modules that are not `.dll`: the DirectShow filters and ACM
# codecs keep the extension their import table names them by, and so does the
# HTML property sheet. The programs are the command interpreter and the tools a
# console session uses. Listed whole, unlike WINE_DLLS.
WINE_PE_EXTRAS=(l3codecx.ax msadp32.acm imaadp32.acm msg711.acm msgsm32.acm
  l3codeca.acm hhctrl.ocx
  cmd.exe attrib.exe chcp.com find.exe findstr.exe hostname.exe sort.exe
  tasklist.exe timeout.exe where.exe whoami.exe xcopy.exe)

usage() {
  # The comment block above, minus the shebang and the `set -eu` line that ends
  # it. Delimited by that marker rather than by line numbers: the numbers used
  # to be here, and the last edit to the app list silently truncated --help.
  sed -n '2,/^set -euo/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'
}

# ---------------------------------------------------------------- 7-Zip
fetch_7za() {
  # One-time setup: download the Windows x64 7-Zip Extra PE into real_exes/.
  # Requires: curl, Homebrew p7zip (for unpacking the Extra archive).
  if [[ -f "$DEST/7za.exe" ]]; then
    echo "7za.exe already present at $DEST/7za.exe"
    file "$DEST/7za.exe"
    exit 0
  fi

  if ! command -v 7za &>/dev/null; then
    echo "Installing p7zip (needed to unpack the Extra archive)…"
    brew install p7zip
  fi

  mkdir -p "$DEST"

  VER=26.02
  VER_COMPACT=2602
  TMP="/tmp/7z-extra-$$"
  mkdir -p "$TMP"

  curl -fL -o "$TMP/extra.7z" \
    "https://github.com/ip7z/7zip/releases/download/${VER}/7z${VER_COMPACT}-extra.7z"

  7za x -y -o"$TMP/out" "$TMP/extra.7z"

  cp -f "$TMP/out/x64/7za.exe"  "$DEST/"
  cp -f "$TMP/out/x64/7za.dll"  "$DEST/"
  cp -f "$TMP/out/x64/7zxa.dll" "$DEST/"

  rm -rf "$TMP"

  echo "downloaded:"
  file "$DEST/7za.exe"
}

# ------------------------------------------------------------------ 2048
fetch_2048() {
  # Fetch and compile the terminal version of 2048 from mevdschee/2048.c
  # into real_exes/. Requires: curl, x86_64-w64-mingw32-gcc (Homebrew mingw-w64).
  FORCE="${1:-}"
  if [[ -f "$DEST/2048.exe" ]] && [[ -f "$DEST/2048.c" ]] && [[ "$FORCE" != "--force" ]]; then
    echo "2048 already present at $DEST/2048.exe (pass --force to re-fetch)"
    file "$DEST/2048.exe"
    exit 0
  fi

  if ! command -v x86_64-w64-mingw32-gcc &>/dev/null; then
    echo "Error: x86_64-w64-mingw32-gcc not found."
    echo "Install with: brew install mingw-w64"
    exit 1
  fi

  mkdir -p "$DEST"

  echo "Downloading 2048.c from mevdschee/2048.c…"
  curl -fL -o "$DEST/2048.c" \
    "https://raw.githubusercontent.com/mevdschee/2048.c/master/2048.c"

  echo "Patching for mingw-w64 (replace POSIX termios with Windows console API)…"
  SRC="$DEST/2048.c"
  python3 << PYEOF
with open("$SRC") as f:
    src = f.read()

# Replace POSIX includes
src = src.replace('#define _XOPEN_SOURCE 500 // for: usleep\n', '')
src = src.replace('#include <unistd.h>', '#include <windows.h>')
src = src.replace('#include <termios.h>', '#include <conio.h>')

# Replace setBufferedInput with Windows console mode version
old_func = "void setBufferedInput(bool enable)\n{\n\tstatic bool enabled = true;\n\tstatic struct termios old;\n\tstruct termios new;\n\n\tif (enable && !enabled)\n\t{\n\t\t// restore the former settings\n\t\ttcsetattr(STDIN_FILENO, TCSANOW, &old);\n\t\t// set the new state\n\t\tenabled = true;\n\t}\n\telse if (!enable && enabled)\n\t{\n\t\t// get the terminal settings for standard input\n\t\ttcgetattr(STDIN_FILENO, &new);\n\t\t// we want to keep the old setting to restore them at the end\n\t\told = new;\n\t\t// disable canonical mode (buffered i/o) and local echo\n\t\tnew.c_lflag &= (~ICANON & ~ECHO);\n\t\t// set the new settings immediately\n\t\ttcsetattr(STDIN_FILENO, TCSANOW, &new);\n\t\t// set the new state\n\t\tenabled = false;\n\t}\n}"

new_func = "void setBufferedInput(bool enable)\n{\n\tstatic HANDLE hStdin = INVALID_HANDLE_VALUE;\n\tstatic DWORD oldMode = 0;\n\tstatic bool enabled = true;\n\tif (enable && !enabled) {\n\t\tif (hStdin != INVALID_HANDLE_VALUE)\n\t\t\tSetConsoleMode(hStdin, oldMode);\n\t\tenabled = true;\n\t} else if (!enable && enabled) {\n\t\thStdin = GetStdHandle(STD_INPUT_HANDLE);\n\t\tGetConsoleMode(hStdin, &oldMode);\n\t\tSetConsoleMode(hStdin, oldMode & ~(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT));\n\t\tenabled = false;\n\t}\n}"

src = src.replace(old_func, new_func)

# Replace usleep with Sleep
src = src.replace('usleep(150 * 1000)', 'Sleep(150)')

with open("$SRC", 'w') as f:
    f.write(src)
PYEOF

  echo "Compiling with x86_64-w64-mingw32-gcc…"
  x86_64-w64-mingw32-gcc -O2 -o "$DEST/2048.exe" "$DEST/2048.c"

  echo "done:"
  file "$DEST/2048.exe"
}

# ---------------------------------------------------------------- Notepad
fetch_notepad() {
  # One-time setup: clone katahiromz/RNotepad and cross-build notepad.exe.
  # Requires: git, cmake, x86_64-w64-mingw32-gcc (Homebrew mingw-w64).
  # Source tree lives inside real_exes/ (gitignored) so it never shows in git status.
  SRC="$DEST/.rnotepad-src"

  if [[ -f "$DEST/notepad.exe" ]]; then
    echo "notepad.exe already present at $DEST/notepad.exe"
    file "$DEST/notepad.exe"
    exit 0
  fi

  mkdir -p "$DEST"

  if [[ ! -d "$SRC" ]]; then
    git clone --depth 1 https://github.com/katahiromz/RNotepad "$SRC"
  fi

  # Drop any stale configure (e.g. one run without CMAKE_SYSTEM_NAME that cached
  # native Apple flags like -arch arm64, which mingw-gcc rejects).
  if [[ -f "$SRC/build/CMakeCache.txt" ]]; then
    rm -rf "$SRC/build"
  fi

  # CMAKE_SYSTEM_NAME=Windows keeps CMake from injecting macOS-only flags
  # (-arch arm64) into the mingw compiler command line.
  # -mcrtdll=msvcrt-os: Homebrew mingw-w64 defaults to the UCRT; the plan and
  # the real Win7 notepad target assume msvcrt.dll, which WIE supports
  # (micro-exes use it). Note the -os variant is required: Homebrew aliases
  # libmsvcrt.a to the UCRT import lib (byte-identical to libucrt.a), and plain
  # -mcrtdll=msvcrt is silently ignored, still linking api-ms-win-crt-*.
  # libmsvcrt-os.a is the real msvcrt.dll import library.
  cmake -S "$SRC" -B "$SRC/build" -G "Unix Makefiles" \
    -DCMAKE_SYSTEM_NAME=Windows \
    -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_C_COMPILER=x86_64-w64-mingw32-gcc \
    -DCMAKE_RC_COMPILER=x86_64-w64-mingw32-windres \
    -DCMAKE_C_FLAGS="-mcrtdll=msvcrt-os"

  cmake --build "$SRC/build" --parallel

  # Upstream output name varies (notepad.exe vs RNotepad.exe); pick whichever exists.
  EXE="$(find "$SRC/build" -maxdepth 2 -iname '*.exe' -type f | head -n 1)"
  if [[ -z "$EXE" ]]; then
    echo "error: no .exe produced in $SRC/build" >&2
    exit 1
  fi

  cp -f "$EXE" "$DEST/notepad.exe"
  echo "built:"
  file "$DEST/notepad.exe"
}

# --------------------------------------------------------- release assets
# Shared by the two release downloads below. The version is pinned above; the
# expected hash is read from the release itself, because GitHub publishes
# `assets[].digest` as `sha256:<hex>`. That is what keeps the pin honest without
# a hand-copied constant: bumping the version cannot leave a stale hash behind,
# and an asset that changed upstream fails the fetch instead of quietly becoming
# the next test input.
api_get() {
  # $1 url. Uses $GITHUB_TOKEN when the environment has one: CI does, and an
  # authenticated call is not bound by the 60/hour anonymous rate limit.
  if [[ -n "${GITHUB_TOKEN:-}" ]]; then
    curl -fsSL -H "Authorization: Bearer $GITHUB_TOKEN" "$1"
  else
    curl -fsSL "$1"
  fi
}

release_asset_sha256() {
  # $1 owner/repo, $2 tag, $3 asset name -> the asset's sha256, bare hex.
  local json
  json="$(api_get "https://api.github.com/repos/$1/releases/tags/$2")"
  ASSET="$3" JSON="$json" python3 -c '
import json, os, sys

name = os.environ["ASSET"]
for asset in json.loads(os.environ["JSON"]).get("assets", []):
    if asset["name"] == name:
        digest = asset.get("digest") or ""
        if not digest.startswith("sha256:"):
            sys.exit("%s has no sha256 digest in that release" % name)
        print(digest[len("sha256:"):])
        break
else:
    sys.exit("no asset named %s in that release" % name)
'
}

release_checksum_sha256() {
  # $1 owner/repo, $2 tag, $3 the release's CHECKSUM asset, $4 the file it names.
  # Needed where the release predates `assets[].digest` (FreeDoom v0.13.0 is
  # from 2024). The asset is a BSD-style list — `SHA256 (name) = <hex>` — inside
  # a PGP-signed message. The signature is left unchecked: what matters here is
  # that the hash travels with the release instead of being copied into this
  # file, which is the whole point of not pinning a constant.
  local body
  body="$(api_get "https://github.com/$1/releases/download/$2/$3")"
  printf '%s\n' "$body" | awk -v f="$4" '$1 == "SHA256" && $2 == "(" f ")" { print $4 }'
}

verify_sha256() {
  # $1 file, $2 expected hex, $3 label for the messages.
  local got
  if [[ -z "$2" ]]; then
    echo "error: $3 — the release published no sha256 to check against" >&2
    return 1
  fi
  got="$(shasum -a 256 "$1" | awk '{print $1}')"
  if [[ "$got" != "$2" ]]; then
    echo "error: $3 checksum mismatch" >&2
    echo "  expected $2" >&2
    echo "  got      $got" >&2
    echo "  the release asset was replaced upstream, or the download truncated" >&2
    return 1
  fi
  echo "$3 verified (sha256 ${got:0:12}…)"
}

# ------------------------------------------------------------ DOOM Retro
fetch_doomretro() {
  # One-time setup: download the pinned DOOM Retro win64 bundle (game exe +
  # its own resource WAD + SDL2/SDL2_mixer + audio codecs) into
  # real_exes/doomretro/. Requires: curl, unzip, python3.
  #
  # The bundle ships no Doom IWAD — `doomretro.wad` is the game's resource file,
  # not a map set — so it cannot boot on its own. `./scripts/fetch.sh freedoom`
  # puts the free ones beside it.
  FORCE="${1:-}"
  DIR="$DEST/doomretro"
  ASSET="doomretro-${DOOMRETRO_VERSION}-win64.zip"

  if [[ -f "$DIR/doomretro.exe" && "$FORCE" != "--force" ]]; then
    echo "doomretro already present at $DIR/doomretro.exe (pass --force to re-fetch)"
    file "$DIR/doomretro.exe"
    exit 0
  fi

  TMP="/tmp/doomretro-$$"
  mkdir -p "$TMP" "$DIR"

  curl -fL -o "$TMP/$ASSET" \
    "https://github.com/bradharding/doomretro/releases/download/v${DOOMRETRO_VERSION}/$ASSET"
  verify_sha256 "$TMP/$ASSET" \
    "$(release_asset_sha256 bradharding/doomretro "v${DOOMRETRO_VERSION}" "$ASSET")" \
    "DOOM Retro $DOOMRETRO_VERSION"

  unzip -q -o "$TMP/$ASSET" -d "$DIR"
  rm -rf "$TMP"

  echo "downloaded:"
  file "$DIR/doomretro.exe"
  # doomretro.wad comes in the bundle and is loaded automatically, but it is a
  # PWAD (DEHACKED + replacement graphics, no maps), so it cannot stand in for
  # the IWAD the engine boots from.
  echo "note: doomretro.wad ships here and is auto-loaded, but it is a PWAD with no"
  echo "      maps — the engine still needs an IWAD: one you own (-iwad doom.wad),"
  echo "      or ./scripts/fetch.sh freedoom"
}

# --------------------------------------------------------------- FreeDoom
fetch_freedoom() {
  # The free IWADs DOOM Retro needs to boot, next to its exe: freedoom1.wad
  # stands in for DOOM.WAD, freedoom2.wad for DOOM2.WAD (the one
  # docs/perf-doom.md and docs/where-time-goes.md run with). FreeDoom is a
  # from-scratch replacement for Doom's art, levels and sound, so no commercial
  # WAD is needed to reproduce those measurements.
  FORCE="${1:-}"
  DIR="$DEST/doomretro"
  ASSET="freedoom-${FREEDOOM_VERSION}.zip"

  if [[ -f "$DIR/freedoom2.wad" && "$FORCE" != "--force" ]]; then
    echo "freedoom already present at $DIR/freedoom2.wad (pass --force to re-fetch)"
    exit 0
  fi

  TMP="/tmp/freedoom-$$"
  mkdir -p "$TMP" "$DIR"

  curl -fL -o "$TMP/$ASSET" \
    "https://github.com/freedoom/freedoom/releases/download/v${FREEDOOM_VERSION}/$ASSET"
  verify_sha256 "$TMP/$ASSET" \
    "$(release_checksum_sha256 freedoom/freedoom "v${FREEDOOM_VERSION}" \
        "freedoom-${FREEDOOM_VERSION}-CHECKSUM" "$ASSET")" \
    "FreeDoom $FREEDOOM_VERSION"

  # The archive also holds the manuals (two PDFs per language) that are not test
  # input, so name the two members instead of unpacking all 24 MB.
  unzip -q -o -j "$TMP/$ASSET" \
    "freedoom-${FREEDOOM_VERSION}/freedoom1.wad" \
    "freedoom-${FREEDOOM_VERSION}/freedoom2.wad" \
    -d "$DIR"
  rm -rf "$TMP"

  echo "downloaded:"
  ls -lh "$DIR/freedoom1.wad" "$DIR/freedoom2.wad"
}

# --------------------------------------------------------------- VSCodium
fetch_vscodium() {
  # Electron/Chromium win64 portable build — exercises D3D11/DXGI/ANGLE/DComp,
  # DWrite/D2D1, WASAPI, WinHTTP/WS2_32, Crypt32/BCrypt/Schannel, Shell32, WinRT.
  FORCE="${1:-}"
  DIR="$DEST/vscodium"
  ASSET="VSCodium-win32-x64-${VSCODIUM_VERSION}.zip"

  if [[ -f "$DIR/VSCodium.exe" && "$FORCE" != "--force" ]]; then
    echo "vscodium already present at $DIR/VSCodium.exe (pass --force to re-fetch)"
    file "$DIR/VSCodium.exe"
    exit 0
  fi

  TMP="/tmp/vscodium-$$"
  mkdir -p "$TMP" "$DIR"

  curl -fL -o "$TMP/$ASSET" \
    "https://github.com/VSCodium/vscodium/releases/download/${VSCODIUM_VERSION}/$ASSET"
  verify_sha256 "$TMP/$ASSET" \
    "$(release_asset_sha256 VSCodium/vscodium "${VSCODIUM_VERSION}" "$ASSET")" \
    "VSCodium $VSCODIUM_VERSION"

  unzip -q -o "$TMP/$ASSET" -d "$DIR"
  rm -rf "$TMP"

  echo "downloaded:"
  file "$DIR/VSCodium.exe"
}

# --------------------------------------------------------------- Audacity
fetch_audacity() {
  # Open-source audio editor (x86_64 portable .7z) — exercises WASAPI
  # (mmdevapi/audioses), DirectSound, winmm, avrt, msacm32, COM/OLE, GUI.
  FORCE="${1:-}"
  DIR="$DEST/audacity"
  ASSET="audacity-win-${AUDACITY_VERSION}-x86_64.7z"
  EXISTING="$(find "$DIR" -maxdepth 3 -iname 'audacity.exe' -type f 2>/dev/null | head -n 1 || true)"

  if [[ -n "$EXISTING" && "$FORCE" != "--force" ]]; then
    echo "audacity already present at $EXISTING (pass --force to re-fetch)"
    file "$EXISTING"
    exit 0
  fi

  if ! command -v 7za &>/dev/null; then
    echo "Installing p7zip (needed to unpack the Audacity archive)…"
    brew install p7zip
  fi

  TMP="/tmp/audacity-$$"
  mkdir -p "$TMP" "$DIR"

  curl -fL -o "$TMP/$ASSET" \
    "https://github.com/audacity/audacity/releases/download/Audacity-${AUDACITY_VERSION}/$ASSET"
  verify_sha256 "$TMP/$ASSET" \
    "$(release_asset_sha256 audacity/audacity "Audacity-${AUDACITY_VERSION}" "$ASSET")" \
    "Audacity $AUDACITY_VERSION"

  7za x -y -o"$DIR" "$TMP/$ASSET" >/dev/null
  rm -rf "$TMP"

  EXE="$(find "$DIR" -maxdepth 3 -iname 'audacity.exe' -type f | head -n 1)"
  echo "downloaded:"
  file "$EXE"
}

# ------------------------------------------------------------------ Godot
fetch_godot() {
  # Open-source game engine (win64 portable) — exercises Vulkan, D3D12, and
  # OpenGL3 (--rendering-driver vulkan|d3d12|opengl3), DXGI, WASAPI, XInput,
  # DirectInput8, WinHTTP/WS2_32, Crypt32, DWM, ComDlg32.
  FORCE="${1:-}"
  DIR="$DEST/godot"
  ASSET="Godot_v${GODOT_VERSION}_win64.exe.zip"
  EXE="$DIR/Godot_v${GODOT_VERSION}_win64.exe"

  if [[ -f "$EXE" && "$FORCE" != "--force" ]]; then
    echo "godot already present at $EXE (pass --force to re-fetch)"
    file "$EXE"
    exit 0
  fi

  TMP="/tmp/godot-$$"
  mkdir -p "$TMP" "$DIR"

  curl -fL -o "$TMP/$ASSET" \
    "https://github.com/godotengine/godot/releases/download/${GODOT_VERSION}/$ASSET"
  verify_sha256 "$TMP/$ASSET" \
    "$(release_asset_sha256 godotengine/godot "${GODOT_VERSION}" "$ASSET")" \
    "Godot $GODOT_VERSION"

  unzip -q -o "$TMP/$ASSET" -d "$DIR"
  rm -rf "$TMP"

  echo "downloaded:"
  file "$EXE"
}

# ----------------------------------------------------------------- PPSSPP
fetch_ppsspp() {
  # Open-source PSP emulator (win64 portable) — exercises D3D11, D3DCompiler,
  # Vulkan, OpenGL, DXGI, XInput, DirectInput8, DirectSound, WASAPI.
  FORCE="${1:-}"
  DIR="$DEST/ppsspp"
  ASSET="PPSSPP-v${PPSSPP_VERSION}-Windows-x64.zip"
  EXE="$DIR/PPSSPPWindows64.exe"

  if [[ -f "$EXE" && "$FORCE" != "--force" ]]; then
    echo "ppsspp already present at $EXE (pass --force to re-fetch)"
    file "$EXE"
    exit 0
  fi

  TMP="/tmp/ppsspp-$$"
  mkdir -p "$TMP" "$DIR"

  curl -fL -o "$TMP/$ASSET" \
    "https://github.com/hrydgard/ppsspp/releases/download/v${PPSSPP_VERSION}/$ASSET"
  verify_sha256 "$TMP/$ASSET" \
    "$(release_asset_sha256 hrydgard/ppsspp "v${PPSSPP_VERSION}" "$ASSET")" \
    "PPSSPP $PPSSPP_VERSION"

  unzip -q -o "$TMP/$ASSET" -d "$DIR"
  rm -rf "$TMP"

  echo "downloaded:"
  file "$EXE"
}

# ------------------------------------------------------------------ ILSpy
fetch_ilspy() {
  # Open-source .NET decompiler (self-contained .NET x64 WPF) — exercises
  # CoreCLR, WPF (D3D9, DWrite, D2D1, WIC, DWM), ComDlg32, Shell32, BCrypt.
  FORCE="${1:-}"
  DIR="$DEST/ilspy"
  ASSET="ILSpy_windows_selfcontained_${ILSPY_VERSION}-x64.zip"
  EXE="$DIR/ILSpy.exe"

  if [[ -f "$EXE" && "$FORCE" != "--force" ]]; then
    echo "ilspy already present at $EXE (pass --force to re-fetch)"
    file "$EXE"
    exit 0
  fi

  TMP="/tmp/ilspy-$$"
  mkdir -p "$TMP" "$DIR"

  curl -fL -o "$TMP/$ASSET" \
    "https://github.com/icsharpcode/ILSpy/releases/download/${ILSPY_TAG}/$ASSET"
  verify_sha256 "$TMP/$ASSET" \
    "$(release_asset_sha256 icsharpcode/ILSpy "${ILSPY_TAG}" "$ASSET")" \
    "ILSpy $ILSPY_VERSION"

  unzip -q -o "$TMP/$ASSET" -d "$DIR"
  rm -rf "$TMP"

  echo "downloaded:"
  file "$EXE"
}

# ---------------------------------------------------------------- Firefox
fetch_firefox() {
  # Mozilla Firefox win64 installer (install with `wie setup`).
  FORCE="${1:-}"
  OUT="$DEST/firefox-${FIREFOX_VERSION}-setup.exe"

  if [[ -f "$OUT" && "$FORCE" != "--force" ]]; then
    echo "firefox already present at $OUT (pass --force to re-fetch)"
    file "$OUT"
    exit 0
  fi

  mkdir -p "$DEST"
  curl -fL -o "$OUT" \
    "https://download-installer.cdn.mozilla.net/pub/firefox/releases/${FIREFOX_VERSION}/win64/en-US/Firefox%20Setup%20${FIREFOX_VERSION}.exe"

  echo "downloaded (install with: wie setup $OUT):"
  file "$OUT"
}

# ----------------------------------------------------------------- Chrome
fetch_chrome() {
  # Google Chrome win64 standalone MSI installer (install with `wie setup`).
  FORCE="${1:-}"
  OUT="$DEST/GoogleChromeStandaloneEnterprise64.msi"

  if [[ -f "$OUT" && "$FORCE" != "--force" ]]; then
    echo "chrome already present at $OUT (pass --force to re-fetch)"
    file "$OUT"
    exit 0
  fi

  mkdir -p "$DEST"
  curl -fL -o "$OUT" \
    "https://dl.google.com/chrome/install/GoogleChromeStandaloneEnterprise64.msi"

  echo "downloaded (install with: wie setup $OUT):"
  file "$OUT"
}

# -------------------------------------------------------------------- VLC
fetch_vlc() {
  # VLC media player win64 portable zip.
  FORCE="${1:-}"
  DIR="$DEST/vlc"
  ASSET="vlc-${VLC_VERSION}-win64.zip"
  EXISTING="$(find "$DIR" -maxdepth 2 -iname 'vlc.exe' -type f 2>/dev/null | head -n 1 || true)"

  if [[ -n "$EXISTING" && "$FORCE" != "--force" ]]; then
    echo "vlc already present at $EXISTING (pass --force to re-fetch)"
    file "$EXISTING"
    exit 0
  fi

  TMP="/tmp/vlc-$$"
  mkdir -p "$TMP" "$DIR"
  curl -fL -o "$TMP/$ASSET" \
    "https://get.videolan.org/vlc/${VLC_VERSION}/win64/$ASSET"
  unzip -q -o "$TMP/$ASSET" -d "$DIR"
  rm -rf "$TMP"

  EXE="$(find "$DIR" -maxdepth 2 -iname 'vlc.exe' -type f | head -n 1)"
  echo "downloaded:"
  file "$EXE"
}

# -------------------------------------------------------------- HandBrake
fetch_handbrake() {
  # HandBrake win64 portable zip (.NET/WPF + isolated HTTP worker).
  FORCE="${1:-}"
  DIR="$DEST/handbrake"
  ASSET="HandBrake-${HANDBRAKE_VERSION}-x86_64-Win_GUI.zip"
  EXE="$DIR/HandBrake.exe"

  if [[ -f "$EXE" && "$FORCE" != "--force" ]]; then
    echo "handbrake already present at $EXE (pass --force to re-fetch)"
    file "$EXE"
    exit 0
  fi

  TMP="/tmp/handbrake-$$"
  mkdir -p "$TMP" "$DIR"
  curl -fL -o "$TMP/$ASSET" \
    "https://github.com/HandBrake/HandBrake/releases/download/${HANDBRAKE_VERSION}/$ASSET"
  verify_sha256 "$TMP/$ASSET" \
    "$(release_asset_sha256 HandBrake/HandBrake "${HANDBRAKE_VERSION}" "$ASSET")" \
    "HandBrake $HANDBRAKE_VERSION"
  unzip -q -o "$TMP/$ASSET" -d "$DIR"
  rm -rf "$TMP"

  echo "downloaded:"
  file "$EXE"
}

# -------------------------------------------------------------------- pot
fetch_pot() {
  # pot translator win64 installer (Tauri/WebView2; install with `wie setup`).
  FORCE="${1:-}"
  ASSET="pot_${POT_VERSION}_x64-setup.exe"
  OUT="$DEST/$ASSET"

  if [[ -f "$OUT" && "$FORCE" != "--force" ]]; then
    echo "pot already present at $OUT (pass --force to re-fetch)"
    file "$OUT"
    exit 0
  fi

  mkdir -p "$DEST"
  curl -fL -o "$OUT" \
    "https://github.com/pot-app/pot-desktop/releases/download/${POT_VERSION}/$ASSET"

  echo "downloaded (install with: wie setup $OUT):"
  file "$OUT"
}

# -------------------------------------------------------------- LocalSend
fetch_localsend() {
  # LocalSend win64 portable zip (Flutter).
  FORCE="${1:-}"
  DIR="$DEST/localsend"
  ASSET="LocalSend-${LOCALSEND_VERSION}-windows-x86-64.zip"
  EXE="$DIR/localsend_app.exe"

  if [[ -f "$EXE" && "$FORCE" != "--force" ]]; then
    echo "localsend already present at $EXE (pass --force to re-fetch)"
    file "$EXE"
    exit 0
  fi

  TMP="/tmp/localsend-$$"
  mkdir -p "$TMP" "$DIR"
  curl -fL -o "$TMP/$ASSET" \
    "https://github.com/localsend/localsend/releases/download/v${LOCALSEND_VERSION}/$ASSET"
  verify_sha256 "$TMP/$ASSET" \
    "$(release_asset_sha256 localsend/localsend "v${LOCALSEND_VERSION}" "$ASSET")" \
    "LocalSend $LOCALSEND_VERSION"
  unzip -q -o "$TMP/$ASSET" -d "$DIR"
  rm -rf "$TMP"

  echo "downloaded:"
  file "$EXE"
}

# --------------------------------------------------------- GitHub Desktop
fetch_github_desktop() {
  # GitHub Desktop win64 installer (Electron; install with `wie setup`).
  FORCE="${1:-}"
  OUT="$DEST/GitHubDesktopSetup-x64.exe"

  if [[ -f "$OUT" && "$FORCE" != "--force" ]]; then
    echo "github-desktop already present at $OUT (pass --force to re-fetch)"
    file "$OUT"
    exit 0
  fi

  mkdir -p "$DEST"
  curl -fL -o "$OUT" \
    "https://desktop.githubusercontent.com/releases/${GITHUB_DESKTOP_RELEASE}/GitHubDesktopSetup-x64.exe"

  echo "downloaded (install with: wie setup $OUT):"
  file "$OUT"
}

# -------------------------------------------------------------- KeePassXC
fetch_keepassxc() {
  # KeePassXC win64 portable zip (Qt).
  FORCE="${1:-}"
  DIR="$DEST/keepassxc"
  ASSET="KeePassXC-${KEEPASSXC_VERSION}-x64.zip"
  EXISTING="$(find "$DIR" -maxdepth 2 -iname 'KeePassXC.exe' -type f 2>/dev/null | head -n 1 || true)"

  if [[ -n "$EXISTING" && "$FORCE" != "--force" ]]; then
    echo "keepassxc already present at $EXISTING (pass --force to re-fetch)"
    file "$EXISTING"
    exit 0
  fi

  TMP="/tmp/keepassxc-$$"
  mkdir -p "$TMP" "$DIR"
  curl -fL -o "$TMP/$ASSET" \
    "https://github.com/keepassxreboot/keepassxc/releases/download/${KEEPASSXC_VERSION}/$ASSET"
  verify_sha256 "$TMP/$ASSET" \
    "$(release_asset_sha256 keepassxreboot/keepassxc "${KEEPASSXC_VERSION}" "$ASSET")" \
    "KeePassXC $KEEPASSXC_VERSION"
  unzip -q -o "$TMP/$ASSET" -d "$DIR"
  rm -rf "$TMP"

  EXE="$(find "$DIR" -maxdepth 2 -iname 'KeePassXC.exe' -type f | head -n 1)"
  echo "downloaded:"
  file "$EXE"
}

# -------------------------------------------------------------- Notepad++
fetch_notepadpp() {
  # Notepad++ win64 portable zip (Win32/Scintilla).
  FORCE="${1:-}"
  DIR="$DEST/notepadpp"
  ASSET="npp.${NOTEPADPP_VERSION}.portable.x64.zip"
  EXE="$DIR/notepad++.exe"

  if [[ -f "$EXE" && "$FORCE" != "--force" ]]; then
    echo "notepadpp already present at $EXE (pass --force to re-fetch)"
    file "$EXE"
    exit 0
  fi

  TMP="/tmp/notepadpp-$$"
  mkdir -p "$TMP" "$DIR"
  curl -fL -o "$TMP/$ASSET" \
    "https://github.com/notepad-plus-plus/notepad-plus-plus/releases/download/v${NOTEPADPP_VERSION}/$ASSET"
  verify_sha256 "$TMP/$ASSET" \
    "$(release_asset_sha256 notepad-plus-plus/notepad-plus-plus "v${NOTEPADPP_VERSION}" "$ASSET")" \
    "Notepad++ $NOTEPADPP_VERSION"
  unzip -q -o "$TMP/$ASSET" -d "$DIR"
  rm -rf "$TMP"

  echo "downloaded:"
  file "$EXE"
}

# ----------------------------------------------------------------- WinRAR
fetch_winrar() {
  # WinRAR win64 installer (install with `wie setup`).
  FORCE="${1:-}"
  OUT="$DEST/winrar-x64-${WINRAR_VERSION}.exe"

  if [[ -f "$OUT" && "$FORCE" != "--force" ]]; then
    echo "winrar already present at $OUT (pass --force to re-fetch)"
    file "$OUT"
    exit 0
  fi

  mkdir -p "$DEST"
  curl -fL -o "$OUT" \
    "https://www.rarlab.com/rar/winrar-x64-${WINRAR_VERSION}.exe"

  echo "downloaded (install with: wie setup $OUT):"
  file "$OUT"
}

# --------------------------------------------------------------- TightVNC
fetch_tightvnc() {
  # TightVNC win64 MSI installer (install with `wie setup`).
  FORCE="${1:-}"
  OUT="$DEST/tightvnc-${TIGHTVNC_VERSION}-gpl-setup-64bit.msi"

  if [[ -f "$OUT" && "$FORCE" != "--force" ]]; then
    echo "tightvnc already present at $OUT (pass --force to re-fetch)"
    file "$OUT"
    exit 0
  fi

  mkdir -p "$DEST"
  curl -fL -o "$OUT" \
    "https://www.tightvnc.com/download/${TIGHTVNC_VERSION}/tightvnc-${TIGHTVNC_VERSION}-gpl-setup-64bit.msi"

  echo "downloaded (install with: wie setup $OUT):"
  file "$OUT"
}

# ----------------------------------------------------------------- Python
fetch_python() {
  # Python win64 installer (install with `wie setup`).
  FORCE="${1:-}"
  OUT="$DEST/python-${PYTHON_VERSION}-amd64.exe"

  if [[ -f "$OUT" && "$FORCE" != "--force" ]]; then
    echo "python already present at $OUT (pass --force to re-fetch)"
    file "$OUT"
    exit 0
  fi

  mkdir -p "$DEST"
  curl -fL -o "$OUT" \
    "https://www.python.org/ftp/python/${PYTHON_VERSION}/python-${PYTHON_VERSION}-amd64.exe"

  echo "downloaded (install with: wie setup $OUT):"
  file "$OUT"
}

# ------------------------------------------------------------------- Kyty
fetch_kyty() {
  # Kyty PS4/PS5 emulator win64 portable zip (Vulkan/SDL2/VirtualAlloc2).
  FORCE="${1:-}"
  DIR="$DEST/kyty"
  ASSET="Kyty-v${KYTY_VERSION}.zip"
  EXE="$DIR/launcher.exe"

  if [[ -f "$EXE" && "$FORCE" != "--force" ]]; then
    echo "kyty already present at $EXE (pass --force to re-fetch)"
    file "$EXE"
    exit 0
  fi

  TMP="/tmp/kyty-$$"
  mkdir -p "$TMP" "$DIR"
  curl -fL -o "$TMP/$ASSET" \
    "https://github.com/InoriRus/Kyty/releases/download/v${KYTY_VERSION}/$ASSET"
  unzip -q -o "$TMP/$ASSET" -d "$DIR"
  rm -rf "$TMP"

  echo "downloaded:"
  file "$EXE"
}

# ------------------------------------------------------------- OBS Studio
fetch_obs() {
  # OBS Studio win64 portable zip (Qt6/D3D11/DXGI/WASAPI/Media Foundation/FFmpeg).
  FORCE="${1:-}"
  DIR="$DEST/obs"
  ASSET="OBS-Studio-${OBS_VERSION}-Windows-x64.zip"
  EXE="$DIR/bin/64bit/obs64.exe"

  if [[ -f "$EXE" && "$FORCE" != "--force" ]]; then
    echo "obs already present at $EXE (pass --force to re-fetch)"
    file "$EXE"
    exit 0
  fi

  TMP="/tmp/obs-$$"
  mkdir -p "$TMP" "$DIR"
  curl -fL -o "$TMP/$ASSET" \
    "https://github.com/obsproject/obs-studio/releases/download/${OBS_VERSION}/$ASSET"
  verify_sha256 "$TMP/$ASSET" \
    "$(release_asset_sha256 obsproject/obs-studio "${OBS_VERSION}" "$ASSET")" \
    "OBS Studio $OBS_VERSION"
  unzip -q -o "$TMP/$ASSET" -d "$DIR"
  rm -rf "$TMP"

  echo "downloaded:"
  file "$EXE"
}

# ------------------------------------------------------------------ PCSX2
fetch_pcsx2() {
  # PCSX2 PS2 emulator win64 portable .7z (Qt6/D3D11/D3D12/Vulkan/XInput/SDL).
  FORCE="${1:-}"
  DIR="$DEST/pcsx2"
  ASSET="pcsx2-v${PCSX2_VERSION}-windows-x64-Qt.7z"
  EXE="$DIR/pcsx2-qt.exe"

  if [[ -f "$EXE" && "$FORCE" != "--force" ]]; then
    echo "pcsx2 already present at $EXE (pass --force to re-fetch)"
    file "$EXE"
    exit 0
  fi

  if ! command -v 7za &>/dev/null; then
    echo "Installing p7zip (needed to unpack the PCSX2 archive)…"
    brew install p7zip
  fi

  TMP="/tmp/pcsx2-$$"
  mkdir -p "$TMP" "$DIR"
  curl -fL -o "$TMP/$ASSET" \
    "https://github.com/PCSX2/pcsx2/releases/download/v${PCSX2_VERSION}/$ASSET"
  verify_sha256 "$TMP/$ASSET" \
    "$(release_asset_sha256 PCSX2/pcsx2 "v${PCSX2_VERSION}" "$ASSET")" \
    "PCSX2 $PCSX2_VERSION"
  7za x -y -o"$DIR" "$TMP/$ASSET" >/dev/null
  rm -rf "$TMP"

  echo "downloaded:"
  file "$EXE"
}

# ----------------------------------------------------------------- ShareX
fetch_sharex() {
  # ShareX win64 portable zip (.NET/WinForms/GDI+/DWM/Shell/Hotkeys).
  FORCE="${1:-}"
  DIR="$DEST/sharex"
  ASSET="ShareX-${SHAREX_VERSION}-portable-x64.zip"
  EXE="$DIR/ShareX.exe"

  if [[ -f "$EXE" && "$FORCE" != "--force" ]]; then
    echo "sharex already present at $EXE (pass --force to re-fetch)"
    file "$EXE"
    exit 0
  fi

  TMP="/tmp/sharex-$$"
  mkdir -p "$TMP" "$DIR"
  curl -fL -o "$TMP/$ASSET" \
    "https://github.com/ShareX/ShareX/releases/download/v${SHAREX_VERSION}/$ASSET"
  verify_sha256 "$TMP/$ASSET" \
    "$(release_asset_sha256 ShareX/ShareX "v${SHAREX_VERSION}" "$ASSET")" \
    "ShareX $SHAREX_VERSION"
  unzip -q -o "$TMP/$ASSET" -d "$DIR"
  rm -rf "$TMP"

  echo "downloaded:"
  file "$EXE"
}

# ---------------------------------------------------------------- Shotcut
fetch_shotcut() {
  # Shotcut video editor win64 portable zip (Qt6/MLT/FFmpeg/OpenGL/D3D11).
  FORCE="${1:-}"
  DIR="$DEST/shotcut"
  ASSET="shotcut-win64-${SHOTCUT_VERSION}.zip"
  EXISTING="$(find "$DIR" -maxdepth 2 -iname 'shotcut.exe' -type f 2>/dev/null | head -n 1 || true)"

  if [[ -n "$EXISTING" && "$FORCE" != "--force" ]]; then
    echo "shotcut already present at $EXISTING (pass --force to re-fetch)"
    file "$EXISTING"
    exit 0
  fi

  TMP="/tmp/shotcut-$$"
  mkdir -p "$TMP" "$DIR"
  curl -fL -o "$TMP/$ASSET" \
    "https://github.com/mltframework/shotcut/releases/download/v${SHOTCUT_VERSION}/$ASSET"
  verify_sha256 "$TMP/$ASSET" \
    "$(release_asset_sha256 mltframework/shotcut "v${SHOTCUT_VERSION}" "$ASSET")" \
    "Shotcut $SHOTCUT_VERSION"
  unzip -q -o "$TMP/$ASSET" -d "$DIR"
  rm -rf "$TMP"

  EXE="$(find "$DIR" -maxdepth 2 -iname 'shotcut.exe' -type f | head -n 1)"
  echo "downloaded:"
  file "$EXE"
}

# ---------------------------------------------------------------- WezTerm
fetch_wezterm() {
  # WezTerm win64 portable zip (Rust/ConPTY/DirectWrite/OpenGL/EGL/Schannel).
  FORCE="${1:-}"
  DIR="$DEST/wezterm"
  ASSET="WezTerm-windows-${WEZTERM_VERSION}.zip"
  EXISTING="$(find "$DIR" -maxdepth 2 -iname 'wezterm-gui.exe' -type f 2>/dev/null | head -n 1 || true)"

  if [[ -n "$EXISTING" && "$FORCE" != "--force" ]]; then
    echo "wezterm already present at $EXISTING (pass --force to re-fetch)"
    file "$EXISTING"
    exit 0
  fi

  TMP="/tmp/wezterm-$$"
  mkdir -p "$TMP" "$DIR"
  curl -fL -o "$TMP/$ASSET" \
    "https://github.com/wezterm/wezterm/releases/download/${WEZTERM_VERSION}/$ASSET"
  unzip -q -o "$TMP/$ASSET" -d "$DIR"
  rm -rf "$TMP"

  EXE="$(find "$DIR" -maxdepth 2 -iname 'wezterm-gui.exe' -type f | head -n 1)"
  echo "downloaded:"
  file "$EXE"
}

# ----------------------------------------------------------------- x64dbg
fetch_x64dbg() {
  # x64dbg debugger win64 portable zip (Win32/Qt/DbgHelp/Toolhelp/Psapi/Debug APIs).
  FORCE="${1:-}"
  DIR="$DEST/x64dbg"
  ASSET="$X64DBG_ASSET"
  EXISTING="$(find "$DIR" -maxdepth 3 -iname 'x64dbg.exe' -type f 2>/dev/null | head -n 1 || true)"

  if [[ -n "$EXISTING" && "$FORCE" != "--force" ]]; then
    echo "x64dbg already present at $EXISTING (pass --force to re-fetch)"
    file "$EXISTING"
    exit 0
  fi

  TMP="/tmp/x64dbg-$$"
  mkdir -p "$TMP" "$DIR"
  curl -fL -o "$TMP/$ASSET" \
    "https://github.com/x64dbg/x64dbg/releases/download/${X64DBG_TAG}/$ASSET"
  verify_sha256 "$TMP/$ASSET" \
    "$(release_asset_sha256 x64dbg/x64dbg "${X64DBG_TAG}" "$ASSET")" \
    "x64dbg $X64DBG_TAG"
  unzip -q -o "$TMP/$ASSET" -d "$DIR"
  rm -rf "$TMP"

  EXE="$(find "$DIR" -maxdepth 3 -iname 'x64dbg.exe' -type f | head -n 1)"
  echo "downloaded:"
  file "$EXE"
}

# ------------------------------------------------------------------ main
# ------------------------------------------------------------------- Wine
fetch_wine() {
  local force="${1:-}" out="$ROOT/guest-dlls/wine" tmp pe
  local deb="wine-stable-amd64_${WINE_VERSION}_amd64.deb"
  # WINE_DLLS name their files without a suffix; the extras carry theirs,
  # because that is the name their importers load them by.
  local files=()
  for pe in "${WINE_DLLS[@]}"; do files+=("$pe.dll"); done
  files+=("${WINE_PE_EXTRAS[@]}")
  if [[ "$force" != "--force" ]]; then
    local fetched=1
    for pe in "${files[@]}"; do
      [[ -f "$out/$pe" ]] || { fetched=0; break; }
    done
    if (( fetched )); then
      echo "Wine PE modules already present in $out (pass --force to re-fetch)"
      return
    fi
  fi
  tmp="$(mktemp -d)"
  curl -fL -o "$tmp/$deb" \
    "https://dl.winehq.org/wine-builds/debian/pool/main/w/wine/$deb"
  echo "$WINE_SHA256  $tmp/$deb" | shasum -a 256 -c -
  (cd "$tmp" && ar x "$deb" data.tar.xz)
  mkdir -p "$tmp/x" "$out"
  local members=()
  for pe in "${files[@]}"; do
    members+=("./opt/wine-stable/lib/wine/x86_64-windows/$pe")
  done
  tar -xf "$tmp/data.tar.xz" -C "$tmp/x" "${members[@]}"
  for pe in "${files[@]}"; do
    x86_64-w64-mingw32-strip --strip-debug \
      -o "$out/$pe" "$tmp/x/opt/wine-stable/lib/wine/x86_64-windows/$pe"
  done
  rm -rf "$tmp"
  echo "installed ${#files[@]} PE modules into $out"
}

main() {
  local app="${1:-}"
  local force=""
  if [[ "${2:-}" == "--force" ]]; then
    force="--force"
  fi

  case "$app" in
    "" | -h | --help | help)
      usage
      [[ "$app" == "" ]] && exit 1 || exit 0
      ;;
    --list | list)
      echo "Available apps:"
      echo "  7za       — 7-Zip Extra x64 console PE        [curl + p7zip]"
      echo "  2048      — mevdschee/2048.c terminal game    [curl + mingw-w64]"
      echo "  notepad   — katahiromz/RNotepad               [git + cmake + mingw-w64]"
      echo "  doomretro — DOOM Retro v$DOOMRETRO_VERSION win64 (SDL2/GL)  [curl + unzip]"
      echo "  freedoom  — FreeDoom v$FREEDOOM_VERSION IWADs (freedoom1/2.wad)  [curl + unzip]"
      echo "  vscodium  — VSCodium v$VSCODIUM_VERSION win64 (Electron/Chromium)  [curl + unzip]"
      echo "  audacity  — Audacity v$AUDACITY_VERSION win64 (WASAPI/DSound)  [curl + p7zip]"
      echo "  godot     — Godot v$GODOT_VERSION win64 (Vulkan/D3D12/GL3)  [curl + unzip]"
      echo "  ppsspp    — PPSSPP v$PPSSPP_VERSION win64 (D3D11/Vulkan/GL)  [curl + unzip]"
      echo "  ilspy     — ILSpy v$ILSPY_VERSION win64 (.NET/WPF/D3D9/DWrite)  [curl + unzip]"
      echo "  firefox   — Mozilla Firefox v$FIREFOX_VERSION win64 installer  [curl]"
      echo "  chrome    — Google Chrome win64 standalone MSI  [curl]"
      echo "  vlc       — VLC v$VLC_VERSION win64 portable  [curl + unzip]"
      echo "  handbrake — HandBrake v$HANDBRAKE_VERSION win64 portable  [curl + unzip]"
      echo "  pot       — pot v$POT_VERSION win64 installer (WebView2)  [curl]"
      echo "  localsend — LocalSend v$LOCALSEND_VERSION win64 portable  [curl + unzip]"
      echo "  github-desktop — GitHub Desktop ($GITHUB_DESKTOP_RELEASE) win64 setup  [curl]"
      echo "  keepassxc — KeePassXC v$KEEPASSXC_VERSION win64 portable  [curl + unzip]"
      echo "  notepadpp — Notepad++ v$NOTEPADPP_VERSION win64 portable  [curl + unzip]"
      echo "  winrar    — WinRAR $WINRAR_VERSION win64 installer  [curl]"
      echo "  tightvnc  — TightVNC v$TIGHTVNC_VERSION win64 MSI  [curl]"
      echo "  python    — Python v$PYTHON_VERSION win64 installer  [curl]"
      echo "  kyty      — Kyty v$KYTY_VERSION PS4/PS5 emulator win64  [curl + unzip]"
      echo "  obs       — OBS Studio v$OBS_VERSION win64 portable (Qt/D3D11/MF)  [curl + unzip]"
      echo "  pcsx2     — PCSX2 v$PCSX2_VERSION PS2 emulator win64 (Qt/D3D12/Vk)  [curl + p7zip]"
      echo "  sharex    — ShareX v$SHAREX_VERSION win64 portable (.NET/WinForms)  [curl + unzip]"
      echo "  shotcut   — Shotcut v$SHOTCUT_VERSION video editor win64 (Qt/MLT)  [curl + unzip]"
      echo "  wezterm   — WezTerm $WEZTERM_VERSION win64 portable (ConPTY/GL/EGL)  [curl + unzip]"
      echo "  x64dbg    — x64dbg $X64DBG_TAG debugger win64 (Win32/DbgHelp)  [curl + unzip]"
      echo "  wine      — Wine $WINE_VERSION CRT DLLs into guest-dlls/wine  [curl + mingw-w64]"
      echo
      echo "Fetch one:  ./scripts/fetch.sh <app>"
      exit 0
      ;;
    7za | 7zip | 7-Zip)
      fetch_7za
      ;;
    2048)
      fetch_2048 "$force"
      ;;
    notepad | rnotepad)
      fetch_notepad
      ;;
    doomretro | doom)
      fetch_doomretro "$force"
      ;;
    vscodium | vscode | electron)
      fetch_vscodium "$force"
      ;;
    audacity | audio)
      fetch_audacity "$force"
      ;;
    godot)
      fetch_godot "$force"
      ;;
    ppsspp)
      fetch_ppsspp "$force"
      ;;
    ilspy | dotnet)
      fetch_ilspy "$force"
      ;;
    firefox)
      fetch_firefox "$force"
      ;;
    chrome | google-chrome)
      fetch_chrome "$force"
      ;;
    vlc)
      fetch_vlc "$force"
      ;;
    handbrake)
      fetch_handbrake "$force"
      ;;
    pot)
      fetch_pot "$force"
      ;;
    localsend)
      fetch_localsend "$force"
      ;;
    github-desktop | githubdesktop)
      fetch_github_desktop "$force"
      ;;
    keepassxc)
      fetch_keepassxc "$force"
      ;;
    notepadpp | notepad++ | npp)
      fetch_notepadpp "$force"
      ;;
    winrar)
      fetch_winrar "$force"
      ;;
    tightvnc)
      fetch_tightvnc "$force"
      ;;
    python)
      fetch_python "$force"
      ;;
    kyty | kytyps5 | kityps5)
      fetch_kyty "$force"
      ;;
    obs | obs-studio)
      fetch_obs "$force"
      ;;
    pcsx2)
      fetch_pcsx2 "$force"
      ;;
    sharex)
      fetch_sharex "$force"
      ;;
    shotcut)
      fetch_shotcut "$force"
      ;;
    wezterm)
      fetch_wezterm "$force"
      ;;
    x64dbg)
      fetch_x64dbg "$force"
      ;;
    wine)
      fetch_wine "$force"
      ;;
    freedoom | freedoom2)
      fetch_freedoom "$force"
      ;;
    *)
      echo "Error: unknown app '$app'" >&2
      echo >&2
      usage >&2
      exit 1
      ;;
  esac
}

main "$@"
