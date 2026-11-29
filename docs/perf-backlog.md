# Perf backlog — where time goes, what to make faster

VM backend only (`WIE_CPU` unset), release build, Apple M3, 2026-11-29.
Every number below was measured on this tree; the reproduction commands are at
the bottom. JIT/iced comparison runs are deliberately out of scope.

Notepad and DOOM Retro — the two real guests this sweep does not cover — have
their own page in [where-time-goes.md](where-time-goes.md), which also carries
the deeper story on three items shared with this list: the uninterruptible
exit-less loop (§8), per-thread translation sharing (§7), and call/ret — its
`ret`-sentinel fault storm is the *mismatch* path behind this list's
steady-state `chain_hops` number (§8).

## Landed since the sweep

Three fixes came out of the Notepad profile and are in the tree; the list below
still holds everything else.

| Fix | Effect |
| --- | --- |
| Presenter wake gate counted re-takes as drains (`present/mod.rs`) | typed-character publish→wake 200–270 ms on 2 of 5 characters → median 0.13 ms, none over 50 ms |
| Host facts filled under the WinAPI lock (`host_facts.rs` + `HostParkReason::Sleep`) | `presenter_max_ms` 88–136 → 0.08–0.49; GUI init pays the prefetch (cold ~199 ms, warm ~26–29 ms) |
| Bridge removal for a *forwarded* control: rejected | the round trip is the guest's own subclass proc (`CallWindowProcW` 336× per 20 typed chars); skipping it saves ~24 µs a message and drops guest code |

The first two move cost rather than delete it, which is why §2 (`init_ms`) now
matters more than it did: the init budget grew by the font/language/name
prefetch, and every small guest waits for it.

## Where the time goes

Full sweep: every runnable micro-exe under `WIE_RUNTIME_PROFILE=1` (3 reps,
median) plus `WIE_VM_STATS=1`, plus two 7-Zip workloads (the one real guest
profiled). Category totals:

| Bucket | Guests | Where the wall goes |
| --- | --- | --- |
| Emu-bound | `long_loop` 105 ms (98% emu), `rep_lengths` 11 ms (78%), `chain_hops` 13.7 ms (81%) | inside one long `hv_vcpu_run` |
| Init-bound | ~50 guests at 2.7–4.5 ms | **70–87% of wall is `init_ms`** (~2.4–2.7 ms), emu only 0.3–1.2 ms |
| Handler-bound | `font_enum` 26 ms, `ws2_echo` 16.3 ms, `gl_quad` 15.1 ms | one host API call each: 21 ms / 11 ms / 9.5 ms |
| Thread-bound | `mt_stress` 24.8 ms, `mt_atomics` 17.9 ms, `mt_contention` 8 ms | idle residency + lock wait + many small runs |
| Exceptions | `cpp_*` ~8 ms each | 54–61% emu, 120–130 host stops each |

Two real-guest rows (7-Zip under `--drive-d`):

| Workload | wall | emu | handlers | VM internals |
| --- | ---: | ---: | ---: | --- |
| `h -scrcsha256` 512 MiB | 1.93 s | 91.2% | 168 ms (16385 `ReadFile` × ~10 µs) | 37493 runs; 250 units = 13.4 ms compile; 0 fallbacks; 11 faults |
| `a -mx1` 64 MiB random | 4.72 s | 96.5% | 162 ms (`WriteFile` 107 ms/1391 calls; `memcpy` 25 ms/31270 calls) | 59388 runs; 565 units = 29.6 ms; 0 fallbacks; 34 faults; 8 cache evictions |

What this says: for **real guests the VM is already compute-shaped** — 91–97%
of wall is guest execution inside `hv_vcpu_run`; translation compile is ~0.7%
and fallback exits are zero. For **micro guests the cost is everything around
the guest**: process spawn + runtime init. The `long_loop` body runs at
native parity (0.0955 s in-run vs 0.09 s for an equivalent native `-O1` loop),
so pure-loop throughput is at the floor; the remaining levers are boundaries,
threads, handlers, and start-up.

## The list

Ordered by expected impact. Each item: evidence → where → direction.

### 1. Headless runs load the GUI world: ~7 ms of pure spawn tax per run

`./target/release/wie --help` takes ~7 ms wall. `otool -L` shows AppKit,
QuartzCore, Metal, Carbon, ApplicationServices linked eagerly; dyld loads 111+
dylibs (SiriTTS, AOSKit, FaceTimeNameUtility and friends come in through the
AppKit chain) for a headless console run. The profile's `wall_ms` starts after
all of it: process wall for `crt_hello` is ~11 ms against a reported 3.66 ms.

* **Make the GUI stack dlopen-on-first-use** (or a separate thin binary /
  cargo feature that `wie run --headless` uses). Worth ~5–6 ms on *every*
  headless run — across the micro suite (~70 guests, several sweeps) that is
  seconds per sweep, and it moves small-guest wall by 2×. Files:
  `crates/wie-cli/src/gui/**` entry points; `crates/wie-cli/src/gui/app.rs`,
  `present_wgpu.rs`.

### 2. `init_ms` ≈ 2.5 ms — the micro-suite's second-biggest cost

Per-run mean of `init_phases` over the sweep (67 runs):

| phase | ms | fix direction |
| --- | ---: | --- |
| `backend-open` | 0.62 | hv VM create + vCPU bring-up + sysreg (`Vm::bring_up`, `hv.rs`) — nothing to pool across processes, but the upper-memory (`SHADOW_BASE`/`CODE_BASE`) assertions and per-slot setup can go lazy |
| `heap-map` | 0.50 | `mem_map` of the **512 MiB** process heap (`memory.rs:131`) — measured scaling: `heap-map` is 0.01 ms at `WIE_PROCESS_HEAP_MB=8`, 0.44 ms at 512 MB, and 0.01 ms under `WIE_MPROTECT=0` (which early-returns the phase). The cost is `sync_host_protect`'s own fast-path check `span_all_frames_default_rw` (`mem/arena.rs:345`): it walks **every 16 KiB host frame** of the span (32768 iterations × arena lookup + `host_prot` hash lookup) to prove nothing was ever tightened. The answer is available in O(1): a fresh arena's `host_prot` cache is empty ⇒ no frame was ever tightened ⇒ skip the walk |
| `shadow-map` | 0.49 | same 512 MiB region, same check, same fix |
| `pe-file-read` | 0.40 | whole-file `std::fs::read` + PE validation; mmap the file or read headers lazily |
| `vfs-wad-stage` | 0.20 | staging copy per run |
| `seed-skeleton` | 0.17 | guest seed skeleton writes |
| `stub-planting+accelerators` | 0.16 | in-guest stub planting |
| `host-facts` | **0.00 console, 25.5-29.2 GUI** | the font scan, the UI-language probe and the host names, prefetched here by `e27fbff` instead of under the WinAPI lock. Gated on the guest importing a GUI library, so a console guest pays nothing; a GUI guest pays the same work it used to pay mid-handler, before anything can block behind it |

Target: heap/shadow maps + PE read alone are ~1.4 ms of the ~2.5 ms; getting
to ≤1 ms init doubles the perceived speed of every small guest. `host-facts` is
a different kind of line — it is a GUI-only, once-per-process cost that used to
be a stall, and it is not in the 2.5 ms mean above (that mean is console
guests).

### 3. VM fallback exits cost ~1.3 µs each; `lock inc [mem]` is the only fallback left

`WIE_VM_STATS`: `mt_atomics` steps **fallback instructions — every one of them
`Inc_rm32`** (3125 in the default run, 3125 per thread when the fixture is given
more iterations), so a locked read-modify-write on memory is the only form this
sweep interprets at all. Two default runs on the same host: 9378 hv runs in
22.15 ms and 28143 runs, i.e. 1.3–2.4 µs per run — the count follows the
fixture's iteration count, the per-run cost is the measured figure's noisy part.
Every other guest in the sweep: 0 steps.

* Lower locked read-modify-write forms (`lock inc/dec/add [mem]`,
  `xchg [mem], reg`) in the VM translator — LDXR/STXR on the mirrored page or
  a host-assisted fast exit — instead of per-instruction interpreter steps.
* Cheaper and broader: **batch consecutive fallback instructions**. The fallback
  already runs REP iterations in one step (`cpu_engine.rs:753`); extend that to
  run until the next exit-worthy event instead of one instruction per hv exit.
* The per-exit constant itself (~0.9–2 µs measured across stop-bound guests)
  is the same lever as (4).

### 4. Host-stop boundary: 120–132 stops dominate exception/CRT micros

`cpp_*` micros: ~120–130 host stops each, emu 4.5–4.9 ms; `ucrt_coverage` 132
stops. Each stop pays save/restore + dispatch + re-entry at the measured
0.9–2 µs. Directions: fast-path more frequent CRT APIs through the in-guest
stub/accelerator lane (the `WIE_GUEST_HEAP/IO/MBWC` accelerators already exist
as the pattern), and shave the boundary constant (fewer register spills per
exit, cached dispatch state).

### 5. `EnumFontFamiliesExW` costs 21 ms in a single call

`font_enum`: 82% of wall inside one handler. `enumerate.rs:206` walks every
system family and calls `enum_family_metrics(&family)` per family
(`gdi32/font_system.rs:76`); each opens the face (`with_face_data`) and
computes ~95 glyph advances. No caching between calls, no parallelism.

* Cache `EnumFamilyMetrics` per (family, id, weight, style) in host state —
  real apps enumerate repeatedly.
* Parallelize the per-family metric pass (the families are independent).
* Defer metrics until the guest asks for `ENUMTEXTMETRIC` fields; many callers
  only want the LOGFONT name list.

### 6. Loopback `connect` = 11 ms; `WriteFile` = 76 µs/call; `ReadFile` = 10 µs/call

* `ws2_echo` spends 68% of wall in **one** `connect` to an already-listening
  127.0.0.1 socket (`ws2_32.rs:589` — plain `TcpStream::connect`). Native is
  <1 ms. Investigate: socket options set by the handler, `WSAStartup` side
  effects, or the listener socket being created through a different path.
* 7z hash: 16385 `ReadFile` × ~10 µs = 168 ms (8.8% of wall). The handler is
  already good (cached open `File`, direct `host_slice_mut` read into guest
  memory — `kernel32/file_io/rw.rs:156`), but it still `clone()`s
  `host_path` and `path` **per call** and syncs the guest cursor every time.
  Make the per-call path allocation-free (store `Arc<OpenFile>` in the cache)
  for ~5–7% off the hash workload.
* 7z compress: 1391 `WriteFile` × 76 µs = 107 ms (2.3%). Same shape: per-call
  clones + cursor sync; consider write-behind cursor updates.

### 7. Thread lifecycle: unattributed worker time, lock wait, vCPU churn

`mt_stress` (4 workers × 512 handler calls): wall 23.7 ms but only 0.5 ms is
accounted in the primary engine — `idle_residency_ms=20.6` hides the workers,
and `winapi_lock_wait: guest_ms=6.87` is contention on the shared WinAPI lock.
10292 hv runs at 0.94 µs are the worker-side boundary churn.

* **Report worker engines in `WIE_RUNTIME_PROFILE`** (merge per-engine
  counters like `WIE_VM_STATS` already does) — right now MT cost is invisible.
* The shared WinAPI mutex: park waiting threads instead of yield-spinning on
  contended handler dispatch (the `WIE_IDLE=park` policy exists but the suite
  default is yield deliberately — make the *lock* wait path park, not the idle
  policy).
* Per-thread translation units are not shared (known, `next.md`): fine today
  (7z a compile = 29.6 ms total), but it caps MT scaling for guests whose
  workers run the same code; sharing per-unit caches across vCPU slots is the
  fix when that shows.

### 8. Known VM constants worth attacking (from `next.md`, now with numbers)

On the last two bullets, [where-time-goes.md](where-time-goes.md) has the
mechanism-level evidence from DOOM Retro: the `ret` sentinel miss is a
hypervisor round trip per occurrence (40% of that guest's exits), and the
uninterruptible loop is why a 12-second profile needed `kill -9`.

* **call/ret = ~25 ns/hop** (`chain_hops`: 400k hops in ~10 ms ≈ 1.5×
  Rosetta) — the verified shadow stack. A fast path for the common
  leaf-function epilogue/prologue shapes, or shadow-stack batching.
* **Misaligned atomics cost an exit each** — same fix family as (3).
* **An exit-less loop cannot be interrupted** — also blocks instruction
  budgets/profilers on tight loops; a periodic timer exit (e.g. every ~10 ms
  via a counter in the translated code) would close both.
* **MMX and segment-prefixed string ops are interpreted** — with 0 fallback
  steps across the whole sweep except `Inc_rm32`, these are rare; leave until
  a real guest hits them.
* **2 GiB attach window / 64 vCPU slots** — capacity, not speed, today.

### 9. Software-GL rasterizer: 9.5 ms in six `glEnd` calls

`gl_quad`'s handler time is 73% of wall, `glEnd` alone 9.47 ms — the
immediate-mode software rasterizer (`opengl32`). Direction: SIMD per-span
rasterization, tile-parallel fill, and vertex batching across
`glBegin`/`glEnd` instead of per-primitive flush. Also matters for the D3D9
software renderer, which shares the rasterization story.

### 10. Minor, measured

* `mirror.rs:252` `ipa_of` linear-scans every attached window per page
  (O(#windows) per fault-in page; ~70 windows for 7z-sized guests). A
  host-range BTreeMap makes it O(log n).
* CPUID does not advertise SHA-NI/AVX (nothing translates them). Guest SHA-256
  already runs at native *scalar* parity (294 MB/s guest vs 306 MB/s native
  scalar on the same 512 MiB), so advertising SHA-NI without translating it
  would be a cliff — but translating SHA-NI is the single biggest lever for
  hashing workloads (native SHA-NI ≈ 10× scalar).
* `WIE_RUNTIME_PROFILE` has no VM counters — the `[vm]` line only prints under
  `WIE_VM_STATS=1`. Merge them so one switch gives the full picture.
* `mtime`-style noise: `dir_watch`'s 213 ms wall is the fixture's own
  `Sleep(200)` (`micro-exes/dir_watch/main.c`), not emulator cost — ignore it
  in sweeps.

## Reproducing

```bash
cargo build -p wie-cli --release
# per-guest profile (medians of 3):
WIE_RUNTIME_PROFILE=1 ./target/release/wie run micro-exes/out/<guest>.exe
# VM boundary + fallback breakdown:
WIE_VM_STATS=1 ./target/release/wie run micro-exes/out/mt_atomics.exe
# real guest (max-api default is 2000 charged stops — raise it):
WIE_RUNTIME_PROFILE=1 WIE_VM_STATS=1 ./target/release/wie run real_exes/7za.exe \
  --max-api 400000000 --drive-d <corpus> -- h -scrcsha256 D:\rnd\r0.bin
```

Sweep scripts and raw outputs for this round live in `/tmp/wie-prof/`
(`sweep.sh`, `agg.py`, `agg_vm.py`, `prof/`, `vm/`, samples).
