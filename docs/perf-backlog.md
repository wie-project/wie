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

The Notepad-profile fixes below came first; the perf-backlog items landed
after it are marked LANDED in the list. Everything in this table is committed
on `feat/vm-translator`.

| Fix | Effect |
| --- | --- |
| Presenter wake gate counted re-takes as drains (`present/mod.rs`, `ef078b3`) | typed-character publish→wake 200–270 ms on 2 of 5 characters → median 0.13 ms, none over 50 ms |
| Host facts filled under the WinAPI lock (`host_facts.rs` + `HostParkReason::Sleep`, `e27fbff`) | `presenter_max_ms` 88–136 → 0.08–0.49; GUI init pays the prefetch (cold ~199 ms, warm ~26–29 ms) |
| Heap/shadow-map frame walk answered in O(1) (`5d96b84`) | `heap-map`/`shadow-map` 0.44→0.01 ms each; ~0.9 ms off every run's init |
| Misaligned locked RMW run on the host (`ae6606c`, `a380472`) | `mt_atomics` fallback steps 9375→0, hv runs 9378→3128 per worker; aligned locked RMW was already lowered (LSE atomics) — only the misaligned form ever fell back |
| `ipa_of` window scan → BTreeMap (`a36040a`) | O(#windows) per page → O(log n) |
| Peer invalidation scoped to changed ranges (`d06dd6e`) | a peer's code drop no longer discards the whole translation cache (DOOM's 21 full drops / 12 s) |
| `ret` sentinel tested inline, not by faulting (`60c4ae4`) | `cpp_threads` shadow-guard faults 27→0; the 40%-of-exits storm loses its round trip |
| Worker engines in the profile report (`328c9ba`) | `mt_stress`'s hidden ~20 ms now visible (`workers: … busy_ms≈17-22`) |
| Intern-before-clone on the API stop path (`39d6f42`) | charged/soft stops stop allocating on the hit path |
| `pe-file-read` split from soft-API preplant + stat-then-fill read (`a77febe`) | phase 0.23→0.04 ms (crt_hello), 0.29→0.14 ms (7za) |
| ReadFile/WriteFile hold the open-file borrow across the call (`888e6a1`) | 7z hash `readfile` handler 73→66 ms; per-call hash lookups 4→3 / 5→2 |
| Font metrics cache (`5d5506f`) | repeat `EnumFontFamiliesExW` in one process costs 0 ms on pass 2 (the once-per-process micro is unchanged by design) |
| Focus read from the mirror (`7aaed1e`) | key/wheel/raw-input handlers no longer take the WinAPI state lock for focus |
| Spare-buffer pool for present hand-backs (`f8a34db`) | no per-frame `vec![0; n]` alloc + memset when the host holds the previous frame |
| `vm:` counters in the `WIE_RUNTIME_PROFILE` report (`320e56a`) | VM boundary counters no longer need `WIE_VM_STATS=1` (`run_ns` still gated — see `VmStats`) |
| Slice deadlines in translated code (vtimer, `arm_slice`) | an exit-less loop is interruptible again: Ctrl+C on a `for(;;){}` guest lands in **0.13 s** (was a hang needing `kill -9`); `long_loop` unchanged at ~109 ms, 2 slices. It also got DOOM Retro its first frame — see [where-time-goes.md](where-time-goes.md) |
| Adaptive acquisition of the shared WinAPI lock (`lock_timed`) | `mt_stress` lock wait **9.84 → 0.83–1.11 ms**, wall **26.9 → 19–20 ms** (5 runs), presenter wait unchanged at 0.00 |
| Headless link line: `gui` cargo feature (`a4452f8`) | headless `otool -L` 16 frameworks → 3; `wie --help` −1.1 ms. **Reverted 2026-12-07**: WIE always ships the GUI, so the feature and the headless build were removed |

Skipped or rejected, with the reason:

| Item | Why |
| --- | --- |
| Bridge removal for a *forwarded* control | the round trip is the guest's own subclass proc (`CallWindowProcW` 336× per 20 typed chars); skipping it saves ~24 µs a message and drops guest code — rejected with numbers, pinned by `9119ec2` |
| Loopback `connect` 8-15 ms | native C repro of the identical sequence costs the same (first successful same-process connect per process on macOS); pre-warm measured no win and a warm thread can hang in `connect()` |
| wgpu `TextureView`/`CommandEncoder` reuse | `CommandEncoder::finish` consumes the encoder and wgpu-core builds a fresh texture per `get_current_texture` (`078c970`) |
| Unit-to-unit chaining, SHA-NI/AVX translation, GL rasterizer SIMD | real projects, not fixes — they stay open below, chaining with the measurement that showed it is already in the translator |

The first two landed fixes move cost rather than delete it, which is why §2
(`init_ms`) matters: the init budget grew by the font/language/name prefetch,
and every small guest waits for it.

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

### 1. Headless runs load the GUI world: ~7 ms of pure spawn tax per run — LANDED (`a4452f8`), cheaper than estimated

`./target/release/wie --help` took ~7 ms wall on the GUI-linked binary; a
libSystem-only floor binary takes ~4.9 ms, so our unique tax was ~2-4 ms. The
dlopen-shim idea was wrong twice over: the AppKit call sites are objc2-based
(not manual `extern "C"`), and the frameworks enter the link line through
winit/muda/rfd/wgpu's own `#[link]` attributes. What landed instead is a
`gui` cargo feature that gated the windowed subtree and the native panel
bridges. It was removed on 2026-12-07: WIE is not meant to exist without its
GUI, so every macOS build links the frameworks and pays this spawn tax.

Measured on this macOS 26 build (dyld now preloads ~600 images — Metal
included — into *every* process, so our link only uniquely forced ~40):
headless `otool -L` 16 frameworks → 3, `wie --help` 7.76 → 6.68 ms (−14%),
`crt_hello` process wall 10.19 → 9.24 ms. The original "~5-6 ms" estimate came
from an older macOS whose dyld did less preloading — on today's OS the
per-spawn win is ~1 ms, and the OS baseline (~4.7 ms exec+dyld floor) is
outside our reach.

### 2. `init_ms` ≈ 2.5 ms — the micro-suite's second-biggest cost

Per-run mean of `init_phases` over the sweep (67 runs):

| phase | ms | fix direction |
| --- | ---: | --- |
| `backend-open` | 0.62 | hv VM create + vCPU bring-up + sysreg (`Vm::bring_up`, `hv.rs`) — nothing to pool across processes, but the upper-memory (`SHADOW_BASE`/`CODE_BASE`) assertions and per-slot setup can go lazy |
| `heap-map` | 0.50 → **0.01** | **LANDED (`5d96b84`)**. `mem_map` of the **512 MiB** process heap (`memory.rs:131`) paid for `sync_host_protect`'s own fast-path check `span_all_frames_default_rw` (`mem/arena.rs:345`), which walked **every 16 KiB host frame** of the span (32768 iterations × arena lookup + `host_prot` hash lookup) to prove nothing was ever tightened. An arena with an empty `host_prot` cache has never had a frame tightened, so the walk is now skipped per arena; an arena holding a tightened frame still gets the exact per-frame walk |
| `shadow-map` | 0.49 → **0.01** | same 512 MiB region, same fix |
| `pe-file-read` | 0.40 → **0.04** | **LANDED (`a77febe`)**. Two findings: the phase timer had started before the 156-row soft-API preplant (that work now reports as its own `soft-api-preplant` phase, 0.12–0.20 ms — the remaining lever), and the read itself swapped `std::fs::read`'s grow-and-shrink for a stat-then-fill read (`read_pe_bytes`) |
| `vfs-wad-stage` | 0.20 | staging copy per run |
| `seed-skeleton` | 0.17 | guest seed skeleton writes |
| `stub-planting+accelerators` | 0.16 | in-guest stub planting |
| `host-facts` | **0.00 console, 25.5-29.2 GUI** | the font scan, the UI-language probe and the host names, prefetched here by `e27fbff` instead of under the WinAPI lock. Gated on the guest importing a GUI library, so a console guest pays nothing; a GUI guest pays the same work it used to pay mid-handler, before anything can block behind it |

Target: heap/shadow maps + PE read alone are ~1.4 ms of the ~2.5 ms; getting
to ≤1 ms init doubles the perceived speed of every small guest. `host-facts` is
a different kind of line — it is a GUI-only, once-per-process cost that used to
be a stall, and it is not in the 2.5 ms mean above (that mean is console
guests).

### 3. VM fallback exits cost ~1.3 µs each; `lock inc [mem]` is the only fallback left — DIAGNOSED AND LANDED (`ae6606c`)

`WIE_VM_STATS`: `mt_atomics` steps **fallback instructions — every one of them
`Inc_rm32`** (3125 per thread), 9378 hv runs at 1.3–2.4 µs each. Every other
guest in the sweep: 0 steps.

The follow-up finding rewrote the premise: **aligned** locked RMWs were already
lowered to LSE atomics by the translator (`rmw.rs`/`general.rs`). The 9375
steps were the fixture's *misaligned* `lock incl G_SPLIT` (offset 14), which
faults the LSE atomic's alignment check and fell back to one iced step per
instruction (3 hv runs + ~40 register FFI calls each). An LDXR/STXR loop cannot
express a misaligned atomic either — exclusives fault on misalignment too — so
the landed fix is the host-assisted exit: the engine decodes the faulting
instruction and runs the whole locked integer RMW on the host under the memory
write lock, flags emitted in the translator's conventions. Result: steps
9375 → **0**, hv runs 9378 → 3128 per worker (only the alignment fault
remains, ~4 µs of svc round trip). `rmw_emulated` counters it in the report.

### 4. Host-stop boundary: 120–132 stops dominate exception/CRT micros

`cpp_*` micros: ~120–130 host stops each, emu 4.5–4.9 ms; `ucrt_coverage` 132
stops. Each stop pays save/restore + dispatch + re-entry at the measured
0.9–2 µs. Directions: fast-path more frequent CRT APIs through the in-guest
stub/accelerator lane (the `WIE_GUEST_HEAP/IO/MBWC` accelerators already exist
as the pattern), and shave the boundary constant (fewer register spills per
exit, cached dispatch state).

### 5. `EnumFontFamiliesExW` costs 21 ms in a single call — cache LANDED (`5d5506f`)

`font_enum`: 82% of wall inside one handler. `enumerate.rs:206` walks every
system family and calls `enum_family_metrics(&family)` per family
(`gdi32/font_system.rs:76`); each opens the face (`with_face_data`) and
computes ~95 glyph advances. The landed cache (`ENUM_FAMILY_METRICS`, keyed by
canonical family name — the value is fully determined by the read-only fontdb
at this lane's fixed selection, so it cannot go stale, and a negative result is
cached too) makes **repeat enumeration in one process free** — the real-app
case. The once-per-process micro keeps paying pass 1 by definition.

* Parallelize the per-family metric pass (the families are independent) — still
  open for the first-call cost.
* Defer metrics until the guest asks for `ENUMTEXTMETRIC` fields; many callers
  only want the LOGFONT name list — still open.

### 6. Loopback `connect` = 11 ms; `WriteFile` = 76 µs/call; `ReadFile` = 10 µs/call

* `ws2_echo` spends 68% of wall in **one** `connect` to an already-listening
  127.0.0.1 socket (`ws2_32.rs:589` — plain `TcpStream::connect`). Native is
  <1 ms. Investigate: socket options set by the handler, `WSAStartup` side
  effects, or the listener socket being created through a different path.
* 7z hash: 16385 `ReadFile` calls over 512 MiB. The per-call **String clones
  named here originally are stale** — `OpenGuestFile.path`/`host_path` have
  been `Arc` since `035e46d`, and `cached_streams` already stored
  `Arc<Mutex<File>>`. What remained per call was 4 `open_files` hash lookups
  (ReadFile) / 5 (WriteFile) plus cursor sync. **Fixed** in `888e6a1`: the
  streaming path now holds the open-file borrow across the call (WriteFile
  probes merged into one lookup) — back-to-back A/B on the same tree took the
  `readfile` handler total from ~73 ms to ~66 ms. Re-measure before
  attributing more to this path: handler totals move ~2× run-to-run on this
  host.
* 7z compress: 1391 `WriteFile` × 76 µs = 107 ms (2.3%). Cursor write-back is
  now part of the held borrow (`888e6a1`); remaining cost is the host write
  itself — write-behind cursor updates are the next lever if it matters.

### 7. Thread lifecycle: unattributed worker time, lock wait, vCPU churn

`mt_stress` (4 workers × 512 handler calls): wall 23.7 ms but only 0.5 ms is
accounted in the primary engine — `idle_residency_ms=20.6` hides the workers,
and `winapi_lock_wait: guest_ms=6.87` is contention on the shared WinAPI lock.
10292 hv runs at 0.94 µs are the worker-side boundary churn.

* **Report worker engines in `WIE_RUNTIME_PROFILE`** — **LANDED (`328c9ba`)**:
  `WorkerTimeStats` rides the worker hooks, and the report gains a
  `workers: emu_ms=… handler_ms=… park_ms=… stops=… busy_ms=…` line
  (`busy_ms≈17-22` on `mt_stress`). Per-engine walls overlap; the line says so.
* The shared WinAPI mutex — **LANDED**, and the measurement inverted the
  direction. Parking was already what the wait did (`std::sync::Mutex` parks a
  contended acquisition in the kernel), which is why 2048 dispatches across four
  workers cost **9.84 ms of wait and 19.6 ms of system time**: a park/wake pair
  is several syscalls, and a handler holds the lock for microseconds
  (`guest_max_ms=0.032`). `lock_timed` now spins 128 `spin_loop` hints before
  parking, so a microsecond hold is absorbed without leaving the caller's
  quantum and a long hold still parks (`mt_runtime.rs`, `LOCK_SPIN`). Measured
  on `mt_stress`, five runs: lock wait **9.84 → 0.83–1.11 ms**, wall **26.9 →
  19–20 ms**, `presenter_ms` unchanged at 0.000. The *other* half — the guest
  critical-section park (`CsWaitQueue::park_brief`, 14 yields then a 1 ms
  condvar timeout) — was measured the other way and left alone: parking
  outright (`mt_contention` 6.8 → 8.2 ms median) is worse than the yield burst,
  because those holds are longer than a spin can cover.
* Per-thread translation units are not shared — **measured, still open, and
  not yet worth sharing**. Per-engine `WIE_VM_STATS` on `mt_stress` shows each
  of the four workers translating 2566–2567 units in **0.05–0.08 ms**, so the
  ~7700 duplicate translations a machine-wide cache would remove are ~0.2 ms of
  a 20 ms run; 7z `a` is 565 units / 29.6 ms of 4.72 s (0.6%). The mechanics
  are known (`VmShared` already owns the address window, and a unit's words
  differ per slot in exactly two literal-pool constants — the lookup table base
  and the shadow-stack top), so the fix stays a copy-with-relocations step
  *when* a guest shows the cap.

### 8. Known VM constants worth attacking (from `next.md`, now with numbers)

On the last two bullets, [where-time-goes.md](where-time-goes.md) has the
mechanism-level evidence from DOOM Retro: the `ret` sentinel miss is a
hypervisor round trip per occurrence (40% of that guest's exits), and the
uninterruptible loop is why a 12-second profile needed `kill -9`.

* **call/ret = ~25 ns/hop** (`chain_hops`: 400k hops in ~10 ms ≈ 1.5×
  Rosetta) — the verified shadow stack. A fast path for the common
  leaf-function epilogue/prologue shapes, or shadow-stack batching. The
  *mismatch* half of this is **LANDED (`60c4ae4`)**: the spent-stack case no
  longer faults (see above), leaving the steady-state cost.
* **Misaligned atomics cost an exit each** — **LANDED (`ae6606c`)**, host-run
  instead of interpreted; the remaining cost is the alignment fault's svc
  round trip itself.
* **An exit-less loop cannot be interrupted** — **LANDED**: the vCPU's virtual
  timer is armed per leg (`Vm::arm_slice`, `WIE_VM_PREEMPT`) and its activation
  ends the run as `Exit::Slice`, with the vCPU parked on the next instruction.
  A `for(;;){}` guest now takes Ctrl+C in 0.13 s and dumps its profile (21
  slices in 1.05 s, one per 50 ms leg); `WIE_VM_PREEMPT=0` restores the old
  hang. `long_loop` is unchanged (~109 ms), so the arming costs nothing
  measurable. The slice is a wall-clock deadline, not an instruction count: it
  does not bound *how much* guest code runs between exits, only how long.
* **MMX and segment-prefixed string ops are interpreted** — with 0 fallback
  steps across the whole sweep after `ae6606c`, these are rare; leave until
  a real guest hits them.
* **2 GiB attach window / 64 vCPU slots** — capacity, not speed, today.

### 9. Software-GL rasterizer: 9.5 ms in six `glEnd` calls

`gl_quad`'s handler time is 73% of wall, `glEnd` alone 9.47 ms — the
immediate-mode software rasterizer (`opengl32`). Direction: SIMD per-span
rasterization, tile-parallel fill, and vertex batching across
`glBegin`/`glEnd` instead of per-primitive flush. Also matters for the D3D9
software renderer, which shares the rasterization story.

### 10. Minor, measured

* `mirror.rs:252` `ipa_of` linear scan — **LANDED (`a36040a`)**: `attached` is
  a host-range `BTreeMap`, lookup O(log n).
* CPUID does not advertise SHA-NI/AVX (nothing translates them; the leaf-7
  return is all zeros, so 7-Zip's dispatcher never takes a SHA path). Guest
  SHA-256 already runs at native *scalar* parity (294 MB/s guest vs 306 MB/s
  native scalar on the same 512 MiB), so advertising SHA-NI without translating
  it would be a cliff. Two findings size the remaining work, and both say the
  headline "10×" is not reachable per instruction:
  - **The ARM crypto extensions are present** (`hw.optional.arm.FEAT_SHA256` =
    1 on this M3) and two of the seven x86 instructions map 1:1 —
    `sha256msg1` ≡ `sha256su0`, `sha1msg2` ≡ dword-reverse ∘ `sha1su1` ∘
    reverse; `sha1nexte` is `sha1h` + `ins` + `add`.
  - **The round instructions do not map 1:1**: ARM's `sha256h`/`sha256h2` do
    *four* SHA-256 rounds each and take packed `(A,B,C,D)`/`(E,F,G,H)`, while
    x86's `sha256rnds2` does *two* and reads the message from `XMM0`
    implicitly. Emulating it lane-wise is ~25–30 NEON ops per two rounds —
    scalar parity, not a win. The win needs *pair fusion* (the guest always
    emits `sha256rnds2 xmm1,xmm0` then `sha256rnds2 xmm0,xmm1`), which is a new
    translator mechanism, not an instruction arm. AVX is worse: no 256-bit
    register file exists, and every dispatcher gates AVX on `XGETBV`, which no
    backend implements.
  So: `exec/` has no SHA arm either (the instructions are absent from *both*
  backends, and from the differential oracle), and the honest landing order is
  interpreter arms first (they are the oracle), then the translated pair, then
  measure `7za h -scrcsha256` before the CPUID bit goes on.
* `WIE_RUNTIME_PROFILE` has no VM counters — **LANDED (`320e56a`)**: a `vm:`
  line in the report carries runs/units/steps/faults/guard-faults/instructions
  (`run_ns` remains `WIE_VM_STATS`-gated; see `VmStats`).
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

Sweep scratch for the original profiling round lived in `/tmp/wie-prof/` and
has since been cleaned; the commands above regenerate everything (the 7z
corpus is `dd if=/dev/urandom of=<corpus>/rnd/r0.bin bs=1m count=512`).
