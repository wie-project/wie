# WIE

[![Project status](https://img.shields.io/badge/status-experimental-orange?style=flat-square)](https://github.com/wie-project/wie)
[![License](https://img.shields.io/github/license/wie-project/wie?style=flat-square)](LICENSE.txt)
[![Rust](https://img.shields.io/badge/rust-1.97+-blue?style=flat-square)](https://www.rust-lang.org/)

WIE (*Wie Is Emulator*) runs 64-bit Windows PE binaries on macOS Apple Silicon. There is no Windows, no Wine and no guest operating system: guest x86-64 code is translated to ARM64 and executed inside a Hypervisor.framework VM, and every Windows API call is intercepted and answered on the host in Rust. A guest's `C:\` is a folder on your Mac, GUI apps open real macOS windows with native menus and dialogs, and printing goes through the native print and page-setup panels.

> **Status: experimental.** Classic GUI apps run today, including real Windows Notepad with menus, Find and Replace, Go To, Time/Date and printing. The D3D9 path covers vertex and pixel shader 2.0 with flow control, on a software rasterizer or on the Metal renderer. 32-bit binaries and full Windows compatibility are out of scope; modern GPU-accelerated software is the long-run target.

## Quick start

Install with Homebrew:

```bash
brew tap wie-project/wie
brew install wie-project/wie/wie
```

Or build from source (Rust 1.97 or newer):

```bash
cargo build -p wie-cli --release
```

The bundled test programs are built separately with the mingw cross-compiler (`brew install mingw-w64`):

```bash
make -C micro-exes
```

Then run something:

```bash
# A Windows console program
./target/release/wie run micro-exes/out/crt_hello.exe

# A Windows GUI program: a real window opens on your Mac
./target/release/wie run --gui micro-exes/out/gui_demo.exe

# A terminal game: per-key input, no Enter, terminal restored on exit
./target/release/wie run --console micro-exes/out/snake.exe

# Real Windows Notepad, the flagship demo: fetch it once, then run it
./scripts/fetch.sh notepad
./target/release/wie run --gui real_exes/notepad.exe
```

Homebrew gives you the binary and skips the first step; the guest fixtures in `micro-exes/out/` still come from `make -C micro-exes`, or fetch a real guest instead with `./scripts/fetch.sh`.

The Wine runtime DLLs a guest needs are downloaded on the first run that needs them, one progress line per DLL. `wie dlls fetch` gets all of them ahead of time, and `wie dlls list` shows what is cached.

### Files and bottles

File operations need no setup. Guest `C:\` maps to a per-user bottle at `~/Library/Application Support/WIE/bottle/`, created on demand; `--root` points it somewhere else and `wie bottle create <name>` gives you a second, isolated one. Files you pick in a native Open or Save panel are read and written in place on your Mac, and `--drive-d` mounts a host folder as guest `D:`.

For the full capability matrix, the measured performance numbers and the roadmap, see [Status](https://github.com/wie-project/wie/wiki/status).

## How it works

```mermaid
flowchart TD
    subgraph guest["guest world"]
        PE["Windows PE64<br/>x86-64 code"]
        IMPORTS["IAT slots"]
    end
    subgraph translation["translation"]
        T1["wie-pe: image into a MEM_IMAGE arena,<br/>IAT rewritten to fake VAs (0x7000...)"]
        T2["wie-cpu: hot blocks to ARM64<br/>via Cranelift, iced fallback"]
        T3["wie-winapi: fake VA hit to<br/>dense WinApiId to Rust handler"]
    end
    subgraph host["host world"]
        H1["GuestMemory: mmap arenas,<br/>soft translate, software perms"]
        H2["WinApiState + winit window,<br/>native menus and dialogs"]
        H3["safe-metal: D3D9 GPU frame<br/>into an IOSurface"]
        H4["present_layer: IOSurface as<br/>the CALayer contents"]
    end
    PE --> T1
    T1 --> IMPORTS
    IMPORTS --> T2
    T2 --> T3
    T1 --> H1
    T2 --> H1
    T3 --> H2
    T3 --> H3
    H3 --> H4
    H2 --> H4
```

Three translations carry the design. The PE image becomes guest memory, and every import slot is rewritten to a fake virtual address. Hot x86-64 blocks are lowered to ARM64; cold or awkward code steps through iced-x86 instead. Hitting a fake address returns control to the runtime, which decodes the dense API id and runs one Rust handler. A fake address and a guest address are both non-host addresses, so every guest memory access soft-translates through region tables and software permission checks.

The window path is one layer, not a swap chain. A CPU frame (GDI, or the software D3D9 rasterizer) is copied into a rotated `IOSurface`; a GPU frame is already an `IOSurface`, so presenting it is zero copy. Either way the window server composites the surface from a Core Animation layer, with no `MTLDevice`, no command queue and no drawable pool in the way.

[How WIE works](https://github.com/wie-project/wie/wiki/How-WIE-Works) goes one level deeper, and [Architecture](https://github.com/wie-project/wie/wiki/Architecture) documents the crate-by-crate detail.

## Crates

```mermaid
flowchart LR
    A["wie-pe"] --> B["wie-cpu"]
    B --> C["wie-winapi"]
    C --> D["wie-runtime"]
    D --> E["wie-cli"]
    F["safe-metal"] --> C
```

| Crate | Role |
| --- | --- |
| `wie-pe` | PE64 parse, resource parsing (dialogs, menus, strings), IAT patching with fake API VAs, COFF section to `PAGE_*` protection mapping |
| `wie-cpu` | Hypervisor VM translator, `JitCpu` (Cranelift x86-64 to ARM64 block JIT plus iced fallback), `IcedCpu` interpreter, and guest memory: mmap arenas, region table, software permission checks |
| `wie-winapi` | Windows API handlers (KERNEL32/UCRT/USER32/GDI32/D3D9 and more), dense `WinApiId` dispatch, guest heap, bottle VFS, sync objects, SEH and MSVC C++ exceptions |
| `wie-runtime` | `RuntimeSession`: PE load, fake-API hooks, in-guest stubs, the run loop, multithreading |
| `wie-cli` | `inspect` / `run` / `trace` / `bottle` / `dlls`; the winit window host, native dialogs, the Core Animation presenter |
| `safe-metal` | Safe, checked bindings over Metal: buffers, textures, IOSurfaces, pipelines, render and blit encoders, frame pacing. A standalone leaf crate that only `wie-winapi` depends on, so the GPU path's `unsafe` lives in one place |

## Docs

| Doc | Topic |
| --- | --- |
| [Getting started](https://github.com/wie-project/wie/wiki/Getting-Started) | Clone to four running Windows programs, step by step |
| [How WIE works](https://github.com/wie-project/wie/wiki/How-WIE-Works) | The execution model in one pass: the loader, the address space, the two execution paths |
| [Architecture](https://github.com/wie-project/wie/wiki/Architecture) | Crate-by-crate deep dive: pe, cpu and memory, winapi, GUI, D3D9, runtime |
| [Status](https://github.com/wie-project/wie/wiki/status) | Capability matrix, performance numbers, roadmap |
| [Next](https://github.com/wie-project/wie/wiki/next) | What is missing and what comes next |
| [Runbook](RUNBOOK.md) | Symptom to action playbook, environment knobs, benchmarks |
| [Contributing guide](https://github.com/wie-project/wie/wiki/Contributing-Guide) | The repo map, the inner loop, one task end to end |
| [Glossary](https://github.com/wie-project/wie/wiki/Glossary) | The vocabulary used in code, issues and the wiki |
| [Missing WinAPI handlers](https://github.com/wie-project/wie/wiki/missing-winapi-handlers) | Known gaps in the Windows API surface |
| [ADRs](https://github.com/wie-project/wie/wiki/ADRs) | Architecture decision records |

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) before you open a pull request. The pre-PR gate is `./scripts/check.sh`, and a performance regression counts as a failure.

## License

GNU Lesser General Public License v3.0 (LGPL-3.0). See [LICENSE.txt](LICENSE.txt).
