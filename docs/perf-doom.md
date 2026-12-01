# DOOM Retro: getting to 30 fps

Progress notes for the frame-rate push, newest measurement first. The
sweep-wide numbers behind the ranked fixes are in
[perf-backlog.md](perf-backlog.md) and [where-time-goes.md](where-time-goes.md).

Baseline command (12 s window, `-iwad freedoom2.wad` is the one that loads):

```sh
cargo build -p wie-cli --release
WIE_RUNTIME_PROFILE=1 WIE_VM_STATS=1 RUST_LOG=wiegui=info \
  ./target/release/wie run --gui real_exes/doomretro/doomretro.exe -- -iwad freedoom2.wad
# fps = frames_published / (wall_ms / 1000)
```

### Fetching the guest

Neither half is in git, and each comes from its own GitHub release:

```sh
./scripts/fetch.sh doomretro   # real_exes/doomretro/: exe, SDL2, doomretro.wad
./scripts/fetch.sh freedoom    # freedoom1.wad + freedoom2.wad beside the exe
cargo build -p wie-cli --release
```

`doomretro.wad` ships with the engine and is loaded automatically, but it is a
PWAD (DEHACKED and replacement graphics, no maps), so it is the second command
that makes the exe boot. FreeDoom stands in for the commercial WADs; a WAD you
own works just as well — put it in the same directory and name it in `-iwad`
(`freedoom2.wad` and `DOOM2.WAD` are the interchangeable pair, Doom 1's
`DOOM.WAD` loads different maps and so gives different numbers).

Both fetches are pinned and verified: the version is a constant in
`scripts/fetch.sh`, and the expected hash is read from the release itself — its
`digest` field, or for FreeDoom's 2024 release its `-CHECKSUM` asset — so a
replaced or truncated download fails before anything is unpacked. `--force`
re-fetches an app that is already present.

The run above is the VM backend, which is the default on Apple silicon; an
explicit `WIE_CPU=vm` turns "the hypervisor will not open" into an error
instead of the JIT fallback.

## 2026-11-30 (cycle 6) — the window is black: the fps numbers count frames nobody can see

Reported by the user ("the screen becomes black and I wait"), reproduced, and it
is two separate bugs. **Every fps figure above measures `frames_published`,
which counts frames the guest rendered and handed to the presenter — not frames
on screen.** Both of the following are true at 30 fps:

1. **The presented frames are empty.** `--gui --screenshot <bmp>
   --screenshot-on-frame N` dumps the guest's own buffer; at N = 40, 120, 200
   and 400 it is **1710×1041 of pure black** (one distinct colour, max channel
   0), on both the capture-stream and the legacy `WIE_CAPTURE_STREAM=0` present
   paths. So the guest's 30 frames/s carry no image.
2. **The presenter never draws.** `RUST_LOG=wiegui=debug` repeats
   `surface acquire skipped (timeout/occluded)` every ~100 ms from ~5.5 s in:
   `get_current_texture()` returns `Timeout | Occluded`, so
   `PresentOutcome::NotDrawn` and nothing reaches the drawable at all.

The window itself exists and is frontmost (`created host window hwnd=… title=DOOM
Retro`, 1726×1146, and the user's screenshot shows it), which is why this looked
like a performance problem: the session runs, the emulator is busy, and the
screen is blank.

Next step is therefore **not** performance work: find why the guest's buffer is
black and why the Metal surface refuses a drawable, in that order — a perfect
presenter would still show black.

### Instrumented: the pixels are empty before they reach the presenter

A temporary whole-buffer probe in `handle_bit_blt` (env-gated, removed) sampled
4104 dwords across the source DIB on every 16th blit for 14 s — 36 probes:

```
DEBUG-pix DIB shape n=0   src_va=0x1639285e0 stride=6904 w=1726 h=1146 top_down=true
          sampled=4104 nonzero=0 max_channel=0 first_row_nonzero=0
```

Same VA, same sane geometry, **every probe all-zero**, and the publish-time
probe agrees (`publish pixels tl=0 mid=0 br=0`). So DOOM's frames are empty
at the source, not darkened by our conversion.

Two leads from the same run:

* `CreateDIBSection` never logs in 10 s, so the blit source is *not* a DIB SDL
  created through that handler — the next question is which object supplies
  `src_va`, and whether `resolve_src_info` is falling back to a synthetic
  window-sized surface instead of the guest's selected bitmap.
* If it is the guest's own DIB, DOOM never writes to it: measure guest writes to
  that VA to tell "SDL does not draw" from "we resolve the wrong buffer".

## 2026-11-30 (cycle 5) — the guest sets the frame period; ~30.5 fps is its answer

Chasing 60 fps, then "max out this guest". Everything below is one 12 s window
at the natural 1726×1146 window unless noted, and every run in this session
sits in **29.4–31.7 fps** whatever is changed:

| lever | setting | frames / wall | fps |
| --- | --- | ---: | ---: |
| baseline | — | 493 / 16.16 s | 30.5 |
| frame cap | `vid_capfps 0` (uncapped) | 492 / 16.45 s | 29.9 |
| vsync | `vid_vsync on` | 497 / 16.19 s | 30.7 |
| park precision | `mach_wait_until` deadline | 430–496 / 15.2–16.2 s | 28.3–30.7 |
| park precision | sleep + 1 ms yield tail | 453–493 | 28.6–30.5 |
| preemption slice | 2 / 4 / 10 / 30 ms | 228–240 per 12 s | ~30 |

**What is established:** the guest *paces itself*. Instrumenting `Sleep`
(temporary, removed) show it asks for **`Sleep(10..12)` once per frame** — 85×
`ms=10`, 35× `ms=11`, 8× `ms=12` over 128 frames. A compute-bound loop does not
sleep at all; a loop with slack does.

**What does not move it:** the frame-cap cvar, vsync, either park-precision
variant, the preemption slice, and window size. The only lever that ever moved
the number was removing work while work was the limiter (`WIE_GUEST_HEAP=0` →
22.5 fps); with the guest heap in place it tracks 30.5 regardless.

### Two claims from the previous section, retracted

* *"The windowed run does 7× less work."* It does not. DOOM Retro renders at its
  own internal resolution and scales in the `BitBlt`; the windowed run only
  shrank the blit (419 → 103 ms) and total execution by 12 % (8.74 → 7.73 s),
  not 7×. The experiment did not vary the guest's render work.
* *"65 faults took 5.0 ms each, a separate bug."* They did not. The instrumented
  figure was the *leg* duration — a run that executes for milliseconds and then
  ends in a fault — not the fault-handling cost. Nothing anomalous there.

### What that leaves

The host's share of a frame is now ~4 ms (handlers 1.3, presenter 1.5, park
overshoot ~1) against the guest's own ~28 ms, and **every host lever worth
≤1 ms sits inside the ±1 fps run-to-run noise**, so none of them can be shown
to help. `~30.5` is what this guest gives on this host. Reaching higher needs
DOOM Retro to stop pacing itself, which is guest behaviour, not emulator speed.

### Tooling gap found and fixed

`[vm] legs` used to report 114,080 legs as `lookup=57 977 hook_stop=56 103` with
no `slice` bucket, while `[vm] slices=612` of them ended on the preemption
timer. `LegEnd` had no slice variant, so the largest single reason a leg ends
was invisible — and it is the bucket that holds the guest's real work. Added;
the same run now reports `legs (110 612): slice=612 lookup=55 941
hook_stop=54 059`, and the buckets sum to the total.

## 2026-11-30 (cycle 4) — the last 4 fps is frame pacing, and two of my claims retracted

Measured with temporary instrumentation (`[DEBUG-sleep]` in `handle_sleep`,
removed before commit): **the guest calls `Sleep(10..12)` once per frame** —
over 128 frames of a 10 s run, `ms=10` 85 times, `ms=11` 35, `ms=12` 8. That is
DOOM Retro pacing itself, and it is the whole of `idle_residency_ms`: not one
`WaitingForMessage` pump wait occurred in the run, so that field is park
residency inside `Sleep`, not the GUI loop's condvar wait.

So the frame is `16.9 ms of guest work + ~11 ms of self-imposed sleep`, i.e. the
guest is aiming at ~28 ms (~35 fps) and we observe 32.2 ms.

### Retraction 1: `vid_capfps` does not explain it

The bottle's config has `vid_capfps 200`, so the *cvar* is not the limiter; the
Sleep above is the pacing, and it is the guest's own arithmetic. (Note
`vid_screenresolution desktop`: the window is created at the host desktop size,
1726×1146, whatever `vid_windowsize` says.)

### Retraction 2: the present/blit experiment was void

`WIE_DISPLAY=640x480` does **not** resize a guest window that SDL created at the
desktop size — the log shows 1726×1146 in both runs, and the `blit_copy_ms`
delta (419 → 233 ms) was run-to-run variance, not an effect. Setting
`vid_screenresolution 640x400` in the bottle config is the real test, and it
leaves the window at 1726×1146 too (DOOM stretches its 640×400 buffer into a
desktop-size borderless window) with the frame count unchanged:

| render resolution | frames / wall | fps | `blit_copy_ms` |
| --- | --- | ---: | ---: |
| `desktop` (1726×1146) | 517 / 16.64 s | 31.1 | 419 |
| `640x400` | 530 / 16.72 s | 31.7 | 321 |

Pixel work is therefore not the wall at either size, and the earlier claim that
"present and BitBlt are off the critical path" was never established — the
experiment behind it did nothing. It is still *likely* (the presenter runs on
its own thread, `present_ms` is measured there), but unproven.

### Retraction 3: short slices do not wedge the session

Cycle 3 reported that `WIE_VM_PREEMPT=2`/`4` "wedges the session". It does not.
Without the profiler, 12 s runs at 10/4/2 ms all exit cleanly with a full
profile dump (228/236/240 frames, `slices` 534/562/568) and the guest retires a
byte-identical 12,130,317 instructions in each. What happens under `sample(1)`
at 2 ms is separate and unexplained: the process exits **status 0 with no
profile block** (5/5) while the same runs without the sampler print it (3/3).
It is an early clean exit, not a hang. No loop, no root cause — left open; the
default slice (10 ms) is unaffected.

### The sleep overshoot is real and worth nothing

The park is late: over 208 consecutive parks, 3855 ms requested took 4054 ms,
**+0.96 ms each**, one park per frame. Compensating it (`park_precise`: sleep to
a deadline in 1 ms steps, then yield) measured **no better** and possibly worse
— 28.6/29.9/30.4/30.5 fps against 29.4/30.5 for the bare `thread::sleep` — so it
was reverted. The likely reason is that the yield tail competes with the
presenter thread, which the frame rate is coupled to.

### What is actually left

Honest number, all runs in this session at the natural window size: **~30 fps,
spread 29.4–31.7**, mean 30.3. That is 87 % of the ~35 fps the guest paces
itself to, and the remaining ~3 ms/frame is host per-frame work, spread thin:
1.3 ms of handlers (0.8 of it the `BitBlt` copy of a 2 M-pixel frame), ~1.5 ms
of presenter time, per-stop dispatch, and the sleep overshoot above.

There is no single lever left in this direction. The next real win is a lower
per-frame cost **inside** the translated render loop, which the per-form
benchmarks say is already at Rosetta parity — or a smaller window resolution,
which is the guest's choice (`vid_screenresolution desktop`), not ours.

## 2026-11-30 (cycle 3b) — the guest heap becomes the default: 29.5 → 30.6–31.1 fps

`WIE_GUEST_HEAP` was opt-in, on the grounds that "the host freelist is cheaper
than the dual guest path in wall/CPU terms". For DOOM Retro it is the other way
round by a third, because a guest that allocates per frame pays two host stops
(~1.4 µs each) per allocation instead of ~20 ns of guest bump/size-class code:

| configuration | frames / wall | fps |
| --- | --- | ---: |
| clock landed, heap off (`WIE_GUEST_HEAP=0`) | 364 / 16.20 s | 22.5 |
| clock landed, heap on (`WIE_GUEST_HEAP=1`) | 471 / 15.96 s | 29.5 |
| heap on **by default** | 517 / 16.64 s | **31.1** |
| heap on by default, repeat | 493 / 16.10 s | **30.6** |

**Landed:** the default is on; `WIE_GUEST_HEAP=0` selects the host freelist as
the ablation arm. Flipping it exposed two places where the accelerator did not
match the host handler, both fixed here rather than papered over:

* **Double free.** `HeapFree` of an already-freed block must return FALSE and
  set `ERROR_INVALID_HANDLE`. The stub zeroes the size header on free, but that
  path fell back to the host heap, which has no record of a block the stub
  allocated — so it returned success. It now reports `ERROR_INVALID_HANDLE` and
  returns FALSE itself (`micro-exes/winapi_heap` stage 9/10).
* **`HeapAlloc(h, 0, 0)`.** The stub returned NULL with a comment claiming it
  matched the host; the host returns a freeable pointer, as Windows does. It now
  allocates a one-byte block (stage 11).

Both were caught by `./scripts/run-micro-suite.sh` the moment the default
flipped — the suite is the gate that keeps the accelerator honest.

### Where it stands

30 fps reached and held across runs (30.6, 31.1). The guest is now
self-paced: its own frame budget is 28.6 ms (35 fps) and the remaining ~3 ms per
frame is host overhead (present 0.8–0.9 s per run, handlers 0.6 s per run,
`blit_copy` 0.4 s per run). The emulator is no longer the wall.

## 2026-11-30 (cycle 3) — the guest clock advances inside the guest: 19.8 → 22.5 fps (29.5 with the heap lane)

Cycle 2 left the clock gating bounded by the slice rather than removed. This
cycle removes it, and the measurement says the remaining wait was real:

| configuration | frames / wall | fps | slice-bounded runs |
| --- | --- | ---: | ---: |
| heap off, table clock (cycle 2) | 321 / 16.25 s | 19.8 | 113 |
| heap off, counter clock | 364 / 16.20 s | **22.5** | 71 |
| `WIE_GUEST_HEAP=1`, table clock | 428 / 16.19 s | 26.4 | 700 |
| `WIE_GUEST_HEAP=1`, counter clock | 471 / 15.96 s | **29.5** | 604 |

**Landed:** `GetTickCount` / `GetTickCount64` / `timeGetTime` /
`QueryPerformanceCounter` are now in-guest stubs that read the hardware counter
(`rdtsc`) and scale it, instead of loading a host-written table slot:

```text
rdtsc ; shl rdx,32 ; or rax,rdx ; mov rcx, <2^64/counter_hz scale> ; mul rcx ; mov rax,rdx ; ret
```

The table form can only move when the host refreshes it, i.e. at a leg
boundary; a guest polling it in a frame limiter therefore cannot see time pass
until the run ends, and burns a preemption slice per wait. That is why the frame
rate tracked the slice length (cycle 2's table) and why it rises when the clock
stops depending on the boundary. `rdtsc` is `mrs x0, cntvct_el0` in the VM and
the same 24 MHz host clock in the interpreter (`crates/wie-cpu/src/clock.rs`),
so both backends pace identically; `WIE_FIXED_CLOCK=1` keeps the frozen table.

**Semantics change, deliberate:** these four APIs now report time since the
counter's origin (host boot, as Windows does) rather than since session start.
Only differences are meaningful to a guest, and the counter has no epoch.
`GetSystemTimeAsFileTime` is wall time and keeps the table.

### What the remaining 4 fps is

Per frame at 29.5: 16.4 ms of guest execution, 16.3 ms of `Sleep(1)` parks
(`idle_residency_ms`), 1.1 ms of handlers and 1.2 ms of present. The guest is
*pacing itself* — its own frame budget is 28.6 ms (35 fps) and 12.8 ms of the
16.4 is render work bounded by the slice. So the wall is now
`guest frame budget (28.6 ms) + host overhead per frame (~5 ms)`, and the
levers are the ones that shrink the host side, not the emulator.

## ## 2026-11-30 (cycle 2) — the virtual clock was gating the frame limiter: 6.5 → 16 fps

The stop mix is not critical sections at all. Recording the stop *addresses*
(`[vm] hot stops`) names them:

```
[vm] hot stops (5823928 entries, 137 slots in use):
[vm]   0x7000000000b0 entries=2894207 share=49.7%   <- HeapAlloc  (id 11)
[vm]   0x7000000000c0 entries=2885652 share=49.5%   <- HeapFree   (id 12)
[vm]   0x700000000120 entries=16923   share=0.3%    <- LeaveCriticalSection
[vm]   0x700000000110 entries=16923   share=0.3%    <- EnterCriticalSection
```

So it is **~361 k malloc/free pairs a second** through the host boundary.
Turning on the existing in-guest heap lane (`WIE_GUEST_HEAP=1`) drops the legs
from 11.6 M to 104 k and the stops to 51 k, which takes 105 → 128 frames
(+22 %) — real, but it exposed the real wall:

* With the heap in-guest, `run_ms` is 11.65 s over **54 150 runs**: the guest
  now runs *long* stretches, so the cost is no longer the boundary.
* Frames do not scale with pixels (`WIE_DISPLAY=640x480` renders the same
  frames as 1726×1146), and `WIE_FIXED_CLOCK=1` stops the guest dead at 2
  frames. Both point at the same thing: **the guest is waiting on a clock, and
  our clock only advances when a leg ends.**

`SessionPumpHooks::prepare_quantum` refreshes the in-guest clock table on every
leg, and a leg ends at the slice deadline. At the old 50 ms default, DOOM
Retro's frame limiter overslept by up to 50 ms per frame:

| slice | frames / wall | fps |
| --- | --- | ---: |
| 50 ms (old default) | 105 / 16.1 s | 6.5 |
| 10 ms | 226–232 / 14.3 s | **15.8–16.2** |
| 5 ms | 211 / 14.1 s | 15.0 |
| 2 ms | 227 / 14.2 s | 16.0 |

**Landed:** the slice default is 10 ms. `long_loop` is unchanged (92–110 ms
against a 550 ms budget), so the extra pump visits cost nothing measurable.

**Landed with it, and this one is a correctness fix:** 5 ms and 2 ms used to
*wedge* the session (no frames, no profile dump). The parked slice state
survived legs that had not come from a slice, so after the pump dispatched a
handler and re-entered at an address it meant to **re-execute**, the engine
resumed at the parked host word and skipped the instruction. `slice_live` now
drops the park on any other leg end; the short slices run, which is how the
table above could be measured at all. The 50 ms default was hiding this.

**Tried and reverted:** `WIE_DISPLAY=WxH` (a fake display-size knob) — the
frame count does not follow the pixel count, so it buys nothing.

### Next lever

The clock gating is now bounded by the slice, not removed: any guest that
waits on `GetTickCount`/`timeGetTime` still pays up to 10 ms of oversleep per
wait, and the refresh itself is a guest-memory write per leg. The real fix is
an **in-guest clock**: the stub reads a hardware counter (the translated
`rdtsc` already reads the virtual counter at EL0) and computes milliseconds in
guest code, so no leg boundary is needed for time to pass. That also removes
the refresh from `prepare_quantum`. Then the remaining in-guest heap toggle
(default off, +22 % when on) should be re-examined on the micro-suite's CPU
wall before flipping.

## 2026-11-30 — the wall is the API stop, not translated code

**Baseline: 47 frames in 11.9 s (3.9 fps); 109 in 17.2 s (6.3 fps).** Handler
time is 0.7 % of wall and `run_ms`/`emu_ms` is 93 %, i.e. the time is inside
`hv_vcpu_run`.

### What the new counters say

`WIE_VM_STATS` now prints a leg-end split and a hot-unit sampler (`vm/hot.rs`):
a leg is one `run_until_stop` call, and every leg ends in exactly one bucket.

```
[vm] legs (5824904): lookup=5824904 hook_stop=5822793 unreadable=0 violation=0 normal=0
[vm] ~1040688060 guest instructions (~178.6/run, entered-unit estimate)
[vm] hot units (5827388 entries, 582 slots in use):
[vm]   0x14013cc34 entries=2891766 share=49.6% insns/unit=63  insns=182181258
[vm]   0x14013b16c entries=2885661 share=49.5% insns/unit=293 insns=845498673
```

* **No leg ends normally.** Every one ends on a lookup miss or a hook stop, so
  the guest stops at an API stub about **970 000 times a second** and every
  stop is one `hv_vcpu_run` (~1.4 µs) plus a dispatch.
* Two guest addresses own 99 % of the entries. `WIE_VM_TRACE` shows their exits
  are `call 1 x16=0x700000000110/0x120/0xb0/0xc0` — the fake-API addresses of
  **EnterCriticalSection, LeaveCriticalSection, HeapAlloc, HeapFree** (ids 17,
  18, 11, 12). So ~47 % of the stops are critical-section traffic and ~36 % is
  heap traffic, with ~178 guest instructions between them.
* `host_stops` in the report said 85 780 for the same run: it counts only the
  charged/noisy dispatch lanes, so it under-reports by ~68× and hid this. Left
  as is (it is a dispatch-accounting figure), but do not read it as "the guest
  made 85 k API calls".

### Why the instruction mix is not the problem

Measured per-form costs on this host (`micro-exes/instr_bench/run.py` with the
packed-float and conversion rows added): the whole pessimistic set is at Rosetta
parity — `addps` 0.65 ns, `mulps` 0.98, `maxps` 0.48, `cvttps2dq` 0.11,
`cvtdq2ps` 0.05, loads 0.07, stores 0.11 — and the only pathological forms are
`pshufd $immediate` (0.35 ns, 3.2× native, 7.6× for `$0`), `cvtss2si`/
`cvttss2si` (0.73 ns, 4.3×) and `shufps` (2.36 ns, 2.4×). A DOOM-shaped loop
emits 1.4–1.8 A64 words per x86 instruction, and the whole binary averages
**1.49** — about 0.3 ns per guest instruction.

So 178 instructions of a unit should cost ~60–90 ns, and the leg costs
**1.4–2.0 µs**. 95 %+ of the wall is the boundary.

Measured boundary cost, independent of the body: one run plus one output stop
is **3.3–3.5 µs** on the VM against **0.19 µs** on Rosetta (same guest, 1 × 1 M
iterations rebuilt with `ITERS=1, PASSES=200`).

### What was tried and reverted

Coalescing the lookup miss into the hook stop (returning the stop from the
`EXIT_LOOKUP` arm instead of looping once more) changed nothing measurable:
`runs ≈ entries` already, so the miss was the *only* round trip per stop. The
extra loop iteration costs a `flags()` read, not a run.

## The plan, ranked

1. **Take the four hot APIs off the host boundary.** The repo already has the
   lane: in-guest stubs (`guest_stubs`) that run the operation as guest code so
   the guest never stops. Uncontended `EnterCriticalSection`/`LeaveCriticalSection`
   is a `lock cmpxchg` on the guest's `RTL_CRITICAL_SECTION` plus an owner TID;
   `HeapAlloc`/`HeapFree` for small sizes is a per-thread bump/size-class
   allocator. This attacks ~83 % of 970 k stops a second, i.e. most of the wall,
   and it is the same shape as the existing `WIE_GUEST_HEAP`/`IO`/`MBWC`
   accelerators. Expect the single biggest win here; it needs a contended-slow
   path that still stops, and a `HeapReAlloc`/`Free` story for pointers the
   guest free-mixes with the host heap.
2. **Make a stop cost less.** 1.4 µs for an exit + dispatch is 3–7× a native
   syscall; the boundary constant is the same one `perf-backlog.md` §4 tracks
   (fewer register spills per exit, cached dispatch state, no `Instant::now`
   unless profiling).
3. **Batch the heap.** If (1) is too invasive, an in-guest `HeapAlloc` that only
   serves sizes ≤ some threshold from a guest-side pool removes ~36 % of stops
   with no locking question at all.
4. **Trim the three slow forms** (`pshufd` index vector → a 128-bit literal-pool
   entry; `shufps` lane `ins` chain → `zip1/zip2`; `cvtss2si`/`cvttss2si` →
   `fcvtzs` + clamp). Single-digit percent, but cheap and isolated.
5. **`Floating-point x87 mismatch**: `fildl`/`fistpl` disagree with Rosetta on
   the stored bytes (`instr_bench` prints `RESULT MISMATCH: x87_fild_fistp`).
   Not a DOOM path; worth its own ticket.

## Open questions

* Which of the four APIs carries the 178-instruction body between stops? A
  `WIE_VM_TRACE` window plus the guest's own symbols (the binary is not
  stripped for SDL2.dll, but doomretro.exe is) would say whether the guest is
  doing real per-span work or spinning in a retry loop we provoke.
* Is the guest's frame rate bound by its own `SDL_Delay`/vsync wait? At 3.9 fps
  with 99 % of wall in guest code, no: it is compute-bound on our boundary.
