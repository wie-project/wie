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
