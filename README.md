# WIE

[![Project status](https://img.shields.io/badge/status-experimental-orange?style=flat-square)](https://github.com/wie-project/wie)
[![License](https://img.shields.io/github/license/wie-project/wie?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.97+-blue?style=flat-square)](https://www.rust-lang.org/)

WIE runs 64-bit Windows PE binaries on Apple Silicon macOS without a Windows installation, a Wine server, or a guest operating system. Guest x86-64 code translates to ARM64 inside a Hypervisor.framework VM, Win32 calls run in Rust on the host, and standard user-mode DLLs like `ucrtbase`, `msvcp140`, `comdlg32`, and `shell32` run directly in the guest using Wine 11.0 PE64 binaries.

## What runs today

- **Windows Notepad:** native macOS window, menu bar, Find/Replace, Go To, Time/Date, native Open/Save dialogs, and printing.
- **7-Zip console:** multithreaded creation, listing, and extraction of `.7z` archives.
- **DOOM Retro and terminal games:** real window rendering for DOOM Retro, plus raw-mode terminal support for games like 2048 and Snake.
- **Graphics and Win32:** D3D9 with VS/PS 2.0 on a software rasterizer or opt-in `safe-metal` GPU backend, OpenGL 1.1/1.5 with GLSL ES 1.00, Winsock TCP, WinINet HTTP, SEH and MSVC C++ exceptions, and DirectInput8/RawInput.

Only 64-bit user-mode PE64 binaries are supported; 32-bit binaries and full Windows compatibility are out of scope. See [Status](https://github.com/wie-project/wie/wiki/status) for the full capability matrix, benchmarks, and roadmap.

## Screenshots

Unmodified Windows programs, each in its own macOS window:

| | |
| --- | --- |
| ![VSCodium editing a Python file](docs/images/vscodium.png)<br>VSCodium | ![The Godot editor with a 3D scene](docs/images/godot.png)<br>Godot, on Vulkan |
| ![Audacity with a stereo track](docs/images/audacity.png)<br>Audacity 4 | ![ILSpy showing a decompiled .NET library](docs/images/ilspy.png)<br>ILSpy, on .NET 10 |
| ![DOOM Retro playing a Freedoom level](docs/images/doom-retro.png)<br>DOOM Retro, with Freedoom | ![The PPSSPP main screen](docs/images/ppsspp.png)<br>PPSSPP |
| ![Firefox showing Wikipedia's Windows API page](docs/images/firefox.png)<br>Firefox | ![Google Chrome showing rust-lang.org](docs/images/chrome.png)<br>Google Chrome |
| ![HandBrake with a video source loaded](docs/images/handbrake.png)<br>HandBrake | ![VLC playing a video clip](docs/images/vlc.png)<br>VLC |
| ![LocalSend ready to receive files](docs/images/localsend.png)<br>LocalSend | ![GitHub Desktop welcome screen](docs/images/github-desktop.png)<br>GitHub Desktop |

## Quick start

Download a prebuilt Apple Silicon binary from [GitHub Releases](https://github.com/wie-project/wie/releases), or build from source on Apple Silicon macOS with Rust 1.97 or newer:

```bash
cargo build -p wie-cli --release
```

Run a Windows binary. Wine runtime DLLs download automatically on first use, and `C:\` maps to `~/Library/Application Support/WIE/bottle/` with no setup:

```bash
# Install an app folder (or .exe) into the default bottle and run it.
# A windowed app also gets a Mac application in ~/Applications/WIE.
wie install path/to/app_folder
wie run app_folder

# Or install an app from its setup program or package (.exe, .msi, .msix, .zip)
wie setup path/to/app-setup.exe

# List or remove installed apps
wie apps
wie uninstall app_folder

# Run standalone console / CLI binaries directly
wie run path/to/cli_app.exe
wie run --console path/to/terminal_app.exe

# Or try the flagship demo: real Windows Notepad
./scripts/fetch.sh notepad
./target/release/wie install real_exes/notepad.exe
./target/release/wie run notepad
```

See [Getting started](https://github.com/wie-project/wie/wiki/Getting-Started) to build the bundled `micro-exes`, manage bottles, mount extra drives, or pre-fetch DLLs.

## How it works

1. **PE loading:** `wie-pe` maps the PE64 image into guest memory and rewrites every import slot to a fake virtual address.
2. **Execution:** `wie-cpu` translates x86-64 blocks to ARM64 inside a Hypervisor.framework VM using hardware stage-2 page tables. `WIE_CPU=vm` is the default on Apple Silicon; `WIE_CPU=iced` runs an iced-x86 interpreter instead, and is what a machine without the hypervisor entitlement falls back to.
3. **Host boundary:** fake-VA exits dispatch to Rust Win32 handlers in `wie-winapi`, native macOS windows and dialogs in `wie-cli`, and zero-copy Core Animation `IOSurface` presentation backed by `safe-metal`.

Read [How WIE works](https://github.com/wie-project/wie/wiki/How-WIE-Works) for the end-to-end walkthrough, or [Architecture](https://github.com/wie-project/wie/wiki/Architecture) for the crate-by-crate design.

## Documentation

All long-form documentation lives in the [WIE wiki](https://github.com/wie-project/wie/wiki):

| Page | What it covers |
| --- | --- |
| [Getting started](https://github.com/wie-project/wie/wiki/Getting-Started) | Install, build fixtures, run four apps, manage bottles |
| [How WIE works](https://github.com/wie-project/wie/wiki/How-WIE-Works) | End-to-end walkthrough from `wie run` to pixels |
| [Architecture](https://github.com/wie-project/wie/wiki/Architecture) | Crate graph and subsystem deep dives |
| [Status](https://github.com/wie-project/wie/wiki/status) and [Next](https://github.com/wie-project/wie/wiki/next) | Capability matrix, benchmarks, and roadmap |
| [Contributing guide](https://github.com/wie-project/wie/wiki/Contributing-Guide) | Codebase map, inner loop, implementing a Win32 handler |
| [Runbook](RUNBOOK.md) | Debugging triage ladder, environment knobs, and profiles |
| [Glossary](https://github.com/wie-project/wie/wiki/Glossary) and [ADRs](https://github.com/wie-project/wie/wiki/ADRs) | Shared terminology and architecture decision records |

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for rules and the `./scripts/check.sh` pre-PR gate.

## License

GNU Lesser General Public License v3.0. See [LICENSE](LICENSE).
