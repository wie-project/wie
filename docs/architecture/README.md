# Architecture

**WIE** runs 64-bit Windows user-mode binaries on Apple Silicon macOS. This directory provides a crate-by-crate deep dive into the system design.

## Docs

| Doc | Topic |
| --- | --- |
| [PE Loading](pe-loading.md) | PE64 parsing, resource extraction, IAT fake virtual addresses |
| [CPU & Memory](cpu-and-memory.md) | Cranelift JIT, memory mapping, TLB, software permissions |
| [WinAPI Handling](winapi-handling.md) | API handlers, guest heap, bottle VFS, SEH emulation |
| [GUI](gui.md) | winit/wgpu host, native dialogs, window procedure forwarding |
| [D3D9](d3d9.md) | Software renderer, shader pipeline, state tracking |
| [VM backend](vm.md) | The default backend: translation inside Hypervisor.framework, and where it meets the rest |
| [Runtime](runtime.md) | RuntimeSession, PE loading, API hooks, run loop, threading |
| [C++ Exceptions](cpp-exceptions.md) | Exception handling across the translation boundary |

## Design Overview

Three translation layers carry the design:

1. **PE → Memory** (`pe-loading.md`): Windows PE64 is parsed into a `MEM_IMAGE` arena; every import is rewritten to a fake VA in the `0x7000…` range.
2. **CPU** (`vm.md`): x86-64 is translated to ARM64 and run inside a Hypervisor.framework VM. The Cranelift JIT (`cpu-and-memory.md`) and the iced interpreter remain selectable.
3. **WinAPI** (`winapi-handling.md`): Hitting a fake VA returns to the runtime, which decodes the dense API ID and dispatches to a Rust handler.

On the JIT and interpreter, every access soft-translates through region tables and software permission checks. On the VM, the machine's page tables do the translation.

Dated JIT measurement reports and finished plans are no longer here. Source comments that name one refer to git history (last present in commit `0036d3e`).

## Crates

```mermaid
flowchart LR
    A["wie-pe"] --> B["wie-cpu"]
    B --> C["wie-winapi"]
    C --> D["wie-runtime"]
    D --> E["wie-cli"]
```

| Crate | Role |
| --- | --- |
| `wie-pe` | PE64 parse + resource parsing (dialogs, menus, strings) |
| `wie-cpu` | Hypervisor VM translator, Cranelift JIT, iced interpreter; guest memory (mmap arenas, TLB, software perms) |
| `wie-winapi` | Windows API handlers (KERNEL32/USER32/GDI32/D3D9/comdlg32), guest heap, bottle VFS, SEH |
| `wie-runtime` | `RuntimeSession`: PE load, fake-API hooks, guest stubs, the run loop, threading |
| `wie-cli` | `inspect` / `run` / `trace`; the winit/wgpu GUI host, native dialogs |