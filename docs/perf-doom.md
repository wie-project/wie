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

## 2026-11-30 (cycle 4) — where the last 4 fps is, and one claim retracted

Three measurements, none of them a code change. They redirect the next attempt
and kill two of my own hypotheses.

### The present path is not on the critical path

`WIE_DISPLAY=640x480` cuts the per-frame blit from 419 ms to 233 ms per 16 s run
(2 M pixels → 0.3 M) and moves the frame count not at all:

| run | frames / wall | fps | `blit_copy_ms` |
| --- | --- | ---: | ---: |
| 1726×1146 (natural size) | 517 / 16.64 s | 31.1 | 419 |
| `WIE_DISPLAY=640x480` | 506 / 16.42 s | 30.8 | 233 |

So `present` (0.85 s/run) and the `BitBlt` copy are **overlapped or off the
critical path**, and zero-copying the DIB into the presenter — the obvious next
idea — would buy nothing measurable. That lever is dead.

### The guest is not frame-capped; it is tic-paced

`vid_capfps 200` in the bottle's `doomretro.cfg` (`~/Library/Application
Support/wie/bottle/drive_c/doomretro.cfg`), i.e. effectively uncapped, so "we
are at DOOM Retro's own cap" is false. What paces it is the 35 Hz tic clock:

* per frame: 16.9 ms of guest work (`emu_ms`), 14.8 ms of the pump waiting for
  the next timer/message (`idle_residency_ms`), 1.2 ms of handlers, 1.6 ms of
  present — 32.2 ms against a 28.6 ms tic budget;
* the guest's work is well under the budget, so the residual ~3.6 ms/tick is
  **wake latency**: the pump sleeps until `next_timer_deadline` and the tic runs
  late by that much, every tic.

That is the next lever — sharpen the timer/message wake, which is worth up to
4 fps (31 → 35) and needs no guest change. It is not the emulator and not the
presenter.

### Retraction: short slices do not wedge the session

Cycle 3 reported that `WIE_VM_PREEMPT=2`/`4` "wedges the session". It does not.
With the profiler out of the picture, 12 s runs at 10/4/2 ms all exit cleanly
with a full profile dump (228/236/240 frames, `slices` 534/562/568) and the
guest retires a byte-identical 12,130,317 instructions in each. What actually
happens under `sample(1)` is separate and unexplained: 12 s runs at 2 ms exit
**status 0 with no profile block** (5/5), the same runs without the sampler
print it (3/3), and the process is gone by the time the harness SIGINTs, so it
is an early clean exit, not a hang. No loop, no root cause — left open, and
note that the default slice (10 ms) is unaffected.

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
