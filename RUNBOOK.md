# WIE runbook

The playbook for when a guest misbehaves, when a change looks wrong, or when you need a number before you push. It maps symptoms to actions, explains the profile report, and states what a commit has to prove.

The switches here are a bisecting tool, not configuration. They are read from the ambient process environment so you can flip one between two runs of the same binary without a rebuild. Most of the switches older notes mention were removed in the great cleanup: the defaults are now compiled in, opinionated, and not adjustable at runtime. The full list of what remains is the [knob table](#environment-knobs-full-table); anything not in it does nothing.

## Start here

Work down this ladder and stop at the first step that changes the symptom. Narrow before deep: each step below is cheaper than reading code.

1. **Reproduce it small.** The single test that names the behaviour, or `./target/debug/wie run --console <exe>` for a guest fixture. A guest that fails on `--console` too is not a windowing bug.
2. **Change the CPU backend.** `WIE_CPU=iced`, then unset it. If `iced` is right and the default `vm` backend is wrong, it is a translation bug. If both are wrong, the bug is above the CPU.
3. **Arm the profile.** `WIE_RUNTIME_PROFILE=1` prints the report to stderr at exit, and Ctrl+C dumps it mid-run.
   For a run that is already going, `wie snapshot` needs no flag: see [Looking at a running WIE](#looking-at-a-running-wie).
4. **Turn on only the logs you need.** `RUST_LOG=error,wie_cpu=debug` for CPU-backend detail; `RUST_LOG=wiegui=info` for the window and D3D9 path.
5. **Then open the symptom table**, which is organized by what you are looking at rather than by subsystem.

If a symptom is an expected limitation rather than a bug, the row says so. Several rows exist only to stop someone debugging behaviour that is deliberate.

## Identity

What is actually running, in one screen.

| Check | Command or note |
| ----- | --------------- |
| Active CPU | `WIE_CPU` unset means **vm** on Apple Silicon, which needs the hypervisor entitlement; without it the run falls back to `iced` with a warning. `WIE_CPU=vm` or `WIE_CPU=iced` to bisect. |
| Active memory | Always mmap arenas with soft translation; the profile reports `mem_backend=mmap`. |
| Active idle | The profile's `idle_policy=…` line names the policy. Parking is event-driven and not switchable. |
| CLI surface | `inspect`, `run`, `trace`, `bottle`, `dlls` (`run-micro` is an alias for `run`, `entry-trace` for `trace`). |
| Interactive console | `wie run --console <exe>` is a raw-mode run for terminal games: per-key input with no Enter, and the terminal is restored on exit. |
| PowerShell | Unpack Microsoft's `PowerShell-7.x-win-x64.zip` as `PowerShell/7`, then `wie install path/to/PowerShell --exe 7/pwsh.exe` and `wie run --console PowerShell`. `Invoke-WebRequest` and other network commands do not work yet. |

## Symptoms and actions

Read the symptom, do the action, and only then read code. Two entries carry most of the weight: `WIE_CPU=iced` separates the CPU backend from everything above it, and `WIE_RUNTIME_PROFILE=1` says what the run did.

| Symptom | What to do |
| ------- | ---------- |
| Wrong result or crash on the default backend | `WIE_CPU=iced` first. If `iced` is right and the default `vm` backend is wrong, it is a translation bug; both wrong means the bug is above the CPU. `WIE_RUNTIME_PROFILE=1` shows what the session actually did. |
| Crash or wrong reads after `VirtualProtect` or a free | The guest-visible oracle is the software permission check; host `mprotect` is always on (`WIE_MPROTECT` was removed, so it can no longer be turned off to bisect). `WIE_CPU=iced` separates a translation bug from a memory-model bug, and the profile's `mem_path` counters show how the access resolved. |
| Suspected translation bug in the `vm` backend | `WIE_CPU=iced`. A wrong result that survives the switch is not the translation. |
| Stale code after a patch or a protection change | A translated block bakes the memory generation into its TLB tag, so every protection change must bump it. `WIE_CPU=iced` confirms the direction; the backend is the narrowest switch left, because the ablation switches went with the block JIT. |
| Idle guest burns 100% CPU in a message wait | Idle parking is event-driven and not switchable (`WIE_IDLE` was removed). For message-loop guests use `--persistent`, which yields on idle instead of gating on `ExitProcess`; the profile's `idle_policy=…` line names the policy in force. |
| `Sleep(n)` returns immediately or is ignored | Parking is decided by the event-driven idle path, not by a knob: `WIE_HOST_SLEEP` is deprecated and no longer parsed, and `WIE_IDLE` was removed. |
| DirectInput guest sees no input or hangs | Expected by design: only a keyboard and a mouse exist. `EnumDevices` returns exactly two devices; `CreateDevice` for a joystick, gamepad or HID GUID fails with `DIERR_INVALIDPARAM`, and `CreateEffect` with `DIERR_UNSUPPORTED`. That is the honest "absent", not a bug. Mouse buttons and the wheel always read 0 because WIE tracks no button or scroll state, so a guest that needs clicks has to use the `WM_LBUTTONDOWN` path. `SDL_DIRECTINPUT_ENABLED=0` is deliberate and must stay: flipping it puts SDL2 on this shim. |
| Guest gets no `WM_INPUT` | `RegisterRawInputDevices` must match the device class (usage page 1, usage 6 for a keyboard, 2 for a mouse). An unregistered window gets nothing, by design. `RIDEV_EXCLUDE` suppresses the legacy `WM_KEY*` and `WM_MOUSE*` messages for that class. Payloads are synthesized from WIE's keyboard and cursor state, not from true hardware raw input. |
| The micro suite suddenly got slow | Measure, do not guess: `./scripts/check.sh --only perf` compares the median of five `long_loop` runs against the 0.55 s budget, and `./scripts/real-guest-perf.sh` covers real guests. The micro exes exit on `ExitProcess`, so idle parking is not in their path. |
| A memory-heavy guest is slow, or the helper count is high | `WIE_RUNTIME_PROFILE=1` prints the `mem_path helpers=… resolve: sticky=… multi=… pin=… walk=…` breakdown. Sticky is the only memory mode and the deeper trace split was removed, so nothing there is switchable. |
| String or SIMD operations return wrong results | `WIE_CPU=iced`. The string bulk, string inline and SIMD switches (`WIE_STRING_BULK`, `WIE_STRING_INLINE`) were removed, so the backend is the narrowest switch left. |
| TLB Neon trouble on aarch64 | `WIE_CPU=iced`. `WIE_TLB_NEON` was removed; the Neon TLB path is unconditional. |
| Host `mprotect` noise or faults | Host `mprotect` is always on and cannot be switched off (`WIE_MPROTECT` was removed). A store the software check granted cannot be refused by the OS, so a refusal is a host-layer bug rather than a tuning problem. |
| Suspicion about the heap freelist | The guest bump/size-class path is the only path (`WIE_GUEST_HEAP` was removed). A wrong `HeapAlloc` result is a guest-heap bug; `WIE_RUNTIME_PROFILE=1` shows `stops_per_1k` for the cost of each host stop. |
| Hang on `WaitFor*` or a contended critical section under multithreading | See [runtime](https://github.com/wie-project/wie/wiki/runtime) for the threading model. `ExitProcess` wakes waiters, so check first whether the peer ever signals. |
| `CreateThread` fails | Threads are 1:1 with host threads and the limit is no longer configurable (`WIE_MT`, `WIE_MT_MAX_THREADS` were removed). A failure here is a host-thread limit or an allocation failure, not a knob. |
| An `Interlocked*` operation returns the wrong value | Expect host atomics reached through soft translation. `WIE_CPU=iced` to confirm. |
| A guest hangs in a wait with every thread parked | `WIE_PARK_AUDIT=1`. If it then runs, the log names the missed wake-up; if it still hangs, the wait is for something that never happens. |
| A guest hangs or livelocks in a spinlock (`pthread_spin_lock`, a `CRITICAL_SECTION` spin, an `Interlocked*` loop), or a lock word reads 0 ("held") with no holder | **No kill switch exists for this class of bug, and `WIE_CPU=iced` does not help.** Implicitly-locked instruction semantics (`XCHG` and `CMPXCHG` with a memory operand are locked on x86-64 without a `LOCK` prefix) are part of the instruction contract, not a disableable subsystem: both backends execute them, and there is no knob that turns atomicity off, because non-atomic execution is simply wrong. Bisect by reading the lock word directly: a word of 0 while every thread spins is corrupt, not contended. Rule out the kill-switchable causes first: a lost `SignalObject` or event (see the `WaitFor*` row), or a host `Interlocked*` handler bug in `wie-winapi`. |
| `7za l <directory>` exits 2 with `Errors: 2` and `0 files` | Expected, and byte-identical to native 7-Zip. `l` on a directory tries to open every file in it as an archive, so a folder of non-archives produces one `ERROR: … Cannot open the file as archive` per file plus the error exit code. Measured side by side with `7zz l` 26.03 (same rows, `Errors: 2`, `rc=2`) on 2026-11-24. `l` on an actual archive exits 0. This is not a VFS or directory-enumeration defect. |
| Every date in guest output is `2024-01-01`, or every row of a guest listing shows the same date | Expected from the fixed file clock: the VFS reports `FIXED_SYSTEM_FILETIME` (2024-01-01T00:00:00Z) for every file, and the guest zone is UTC (`GetTimeZoneInformation` returns `Bias = 0`), so guest-local dates equal UTC. The separate wall-clock switch (`WIE_FIXED_CLOCK`) was removed. A per-row identical date that is not 2024-01-01 was a real bug until 2026-11-24, when `FileTimeToSystemTime` ignored its input and wrote a constant `2026-07-09 12:00:00`: `7za l <archive>` printed that on every row while the stored timestamps were correct. |
| Tests fail with `missing guest fixture: …/micro-exes/out/*.exe` | Not an emulator bug: the untracked fixture is absent. `make -C micro-exes` (needs `brew install mingw-w64`). |
| Tests fail with `missing real guest fixture: …/real_exes/notepad.exe` | Not an emulator bug: the untracked RNotepad build is absent. `./scripts/fetch.sh notepad`, or `--list` for 7za, 2048, doomretro and freedoom. |
| `./scripts/run-micro-suite.sh` goes quiet after `--- run console_hello.exe ---` and never exits | It is blocked on inherited stdin, not on the guest: the console fixture reads input. Backgrounding or piping the suite (an agent, a CI job, `nohup`) needs `</dev/null`. Run it in the foreground, or as `./scripts/run-micro-suite.sh all </dev/null`. |
| A test "passes" suspiciously fast (under 0.1 s) in `micro_gui_window` | A vacuous pass. The guest fixture was missing and the test returned early. Both fixture trees are gitignored; see [Testing](https://github.com/wie-project/wie/wiki/TESTING#prerequisites-the-guest-fixtures). |
| Guest menus, dialogs or strings come out in a language you did not ask for | Expected by design: WIE mirrors the host UI language into guest resource selection (`AppleLanguages[0]` on macOS), so a German macOS gets a German Notepad. Pin it with `WIE_UI_LANGID=en-US` (or `LC_ALL` / `LANG`). Never assert on localized guest text in a test: menu titles, accelerators and the status-bar Ln/Col string are all localized, so only command ids are locale-independent. Console programs (`cmd`, `findstr`, …) are the exception: they stay in English unless `WIE_UI_LANGID` or the environment pins a language, because scripts read their output. |

## Regression matrix

```bash
cargo build -p wie-cli --release
./scripts/run-micro-suite.sh                 # default backend (vm on Apple Silicon)
WIE_CPU=iced ./scripts/run-micro-suite.sh    # interpreter only: rule out the vm backend
```

`--matrix` is the same pair in one command. There is no third backend and no JIT memory-mode arm left: an arm that sets a variable nobody reads is a silent no-op rather than an error, which is why the dead arms were dropped instead of kept.

## Looking at a running WIE

```bash
wie ps                                    # the WIEs that run now, with their host pids
wie snapshot                              # what the only one does over the next 2 s
wie snapshot 1234 --seconds 5             # one of several
wie snapshot --wait --seconds 6 --timeline   # start this first, then the app: its launch
```

The run needs no flag and no special build. It publishes what each guest thread does, and only samples it (once per millisecond) and counts API calls while a snapshot is taken.

- **Memory** splits the footprint by owner. "Everything else" in WIE's own heap is what no row above it accounts for.
- **Guest processes, busiest threads and the timeline** give milliseconds per state: `guest` runs translated code, `translate` translates or places it, `handler` is inside a WinAPI call, `lock` waits for the WinAPI state lock, `host` is the run loop between those (faults, exits, dispatch), and `wait` waits for something the guest asked for.
- **WinAPI handlers** counts only calls that stopped the guest. An API with an in-guest stub does not show, and neither do the SRW releases and `Try*` calls the run loop answers itself.
- To find the longest wait in a scenario, take a snapshot during it, read the busiest thread's row, and follow its largest column.

## Profile snapshot

```bash
WIE_RUNTIME_PROFILE=1 ./target/release/wie run micro-exes/out/long_loop.exe
# expect ~100% CPU on pure loops; mem_backend=mmap;
# mem_path helpers=… resolve: sticky=… multi=… pin=… walk=…
```

The report is a set of one-line counters, most of them emitted only when they have something to say:

- `insn_coverage`, always present, with its own `insn_coverage_caveat` line. See below.
- `mem_path`, the soft-translation breakdown: how many accesses needed a helper, and how the resolve went.
- `winapi_lock_wait`, when guest threads contend on the WinAPI state lock.
- `idle_policy`, the parking policy in force.
- Present and frame counters when frames were published, and the guest-DLL export counters when the session served one.

The report prints on the exit path and on SIGINT (`kill -INT`), so a long-running target can be profiled without a debugger. Micro exes finish in milliseconds, so the SIGINT path never arms for them; use a real guest.

### Reading `insn_coverage`

`insn_coverage: total=… vm=… iced=… … basis=dynamic_retired` is a **dynamic retired-instruction** count, not the block-entry ratio it once was: a translated block charges one count per self-loop trip, and worker-thread engines are merged in. `long_loop` legitimately reports around 1.1e9, and a multithreaded guest's `iced` share matches an interpreter-only run to the instruction.

Use it to rank ISA families and to compare runs. The companion caveat line states the one remaining undercount: a REP string helper is charged one instruction instead of `rcx` iterations, so a `rep movs*`-dominated row is a lower bound. `degraded` is exact everywhere.

`insn_per_entry` is the smell detector. High means a hot self-loop, where one entry retires a lot. Low means call- or edge-bound code. When a number looks wrong, re-run with `WIE_CPU=iced` and compare the `iced` total rather than reasoning about translated blocks.

## The inner loop: test what you touched

`./scripts/check.sh` is the pre-PR gate, and it is meant to be slow. For the edit loop, name the package and the module you touched: `crates/<dir>` maps to its manifest `name`, and the `::`-joined module path is the `-E 'test(...)'` expression.

```bash
cargo check -p <crate> --all-targets                        # compile only: the refactor loop
cargo nextest run -p <crate> -E 'test(<module>)'            # touched module only
cargo nextest run -p <crate> --release -E 'test(<module>)'  # codegen changes
./scripts/check.sh                                          # before pushing
```

Measured on a warm target dir, which is why the defaults are what they are:

| command | wall | note |
|---|---|---|
| `cargo check -p wie-cpu --all-targets` | ~1.4 s | compile feedback without linking a test binary |
| `nextest -p wie-cpu` (544 tests) | ~4.3 s | filtering saves nothing here: the suite is already cheap |
| `nextest -p wie-cpu --release` | +30-60 s | rebuilds everything; only for codegen-sensitive changes |
| `nextest -p wie-runtime` (whole package) | ~120 s | builds 52 GUI and 45 micro test binaries, each linked against the full runtime |
| `nextest -p wie-runtime --lib -E 'test(module)'` | ~20-30 s build, 0.03 s test | one lib binary instead of 97 |

The lesson is in the last two rows: the cost is **linking test binaries**, not running tests, so the target selector matters more than the filter. Read the test count before trusting a green filtered run, because nextest exits 4 today when nothing matches while a `--no-tests=pass` config would silently green a wrong filter.

### What a commit has to prove

Proportional to the diff, and no more.

| change | before committing |
|---|---|
| a locale string, a doc, a comment | nothing; `cargo check` if a type is involved |
| one function in one module | `cargo check -p <crate> --all-targets` plus the test that names that behaviour (one `-E 'test(...)'` expression) |
| a lowering, encoder or emitter arm | the above, plus a dual-engine parity case, plus `--release` if the codegen shape changed |
| a shared interface, or anything about to be pushed | `./scripts/check.sh` once |

The whole-package suites (`nextest -p wie-cpu`, `-p wie-runtime`) are push-time gates, not edit-time ones. Re-running 547 CPU tests or 196 runtime tests after a one-line fix buys nothing the touched-behaviour test did not already answer, and a 120 s `wie-runtime` run per edit is how a change stops moving. If a diff could plausibly break a neighbour, name the neighbour and run that test: the point is to name the risk, not to blanket re-run everything.

## Benchmarks and the regression gate

There is no criterion suite left: the `wie-cpu` bench trained on the block JIT and went with it, so whole-program timing is the gate rather than a micro-benchmark. `.github/workflows/bench.yml` still exists for an on-demand `cargo bench -p wie-cpu`, which has no bench target to run until one is written for the VM backend.

**Whole-program timing is gated** by the `perf` step of `scripts/check.sh`:

```bash
./scripts/check.sh --only perf          # long_loop budget, best-of-5, median decides
```

The budget is a 0.55 s median over five runs of `./scripts/run-micro-suite.sh exe long_loop`, release build on the default `vm` backend. That figure is load-dependent: measured 0.25/0.26/0.30 s (min/median/max, n=5) on an idle host, 0.43/0.47/0.50 s at load average ~3.4, and 0.7-0.9 s on a busy one. Treat 0.55 s as a ceiling that catches a real regression rather than a target: one reading tells you about the host as much as about the guest. This replaces the deleted `bench-gate.sh`, which enforced a >10% criterion regression but gated no whole-program wall time at all.

Two things make it noisier than it looks, and both have produced a false reading:

- **Host load dominates.** On a loaded machine the same binary reads 0.7-0.9 s and the budget fails for a reason unrelated to the change. The median of five damps this without removing it, and `WIE_PERF_MAX_LOAD` (default 2.0) makes the gate decline to measure instead of reporting a number it knows is contaminated. Above that load a rep is skipped and says so, and a sweep with nothing measurable exits non-zero rather than reporting the host.
- **Measure through the suite, not the raw exe.** `./target/release/wie run micro-exes/out/long_loop.exe` also stages the exe into the bottle and reads higher than the guest alone.

Not wired into CI on purpose: a timing gate is meaningless on a shared runner.

**Real guests are measured by `scripts/real-guest-perf.sh`**, not by `long_loop`: `long_loop` is a compute micro and says nothing about file I/O, compilation or allocation. The harness owns a deterministic corpus (`--make-corpus`, verified by CRC on every run), writes every archive under `--corpus` so it can be deleted from a host directory (a `C:`-relative archive cannot be deleted, because guest `C:` is the bottle, and the next `7za a` silently becomes an update that halves the work), interleaves reps across arms, warms each arm once, and prints per-class ratios from the median of per-rep pairs:

```bash
./scripts/real-guest-perf.sh --make-corpus /tmp/wie-perf-corpus
./scripts/real-guest-perf.sh                    # mx1s, mx9s, h × def/iced
./scripts/real-guest-perf.sh --classes mx9 --reps 2     # ~1 min per run, opt-in
```

The two arms are the default `vm` backend and the `iced` interpreter, so a ratio answers one question: what the VM translation is worth on this workload.

Absolute times are printed as a spread and are not results; the ratios are. Calibration is a guest-instruction count per class, which is load-independent and is also the number the archive hazard moves.

## Environment knobs (full table)

This is the complete list. There is no shortlist anywhere else, and a switch not in the table does nothing.

**This table is self-checking.** `crates/wie-runtime/tests/runbook_knobs.rs` scans every crate for `WIE_*` names that appear as the argument of an environment read or write, parses the first column of the table below, and asserts the two sets are equal (modulo `RUST_LOG`). Adding a knob therefore means touching code **and** this table, and the test fails if you forget either half. Because the extraction only matches read call sites, a doc comment that merely mentions a dead knob does not keep its row alive.

> **The knobs that are gone.** Latest-wins coalescing and throttling, pre-reserve, size-class TLS, compact strings, the D3D9 in-place pooled target, bulk strings, the guest heap accelerator and event-driven idle parking are all unconditional now, with no environment variable. The switches that used to gate them were removed in the great cleanup. Each name below is listed here rather than as a table row, because a row would read as a working switch:
>
> - `WIE_COMPACT_STRING` and `WIE_D3D9_INPLACE` never existed as knobs: compact strings and the D3D9 in-place pooled target are unconditional, and neither ever shipped an env gate.
> - `WIE_HOST_SLEEP` deprecated and no longer parsed: `Sleep(n>0)` parking is decided by the event-driven idle path.
> - `WIE_IDLE_PARK_MS` removed 2026-11. Persistent and GUI idle parking is event-driven, so there was no quantum left to configure.
> - `WIE_SURFACE_PAD` removed with the retired 64 px pitch padding: surfaces are pitched at the logical width, `write_texture` needs no `bytes_per_row` alignment, and the padding only forced per-row copies.
> - The block JIT's compile, optimiser, chaining, tiering, verify and code-cache switches went with the backend, and the memory-mode arms went with them. The VM backend and the interpreter have no tuning switches, so `WIE_CPU` is the only backend control left.

| Variable | Effect |
| --- | --- |
| `WIE_CPU=vm` \| `iced` | CPU backend. Default **vm** on Apple Silicon, falling back to `iced` when the VM cannot open (no hypervisor entitlement, or a virtualised host); `vm` needs that entitlement. `iced` is the pure interpreter and is the switch that rules a translation bug in the VM backend in or out. |
| `WIE_ROOT` / `--root` | Bottle root override for guest `C:\` (default `~/Library/Application Support/WIE/bottle`) |
| `WIE_DRIVE_D` / `--drive-d` | Host directory mounted as guest `D:\` (`auto` = host cwd) |
| `WIE_GUEST_DLLS=<dir>` | Seed a bottle's `System32` from the DLLs in `<dir>` instead of the guest DLL cache (`~/Library/Caches/WIE/guest-dlls/<release>`); also turns off the first-run download. The test gates point it at `guest-dlls/wine`. |
| `WIE_GUEST_DLLS_URL=<base>` | Download guest DLLs from `<base>/<name>.dll` instead of the pinned GitHub release, for a mirror or a local server. The pinned sha256 still applies. |
| `WIE_DLL_OVERRIDES="name=policy;..."` | Hybrid DLL boundary overrides, Wine syntax: `native`/`n`, `builtin`/`b`, `native,builtin`/`n,b`, `builtin,native`/`b,n`, and `*` as a wildcard |
| `WIE_GUEST_ENV="NAME=VALUE;..."` | Environment variable pairs injected into the guest process |
| `WIE_HEAP_TCACHE=0` | Turn off the per-thread process-heap caches (default **on**). Each guest thread keeps a small thread-local free list per size class in a block its TEB points at, so the common `HeapAlloc`/`HeapFree` in guest code takes no atomics; `0` leaves every TEB slot clear and the helpers use the shared lock-free free lists instead — same allocator, no caches. A heap symptom that disappears with `0` is a thread-cache bug (a block stranded in a cache, or a cache entry the host mis-read while flushing); one that survives is in the shared lists. |
| `WIE_TRANSLATION_CACHE=0` | Neither read nor write the translations kept between runs (`~/Library/Caches/WIE/translations`, one file per program; default **on**). A kept unit runs only after its guest bytes compare equal, and only in the build of WIE that wrote it. The same switch covers `~/Library/Caches/WIE/images`: large program files laid out as in memory, which guest processes map instead of copying, and `~/Library/Caches/WIE/shaders`: HLSL shaders already compiled. Deleting the files is always safe. A symptom that disappears with `0` is a bug in one of these caches. |
| `WIE_UI_LANGID` | Pin the guest Windows UI language, for example `0x409`, `en-US` or `fr` |
| `WIE_D3D9=cpu` \| `gpu` | D3D9 frame path, default **cpu**. The two paths are described below. |
| `WIE_D3D9_SCALE=2\|4\|8` | D3D9 render-resolution divisor, upscaled on `Present` |
| `WIE_VULKAN=0` | Hide the Vulkan device from programs (default **on**): `vkEnumeratePhysicalDevices` finds none, and programs use Direct3D or OpenGL instead. A drawing fault that disappears with `0` is in WIE's Vulkan. |
| `WIE_PRESENT_PACING_HZ` | Frame-rate cap for `Present`, for example `60`. Unset means uncapped. |
| `WIE_DPI=<96..384>` | The DPI every program of the run is told (default **96**). With `192`, a guest pixel is one physical pixel of a Retina display instead of four: text is as sharp as in a Mac app, for four times the pixels to draw. A program that does not scale itself comes out half as large. |
| `WIE_PASTEBOARD=<name>` | Share the guest clipboard with the named macOS pasteboard instead of the general one, so a test leaves the user's copy alone |
| `WIE_PRINT_TO=<dir>` | Redirect GDI `EndDoc` printed pages to `<dir>/page-N.bmp` |
| `WIE_API_TRACE=1` | With `RUST_LOG=debug`, print every API call of the run at its end instead of the first and last ones |
| `WIE_AUDIO=null` | Audio output to the in-memory sink instead of CoreAudio (`none`, `0` and `off` are synonyms). Without it, a host device that fails to open falls back to the same sink silently. |
| `WIE_MAIL=capture` | Open nothing on the host: neither the mail client from `MAPISendMail`/`MAPISendMailW`, nor the browser for a web address a guest opens (`ShellExecute`, `wie-open.exe`); the address is only logged. Anything else, including unset, opens it through `/usr/bin/open`. |
| `WIE_RUNTIME_PROFILE=1` | Runtime profile report to stderr on exit: `mem_backend`, wall and CPU%, host stops, and `winapi_lock_wait:` when guest threads contend. While it is armed, Ctrl+C stops the session cleanly at the next quantum or API-stop boundary, dumps the report and exits 130; guest Ctrl+C delivery is suppressed while profiling. |
| `WIE_THREAD_RIPS=<ms>` | While `WIE_RUNTIME_PROFILE` is armed, print the `thread_rips:` block (each guest thread's sampled `rip`, `rsp`, argument registers and unwind chain) to stderr every `<ms>` milliseconds instead of waiting for the exit path. For a session that cannot be stopped: a primary thread parked in an infinite `WaitForSingleObject` never returns to the pump's profiling-Ctrl+C check, so neither Ctrl+C nor a clean shutdown prints the report. Unset means only the exit path, which is the normal case. |
| `WIE_PARK_AUDIT=1` | Every parked guest thread looks again each 50 ms, and logs `a park ended with no wake-up` when it finds an answer nobody sent it a wake-up for. Parks have no periodic look otherwise, so a guest that hangs without this knob and runs with it is missing a wake-up. Costs idle CPU. |
| `RUST_LOG` | Tracing filter. The CLI defaults to `warn`. |

### The D3D9 frame paths

`WIE_D3D9=cpu` is the software rasterizer and the default: `Clear` and `Draw*` write the host 0RGB backbuffer and `Present` blits it into the window surface.

`WIE_D3D9=gpu` runs the frame on the process-wide Metal device through `safe-metal`, with no `unsafe` outside that crate. The colour `Clear` is a load action at the head of the frame's render pass into an offscreen BGRA8 render target that is an IOSurface, so publishing it is zero copy. `DrawPrimitive`, `DrawIndexedPrimitive` and their `UP` variants rasterize triangle lists, strips and fans there with the fixed-function state the CPU renderer honours: blend, alpha test, z test and write, scissor, fog, stage-0 colour and alpha ops, address modes and filters. The shaders are generated per state combination.

A bound vertex or pixel shader runs on the GPU too. `Create*Shader` translates its bytecode to WGSL once, `naga` translates that to Metal shading language with bounds checks on every indexed load, and the device compiles the result once per pipeline key.

A frame is one command buffer and one render encoder: draws are queued and replayed at the next boundary, uniforms of 4 KB or less go through `set_*_bytes`, larger ones and dynamic vertex or index data ride a ring buffer, and static buffers and textures are cached per D3D9 object.

A draw the GPU path does not model falls back deliberately: points and lines, an offscreen `SetRenderTarget`, a shader the translator rejects, a depth surface that is not backbuffer-sized. The target is read back into the CPU backbuffer, the whole device moves to the CPU renderer with one `WARN` (`D3D9: this device falls back to the CPU renderer`), and a frame is never silently wrong. The move is logged as `D3D9: WIE_D3D9=gpu …` under `RUST_LOG=wiegui=info`.

The capture stream is off in `gpu` mode because the guest renderer owns the published frame. With `WIE_RUNTIME_PROFILE=1` the report also carries `gpu: frames=… draws=… encoders=… command_buffers=… pipeline_switches=… redundant_skipped=… pipelines_compiled=… ring_bytes_per_frame=…`.

## Bottles

Named bottles live under `~/Library/Application Support/WIE/bottles/<name>/`, each with a `drive_c/` that is the guest `C:\` volume. The default single bottle at `WIE/bottle` is unchanged.

```bash
wie bottle create <name>                 # new empty bottle
wie bottle list                          # existing bottles
wie bottle info <name>                   # path, drive_c, size
wie bottle path <name>                   # host root, for --root scripting
wie bottle delete <name> [--yes]         # remove a bottle
wie bottle add <name> <host-path> [--target C:\Apps\Foo]   # copy a file or folder in
wie bottle run <name> C:\App\app.exe [args...]             # run inside the bottle
```

`bottle run` is `run --root <bottle>` with the exe resolved inside `drive_c`.

## Launching apps

These commands use the debug build (`target/debug/wie`). Run modes are micro (the default, until `ExitProcess`), `--persistent`, `--console`, `--gui` and `--screenshot`.

### Standalone executable, which stages only the exe

```bash
target/debug/wie run /path/to/app.exe
```

This copies just the executable into the bottle at `{root}/drive_c/Program Files/{name}/{name}.exe`, install-style, leaving the source untouched, and starts the guest with that folder as its current directory. Sibling files from the exe's host folder stay out.

### Full portable app folder

```bash
target/debug/wie run --app-dir /path/to/App app.exe -- relative-resource.dat
```

`--app-dir <HOST_DIR>` stages the whole folder: DLLs, plugins, data files and nested subdirectories keep their relative paths under `C:\Program Files\{name}\`, and relative guest arguments resolve against that staged folder. The run source must live inside the folder, and a miss is rejected up front. Micro, `--gui` and `--screenshot` accept it; `--console` and `--persistent` reject it.

### Named bottle: create, stage, run

```bash
wie bottle create doomretro
wie bottle add doomretro /path/to/DoomRetro --target 'C:\Program Files\DoomRetro'
target/debug/wie run --bottle doomretro doomretro.exe -- C:\DOOM2.WAD
```

`bottle add` copies the host file or folder into the bottle's `drive_c`, with `--target` defaulting to `C:\<basename>`. With `--bottle <name>` the exe argument may be a bare basename (a unique, case-insensitive match anywhere under `drive_c`), a `drive_c`-relative path, an explicit guest `C:\…` path that must exist, or an existing host path, which is passed through. No match is an error naming the searched exe and bottle; several basename matches are an ambiguity error that lists the candidates and suggests a full `C:\…` path.

### GUI runs: named bottle versus explicit root

```bash
target/debug/wie run --gui --bottle doomretro doomretro.exe
target/debug/wie run --gui --root /path/to/bottle app.exe
```

`--bottle <name>` is the only root form `--console` and `--persistent` accept, and it works for every entry. `--root <PATH>` (or `WIE_ROOT`) is the explicit host-root form for the micro, `--gui` and `--screenshot` entries. The two are mutually exclusive.

With `--gui`, every absolute `C:` or `D:` guest argument is preflighted against the mapped volumes before the guest thread starts, so a missing file fails the launch with an error naming both the guest path and its mapped host path, instead of a runtime open failure. No file dialog pops for it, because `GetOpenFileName` stays interactive. A `D:` argument with no `--drive-d` bridge is unmappable and passes through.

### Flags

| Flag | Effect |
| --- | --- |
| `--` | Everything after it is guest argv, verbatim (`run app.exe -- -n 3 -m hi`). Micro and `--gui` accept it; `--console` and `--persistent` reject it. |
| `--app-dir <dir>` | Stage a complete host folder instead of the exe-only default |
| `--root <path>` | Explicit host root for guest `C:\` (env `WIE_ROOT`); micro, `--gui` and `--screenshot` only |
| `--bottle <name>` | Named bottle (guest `C:\` is `WIE/bottles/<name>/drive_c`), the only root form `--console` and `--persistent` accept; the exe is resolved inside `drive_c` |
| `--persistent` | Message-driven loop that yields on idle instead of gating on `ExitProcess`, for message-loop guests. Bounded by `--max-api`, default 5,000,000. |
| `--console` | Raw-mode interactive terminal for terminal games: per-key input with no Enter, terminal restored on exit, runs until the guest exits |

## Docs map

| Topic | Doc |
| ----- | --- |
| Guest fixtures (`micro-exes/out/`, `real_exes/`) and the "missing guest is a failure" rule | [Testing](https://github.com/wie-project/wie/wiki/TESTING#prerequisites-the-guest-fixtures) |
| Multithreading | [runtime](https://github.com/wie-project/wie/wiki/runtime) |
| What works today, and the roadmap | [Status](https://github.com/wie-project/wie/wiki/status) |
| Crate-by-crate architecture | [Architecture](https://github.com/wie-project/wie/wiki/Architecture) |
| Live progress log | `.slim/deepwork/gui-implementation.md`, local and gitignored, so not a citable source |

## Non-goals

- Wine-style identity `mmap(guest_va)` is **never** a remediation path.
- Rolling back to HashMap or hybrid storage: **removed** in the great cleanup.
- Full Windows wait and APC debugging: not modelled.
