# WIE Runbook (quick mitigations)

One-page playbook for regressions after the foundational work and the **great cleanup** (mmap-only memory, compressed CLI). Prefer kill-switches over deep debug first.

## Identity

| Check | Command / note |
| ----- | -------------- |
| Active CPU | `WIE_CPU` unset → **vm** (Apple silicon; falls back to jit with a warning); `WIE_CPU=jit` or `iced` to bisect. Every `WIE_JIT_*` knob needs `WIE_CPU=jit` |
| Active mem | Always **mmap** arenas (`WIE_RUNTIME_PROFILE=1` → `mem_backend=mmap`) |
| Active idle | profile line `idle_policy=…` |
| CLI | `inspect` / `run` / `trace` / `bottle` (`run-micro` and `entry-trace` are aliases) |
| Interactive console | `wie-cli run --console <exe>` — raw-mode run for terminal games (per-key input, no Enter; terminal restored on exit) |

## Symptoms → actions

| Symptom | Try |
| ------- | --- |
| Wrong result or crash on the default backend | `WIE_CPU=jit`, then `WIE_CPU=iced`; `WIE_VM_STATS=1` for what the VM did |
| Crash / wrong reads after `VirtualProtect` / free | `WIE_MPROTECT=0`; bisect with `WIE_JIT_MEM=slow` / `WIE_CPU=iced` |
| Suspected JIT miscompile | `WIE_CPU=iced` or `WIE_JIT_MEM=slow` |
| Stale code after patch / protect | Expect `FlushInstructionCache` / X-loss inv; bisect with `WIE_JIT_CHAIN=0` |
| Idle guest burns 100% CPU (message wait) | `WIE_IDLE=park` (interactive `run --persistent` defaults to park) |
| `Sleep(n)` ignored / too fast | Ensure not forced busy: `WIE_IDLE=park` (`WIE_HOST_SLEEP` is deprecated and no longer parsed) |
| DirectInput guest sees no input / hangs | Expected: only a keyboard and a mouse exist. `EnumDevices` returns exactly two devices; `CreateDevice` for a joystick/gamepad/HID GUID fails with `DIERR_INVALIDPARAM` and `CreateEffect` with `DIERR_UNSUPPORTED` — that is the honest "absent", not a bug. **Mouse buttons and the wheel always read 0** (WIE tracks no button/scroll state), so a guest needing clicks must use the `WM_LBUTTONDOWN` path. `SDL_DIRECTINPUT_ENABLED=0` is deliberate and must stay: flipping it puts SDL2 on this shim. |
| Guest gets no `WM_INPUT` | `RegisterRawInputDevices` must match the device class (usage page 1, usage 6 = keyboard / 2 = mouse); an unregistered window gets nothing by design. `RIDEV_EXCLUDE` suppresses the legacy `WM_KEY*`/`WM_MOUSE*` messages for that class. Payloads are synthesized from WIE's keyboard/cursor state, not true hardware raw input. |
| Micros suddenly slow | Avoid `WIE_IDLE=park` on suite; default micro idle is **yield** |
| Memory-heavy guest slow / high helpers | Profile with `WIE_JIT_MEM_TRACE=1`; expect pin hits on VA heaps; bisect `WIE_JIT_MEM=slow` |
| String / SIMD wrong results | `WIE_STRING_BULK=0`, `WIE_STRING_INLINE=0`, `WIE_JIT_SIMD=0` |
| TLB Neon issues on aarch64 | `WIE_TLB_NEON=0` |
| Host mprotect noise / faults | `WIE_MPROTECT=0` (SPC still enforces) |
| Heap freelist suspicion | `WIE_GUEST_HEAP=0` (host freelist only; the guest bump/size-class path is the default) |
| Hang on Wait / CS under MT | See [runtime](https://github.com/wie-project/wie/wiki/runtime) (threading model); `ExitProcess` wakes waiters; check peer never signals |
| `CreateThread` fails | Unset `WIE_MT=0`; raise `WIE_MT_MAX_THREADS` (default 64) |
| Interlocked wrong | Expect host atomics via soft-translate; try `WIE_CPU=iced` |
| Guest hangs / livelocks in a spinlock (`pthread_spin_lock`, `CRITICAL_SECTION` spin, `Interlocked*` loop), or a lock word reads `0` ("held") with no holder | **No kill switch exists for this class of bug, and `WIE_CPU=iced` does not help.** Implicitly-locked instruction semantics (`XCHG`/`CMPXCHG` with a memory operand are locked on x86-64 *without* a `LOCK` prefix) are part of the instruction contract, not a disableable subsystem: both backends execute them and there is no knob that turns atomicity off, because non-atomic execution is simply wrong. Bisect by reading the lock word directly (`[word] == 0` while every thread is spinning ⇒ corrupt, not contended). Other likely causes to rule out first: a lost `SignalObject`/event (see the `Wait` row above), or a host `Interlocked*` handler bug in `wie-winapi` — those *are* kill-switchable. |
| `7za l <directory>` exits **2** with `Errors: 2` (and `0 files`) | Expected, and byte-identical to native 7-Zip: `l` on a *directory* tries to open every file in it as an archive, so a folder of non-archives yields one `ERROR: … Cannot open the file as archive` per file plus the error exit code. Measured side by side with `7zz l` 26.03 (same rows, `Errors: 2`, `rc=2`) on 2026-11-24. Not a VFS/dir-enumeration defect; `l` on an actual archive exits 0. |
| Every date in guest output is `2024-01-01`, or every row of a guest listing shows the *same* date | Expected for the fixed clock: the VFS reports `FIXED_SYSTEM_FILETIME` (2024-01-01T00:00:00Z) for every file, and the guest zone is UTC (`GetTimeZoneInformation` → `Bias = 0`), so guest-local dates equal UTC. `WIE_FIXED_CLOCK=1` freezes the wall clock the same way. A *per-row identical* date that is **not** 2024-01-01 was a real bug until 2026-11-24: `FileTimeToSystemTime` ignored its input and wrote a constant `2026-07-09 12:00:00`, so `7za l <archive>` printed that on every row while the stored timestamps were correct. |
| Tests fail with `missing guest fixture: …/micro-exes/out/*.exe` | Not an emulator bug — the untracked fixture is absent. `make -C micro-exes` (needs `brew install mingw-w64`) |
| Tests fail with `missing real guest fixture: …/real_exes/notepad.exe` | Not an emulator bug — the untracked RNotepad build is absent. `./scripts/fetch.sh notepad` (`--list` for 7za / 2048 / doomretro / freedoom) |
| `./scripts/run-micro-suite.sh` goes quiet and never exits, stuck right after `--- run console_hello.exe ---` | It is blocked on inherited **stdin**, not on the guest: the console fixture reads input. Backgrounding or piping the suite (from an agent, a CI job, `nohup`) needs `</dev/null`. Run it in the foreground, or as `./scripts/run-micro-suite.sh all </dev/null` |
| A test "passes" suspiciously fast (<0.1 s) in `micro_gui_window` | Vacuous-pass smell. It means the guest fixture was missing and the test returned early. Both fixture trees are gitignored; see [Testing](https://github.com/wie-project/wie/wiki/TESTING#prerequisites--the-guest-fixtures-must-exist) |
| Guest menus / dialogs / strings come out in a language you did not ask for | Expected by design: WIE mirrors the HOST UI language into guest resource selection (`AppleLanguages[0]` on macOS), so a German macOS gets a German notepad. Pin it with `WIE_UI_LANGID=en-US` (or `LC_ALL`/`LANG`) — see the knob table. **Never assert on localized guest text in a test**: menu titles, accelerators and the status-bar Ln/Col string are all localized, so only command *ids* are locale-independent. |

## Regression matrix

```bash
cargo build -p wie-cli --release
./scripts/run-micro-suite.sh                 # mmap + jit (+ MT micros)
WIE_CPU=iced   ./scripts/run-micro-suite.sh
WIE_JIT_MEM=slow ./scripts/run-micro-suite.sh
WIE_JIT_MEM=pin  ./scripts/run-micro-suite.sh
```

## Profile snapshot

```bash
WIE_RUNTIME_PROFILE=1 ./target/release/wie run micro-exes/out/long_loop.exe
# expect ~100% CPU on pure loops; mem_backend=mmap; mem_path helpers=… resolve: sticky= multi= pin= walk= …
```

With `WIE_JIT_OPCODE_HISTO=1` the profile block also ends with the sampled
iced-residue opcode histogram (top 60 mnemonics), a
`[wie] jit_lower_refusals: unsupported=… form=… verifier=…` split, and, when
anything was recorded, the `[wie] jit_bg_ledger:` promotion-outcome line.

The histogram's buckets have **two producers** and they are not comparable: iced
residue is sampled 1/64, while a JIT refusal is counted once per rejected block
and is not sampled (a rejected block is compiled at most once per VA, so 1/64
would hide it). For ranking *residue* prefer the exact interpreter counts from
`WIE_EXEC_TRACE=1`, which prints its own `iced-interp mnemonic counts` section
with no sampling and no refusals mixed in.

`jit_lower_refusals` splits the refusals by *why*, which the mnemonic-keyed
histogram cannot: `unsupported` is "the JIT does not implement this
instruction", `form` is "it does, but not this operand shape", and `verifier` is
a Cranelift/IR failure. Both counters cover the **admission gate** (a block that
starts at an instruction the operation-class table refuses) as well as the
lowering itself, because the gate refuses most real residue and used to report
nothing. A guest whose `form` count is high is a lowering gap; a high
`unsupported` count is by design (x87, `cpuid`, locked RMW). The per-instruction
detail — rip, `kind`, `site=gate|lower`, and the operand-shape name — is a debug
line: `RUST_LOG=error,wie_cpu::jit::lower::err=debug`. Both are part of
the report itself — they print on SIGINT (`kill -INT`) exactly like the rest,
no `RUST_LOG` needed. Capture long-running targets only: micro-exes exit in
milliseconds and the SIGINT path never arms.

Every profile run also carries `[wie] jit_code_cache: restored=… refused=…
unpersistable=… hit_rate=…%` — the `WIE_JIT_CODE_CACHE` counters. It is
printed **unconditionally**, zeros included: with the knob off every counter is
genuinely 0, so `restored=0 refused=0 … hit_rate=0%` means "measured, the cache
did nothing", which a line that only existed when the knob was on could not
tell you apart from "this build does not measure it". `hit_rate` is
`restored / (restored + refused)` — a block with no blob at all is an absent
cache, not a failed restore — so read `restored / compiles` off the same report
for the share of block compiles avoided. The exit-time summary below prints the
refusal breakdown by reason and bytes replayed, and does not run for every
guest; this line is the always-there version.

```bash
WIE_JIT_OPCODE_HISTO=1 WIE_RUNTIME_PROFILE=1 ./target/release/wie run real_exes/7za.exe -- b &
sleep 15 && kill -INT %1   # histogram lands at the end of the profile dump
```

### Reading `insn_coverage`

`insn_coverage: total=… jit=… iced=… basis=dynamic_retired` is a **dynamic
retired-instruction** count, not the block-entry ratio it used to be: a compiled
block charges one count per self-loop trip, and guest worker-thread engines are
merged in. `long_loop` legitimately reports ~1.1e9; `cpp_threads`' `iced`
matches the exact `WIE_EXEC_TRACE` interpreter count to the instruction. Use it
to rank ISA families and to compare runs.

The one known undercount is a REP string helper (1 instruction instead of `rcx`
iterations), so treat a `rep movs*`-dominated row as a lower bound.
`insn_per_entry` is the smell detector: **high** = a hot self-loop (one entry
retiring a lot), **low** = call/edge-bound code. When a number looks wrong,
cross-check against the exact per-instruction counter rather than reasoning
about blocks:

```bash
WIE_RUNTIME_PROFILE=1 WIE_EXEC_TRACE=1 ./target/release/wie run micro-exes/out/cpp_threads.exe 2>&1 \
  | grep -E 'insn_coverage:|iced-interp mnemonic counts'
# insn_coverage: … iced=187 …
# --- iced-interp mnemonic counts (total=187) ---   ← must match
```

## The inner loop: test what you touched

`./scripts/check.sh` is the pre-PR gate and it is meant to be slow. For the edit
loop, name the package and the module you touched: `crates/<dir>` maps to its
manifest `name`, and the module path `::`-joined is the `-E 'test(...)'`
expression.

```bash
cargo check -p <crate> --all-targets                  # compile only: the refactor loop
cargo nextest run -p <crate> -E 'test(<module>)'      # touched module only
cargo nextest run -p <crate> --release -E 'test(<module>)'  # codegen changes
./scripts/check.sh                                    # before pushing
```

Measured on a warm target dir, which is why the defaults are what they are:

| command | wall | note |
|---|---|---|
| `cargo check -p wie-cpu --all-targets` | ~1.4 s | compile feedback without linking a test binary |
| `nextest -p wie-cpu` (544 tests) | ~4.3 s | filtering saves nothing here — the suite is already cheap |
| `nextest -p wie-cpu --release` | +30-60 s | rebuilds everything; only for codegen-sensitive changes |
| `nextest -p wie-runtime` (whole package) | ~120 s | builds 52 GUI **and** 45 micro test binaries, each linked against the full runtime |
| `nextest -p wie-runtime --lib -E 'test(module)'` | ~20-30 s build, 0.03 s test | one lib binary instead of 97 |

The lesson is in the last two rows: the cost is **linking test binaries**, not
running tests, so the target selector matters more than the filter. Read the test
count before trusting a green filtered run — nextest exits 4 today when nothing
matches, but a `--no-tests=pass` config would silently green a wrong filter.

### What a commit has to prove

Proportional to the diff, and no more:

| change | before committing |
|---|---|
| a locale string, a doc, a comment | nothing; `cargo check` if a type is involved |
| one function in one module | `cargo check -p <crate> --all-targets` + the test that names that behaviour (one `-E 'test(...)'` expression) |
| a lowering/encoder/emitter arm | the above, plus a dual-engine parity case, plus `--release` if codegen shape changed |
| a shared interface, or anything about to be pushed | `./scripts/check.sh` once |

The whole-package suites (`nextest -p wie-cpu`, `-p wie-runtime`) are *push-time*
gates, not edit-time ones: re-running 547 CPU tests or 196 runtime tests after a
one-line fix buys nothing the touched-behaviour test did not already answer, and a
120 s `wie-runtime` run per edit is how a lane stops making edits. If a change could
plausibly break a neighbour, say which neighbour and run *that* test — the point is
to name the risk, not to blanket-re-run everything.

## Benchmarks & regression gate

Criterion suites live in `crates/wie-cpu/benches/jit_hot_paths.rs`
(`exec/*`, `compile/*`, `mem/*`). Run them with:

```bash
cargo bench -p wie-cpu                      # writes target/criterion/
```

Baselines are per-machine (stored under `target/criterion/`, never committed).
Criterion keeps the previous run's estimates itself, so the comparison is
`cargo bench` now vs `cargo bench` on a known-good tree — there is no committed
reference to diff against, and comparing criterion medians is a manual step.
`.github/workflows/bench.yml` runs the same command on demand
(`workflow_dispatch`, no schedule) and uploads `target/criterion` as an
artifact.

**Whole-program timing is gated** by the `perf` step of `scripts/check.sh`:

```bash
./scripts/check.sh --only perf          # long_loop budget, best-of-5, median decides
```

Budget **0.55 s** median over 5 runs of `./scripts/run-micro-suite.sh exe
long_loop` (release JIT, default `WIE_JIT_OPT=none`). The figure is heavily
load-dependent: measured **0.25/0.26/0.30 s** (min/median/max, n=5) on an idle
host, **0.43/0.47/0.50 s** at load average ~3.4, and 0.7–0.9 s when busy. Treat
0.55 s as a ceiling that catches a real regression, not as a target — one reading
tells you about the host as much as about the JIT. This replaces the deleted
`bench-gate.sh`, which enforced a >10 % criterion regression but nothing gated
whole-program wall time.

Two things make it noisier than it looks, both of which have produced a false
reading during development:

- **Host load dominates.** On a loaded machine the same binary reads ~0.7–0.9 s
  and the budget fails for a reason unrelated to the JIT. The median of five
  damps this but does not remove it; re-measure idle before believing a failure.
- **Measure through the suite, not the raw exe.** `./target/release/wie run
  micro-exes/out/long_loop.exe` also stages the exe into the bottle and reads
  higher than the guest alone.

Not wired into CI on purpose: a timing gate is meaningless on a shared runner.

**Real guests are measured by `scripts/real-guest-perf.sh`**, not by `long_loop`:
`long_loop` is a compute micro and says nothing about file I/O, compilation or
allocation. The harness owns a deterministic corpus (`--make-corpus`, verified by
CRC on every run), writes every archive under `--corpus` so it is deleted from a
host directory (a `C:`-relative archive cannot be deleted — guest `C:` is the
bottle — and the next `7za a` silently becomes an *update*, halving the work),
interleaves reps across arms, warms the per-arm code-cache ledger, and prints
per-class ratios from the median of per-rep pairs:

```bash
./scripts/real-guest-perf.sh --make-corpus /tmp/wie-perf-corpus
./scripts/real-guest-perf.sh                    # mx1s, mx9s, h × def/chain0/opt_speed
./scripts/real-guest-perf.sh --classes mx9 --reps 2     # ~1 min per run, opt-in
```

It follows the `perf` step's load convention (`WIE_PERF_MAX_LOAD`, default 2.0):
above it a rep is skipped and says so, and a sweep with nothing measurable exits
non-zero rather than reporting the host. Absolute times are printed as a spread
and are **not** results; the ratios are. Calibration is a guest-instruction count
per class (load-independent), which is also the number the archive hazard moves.

## Environment knobs (full table)

The README keeps the shortlist; the complete set lives here.

**This table is self-checking.** `crates/wie-runtime/tests/runbook_knobs.rs`
scans every crate for `WIE_*` names that appear as the argument of an
environment read or write, parses the first column of the two tables below, and
asserts the two sets are equal (modulo `RUST_LOG`). Adding a knob therefore
means touching code **and** this table, and the test fails if you forget either
half. Because the extraction only matches read call sites, a doc-comment that
merely *mentions* a dead knob does not keep its row alive.

> **Wave3 defaults (final gate):** padded surface pool + wgpu scratch, latest-wins coalescing/throttling (`drain_pending_publishes` + `retry_delay`), pre-reserve (Q4/C) and size-class TLS are **default on** — steady zero-alloc with no env required. CompactString and the D3D9 in-place pooled target are likewise unconditional now: neither ever shipped an env gate, so `WIE_COMPACT_STRING` / `WIE_D3D9_INPLACE` never existed as knobs and are not listed below. The JIT direct register hand-off (Q8/C) is **still unbuilt** despite the "default on" wording in ADR-0002 (implementation status note added 2026-09-02 — zero call sites; see `docs/implementation-plan.md` Wave 3), so there is no knob for it and none is listed below. The 64 px pitch padding ADR-0001 introduced is **retired** (surfaces are pitched at the logical width) — `write_texture` needs no `bytes_per_row` alignment, so the padding only forced per-row copies; `WIE_SURFACE_PAD` is gone with it.
>
> **Removed knobs — do not go looking for these.** Seven names appear in older
> notes and older checkouts but no code reads them any more. Each is listed here
> rather than as a table row, because a row would read as a working switch:
>
> - `WIE_JIT_DIRECT_REGS` — removed 2026-09-25; the direct register hand-off was never implemented.
> - `WIE_JIT_TAILCHAIN` — removed 2026-09-25; Cranelift 0.133 rejects tail-call hops under every ABI convention these blocks use, so the shipped chain hop is the nested-call + `MAX_CHAIN_DEPTH` guard shape (ADR-0002 status note, `bcf3880`).
> - `WIE_JIT_VERIFY` — never implemented; use `WIE_JIT_VERIFIER` above.
> - `WIE_HOST_SLEEP` — **deprecated and no longer parsed**; `Sleep(n>0)` parking is controlled entirely by `WIE_IDLE=park` (see `crates/wie-winapi/src/idle.rs`).
> - `WIE_JIT_HOTNESS_THRESHOLD` — **deleted**; its value was never read. `select_hot_threshold` used it only as an `== 0` switch, and that regime is now a `forced_eager` boolean in the signature (`cfg!(test)`). Promotion is always work-weighted: use `WIE_JIT_TARGET_WORK`.
> - `WIE_JIT_EAGER_BLOCK_INSNS` — **deleted** with the eager-by-size rule and its unit test. It defaulted to 0 (off) because the arithmetic never worked: a one-shot 96-insn block costs ~9 µs interpreted against ~1 ms compiled, so paying to compile it is a ~100× loss when it never revisits.
> - `WIE_IDLE_PARK_MS` — **removed 2026-11**: no code reads it any more. Its last consumer (`apply_message_park`) went with the idle rework in `8da12a5`, leaving the accessor with zero callers; persistent/GUI idle parks are event-driven, so there was no quantum left to configure.

| Variable | Effect |
| --- | --- |
| `WIE_CPU=vm` \| `jit` \| `iced` | CPU backend (default **vm** on Apple silicon, else `jit`; `vm` needs the hypervisor entitlement) |
| `WIE_ROOT` / `--root` | Bottle root override for guest `C:\` (default: `~/Library/Application Support/WIE/bottle`) |
| `WIE_DRIVE_D` / `--drive-d` | Host directory mounted as guest `D:\` (`auto` = host cwd) |
| `WIE_GUEST_DLLS=<dir>` | Seed a bottle's `System32` from the DLLs in `<dir>` instead of the guest DLL cache (`~/Library/Caches/WIE/guest-dlls/<release>`); also turns off the first-run download. The test gates point it at `guest-dlls/wine` |
| `WIE_GUEST_DLLS_URL=<base>` | Download guest DLLs from `<base>/<name>.dll` instead of the pinned GitHub release (a mirror or a local server); the pinned sha256 still applies |
| `WIE_DLL_OVERRIDES="name=policy;..."` | Hybrid DLL boundary overrides (Wine syntax: `native`/`n`, `builtin`/`b`, `native,builtin`/`n,b`, `builtin,native`/`b,n`, `*` wildcard) |
| `WIE_GUEST_ENV="NAME=VALUE;..."` | Inject environment variable pairs into the guest process |
| `WIE_UI_LANGID` | Pin the guest Windows UI language (e.g. `0x409`, `en-US`, `fr`) |
| `WIE_D3D9_SCALE=2\|4\|8` | D3D9 render resolution divisor (upscaled on `Present`) |
| `WIE_D3D9=cpu` \| `gpu` | D3D9 frame path (default **cpu**). `cpu` is the software rasterizer: `Clear`/`Draw*` write the host 0RGB backbuffer and `Present` blits it into the window surface. `gpu` runs the frame on the process-wide wgpu device: the colour `Clear` is a render pass into an offscreen `Bgra8Unorm` render target, `DrawPrimitive[Indexed]Primitive[UP]` rasterizes triangle lists/strips/fans there with the fixed-function state the CPU renderer honours (blend, alpha test, z test/write, scissor, fog, stage-0 color/alpha ops, address modes and filters — the shaders are generated per state combination), and `Present` publishes that texture, which the wgpu presenter blits straight to the drawable (no upload, no CPU readback). A bound vertex/pixel shader runs on the GPU too: `Create*Shader` translates its bytecode to WGSL once, and the device only assembles modules from that translation. A draw the GPU path does not model — points/lines, an offscreen `SetRenderTarget`, a shader the translator rejects, a depth surface that is not backbuffer-sized — reads the target back into the CPU backbuffer and moves the **whole device** to the CPU renderer with one `WARN` (`D3D9: this device falls back to the CPU renderer`), never a silently wrong frame. Logged as `D3D9: WIE_D3D9=gpu …` under `RUST_LOG=wiegui=info`; the capture stream (`WIE_CAPTURE_STREAM`) is off in `gpu` mode because the guest renderer owns the published frame |
| `WIE_PRESENT_PACING_HZ` | Target frame rate cap for `Present` (e.g. `60`; unset = uncapped) |
| `WIE_PRESENT=auto` \| `layer` \| `wgpu` | Window presenter (default **auto**: per window). `layer` copies each guest frame into an IOSurface and sets it as a Core Animation layer's `contents`, so no `MTLDevice`, command queue or drawable pool exists (measured: 52 MB / 142 MB footprint for notepad / DOOM Retro, against 157 MB / 300 MB with `wgpu`); `wgpu` uploads the frame to a Metal texture and blits it to a drawable. Both scale with nearest-neighbour sampling. `auto` starts every window on `layer` and moves a window to `wgpu` when the guest makes it GPU-class (a D3D9 device or a current WGL context on that window) — logged as `present backend: layer` then `present backend: layer -> wgpu (GPU-class window)` under `RUST_LOG=wiegui=info`; a GDI window stays on `layer`. `layer` and `wgpu` pin every window, mark or no mark. `layer` falls back to `wgpu` with a `wiegui` warning if the IOSurface cannot be created |
| `WIE_PRINT_TO=<dir>` | Redirect GDI `EndDoc` printed pages to `<dir>/page-N.bmp` |
| `WIE_RUNTIME_PROFILE=1` | Runtime profile report to stderr on exit: `mem_backend`, wall/CPU%, host stops, `winapi_lock_wait:` when guest threads contend, JIT counters. While armed, **Ctrl+C** stops the session cleanly at the next quantum/API-stop boundary, dumps the report and exits 130; guest Ctrl+C delivery is suppressed while profiling |
| `RUST_LOG` | Tracing filter (CLI defaults to `warn`) |

> All internal JIT, VM, memory, and WinAPI performance switches and ablation flags were removed in favor of opinionated performant defaults (EL0 VM without software guards, 10 ms preemption slice, host arena reclaim, sticky JIT memory, block chaining, loop regions, bulk strings, capture stream, guest heap accelerator, and event-driven idle parking).
## Bottles

Named bottles live under `~/Library/Application Support/WIE/bottles/<name>/`
(each with a `drive_c/` — the guest `C:\` volume; the default single bottle
at `WIE/bottle` is unchanged). Manage them with:

    wie bottle create <name>                 # new empty bottle
    wie bottle list                          # existing bottles
    wie bottle info <name>                   # path, drive_c, size
    wie bottle path <name>                   # host root (for --root scripting)
    wie bottle delete <name> [--yes]         # remove a bottle
    wie bottle add <name> <host-path> [--target C:\Apps\Foo]   # copy file/folder in
    wie bottle run <name> C:\App\app.exe [args...]             # run inside the bottle

`bottle run` is `run --root <bottle>` with the exe resolved inside `drive_c`.

## Launching apps

Launch commands below use the debug build (`target/debug/wie`). `run` modes:
micro (default, until `ExitProcess`) | `--persistent` | `--console` | `--gui`
| `--screenshot`.

### Standalone executable — stages only the exe

```bash
target/debug/wie run /path/to/app.exe
```

Copies just the executable into the bottle — `{root}/drive_c/Program Files/{name}/{name}.exe`
(install-style; the source is untouched) — and starts the guest with that folder as its
current directory. Sibling files from the exe's host folder stay out.

### Full portable app folder

```bash
target/debug/wie run --app-dir /path/to/App app.exe -- relative-resource.dat
```

`--app-dir <HOST_DIR>` stages the whole folder: DLLs, plugins, data files and nested
subdirectories keep their relative paths under `C:\Program Files\{name}\`, and relative
guest args resolve against that staged folder. The run source must live inside the folder
(a miss is rejected up front). Micro / `--gui` / `--screenshot` only — `--console` /
`--persistent` reject it.

### Named bottle: create → stage → run

```bash
wie bottle create doomretro
wie bottle add doomretro /path/to/DoomRetro --target 'C:\Program Files\DoomRetro'
target/debug/wie run --bottle doomretro doomretro.exe -- C:\DOOM2.WAD
```

`bottle add` copies the host file/folder into the bottle's `drive_c` (`--target` defaults
to `C:\<basename>`). With `--bottle <name>` the exe argument may be a bare basename
(unique, case-insensitive match anywhere under `drive_c`), a `drive_c`-relative path, an
explicit guest `C:\…` path (mapped, must exist), or an existing host path (passed
through). No match is an error naming the searched exe and bottle; several basename
matches are an ambiguity error listing the candidates and suggesting a full `C:\…` path.

### GUI runs: named bottle vs explicit root

```bash
target/debug/wie run --gui --bottle doomretro doomretro.exe
target/debug/wie run --gui --root /path/to/bottle app.exe
```

`--bottle <name>` is the only root form `--console` / `--persistent` accept, and works for
every entry; `--root <PATH>` (env `WIE_ROOT`) is the explicit host-root form for the micro
/ `--gui` / `--screenshot` entries. The two are mutually exclusive. With `--gui`, every
absolute `C:` / `D:` guest argument is preflighted against the mapped volumes BEFORE the
guest thread starts — a missing file fails the launch with a clear error (naming the guest
path and its mapped host path) instead of a runtime open failure. No file dialog ever pops
for it (GetOpenFileName stays interactive); a `D:` arg with no `--drive-d` bridge is
unmappable and passes through.

### Flags

| Flag | Effect |
| --- | --- |
| `--` | Everything after it is guest argv, verbatim (`run app.exe -- -n 3 -m hi`). Micro and `--gui` accept it; `--console` / `--persistent` reject it |
| `--app-dir <dir>` | Stage a complete host folder instead of the exe-only default (above) |
| `--root <path>` | Explicit host root for guest `C:\` (env `WIE_ROOT`); micro / `--gui` / `--screenshot` only |
| `--bottle <name>` | Named bottle (guest `C:\` = `WIE/bottles/<name>/drive_c`); the only root form `--console` / `--persistent` accept; exe resolved inside `drive_c` (above) |
| `--persistent` | Message-driven loop that yields on idle instead of gating on `ExitProcess` — for message-loop guests (games, GUI apps); bounded by `--max-api` (default 5,000,000) |
| `--console` | Raw-mode interactive terminal for terminal games: per-key input (no Enter), terminal restored on exit; runs until the guest exits |

## Docs map

| Topic | Doc |
| ----- | --- |
| Guest fixtures (`micro-exes/out/`, `real_exes/`) and the "missing guest = failure" rule | [Testing](https://github.com/wie-project/wie/wiki/TESTING#prerequisites--the-guest-fixtures-must-exist) |
| Multithreading | [runtime](https://github.com/wie-project/wie/wiki/runtime) (threading model) |
| Live progress log | `.slim/deepwork/gui-implementation.md` (local, gitignored) |

## Non-goals of this sheet

- Wine-style identity `mmap(guest_va)` — **never** a remediation path.
- Rolling back to HashMap / hybrid storage — **removed** in the great cleanup.
- Full Windows wait / APC debugging — not modelled.
