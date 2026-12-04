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
| Hang on Wait / CS under MT | See [`docs/architecture/runtime.md`](architecture/runtime.md) (threading model); `ExitProcess` wakes waiters; check peer never signals |
| `CreateThread` fails | Unset `WIE_MT=0`; raise `WIE_MT_MAX_THREADS` (default 64) |
| Interlocked wrong | Expect host atomics via soft-translate; try `WIE_CPU=iced` |
| Guest hangs / livelocks in a spinlock (`pthread_spin_lock`, `CRITICAL_SECTION` spin, `Interlocked*` loop), or a lock word reads `0` ("held") with no holder | **No kill switch exists for this class of bug, and `WIE_CPU=iced` does not help.** Implicitly-locked instruction semantics (`XCHG`/`CMPXCHG` with a memory operand are locked on x86-64 *without* a `LOCK` prefix) are part of the instruction contract, not a disableable subsystem: both backends execute them and there is no knob that turns atomicity off, because non-atomic execution is simply wrong. Bisect by reading the lock word directly (`[word] == 0` while every thread is spinning ⇒ corrupt, not contended). Other likely causes to rule out first: a lost `SignalObject`/event (see the `Wait` row above), or a host `Interlocked*` handler bug in `wie-winapi` — those *are* kill-switchable. |
| `7za l <directory>` exits **2** with `Errors: 2` (and `0 files`) | Expected, and byte-identical to native 7-Zip: `l` on a *directory* tries to open every file in it as an archive, so a folder of non-archives yields one `ERROR: … Cannot open the file as archive` per file plus the error exit code. Measured side by side with `7zz l` 26.03 (same rows, `Errors: 2`, `rc=2`) on 2026-11-24. Not a VFS/dir-enumeration defect; `l` on an actual archive exits 0. |
| Every date in guest output is `2024-01-01`, or every row of a guest listing shows the *same* date | Expected for the fixed clock: the VFS reports `FIXED_SYSTEM_FILETIME` (2024-01-01T00:00:00Z) for every file, and the guest zone is UTC (`GetTimeZoneInformation` → `Bias = 0`), so guest-local dates equal UTC. `WIE_FIXED_CLOCK=1` freezes the wall clock the same way. A *per-row identical* date that is **not** 2024-01-01 was a real bug until 2026-11-24: `FileTimeToSystemTime` ignored its input and wrote a constant `2026-07-09 12:00:00`, so `7za l <archive>` printed that on every row while the stored timestamps were correct. |
| Tests fail with `missing guest fixture: …/micro-exes/out/*.exe` | Not an emulator bug — the untracked fixture is absent. `make -C micro-exes` (needs `brew install mingw-w64`) |
| Tests fail with `missing real guest fixture: …/real_exes/notepad.exe` | Not an emulator bug — the untracked RNotepad build is absent. `./scripts/fetch.sh notepad` (`--list` for 7za / 2048 / doomretro / freedoom) |
| `./scripts/run-micro-suite.sh` goes quiet and never exits, stuck right after `--- run console_hello.exe ---` | It is blocked on inherited **stdin**, not on the guest: the console fixture reads input. Backgrounding or piping the suite (from an agent, a CI job, `nohup`) needs `</dev/null`. Run it in the foreground, or as `./scripts/run-micro-suite.sh all </dev/null` |
| A test "passes" suspiciously fast (<0.1 s) in `micro_gui_window` | Vacuous-pass smell. It means the guest fixture was missing and the test returned early. Both fixture trees are gitignored; see [docs/TESTING.md](TESTING.md#prerequisites--the-guest-fixtures-must-exist) |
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
| `WIE_CPU=jit` \| `iced` \| `vm` | CPU backend (default **vm** on Apple silicon, else jit); `vm` needs the hypervisor entitlement |
| `WIE_MPROTECT=0` | Disable optional host `mprotect` dual-protection (SPC remains on) |
| `WIE_JIT_DEAD_FLAGS=0` | JIT: stop dropping flag writers that a later instruction in the same block overwrites before anything reads them (the dead-flag elimination), and stop the loop-region flag liveness (a region then carries all six flags on every edge); every writer then materialises its flags as before. Bisect switch for a flags-related miscompile |
| `WIE_HOST_RECLAIM=0` | VM backend: stop the 1 s pass that drops host mappings of guest arenas (footprint -75 MB on DOOM Retro; guest data is untouched) |
| `WIE_JIT_MEM=sticky` \| `pin` \| `slow` | JIT mem lower (default **sticky** = direct-mapped refill-table IR + stack pin; the mode name is historical — the inline structure has not been a 2-way sticky cascade since the refill table landed; `pin` adds top-2 data-pin IR ahead of the helper — measured **22–25 % slower** on `7za h`/`x`, 6/6 pairs, so it is opt-in; `slow` = helper-only oracle). Bisect a suspected memory-lowering miscompile with `slow` |
| `WIE_JIT_MEM_TRACE=1` | Dump helper mem-path histogram on finalize |
| `WIE_JIT_OPCODE_HISTO=1` | Sample an opcode histogram over the iced residue (top 60 mnemonics), appended to the `WIE_RUNTIME_PROFILE` report. Set it together with `WIE_RUNTIME_PROFILE` and SIGINT a long-running target to see which instructions keep escaping the JIT. Capture long-running targets only — micro-exes exit in milliseconds and the SIGINT path never arms |
| `WIE_JIT_DUMP_IR=<path>` | Append the **CLIF** of compiled blocks to `path`, one `; block <n> rip=0x… insns=…` header per block followed by `func.display()`. Samples every **50th** compile, capped at **2000** blocks, so the dump covers the whole run instead of its prologue. Off by default. Use it when the question is *what shape does the emitter produce* — with `WIE_JIT_OPT=none` the emitter is the optimiser, so a redundant `band`/`uextend` in CLIF is a real host instruction, and counting ops in the dump is the only direct answer. Concurrent compiles append one `write` per block, so records never interleave |
| `WIE_JIT_DUMP_IR_STRIDE=<n>` | Dump one compile in `n` instead of the default 50. `1` dumps every block, which is the only way to reach a block whose compiled index you cannot predict — but combined with the 2000-block cap it fills up on startup code |
| `WIE_JIT_DUMP_IR_RIP=<hex>[-<hex>]` | Dump only blocks whose guest start is in this range, at every compile, ignoring both the stride and the cap. Use this once a sampler has named the block you care about: DOOM Retro's palette scan is compile 3,000+ of the run, so no stride reaches it |
| `WIE_JIT_MAP=<path>` | Append `<host_addr> <guest_start> <insns> <tier>` for every compiled block. Sort by address and each block owns `[addr, next_addr)`, which is what makes an OS sampler usable on this process: `sample <pid>` reports JIT'd code as `<unknown binary>`, and cranelift's symbol registry is invisible to it. Costs nothing at run time (one `write` per compile), unlike a counter in emitted code, so it does not perturb what it measures |
| `WIE_JIT_SUPER=0` | **Ablation switch** for the block-wide stack super path, which is on for **self-loops only**. The path proves the whole stack range once on entry and turns each access into a bare host load/store; a block that *assigns* the base is refused (assigning it makes it a data pointer, not a stack base), as is any block with an index register, a non-stack memory operand, a string op or a fast call. There is no `=all`: it measured 1.008 / 0.971 / 0.992 / 1.061 across mx9 / mx1 / `x` / `h` (interleaved pairs, 2026-11-25) — noise — because it emits two paths *inside* one block and so cannot change how often a block is entered, which is the only thing a memory path could win on. It is deleted, not merely defaulted off, because it also used to segfault on `7za h`. Nothing validates the value, so a stale `=all` in an old script is accepted and ignored — it silently measures the self-loop default |
| `WIE_JIT_CHAIN=0` | Disable FuncRef chaining / chain table / edge IC |
| `WIE_JIT_REGION=0` | **Default on since 2026-11-27**; `0` restores one function per basic block (measurements: `docs/architecture/rosetta-speed-plan.md`). The text below describes the region path: compiles a hot RIP that is a **loop header** as **one Cranelift function for the whole loop region** — entry loads the guest file once, each region block is a CLIF block with guest GPRs as SSA values, the back edge is a native `jump`, and each exit writes the file back once and leaves through the ordinary chain edge — instead of one function per basic block chained by hops. **Earlier history, when it was off:** the loop it was built for (DOOM Retro's 2-block, 36-instruction inner loop at `0x140066570`) is pinned by an emission test — 69 CLIF blocks / 1562 CLIF ops, one function, native back edge — but **no frames or duration arm was completed** on the host that built it, so "one loop, not a corpus" understates it: the number that would justify a default does not exist yet; the exit writeback is deliberately the conservative whole-file set (`WIE_JIT_REGION` runs a region's exits as "store all 16 GPRs + RFLAGS"), so a corpus might want it tightened before it becomes everyone's default; and a region is one compilation unit for up to 8 blocks, so its compile cost is paid against a visit threshold calibrated for a single block. Anything that can silently miscompile rather than slow down stays behind a knob — the rule `WIE_JIT_CODE_CACHE` follows — and this is the opposite of how `WIE_JIT_MEM`'s default was justified, which had 6/6 paired runs behind it. A region **also** changes the code-cache key: it is folded into the emitter fingerprint, so `=1` and `=0` use separate `.code` files rather than one file with two meanings per key. Bisect a suspected region miscompile by unsetting it; `WIE_JIT_DUMP_IR_RIP=0x…` shows the region as one function (`; region <n> rip=… insns=…`) with the back edge as `jump`. **Where a region comes from** matters when reading a log: three hooks can form one — a hot RIP promoted inline, an urgent background promotion, and (added 2026-11-25) the **latch** of a loop compiling, which folds the loop at a header that may already have been compiled as a plain block. The third exists because boot mode compiles the *first sighting* of every block and installs it `Ready`, and nothing re-compiles a `Ready` entry, so a loop entered during the first 5 M instructions used to stay one block per hop for the rest of the process. Measured with the same build, fold off vs on, on `micro-exes/out/cpp_dtor.exe`: 0 regions vs 2, and the two RIPs that fold off compiles as blocks (`0x1400101e0`, `0x140010500`) are the two the fold turns into regions (2 blocks / 6 insns each, `live_in=2`, 2 exits, 1 back edge). DOOM Retro with `--iwad freedoom2.wad` reaches its real inner loop and forms a region there too — `start=0x140066570 blocks=2 insns=36 live_in=7 exits=2 back_edges=1`, i.e. the same loop the emission test pins. `RUST_LOG=wie_cpu::jit=debug` reports each fold (`jit loop region folded from its latch`) next to the region's own `jit compiled loop region` line, which also carries the region's `tier`, its block starts and its live-ins. **Self-loops have their own knob and it is off**: `WIE_JIT_REGION=1` does **not** arm one-block regions; `WIE_JIT_REGION_SELF_LOOP=1` does. The reason is measured, not precautionary — see that knob's row. A self-loop comes from its own formation (`form_self_loop_region`, one block, no exploration), not from the SCC fold, and that distinction is not cosmetic: a self-loop **nested inside a larger loop** — which the blit is — has a cycle in its strongly connected component that does not pass through the entry, so the SCC fold refuses it `Irreducible { at: … }` and the blit stayed on the block path. The one-block form takes it: `0x1800d8fb0` is 8 guest instructions, `live_in=[RAX RDX R8 R9 R10]`, one exit (`0x1800d8fca`, the `jne`'s fall-through), one back edge `(0,0)`. The two forms are tried SCC-first (`region_emit::form_region`), because a block that branches to itself can also sit on a *bigger* foldable cycle and a region must not shrink. That is only sound to fold because the region compiles at the **tier the block would have had** — `JitShared::decide_tier`, i.e. `speed` for a self-loop when `WIE_JIT_TIER` is armed — so a region never replaces a measured `speed` block with an unmeasured base one; a multi-block loop's region is not a self-loop and stays at base, and it is **not** gated by `WIE_JIT_REGION_SELF_LOOP` (multi-block regions are neutral-to-faster: `chain_hops` 56.8 → 39.1 ms and 65 307 dispatcher entries → 1) |
| `WIE_JIT_REGION_SELF_LOOP=1` | Allow region formation to fold a **one-block self-loop** (a block whose own terminator returns to its entry) as a region: one CLIF block, one native back edge, the block's remaining successor slots as exits. Only consulted when `WIE_JIT_REGION=1`; multi-block folds are unaffected either way. The shape is reachable and the emitted region is correct: `0x140001040`'s region is `blocks=1 insns=11 live_in=1 ([RSP]) tier=Speed`, and the IR header is the whole proof of the shape change — `; region 1 rip=0x140001040 insns=11` with the knob on against `; block 1 rip=0x140001040 insns=11` with it off. With `WIE_JIT_REGION=1` and this knob off the pipeline logs `not a region … reason=SelfLoopGatedOff { at: 0x140001040 }`, because the gate is applied to the **shape** (`blocks == 1`), not to the formation that produced it. **Default off, and the reason is the hot block, not a ratio.** On `long_loop` the arms are **neutral within noise** — `cargo build --release` of this tree, four interleaved reps, `emu_ms` 341.42 / 318.52 / 313.81 / 360.06 (median ~330) with regions off against 372.34 / 350.20 / 297.24 / 296.93 (median ~323) with `WIE_JIT_REGION=1 WIE_JIT_REGION_SELF_LOOP=1`, i.e. the armed arm is a hair *faster* on the median — while retiring identical guest work (`insns=1100000012`, exit 0) and never leaving the frame (`hops=0`, `block_entries=1`, `cache_hits=1` in every arm, so the native back edge *is* taken and this is not a dispatch-per-iteration effect). What keeps it off is **DOOM Retro's scaled blit `0x1800d8fb0`**: a self-loop, 54.1 % of guest time, and **171 host instructions per iteration as a region against 156 as a block** (`docs/architecture/region-regalloc.md`). The entry hoist a region buys is one the block prologue already does, and the four predicates plus four descriptor re-loads per access come from `mem.rs`, not from this path — so nothing there is free. What is left was a per-iteration tax the one-block shape could not amortise: each region block re-derived its flag state (`decompose_packed`, 18 CLIF ops) and re-packed the carrier (`flush_pending`, ~14) at the block boundary, where the block path defers that pack to an edge it rarely reaches. **That tax is paid off as of `b916b4a`** — the six flag fields now cross an internal edge as block parameters, the pack survives only on edges into exit blocks and on the cold invalidation bailout, and the one decode left is one `decompose_packed` in the prologue. Per block, same build, measured from the emitter's own CLIF: `0x140001040`'s loop body **43 → 18 ops (−25 per iteration)**; DOOM `0x140066570`'s two iteration blocks **40 → 15 and 249 → 224 (−50 per iteration)**. Static totals *rise* (1404 → 1451, 1619 → 1641) because the decode moved to per-*entry* — which is why the emitter records per-block counts and not just a total. The blit `0x1800d8fb0` itself was **not** reachable in the bounded runs that measured the rest (131 regions, none in `0x1800_0000`), so its 171 → ~150-156 is still a prediction, not a measurement. **Two earlier ratios are superseded, not deleted** — each was true of the build that produced it, and each is paired with what changed it: **6.3x** (`emu_ms` 205/210/214 vs 1318/1319/1320 at `8febf9b`) before `4991913` hoisted the memory-probe span, which made *both* arms cheaper and left **4.5x** (`emu_ms` 936.6 / 941.5 / 952.8 / 944.6 on the tree at `4991913` against 161.8 / 208.9 / 206.8 / 130.5 with regions off), before `c0e6934` stopped the entry decoding a RFLAGS word that no hot instruction reads. `0x140001040` has `live_in=[RSP]` and reads no flag, so that commit removes exactly the `decompose_packed`/`flush_pending` pair the 4.5x was attributed to — consistent with the ratio closing, not proof that it was the only term. The ratio is also **load-sensitive**, and that matters more than either number: the same three arms on a host at load average 11-12 with a game holding 131 % of a core give ~5.7x, and `WIE_JIT_SSA_FLAGS=0` removes only ~15 % of the armed arm there (2155/2468 → 1822/2278 ms) rather than the 32 % it removed on the pre-hoist build (1302 → 884 ms). Under contention the excess therefore looks memory-bound — spill traffic for the 17-wide `STATE_PARAMS` carried across the back edge (hypothesis, not measured) — rather than flag-ALU. Measure this on an idle host or not at all. The flag half of that condition is now met (`b916b4a`, above); narrowing `STATE_PARAMS` to `live_in() ∪ written` is still open, so the arm is worth re-measuring but is still not a shipping default. **Correctness datum, 2026-11-25, and it is a refutation rather than a strike against this knob.** A single `./scripts/run-micro-suite.sh all` run with this knob armed failed `mt_contention.exe` with `exit=17 expected=0` while the off and `WIE_JIT_REGION=1` arms passed in the same sweep, which reads as "the self-loop fold breaks a two-thread pingpong handshake". It does not, and one suite run cannot show it either way: `mt_contention 4 64 ff` fails about **one run in three with every knob off** — 8/40 with regions off, 7/23 with this knob armed, 3/13 with `WIE_JIT_REGION=1` alone — and the same suite failed on its **third** consecutive off-arm run. A second sweep that reversed the pattern (off failing, the armed arms passing) is what settled it. Discriminators, all on the release build at load 3-5: **`WIE_CPU=iced` never fails (0/10)**, so it is the JIT path and not the guest or the WinAPI layer; it needs **≥4 guest threads** (1/2/3 threads: 0/20, 0/20, 0/15); it follows the **phase mask**, not the knob (pingpong alone 0/10, `private|page_excl` 0/20, `va_churn` alone 1/20 *on that build* — 10/20 on the clean `4b72ae7` worktree below — full 2/10); and it survives every memory and dispatch shape — `WIE_JIT_MEM=slow` 3/10, `=pin` 1/10, `WIE_JIT_CHAIN=0` 4/20. The failure is a **spurious invalid-memory verdict**: a worker thread is failed by `wiegui: worker thread invalid guest memory`, and the recorded accesses are to pages the guest holds mapped — image `.data`/`.bss` (`addr=0x140002004` `g_iters`, `0x140004328` `g_inc`, `0x140004128` `g_barrier_gate`, `0x1400041c8` `g_churn_fail[18]`) and the **top of each thread's stack**, 2 MiB apart (`0x222f_ff68`…`0x228f_ff68`, `0x224f_ffa0`, `0x224f_ffd8`); in a 27-record sweep not one recorded address was inside a churn buffer. Annotated against the exe's own disassembly, **26 of 27 records are a real access by the instruction at the named rip** — `call`/`ret` carry implicit stack accesses, so `callq *%r12` (`ff d4`) faulting at the top of a stack is its return-address push and `retq` at `0x140001194` faulting at `0x224fffd8` is its pop, neither of which is a mismatch. The one record that cannot be explained that way is `rip=0x14000139e` (`83 c7 01`, `addl $0x1,%edi`, register-only) with `addr=0x1 size=1`. Once a worker is killed, the guest's own handshake counts disagree and the run exits 17, which is the *symptom* `mt_contention` reports — the verdict and the exit code are one event and not two: across 60 full-mask reps the exit codes were 13, 14 and 17 (whichever phase check the worker was inside when it died) and **all 17 failures carried the verdict line, none failed without it**. Owner is the memory layer, not this file's neighbours, and the shape has a name in that lane: the "third category" — a live page reported `unmapped` while a **peer** thread frees a *different* region (`docs/architecture/cpu-and-memory.md`), which `mt_contention`'s `va_churn` phase manufactures continuously. Two signals agree it is not a per-thread cache in the emitter: `WIE_JIT_MEM=slow` fails too, so the verdict comes from the helper path and not only the inline `refill`/`sticky` tables, and `run_compiled` already refreshes `pins` + `refill` on every `mem_gen` change while `invalidate_tlb()` runs only on the thread that did the `VirtualAlloc`/`VirtualFree`. The sibling test `jit::lower::mem_fault_race_tests::a_peer_free_of_another_region_never_makes_a_stable_page_unmapped` is that lane's harness for this exact case; until it and the reader path it exercises are green, a JIT run that uses `va_churn` can fail this way in any arm. Reproduce, budgeted: `timeout -k 2 -s INT 20 wie run micro-exes/out/mt_contention.exe 4 64 40 </dev/null`, twenty times — `va_churn` **alone** is the sharp shape, **10/20** failures against **5/20** for the full `ff` mask, because the seven phases that never fail dilute it; it holds at 8/12 under `WIE_JIT_MEM=slow`, 7/12 under `WIE_JIT_CHAIN=0` and 8/12 with every region knob at its default, so no emitter knob arm is immune. `4 64 ff` for the suite-level shape, and `2 64 ff` / `3 64 ff` as the controls that do not fail (0/20 each — it needs ≥4 guest threads). All of those counts are from a clean worktree at `4b72ae7`. Turn it on to re-measure, not to ship. |
| `WIE_HOIST_DUMP=<dir>` | **Test-only diagnostic, no emulator effect.** `lower/mem_hoist_tests.rs` emits each memory-probe shape — today's stack-pin chain, the hoisted pin span, today's pin-then-refill path, the hoisted slot span — into a scratch Cranelift function at `opt_level=none`, and with this variable set writes each one's CLIF and its AArch64 disassembly into `<dir>`. That dump is where the figures the assertions are built on came from: 13 executed instructions per access today against 8 for the hoisted pin span, and the laid-out bounds of 31/61/56/99 words per shape. Only `cfg(test)` code reads it |
| `WIE_HOST_EXPORTS=0` (alias `WIE_SDL2_NATIVE=0`) | Serve **no** guest-DLL export from host code: every export SDL2 asks for falls through to the guest's own implementation, exactly as before that path existed. This is the ablation arm for the SDL2 host exports (`SDL_LowerBlit`/`SDL_UpperBlit`, `SDL_FillRect(s)`, `SDL_LockSurface`/`SDL_UnlockSurface`), and the profile says which arm ran (`sdl2_host_export: disabled (WIE_HOST_EXPORTS=0); SDL2 ran entirely as guest code`). It is the only way to A/B the native blit against the guest's, so a pixel or timing comparison that does not name this variable is not a comparison. The counters it suppresses are the ones that answer "did the interception fire" — `SDL_LowerBlit` calls/declined, the decline-reason tally (`map_stale`, `palette_stale`, `scaled`, …), and the count of colour tables rebuilt in place |
| `WIE_STRING_BULK=0` | Disable host-span bulk REP MOVS/STOS |
| `WIE_STRING_INLINE=0` | Disable inline 16–64 B REP Neon path |
| `WIE_JIT_SIMD=0` | Scalar XMM lowering (no CLIF SIMD / Neon) |
| `WIE_TLB_NEON=0` | Scalar 4-way TLB tag scan |
| `WIE_JIT_OPT=none\|speed_and_size\|speed` | Cranelift opt_level (default **none**). Cheap compile by default: 7-Zip is ~1.5x faster cold / ~1.7x warm; a pure-compute loop no longer pays for it, because `WIE_JIT_TIER` compiles self-loop blocks at `speed` per block (measured: `long_loop` 0.240/0.249 s with tier-up vs 0.323/0.335 s without). Set `speed` to force every block. Also part of the persistent cache key, so the two never share a ledger. |
| `WIE_JIT_TIER=0` | **Bisect switch for per-block tier-up** (default **on**). `0`/`false`/`off`/`no` builds one Cranelift module at the base `opt_level` and compiles every block there — the pre-2026-09-27 behaviour, verified against a pre-change binary (identical profile counters, wall inside noise). Use it to attribute any regression to tier-up. Note: with it off, the four `jit::tests::tier_tests` cases fail by design. |
| `WIE_JIT_TIER_BUDGET` | Cap on tier-up **decisions** per run (default **8**, clamped to 65,536; `0` = tier nothing). Charged at decision time, before the compile. Sized from measurement: a compute-bound guest needs 1 (`long_loop`) and repays 1.35x, while 7-Zip Extra has 18 self-loops and repays none (measured +19 ms `emu_ms` warm for 8 speculative tier compiles). Lower it to keep speculative `speed` compiles off a tool's start-up; raise it for multi-kernel compute guests. The `jit_tier: tier_compiles=… tier_rejects=… budget_left=…` line in `WIE_RUNTIME_PROFILE` reports the outcome. |
| `WIE_JIT_LOOP_HOTNESS` | Visits before a **known pure self-loop** compiles (default **8**; `0` in tests). One Cranelift pass beats paying the iced warmup, so loops tier sooner than general blocks; lowering it further thrashes short non-loop blocks on 7-Zip and costs wall clock |
| `WIE_JIT_TARGET_WORK` | Work-weighted promotion target (default **900**, clamped; keeps a 9-insn block at ≈100 visits). The only hotness accounting knob: promotion is always work-weighted, so a block of N instructions waits `clamp(target_work / N, 8, 10_000)` visits. That `1/N` shape is only correct if compile cost is flat in block size, which measurement says it is not — see `docs/architecture/compile-selection-policy.md`, which also records why the corrected shape is not shipped yet |
| `WIE_JIT_BG=0` | Disable the background compile worker (default **on** for real runs, **off** under `cfg(test)`, where every block is forced eager anyway and the inline path keeps the unit suite deterministic). With it off, compilation happens inline on the guest thread |
| `WIE_JIT_BG_TIMEOUT_US` | Max guest-wait for a background compile before falling back to inline (default **1000**). A single compile is ~50–500 µs, so this is ~20× headroom; the fallback only fires on queue backlog or a dead worker |
| `WIE_JIT_SSA_FLAGS=0` | Disable the extra Cranelift SSA construction flags. Off-by-default tuning surface; `0`/`false`/`off` disables |
| `WIE_EXEC_TRACE=1` | Iced-residue diagnostics: per-mnemonic interpreter counters, a first-sight log of every mnemonic kept out of the JIT, and the mem-path histogram. Works in **release** too — 7-Zip residual discovery should not require a debug build. Run `WIE_EXEC_TRACE=1 <exe>` to see what stays in the interpreter, and cross-check `insn_coverage` against the counters |
| `WIE_DEGRADE=1` | **Skip** an unimplemented mnemonic instead of stopping: registers and memory are left unchanged, so guest results can be silently wrong. Default **off** (the run stops, naming the instruction and address). Use only to see which further opcodes a guest needs |
| `WIE_JIT_WORKERS` | Background compile worker count (default ≈ `available_parallelism()/2`, clamped `[1, 4]`). More workers cut boot-time compile latency on multicore hosts; workers compete with guest threads for cores while active. |
| `WIE_JIT_VERIFIER=0\|1` | **Switch for the Cranelift IR verifier** (default: **on in debug builds, off in release** — i.e. `cfg!(debug_assertions)`; an explicit value wins in both directions in both profiles, so `0` is how you stop paying for it while bisecting a JIT bug in a debug build and `1` is how you re-arm it in a release build to confirm a suspected miscompile). The verifier runs *per compiled function* and checks CLIF SSA/dominance, type correctness, use-before-def and operand constraints, so it is the only thing that makes an ill-typed lowering fail loudly with a diagnostic instead of emitting wrong host code. It never checked x86 *semantics* — the JIT-vs-iced differential is the semantic gate, so what the release default gives up is type/SSA safety, not lowering-meaning correctness. Measured on 7-Zip Extra `7za.exe i --max-api 400000`, release JIT, 15 interleaved A/B pairs against one build on a shared saturated warm ledger: compile *work* is unchanged (`eager` 517, `hot` 18, `bg_compiles` 530, `tier_compiles` 8 in both arms) but compile *time* drops — paired ratio 0.595 median (15/15 pairs, sign test p=6e-5) — and `wall_ms` drops with it, 419→259 ms min / 679→464 ms median. On the compute-bound `long_loop` the same saving is invisible in wall clock (paired ratio 1.031, 7/20 pairs, p=0.26) because only 4 blocks ever compile. **Why this is safe for CI: `cargo nextest` runs the dev profile, so the test suite compiles with the verifier ON while release micro-suite runs run with it OFF — existing CI already exercises both arms and needed no change.** That is the compensating control, not a demonstration that the verifier is redundant: nothing in this repo records it ever firing, so "the suite is green with it off" means *no known bug is masked*, **not** *the verifier is unnecessary*. Full workspace suite green in both arms (1827/1827). Replaces the never-implemented `WIE_JIT_VERIFY`. |
| `WIE_JIT_REGALLOC=single_pass` | Opt in to Cranelift's `single_pass` register allocator for the `none` base tier (default **`backtracking`**; the `speed` tier always keeps `backtracking`). Trade-off measured on cranelift 0.138: compile is faster (7-Zip `i` cold median 77 -> 68 ms) but the code is slower, and tier-up only recompiles self-loop blocks, so a loop *region* stays at the base tier for the whole run. DOOM Retro's start-up palette search (the loop headed at `0x1400665c4`, 99.9 % of its first 10 s) ran 1.13 G guest insns/s under `single_pass` against 1.39 with `backtracking`, hence the default. Part of the ledger key. |
| `WIE_JIT_CACHE` | Persistent JIT code-cache **ledger** (`$WIE_CACHE_DIR/jit`, else `$XDG_CACHE_HOME/wie/jit`). Records per-PE block metadata (`guest_va + FNV-1a of the exact guest bytes` → extent, insn count) plus negative entries for blocks that failed to compile. On warm boot a record takes the eager path **only if it earned one**: it carries the entry count the block reached (published at first entry and each doubling, `FORMAT_VERSION` 4), and eager requires `entries >= 2` — a block entered once cannot save a dispatch, twice is a loop head. An absent count (a v3 record, prefix-decoded) means 0 and is therefore never eager, so an old ledger file loads and simply stops short-cutting; measured effect on 100 s of DOOM Retro: 86 % of records (5559 never entered + 496 entered once of 7007) are refused, which is the storm this replaces. Known-bad blocks skip re-decode entirely. Every consumption is hash-validated against current guest bytes — SMC/protect invalidations tombstone matching records. Records also carry the opt level that produced them (`compiled_at_opt`, `FORMAT_VERSION` 4 as of the entry-count rule), because with per-block tiering one process compiles the same guest bytes at two levels and a `Ready`/`Never` verdict is a claim about compiler settings; a record whose level does not match the file it is in is rejected on load. Tier-level records are written to a second ledger file keyed by the tier's own `(pe_hash, opt_level)` and are never read back by the process that wrote them — a `WIE_JIT_OPT=none` run must not consume `speed` verdicts, and a later `WIE_JIT_OPT=speed` run loads that file as its own base. Default **on** (off in unit tests). `0`/`false`/`off` disables; `1`/`true`/`on`/`yes` (any case) enables at the default directory, matching `WIE_JIT_CODE_CACHE`; any other value is treated as an explicit directory path. NOTE: this ledger is **metadata only** — it removes the hotness warm-up but the ~3 ms/block tier-1 compile still runs on every launch. See `WIE_JIT_CODE_CACHE` below for the machine-code half. |
| `WIE_CACHE_DIR` | Root directory for the `WIE_JIT_CACHE` ledger (default `$XDG_CACHE_HOME/wie`, else the macOS / Linux user-cache convention). Set it to point the JIT cache at a scratch dir when bisecting warm-boot behaviour |
| `WIE_JIT_CODE_CACHE` | Persisted JIT **machine code** (`$WIE_CACHE_DIR/jit/code/<key>.code`), the code half of the warm-boot cache. **Default OFF** — the only off-by-default knob here, because a restored block is *replayed host code* and a bug in it is a wrong answer rather than a slowdown. With it on, a block whose emitted bytes plus relocations are persisted is **re-defined instead of compiled** on the next launch, skipping the ~3 ms/block Cranelift pass that dominates launch latency for a guest with thousands of hot blocks. `0`/`off`/unset disables; `1`/`true`/`on`/`yes` enables; it is also forced off under `cfg(test)` and `cargo-nextest`. Safety rests on a total enumeration of what the emitted code can reference (see `crates/wie-cpu/src/jit/engine/code_cache.rs`), and a blob is persisted **iff every one of its relocations is in one of two replayable classes**. (1) A **host import**, declared in the same fixed order every run and re-checked on restore against the live module's import list by name. (2) Since `FORMAT_VERSION` 3, a **direct chain-table call to another compiled block**: the emitted `bl` names a `FuncId`, which means nothing in another process, so the blob records the successor's **guest VA** and restore re-resolves it through the live `chain_ids` table — the same tier-tagged snapshot a fresh compile chains against — and refuses the whole blob when that VA has no chainable block in this run, so a successor that was never compiled here or was invalidated since costs a compile, never a jump. Intra-function branches need no relocation; any *other* reference to a block `FuncId` (data / `adrp`), Cranelift internal libcalls, data objects and `is_pic` GOT references are **not replayable and are refused**. Chained blocks are therefore persisted and replayed as of v3; before that they were written and then refused at restore into the `target=` bucket, which is what capped the hit rate. Guards, all of which fall back to compiling: guest-byte FNV-1a, `FORMAT_VERSION` 3, the WIE version, PE identity, opt level, an import-list fingerprint, an emitter fingerprint covering every lowering-affecting knob plus debug/release and host shape (it does **not** cover emitter *source*, so a lowering change must bump `FORMAT_VERSION` itself), and a full structural bounds check before any relocation offset reaches cranelift-jit's applier (whose own check is a `debug_assert`, i.e. absent in release). **No generation gate.** The emitted invalidation guard used to embed the compile-time `JitShared::invalidate_gen` as an immediate, so a restored blob carried the previous process's generation forever and bailed to the dispatcher at every chain edge; restores were therefore gated on `record.inv_gen == live`, which silently acted as a *chainability* filter rather than a safety check. The guard now reads its bake from `JitCtx::inv_gen_baked` (stamped per dispatcher entry, matching what `trampolines::chain_tail` has always done), so the emitted code carries **no per-process value at all** and a blob recorded under any generation replays *and chains*. `inv_gen` stays on disk as a recorded diagnostic only, not a gate. The coarser guard compares *frame* generation, so invalidating an unrelated page costs a surviving block its chaining until it is recompiled — an extra dispatcher exit, never a wrong answer, because `invalidate_gen` is monotonic. `FORMAT_VERSION` moved to 2 for that change even though `DiskBlob`'s layout was unchanged, precisely because the emitter fingerprint cannot see it — and to 3 when chain edges were added, which moved the layout as well. Hit rate is reported **once per guest session** at teardown under `RUST_LOG=wie=info` (`jit code cache: probes=… restored=… compiled=… unpersistable=… refused(bytes=… file=… target=… malformed=…) missing=… replayed=… replayed_bytes=… flushes=… hit_rate=…% unpersistable_silent(nofunc=… lock=… nomod=… capture=… hash=…)`). `probes=` counts **consultations**, not hits: a miss is a consultation, so `probes=0` means the cache was never asked and `probes>restored` means it was asked and had nothing. The identity to check is `probes = restored + refused + missing + deferred`; a `probes` that merely tracks `restored` is a hit-only counter and cannot tell "never looked" from "looked and missed". `unpersistable_silent(...)` is the *other* failure class from `unpersistable`: those five numbers are blocks dropped inside `record_code` **before** a `PersistedCode` existed, so they never reached the format at all — `lock` (the engine was held; benign, expected under load), `nofunc` (no Cranelift id), `nomod` (no module for the tier), `hash` (the guest bytes could not be read back to key the blob) and `capture` (the module had no captured emission — which is what every **restored** block looks like, since it was never compiled here, so on a warm run `capture` tracks `restored`; measured on `crt_hello`: run 1 `restored=0 capture=0`, run 2 `restored=2 capture=2`). Every reason prints even when zero, because a field that only appears when non-zero is how `restored=0 refused=0` stayed unreadable.. The flush is an explicit `JitShared::finish_jit_caches()` call from `RuntimeSession::drop`, **not** a `Drop`: the last `Arc<JitShared>` does not reliably drop when a guest session ends (measured: still at strong-count 1 inside `RuntimeSession::drop` for console guests, 0 for GUI ones), so a drop-only flush silently never ran and those warm boots stayed permanently cold — 7-Zip included. The flush is idempotent (a no-op when nothing was recorded since the last write) and the counters print exactly once even though `Drop` remains as a backstop, so **seeing the line at all is the signal that the cache is live for that guest**. **`restored=0` with a non-zero `compiled` means the knob is on but nothing qualified**: check the refusal breakdown first (`bytes=` = the file is stale or an SMC guest, `file=` = identity/format mismatch, `target=` = a relocation this run cannot re-resolve (a chain edge whose successor is not chainable here, or an index that names no declared import), `malformed=` = a damaged file), and note that `WIE_JIT_CHAIN` is part of the emitter fingerprint, so toggling it keys a *different* `.code` file rather than reusing this one. Measured before v3: 7-Zip `7za a -mx1` over 78 files goes from `restored=0 compiled=6561` on the first run to `restored=2086 compiled=5341` on the second, and the archive it produces is byte-identical to one built with the cache off. The v3 effect on that workload is **unmeasured**. |
| `WIE_FIXED_CLOCK=1` | Freeze the guest clock table (deterministic runs). Also the ablation arm for the in-guest counter clock: with it set, `GetTickCount`/`GetTickCount64`/`timeGetTime`/`QueryPerformanceCounter` go back to reading the host-written table and `rdtsc`-scaled stubs are not planted |
| `WIE_CLOCK_MEMO_US` | Memo window in µs for the guest clock snapshot (default **250**; `0` disables). Inside one window every clock API — `GetTickCount`, `GetTickCount64`, `timeGetTime`, `QueryPerformanceCounter`, `GetSystemTimeAsFileTime`, and the B5 table refresh — is answered from one memoized reading instead of re-reading the host clock, so the expensive `SystemTime::now()` (which reaches `mach_absolute_time` through `clock_gettime`) is read once per window rather than once per call. `clock_table_values` is called ~2.8 M times per minute on a DOOM Retro run, which is why this matters. **250 µs is chosen to be invisible to a frame limiter but wide enough to collapse SDL2's per-event/per-tic polling bursts**: it is 1.5 % of a 16.7 ms (60 fps) frame and 0.9 % of a 35 Hz tic, so a pace loop sees a clock that is quantised more finely than it acts on, while a poll storm inside one iteration of that loop collapses to a single read. Monotonicity is unaffected: the monotonic slots derive from a process-wide running maximum of the session `Instant`, so the value is either a strictly later reading or the identical memoized one, never an earlier one. A value above `1_000_000` is clamped to one second — a window longer than the interval a guest polls at can freeze a `Sleep`-loop or a watchdog that expects movement between two reads. Turning it off (`=0`) restores one host read per call for every API, which is the ablation arm |
| `WIE_D3D9_SCALE=2\|4\|8` | D3D9 render resolution divisor (quarter-scale = 4; Present upscales to the window) |
| `WIE_PRESENT_PACING_HZ` | Pace `Present` to a target frame rate (e.g. `60`); unset = no pacing. Sleeps out the remainder of each interval, so it is a **throttle**, not a vsync — useful for making a guest that busy-loops between Presents behave like a 60 fps app. Resolved once per process; non-numeric or `<= 0` is ignored |
| `WIE_RUNTIME_PROFILE=1` | Wall/CPU%, host stops, JIT counters, `mem_backend`. While armed, **Ctrl+C** stops the session cleanly at the next quantum/API-stop boundary, dumps the report to stderr and exits 130; guest Ctrl+C delivery is suppressed while profiling |
| `WIE_PROCESS_HEAP_MB` | Guest process-heap size in MiB (default **512**) |
| `WIE_NO_HOOK_SLICES` | Cap on **consecutive** no-hook slices (default **4096**; a positive integer, an invalid value warns and keeps the default). One slice is at most `instruction_budget` (20 M) guest instructions, so this bounds one *run* of pure compute between two fake-API stops: it is a runaway net, not a workload budget, and the count resets on every API stop. Measured peaks on the calibrated corpus: `7za h` 1, `7za a -mx1` 3, `7za a -mx9` **84** (1.68 G instructions without a single Win32 call — LZMA's match finder), so 512 leaves ~6x headroom over the heaviest legitimate run; `WIE_RUNTIME_PROFILE=1` prints the observed peak (`no_hook: slices_max=`) on every run, which is the number to read before raising or lowering this |
| `WIE_GUEST_ENV="NAME=VALUE;NAME2=VALUE2"` | Inject pairs into the guest environment of every new session (upsert, case-insensitive names like Windows). This is how headless CLI runs reach the micro-exes' self-test modes (`WIE_GUEST_ENV=WIE_SELFTEST=2`) without a dedicated flag; the tests' `set_guest_env` path stays authoritative and this is unset there, so CI is unaffected. A pair without `=` is dropped with a warning |
| `WIE_DLL_OVERRIDES="name=policy;..."` | Hybrid DLL boundary overrides (Wine syntax: `native`/`n`, `builtin`/`b`, `native,builtin`/`n,b`, `builtin,native`/`b,n`, `*` wildcard). Defaults: OS-boundary DLLs (`kernel32`, `ntdll`, `user32`, `gdi32`, `ws2_32`, …) are `builtin`; pure user-mode/runtime DLLs (`ucrtbase`, `vcruntime*`, `msvcp*`, `comctl32`, `ole32`, `oleaut32`, `crypt32`, …) are `native,builtin` (load real PE DLL from disk if present, else host fallback); app DLLs are `native` |
| `WIE_API_JOURNAL=path` | Per-API journal for backend A/B diffs (cached once per process; see `crates/wie-runtime/src/knobs.rs`) |
| `WIE_ROOT` / `--root` | Optional bottle override for guest `C:\` file APIs (default: per-user app-data bottle at `~/Library/Application Support/WIE/bottle`, created on demand) |
| `WIE_DRIVE_D` / `--drive-d` | Host root for guest `D:\` bridge (`auto` = host cwd) |
| `WIE_PRINT_TO=<dir>` | EndDoc headless oracle: write rendered pages as `page-N.bmp` (no bridge needed) |
| `WIE_GUEST_HEAP=0` | Turn **off** the in-guest `HeapAlloc`/`HeapFree` rewire (default is on). Use it to tell a guest-heap bug from a host-freelist one |
| `WIE_GUEST_IO=0` \| `all` | I/O accelerator: the default answers **seeks and sizes in guest code** from the handle table; `=0` puts every file API on the host path. `all`/`1` are still accepted and now mean the same as the default: the guest ReadFile rewrite was **removed** together with the file-data arena mirror, because the mirror was measured to serve nothing. The counters, before the change (`readfile_mirror calls=3872 mirrored=232 (6.0%) mirrored_bytes=8083968 host_bytes=28876800`, now reported as `readfile_slots … slotted=232 …`): 3 640 of 3 872 calls (94.0 %) were on handles with no mirror at all, and the 232 that owned one still crossed to the host; under `all` those counters came back **byte-identical**, so nothing was served from the arena even in the configuration built to use it, while the copy cost 5 199.62 us per call over 3 calls (open-time page faults). The handle table still carries length and cursor; its data-pointer field is written 0. Post-change the same guest shows `createfilew` at 5.39 ms over 34 calls against 31.91 ms before |
| `WIE_GUEST_MBWC=1` | Guest MultiByte↔WideChar helpers |
| `WIE_IDLE=busy\|yield\|park` | Host idle policy: micros default **yield**; interactive default **park** |
| `WIE_IDLE_CAP_MS` | Hard cap on a **single** `Sleep` park in ms (default **60000**, min 1). Bounds how long one guest `Sleep(huge)` can wedge a parked host thread |
| `WIE_API_TRACE=1` | Full API dump (head+tail only by default) |
| `WIE_INPUT_SCRIPT=<path>` | GUI input script path |
| `WIE_VFS_DOWNLOADS=1` | **Test-only.** Opt in to the `micro_vfs_roundtrip` case that exercises the *real* macOS `~/Downloads` directory instead of a temp bottle; unset (the default) skips that case. See `crates/wie-runtime/tests/micro_vfs_roundtrip.rs` |
| `WIE_MT=0` | Disable guest worker spawn |
| `WIE_MT_MAX_THREADS` | Cap on guest worker threads (default **64**) |
| `WIE_MT_DEBUG=1` | Verbose guest worker-thread tracing (spawn / park / worker-exit paths). Cached once per process — set it before the first worker starts. Also gates the two fault-path diagnostics added 2026-11-25: `[decode]` (a decode-time instruction fetch that failed or needed a retry, with the verbatim fetch error) in `exec/cache.rs`, and `[stub]` (the exact reason a JIT load/store stub faults — unmapped, permission, generation-changed — printed before the fault is set) in `jit/lower/mem.rs`. Both are behaviour-neutral and both are the only way to see *why* a fetch or an access was refused |
| `WIE_DECODE_RETRY=<n>` | Decode-time fetch attempts, default **3**. An instruction fetch that fails with `instruction fetch generation changed …` while another thread maps/protects/frees is retried with a fresh memory generation, and only a genuine decode failure is reported as such — a fetch error is `InvalidMemory(Fetch)`, never "invalid instruction". `0` restores the pre-fix single-attempt behaviour so the race can be reproduced deliberately (it is ~1 event per 60 loaded runs, so one 60-run arm is underpowered). See `crates/wie-cpu/src/exec/cache.rs` |
| `WIE_ALLOW_MISSING_GUESTS=1` | **Test-only.** Downgrade the "missing guest fixture" panic to a skip, for a machine without the mingw-w64 cross toolchain. Never read on a production path; prefer `make -C micro-exes` |
| `WIE_BMP_FIXTURE=<path>` | **Test-only.** Points `a_real_guest_frame_round_trips_byte_identically` (an `#[ignore]`d test in `crates/wie-cli/src/bmp.rs`) at a real captured `--screenshot` BMP, so the single-write writer is checked byte-for-byte against the per-pixel implementation on an actual guest frame rather than on a synthetic one. Unset (the default) skips the test. Note the fixture must be a *complete* capture: before the single-write change the writer streamed rows, so a SIGINT'd run left a header claiming a full frame over a truncated file, which `file` happily reports as valid |
| `WIE_UI_LANGID` | **Pin the guest UI language** (default: mirror the host). A Windows LANGID (`0x409`, `1033`) or a language tag (`en-US`, `de`, `fr_FR.UTF-8`); `C`/`POSIX` mean en-US. Consulted **before** `LC_ALL` / `LANG` / the macOS `AppleLanguages` probe, so it always wins. An unparseable or unknown-language value is **ignored**, never coerced to en-US, and falls through to the next source. Derived once per process, so set it before the first `GetUserDefaultUILanguage` / `LoadMenuW` / `LoadString*`. Use it in CI to make resource selection deterministic instead of depending on the runner's UI language. |
| `RUST_LOG` | tracing filter (CLI defaults to `warn`) |
| `WIE_VM_STATS=1` | VM backend: print open, run, translation, stage-1 and demand-fault costs, and the fallback tally |
| `WIE_VM_GUARD=1` | VM backend: test every access for an upper-half address (refuses loads too; costs 36–98 % on access-dense code) |
| `WIE_VM_EL0=0` | VM backend: run translated code at EL1 |
| `WIE_VM_CACHE_WORDS=<n>` | VM backend: shrink the code cache, to exercise eviction |
| `WIE_VM_SEGMENTS=<n>` | VM backend: cache segment count (`1` = flush everything on overflow) |
| `WIE_VM_UNIT=<n>` | VM backend, debugging: instructions per translation unit |
| `WIE_VM_TRACE=1` | VM backend, debugging: print unit entries, exits and faults |
| `WIE_VM_WATCH=<0..15>` | VM backend, debugging: append one guest register to each trace line |
| `WIE_VM_WATCH_MEM=<hex>` | VM backend, debugging: append the 8 bytes at a guest address to each trace line |
| `WIE_VM_REGS=1` | VM backend, debugging: dump the guest registers at every unit entry |
| `WIE_VM_PREEMPT=<ms>` | VM backend: the wall-clock deadline a translated run may not exceed without returning to the host (`10` by default, via the vCPU's virtual timer; the pump refreshes the in-guest clock only at leg boundaries, so a longer slice makes clock-waiting guests oversleep — DOOM Retro held 6.5 fps at `50` and 16 at `10`). `0` turns preemption off — restore it to reproduce the old "a loop with no exit cannot be interrupted" behaviour, where Ctrl+C on a spinning guest needed `kill -9` |
| `WIE_ICED_REGS=1` | Interpreter, debugging: dump registers before each step at a listed rip |
| `WIE_REGS_RIPS=<file>` | The hex rips `WIE_ICED_REGS` dumps at, one per line |

### Wave3 remaining knobs — sketch (all default **on**, no env required; `=0` opts out for matrix/bisect)

| Variable | Default | Opt-out | Lane |
| --- | --- | --- | --- |
| Surface row pitch | **logical width** (`surface_stride`); the ADR-0001 64-px padding is retired — the presenter borrows the frame at its own pitch because `write_texture` requires no `bytes_per_row` alignment. No knob | — | Q2/D |
| present channel | **on** (`PresentChannel` latest-wins slot; `take_frame` is lock-free on the presenter side, ADR-0003) | none — always on | Wave 1a |
| `WIE_CAPTURE_STREAM` | **on in GUI sessions** (Wave 2, 2026-09: `IDirect3DDevice9::Present` flushes the `wie-capture-stream` render thread — the **sole** GUI render-thread path, replay + RT/depth handback + publish all run off the big lock; headless/micro-suite keep the legacy in-handler path) | `WIE_CAPTURE_STREAM=0` (legacy in-handler present — also the headless/CI hash oracle) | Wave 2 |
| present throttling / latest-wins | **on** (`drain_pending_publishes` + `retry_delay` coalesce) | `cfg(test)` skips (tests assert publish) | Q5/C |
| pre-reserve / scratch reuse | **on** (capacity-retained `Vec`s, pooled `WgpuPresenter` scratch) | none — always on | Q4/C |
| CompactString | **on** (inline small strings; see `compact_string` crate in `wie-winapi` where string-heavy) | none — unconditional; it never shipped an env gate | Q6/C |
| size-class TLS | **on** (24 classes, TLS-pooled) | none — always on | TLS lane |
| mimalloc | **feature** `mimalloc` (if enabled, host allocator) | default allocator if feature off | Q7/C |
| D3D9 in-place | **on** (pooled `WindowSurface` slice as render target — no temp `Vec<u32>`) | none — unconditional; it never shipped an env gate | Q9/C |
| *(no variable)* direct register hand-off (Q8/C) | **NOT implemented** — no x19–x28 ABI exists, and the env gate was removed 2026-09-25, so there is no opt-out either | — | Q8/C |

> If a knob is not listed above, it is **not** a Wave3 gate — see the full table. All Wave3 paths are verified steady zero-alloc under `WIE_RUNTIME_PROFILE=1` without setting any of these.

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
| Guest fixtures (`micro-exes/out/`, `real_exes/`) and the "missing guest = failure" rule | [`docs/TESTING.md`](TESTING.md#prerequisites--the-guest-fixtures-must-exist) |
| Multithreading | [`docs/architecture/runtime.md`](architecture/runtime.md) (threading model) |
| Live progress log | [`../.slim/deepwork/gui-implementation.md`](../.slim/deepwork/gui-implementation.md) |

## Non-goals of this sheet

- Wine-style identity `mmap(guest_va)` — **never** a remediation path.
- Rolling back to HashMap / hybrid storage — **removed** in the great cleanup.
- Full Windows wait / APC debugging — not modelled.
