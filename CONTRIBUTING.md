# Contributing to WIE

WIE takes changes from anyone who is willing to test them on a real Mac. A patch that makes one more Windows program work is welcome, and so is a patch that makes an existing one faster or a rule in this file easier to follow.

Read this page before you open a pull request. It is short, and every rule in it has a machine check or a review practice behind it.

## Development setup

You need macOS on Apple Silicon, Rust 1.97 or newer, and `mingw-w64` (`brew install mingw-w64`) if you want to build the guest fixtures.

```bash
make -C micro-exes                       # guest fixtures in micro-exes/out/
cargo build -p wie-cli                   # the debug binary
./scripts/fetch.sh notepad               # optional: a real guest to try
```

The guest fixtures and `real_exes/` are untracked, so a fresh checkout has neither. A test that needs one fails with `missing guest fixture` or `missing real guest fixture` rather than silently passing.

## The inner loop

Iterate in debug. Release means fat LTO, and it is only for the numbers the gate compares and for the final gate run.

```bash
cargo check -p <crate> --all-targets     # compile feedback, no link
cargo nextest run -p <crate> <test_name> # the tests you touched
./target/debug/wie run micro-exes/out/crt_hello.exe
./scripts/run-micro-suite.sh all --debug -j "$(sysctl -n hw.ncpu)"
```

The integration suite builds the guest PEs and runs them. `-j` applies to the `all` sweep, each exe gets its own temporary bottle, and `WIE_SUITE_JOBS` sets the default job count. `./scripts/run-micro-suite.sh cpp_exes` runs one category (`cpp_exes`, `seh_exes`, `dll_tests`).

`./scripts/check.sh` is the pre-PR gate, and it is meant to be slow. `--list` prints its ten steps (`dep-direction`, `winapi-port`, `fmt`, `guest-dlls`, `clippy`, `micro-exes`, `nextest`, `micro-suite`, `entitlement`, `perf`); `--only <step>` runs one of them.

## Finding missing WinAPI handlers

Before running a new Windows binary or after installing an app, use `wie scan` to inspect the static PE import tables against WIE's dispatch tables and the bottle's Wine `system32` DLLs:

```bash
./target/debug/wie scan <exe|dir|app-name>
./target/debug/wie scan GitHubDesktop --json
./target/debug/wie scan path/to/app/ --include-wine --root /path/to/bottle
```

- Pass a single `.exe`/`.dll`, a directory (scanned recursively for `.exe`, `.dll`, `.node`, `.ocx`, `.cpl`, `.pyd`), or an installed app name from `wie apps`.
- App-bundled DLLs and Wine-provided `system32` DLLs are filtered out by default so the output focuses on host WinAPI gaps; add `--include-wine` to list Wine-served imports too.
- `--json` emits a machine-readable summary for scripting across multiple apps.

## Before you open a pull request

**1. The gate is clean.** Run `./scripts/check.sh` and fix what it reports. Formatting problems, clippy warnings and test failures are all yours to fix before review, not after.

**2. The integration suite passes and has not got slower.** Every test exe must still pass after your change. If something breaks, fix it. If something is measurably slower, that is a failure, not a note.

**3. `unsafe` stays minimal.** See [`unsafe`](#unsafe) below.

## Performance is a test

The live `long_loop` pin is on the [Status wiki page](https://github.com/wie-project/wie/wiki/status): about 0.11 s on the default `vm` backend, against a 0.55 s budget. `WIE_CPU=iced` runs the interpreter instead: it is the bisect path, not a performance target.

Treat a jump in that pin as a real regression. Measure on a quiet host and compare best-of-N, not a single run: interference only ever adds time, so one slow reading says as much about the host as about the code.

## Code quality and lints

Two mechanisms are machine-enforced, and the split is by crate. Do not quote either as a gate without checking that the crate you are touching is behind it. The attributes at the top of each crate's `lib.rs` are the source of truth.

**Workspace table, every crate.** `[workspace.lints.clippy]` denies `todo`, `unimplemented`, `dbg_macro` and `print_stdout`. All workspace crates opt in with `[lints] workspace = true`, so the rustc denies bind everywhere as well: `unsafe_code`, unused imports, `unused_must_use`, `let_underscore_drop`, the 2018 idioms and the 2021 prelude collisions.

**Per crate, in source.** Each `lib.rs` carries a `#![cfg_attr(not(test), deny(...))]` block for the panic family: `unwrap_used`, `expect_used`, `panic`. `wie-pe`, `wie-winapi`, `wie-runtime` and `wie-cli` carry it; `wie-cpu` is the exception, because its CPU and memory subtrees assert on instruction and memory invariants. `indexing_slicing` is denied the same way in `wie-pe` and `wie-cli`, and `as_conversions` in `wie-pe`.

These are `deny`, not `warn`, so they fail the build even though `check.sh` and CI run clippy without `-D warnings`. Everything else clippy knows is advisory: write natural Rust, and prefer fixing the code over silencing the lint.

Clippy is clean across the workspace today, which is what makes this affordable: a new warning is a signal rather than noise.

`#[allow]` and `#[expect]` leniency belongs in test code. Production code should carry no clippy escapes. A real production exception is written `#[expect(clippy::..., reason = "...")]`, never `#[allow]`, because `expect` fails the build once the site stops firing and the annotation cannot rot. There are six, in three places: two `panic!`s in `lock_order.rs`, three `.expect("surface ensured")` in `opengl32_wgl.rs`, one `.expect("device presence checked above")` in `dinput/device.rs`. `.expect()` in tests is legal everywhere.

## `unsafe`

`unsafe` is allowed only in critical places, and it stays at the minimum a working change needs. In practice it is confined to these crates:

| Crate | Where |
| --- | --- |
| `wie-cpu` | CPU and memory FFI: `vm/hv.rs` (the Hypervisor.framework calls), `mem/arena.rs`, `simd.rs` |
| `safe-metal`, `safe-media`, `safe-webkit` | objc2 calls behind a CPU-side check, plus the `unsafe impl Send`/`Sync` pairs a `Retained`-holding wrapper needs |
| `wie-cli` | macOS AppKit FFI for the print and page-setup panels |
| `wie-winapi` | the console host terminal, the NEON and raster paths, kernel32 sync |

`wie-pe`, `wie-clr` and `wie-runtime` contain none.

`unsafe_code = "deny"` is in the workspace table, so the permission has to be restated where the code is: a per-file `#![allow(unsafe_code)]` fence in the `wie-cpu` files that need it (the VM and memory subtrees), or an item-level `#[expect(unsafe_code)]` everywhere else. Every `unsafe` block carries a `// SAFETY:` comment naming the invariants the caller must uphold. That comment is a review rule, not a lint, which makes it the one thing on this page a machine will not catch for you.

## File size

Target about 1000 lines per source file. There is no hard cap and no machine check. Split by cohesion along the seams that already exist: a file that outgrows its seam should become a module directory, not a longer file.

## Doc comments

Every `pub` item gets a `///` doc. A noun-phrase fragment carries no trailing period; a complete sentence does. Pick one verb style per file, imperative ("Return the...") or declarative ("Returns the..."), and stay consistent inside that file.

Every file gets a `//!` module doc of one to three sentences: what the module is and why it exists separately. No "extracted from" boilerplate.

Backtick identifiers in prose. "guest VA" is the canonical term for a guest virtual address. No lane or ticket tokens in doc comments (`P4c`, `B9`, "this lane"): a reader six months from now has no way to resolve them.

## AI-assisted contributions

You may submit code that a model wrote. Two conditions, and they are not negotiable:

1. **You reviewed it.** You read every line and you can explain why it is there.
2. **You verified it** against the rules on this page: the gate is clean, the suite passes at the same speed, `unsafe` is minimal and annotated, and the doc comments say what the code does.

A model cannot test your patch on your Mac, and it cannot answer a reviewer's question in the pull request. You are the author even when you did not type it.

## Where to read next

- [Contributing guide](https://github.com/wie-project/wie/wiki/Contributing-Guide) on the wiki
- [Testing](https://github.com/wie-project/wie/wiki/TESTING): the fixture prerequisites and what a vacuous pass looks like
- [Architecture](https://github.com/wie-project/wie/wiki/Architecture): crate-by-crate, before you change a subsystem
- [RUNBOOK.md](RUNBOOK.md): symptom to action, and every environment knob

Once the gate is clean and the suite passes at the same speed, send the pull request.
