# CLAUDE.md

WIE runs 64-bit Windows programs on Apple Silicon Macs. Guest x86-64 code is translated to ARM64 and runs inside a Hypervisor.framework VM; Windows API calls stop the guest and are handled in Rust, or by Wine's PE DLLs running as guest code. 32-bit programs are not supported.

## Building and testing

Build in debug only. Release is a fat-LTO build: make one only when the user asks.

```bash
cargo check -p <crate>                      # while iterating
cargo build -p wie-cli                      # only when a guest run needs it
CARGO_PROFILE_DEV_OPT_LEVEL=1 cargo build -p wie-cli   # still debug; use it for GUI apps and timings
./target/debug/wie run micro-exes/out/crt_hello.exe
./target/debug/wie run --gui vscodium       # an app installed in the bottle
```

- Keep cargo runs few and narrow; one target dir, `target/`. The disk is small: check `df -h` before a large build.
- One test: `cargo nextest run -p <crate> <test_name>`.
- Micro-exes: `make -C micro-exes` (needs Homebrew `mingw-w64`), then `./scripts/run-micro-suite.sh all --debug -j "$(sysctl -n hw.ncpu)" </dev/null`, or `… exe <name> --debug` for one. Run the sweep once, at the end.
- `wine_wave3_dlls.exe` (exit 104) fails without any change of yours.
- `./scripts/check.sh` is the full pre-PR gate; `--list` names its steps, `--only <step>` runs one. Its last three steps use a release build.
- A `wie-cpu` test binary needs the hypervisor entitlement (`tools/hv-probe/hypervisor.plist`). Without it the VM tests skip themselves and still pass.

## Debugging

- `WIE_CPU=iced` runs the interpreter instead of the VM: right there and wrong by default means a translation bug. Use it on micro-exes, not on GUI apps, where it is far too slow.
- `WIE_RUNTIME_PROFILE=1` prints a report at exit or on Ctrl+C. The `vm session` lines show translation cost.
- `RUNBOOK.md` maps symptoms to actions and lists every knob. `runbook_knobs.rs` fails if a knob is missing from it.
- `wie run --gui --input-script <file>` drives an app and takes snapshots. Look at them before calling a GUI change working.
- For a large app's bug, write a small guest program that reproduces it first.

## Architecture

Workspace crates; `check_deps` in `scripts/check.sh` lists and enforces the allowed edges.

| Crate | Role |
| --- | --- |
| `wie-pe` | PE64 parsing, section mapping, import patching |
| `wie-clr` | .NET (CIL) runtime; reaches Windows only through its `HostBridge` trait |
| `wie-cpu` | The VM backend and x86-64 → ARM64 translator (`vm/`, `a64/`), the interpreter (`exec/`), guest memory (`mem/`) |
| `wie-winapi` | Windows API handlers, file system and bottle, windowing, graphics, sync, exceptions |
| `wie-runtime` | `RuntimeSession`: load, run loop, threads, child processes |
| `wie-cli` | The `wie` command and the macOS window; reaches `wie-winapi` only through `wie_runtime::host` |
| `safe-metal`, `safe-media`, `safe-webkit` | Safe wrappers over Apple frameworks; depend on no `wie-*` crate |

A call into an API goes: import slot → fake address (`0x7000_0000_0000_xxxx`) → the guest stops → `RuntimeSession` resolves a `WinApiId` → the handler reads its arguments from a `HandlerContext` and returns with `return_from_win64_api`. Hot APIs have in-guest stubs and never stop.

### Rules that break things when ignored

- **Guest addresses are never host addresses.** All guest memory goes through the software translation and its permission checks (4K guest pages on 16K host pages).
- **Threading is 1:1**: one host thread and one vCPU per guest thread. WinAPI state is behind one shared mutex; a handler must release it before it waits.
- **Stale code**: mark a page as code, then copy it, then translate. A stored unit runs only after its bytes compare equal. Keep that order in `vm/cpu_engine.rs`.
- **Struct layouts must match Windows exactly.** One wrong `WIN32_FIND_DATA` offset sent 7-Zip into infinite recursion. Check against the SDK headers, not a sibling struct.
- **`DYNAMIC_FAKE_APIS` and `PREPLANTED_SOFT_APIS` are append-only**: their order is the ABI. So are the ids in `winapi_ids!`.
- **Performance regressions are failures.** `long_loop` has a 0.55 s budget.
- **Host code is Rust only**, no new C dependencies. Prefer an unmodified Wine PE DLL over a new Rust reimplementation.

### Adding an API

- *Hot or common:* one `winapi_ids!` row in `dispatch_table/decl.rs`, the handler, and the counts in the assertion beside it.
- *Module that uses `soft_exports!`:* one row and the handler.
- *Module with a handwritten `EXPORTS`* (`kernel32`, `user32`, `gdi32`, …): the handler, the dispatch arm, and the `EXPORTS` row. A missing arm fails at run time as `unsupported WinAPI call`; a missing row only makes `wie inspect` wrong.

## Lint policy

Enforced by the build:

- `[workspace.lints]` in `Cargo.toml`, all crates: `unsafe_code`, unused imports and results, `todo!`, `dbg!`, `println!` (except `wie-cli`).
- `#![cfg_attr(not(test), deny(…))]` at each crate root: no `unwrap`, `expect` or `panic` in production code of `wie-pe`, `wie-clr`, `wie-winapi`, `wie-runtime`, `wie-cli`; no unchecked indexing in `wie-pe` and `wie-cli`; no `as` in `wie-pe`.

By convention: an exception is `#[expect(…, reason = "…")]`, never `#[allow]`. `unsafe` stays in `wie-cpu`, the `safe-*` crates, and the few annotated sites in `wie-cli` and `wie-winapi`, each with a `// SAFETY:` comment.

Architecture pages, decisions and test notes are on the [wiki](https://github.com/wie-project/wie/wiki). `CONTRIBUTING.md` has the style rules.
