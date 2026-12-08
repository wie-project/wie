# WIE

[![Project status](https://img.shields.io/badge/status-experimental-orange?style=flat-square)](https://github.com/wie-project/wie)
[![License](https://img.shields.io/github/license/wie-project/wie?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.97+-blue?style=flat-square)](https://www.rust-lang.org/)

WIE (*Wie Is Emulator*) runs 64-bit Windows PE binaries on Apple Silicon macOS without a Windows installation, a Wine server, or a guest operating system. Guest x86-64 code translates to ARM64 inside a Hypervisor.framework VM, Win32 calls run in Rust on the host, and standard user-mode DLLs (`ucrtbase`, `msvcp140`, `comdlg32`, `shell32`, `crypt32`, `dbghelp`, and friends) run directly in the guest using Wine 11.0 PE64 binaries.

## What runs today

- **Windows Notepad:** native macOS window, menu bar, Find/Replace, Go To, Time/Date, native Open/Save dialogs, and printing.
- **7-Zip console:** create, list, and extract `.7z` archives (multithreaded).
- **DOOM Retro & terminal games:** real window rendering for DOOM Retro; raw-mode terminal support for games like 2048 and Snake.
- **Graphics & Win32:** D3D9 (VS/PS 2.0 on software rasterizer or opt-in `safe-metal` GPU path), OpenGL 1.1/1.5 + GLSL ES 1.00, Winsock TCP, WinINet HTTP, SEH/MSVC C++ exceptions, and DirectInput8/RawInput.

64-bit user-mode PE64 binaries only; 32-bit binaries and full Windows compatibility are out of scope. See [Status](https://github.com/wie-project/wie/wiki/status) for the full capability matrix, benchmarks, and roadmap.

## Quick start

Install with Homebrew:

```bash
brew tap wie-project/wie
brew install wie-project/wie/wie
```

Or build from source (Apple Silicon macOS, Rust 1.97+):

```bash
cargo build -p wie-cli --release
```

Run a Windows binary. Wine runtime DLLs download automatically on first use, and `C:\` maps to `~/Library/Application Support/WIE/bottle/` with no setup:

```bash
# Run any 64-bit Windows program
wie run path/to/app.exe
wie run --gui path/to/gui_app.exe
wie run --console path/to/terminal_app.exe

# Or try the flagship demo: real Windows Notepad
./scripts/fetch.sh notepad
./target/release/wie run --gui real_exes/notepad.exe
```

For building the bundled `micro-exes`, managing bottles (`--root`, `--bottle`, `--drive-d`), and pre-fetching DLLs (`wie dlls fetch`), see [Getting started](https://github.com/wie-project/wie/wiki/Getting-Started).

## How it works

1. **PE loading (`wie-pe`):** maps the PE64 image into guest memory and rewrites every import slot to a fake virtual address.
2. **Execution (`wie-cpu`):** translates x86-64 blocks to ARM64 inside a Hypervisor.framework VM with hardware stage-2 page tables (Cranelift JIT and iced-x86 interpreter remain selectable).
3. **Host boundary (`wie-winapi`, `wie-runtime`, `safe-metal`, `wie-cli`):** fake-VA exits dispatch to Rust Win32 handlers, native macOS windows/dialogs, and zero-copy Core Animation `IOSurface` presentation.

Read [How WIE works](https://github.com/wie-project/wie/wiki/How-WIE-Works) for the end-to-end walkthrough, or [Architecture](https://github.com/wie-project/wie/wiki/Architecture) for the crate-by-crate design.

## Documentation

All long-form documentation lives in the [WIE wiki](https://github.com/wie-project/wie/wiki):

| Page | What it covers |
| --- | --- |
| [Getting started](https://github.com/wie-project/wie/wiki/Getting-Started) | Install, build fixtures, run four apps, manage bottles |
| [How WIE works](https://github.com/wie-project/wie/wiki/How-WIE-Works) | End-to-end walkthrough from `wie run` to pixels |
| [Architecture](https://github.com/wie-project/wie/wiki/Architecture) | Crate graph and deep dives (PE, VM, CPU, Runtime, WinAPI, GUI, D3D9, C++ EH) |
| [Status](https://github.com/wie-project/wie/wiki/status) & [Next](https://github.com/wie-project/wie/wiki/next) | Capability matrix, benchmarks, and roadmap |
| [Contributing guide](https://github.com/wie-project/wie/wiki/Contributing-Guide) | Codebase map, inner loop, implementing a Win32 handler |
| [Runbook](RUNBOOK.md) | Debugging triage ladder, environment knobs, and profiles |
| [Glossary](https://github.com/wie-project/wie/wiki/Glossary) & [ADRs](https://github.com/wie-project/wie/wiki/ADRs) | Shared terminology and architecture decision records |

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for rules and the `./scripts/check.sh` pre-PR gate.

## License

GNU Lesser General Public License v3.0 (LGPL-3.0). See [LICENSE](LICENSE).
