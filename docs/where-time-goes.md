# Where the time goes: Notepad and DOOM Retro

Measured 2026-11-29 on Apple silicon, release build, **VM backend only**
(`WIE_CPU=vm`; the JIT and the iced interpreter are out of scope here). The two
guests were profiled at the same time on one host at load 3–6, so absolute
latencies are upper bounds and the ratios are the part to trust. Every number
below is measured unless marked *inferred*. The sweep across every micro guest
and 7-Zip, with the cross-workload ranking, is in
[perf-backlog.md](perf-backlog.md).

How the numbers were taken:

```sh
WIE_RUNTIME_PROFILE=1 WIE_VM_STATS=1 WIE_INPUT_SCRIPT=/tmp/s.txt \
  ./target/release/wie run --gui <guest> < /dev/null
sample <pid> 8 -file /tmp/prof.txt      # host stacks while the guest runs
```

Input-script lines are `sleep <ms> | key <vk> | type <text> | click <x> <y> |
snapshot <file>`.

## Notepad (`real_exes/notepad.exe`)

Twelve seconds with five typed characters, against a control run with none.

| Number | Value | What it is |
| --- | ---: | --- |
| `emu_ms` | 7.78 ms (5.3 %) | Guest code execution |
| `handler_ms` | 138.62 ms (94.5 %) | API handlers |
| `init_ms` | 4.34 ms | Process start-up, end to end |
| `idle_residency_ms` | 11 786 / 11 943 | Parked on a condvar |
| `host_stops` | 2 164 (1 082 charged) | API stops, ~180/s |
| `present_ms` | 0.28–1.52 ms/frame | Guest surface to window, wgpu upload |
| `publish_ms` | 0.4 µs | Handing the frame to the presenter |
| `sendmessagew` | 101 calls, 120.20 ms | ~1.19 ms/call |
| `callwindowprocw` | 158 calls, 5.75 ms | Guest wndproc re-entry |
| `getmessagew` | 378 calls, 2.54 ms | Message pump |
| `winapi_lock_wait` | `presenter_ms=0.32-5.2`, max 0.08-0.49 | Worst single acquisition (was 88-136 before the fix) |
| Per typing char | +14 `SendMessageW`, +14 `CallWindowProcW`, +3.2 `Dispatch`/`GetMessage`, ~97 stops | Call counts |
| Per typing char | 0.20–0.35 ms guest, ~0.5 ms handlers | Work |

### Where the time goes

1. **Guest execution is 5 % of accounted time.** Started fast because start-up
   is 4.34 ms of that; nothing here is a translation or VM-exit problem. On
   Notepad the VM does 1 070 runs and translates 43 units in twelve seconds.
2. **The keystroke's frame is dropped.** 0 of 35 publishes woke the presenter
   within 50 ms, and the character-to-pixels gap split as 1.36, 208.08, 268.04,
   0.47, 0.96 ms: two of five characters waited a fifth to a quarter second.
   The presenter wakes on its own timer mid-dispatch, takes the pre-paint frame,
   logs "skipping unchanged", and the coalesced publish 0.3 ms later does not
   wake it again — the character appears on the next caret-blink repaint
   (530 ms cadence, which is also why an idle Notepad still publishes ~2
   frames/s).
3. **One handler holds the state lock for ~90–103 ms at start-up.** `WinApiState`
   sits behind one `Arc<Mutex<_>>` (`wie-winapi/src/state/mod.rs:403`) and the
   guest holds it for the whole handler
   (`wie-runtime/src/session/pump.rs:857`). The long holds are first-touch host
   work — `db.load_system_fonts()` (`wie-winapi/src/gdi32/font_system.rs:28`),
   `Command::new("defaults")` (`wie-winapi/src/user32/lang.rs:253`),
   `scutil`/`hostname` (`wie-winapi/src/kernel32/misc/identity.rs:15,42`) — plus
   `Sleep(n)` under a park policy (`kernel32/misc/mod.rs:605`), which sleeps
   *with the lock held*, and a D3D9 read-back rendezvous that can wait 2 s
   (`d3d9/capture.rs:644`). It is one-shot, not per-keystroke, but a key pressed
   during it is not even queued: the key handler's first act is
   `focus_window()` → `lock_state()` (`wie-cli/src/gui/app/input_events.rs:116`,
   `session/window/mod.rs:96`).
4. **A character costs 14 round trips through the emulator.** `SendMessageW`
   does not call the guest wndproc: it returns `GuestCallbackRequested`
   (`user32/message/mod.rs:246`), the pump pushes a pending callback
   (`pump.rs:260`), installs a frame under the lock
   (`guest_callback.rs:70`), re-enters the engine as a new quantum, then
   re-locks twice to complete (`pump.rs:322,363`). The WM_CHAR path nests that:
   the EDIT control's handler raises another callback while one is in flight, so
   Notepad's wndproc runs *inside* the EDIT's WM_CHAR and sends ~5 `SB_SETTEXTW`
   of its own (`user32/controls/mod.rs:1241`). Each call also clones the export
   library/name before the interning lookup (`pump.rs:229`).
5. **The presenter burns its wake-ups in AppKit timers.** 47 % of presenter
   samples are `mk_timer_arm`/`mach_msg`/`kevent_qos`; no Metal, wgpu or memcpy
   frame appears in the top eight. Present itself is cheap — the frame is
   *moved* into an `Arc` and uploaded from a borrowed slice
   (`present/mod.rs:1056`, `gui/present_wgpu.rs:638`).

### What to fix, in order

**Fixed and landed** (`ef078b3`, `e27fbff`), with the measurement that closed
each:

1. **The dropped frame was the gate.** `take_frame` counted every take as a
   drain, including the ones that hand back a frame the host already presented —
   and the presenter re-takes the slot on every redraw it is asked for, so each
   caret blink pushed `taken_seq` past `published_seq` and the next publish's
   wake was suppressed while nothing was pending. A slot now remembers that it
   was handed out and the gate compares `taken >= prev`.
   **Measured**: publish→wake median **0.13 ms**, worst 15.9 ms (first paint),
   none over 50 ms in 19 publishes — against **0 of 35** waking at all before.
2. **Host-only first-touch work is off the lock.** The font scan, `defaults`,
   `scutil`/`hostname` now fill at session init
   (`wie-winapi/src/host_facts.rs`, a `host-facts` init phase), and `Sleep`
   hands its wait to the runtime as `HostParkReason::Sleep` instead of sleeping
   with the lock held.
   **Measured**: `presenter_max_ms` **88–136 → 0.08–0.49** over three runs. GUI
   init grows by the prefetch (cold ~199 ms, warm ~26–29 ms) — the same work,
   moved where nothing waits behind it.

**Rejected, with the numbers that refute it**

3. *Do not bridge a forwarded built-in control.* The round trip is the guest's
   own code: Notepad subclasses its EDIT, `EDIT_WndProc` sees every message and
   forwards the rest through `CallWindowProcW` — 336 of those per 20 typed
   characters, which is what keeps the title star and the Ln/Col readout
   honest. `dispatch_control_proc` already discriminates on `GWLP_WNDPROC`
   (`user32/controls/mod.rs:659`), so the only way to remove the trips is to
   skip the subclass, worth ~24 µs a message and silently wrong.
   `state/tests/subclass.rs` now pins both halves of the rule.

**Still open**

4. ~~**Read focus from the mirror** in the key handler~~ — **LANDED
   (`7aaed1e`)**: `GuestHandle::focus_window` now reads the mirror the way
   `window_at_in` does, so the key handler (`input_events.rs:116`), the wheel
   handler and the four raw-input lane callers never take the state lock for
   focus; the one `SetFocus` mutation site that never refreshed the mirror now
   rebuilds it in-handler (`user32/window/mgr.rs`).
5. ~~**Reuse the per-frame and per-callback allocations**~~ — landed in parts:
   the two pre-sized spares in the surface hand-back (`f8a34db`) and intern
   before cloning (`39d6f42`). The per-frame `TextureView`/`CommandEncoder`
   pair (`present_wgpu.rs`, the acquire branch of `present_inner`) is NOT
   reusable — both allocations are mandated by wgpu 30's API, not ours:
   `CommandEncoder::finish(self)` consumes the encoder (wgpu-30
   `api/command_encoder.rs:60`; there is no reset), and every
   `get_current_texture` hands back a FRESH `wgpu::Texture` resource
   (wgpu-core-30 `present.rs` constructs `resource::Texture::new` per acquire,
   plus an internal clear view of its own), so a view is bound to a texture
   that exists for one frame — a spare view keyed by texture identity would
   never hit. Both objects are small (the Metal view is an `Arc` clone of the
   drawable texture, not a GPU object); the measurable per-frame cost was the
   spare-buffer alloc+memset, which is gone.

## DOOM Retro (`real_exes/doomretro/`)

**It publishes frames now** — 47 of them in 11.9 s of a `-iwad freedoom2.wad`
run under `--gui`, with the `SDL_app` window created and `present_ms_last`
0.791 ms. This section is written against the *older* tree, which published
none, and the difference is one knob: the session was wedged inside a single
`hv_vcpu_run` that no exit interrupted, so the pump never serviced the video
path. Slice deadlines ([perf-backlog.md](perf-backlog.md) §8, landed after this
table) end that run every 50 ms; the same command under `WIE_VM_PREEMPT=0`
still publishes nothing and still ignores Ctrl+C.

The original two faults are behind the earlier "needs a real window" note in
[next.md](next.md): the guest wants `-iwad` (single dash; `--iwad` makes it call
`GetOpenFileNameA`, whose native panel blocks the pump), and with the WAD found
the guest still never presented. Both are worth keeping in mind before blaming
the emulator — but the frame now arrives without either changing.

The same command today, 11.9 s of it (compare with the baseline table below,
which is the pre-slice tree):

| Number | Value | What it is |
| --- | ---: | --- |
| `emu_ms` | 8 951.0 (99.4 %) | Guest execution — the video path is guest work, not handler work |
| `handler_ms` | 52.0 (0.6 %) | Was 527.3, most of it the `Sleep`-under-the-lock shape that `e27fbff` moved out |
| VM runs | 5 825 171 in 8 109.7 ms | 1.39 µs per run; not comparable with the 0.92 µs below, because the guest is now doing video work instead of faulting |
| Unit entries | 5 822 171 | 1.00 runs per entry: the sentinel storm is gone |
| Units translated | 1 017 in 96.4 ms | 0.8 % of wall |
| Guard faults | **0** | `60c4ae4`'s inline test, confirmed on the guest that motivated it |
| Demand faults | 976 | unchanged |
| Evictions | 22 | ~1.8/s, still peer invalidation |
| Slices | 45 | ~3.8/s, only the runs that would otherwise never return |
| `host_stops` | 85 044 (36 411 noisy, 6 111 charged) | API stops |

What the run costs anyway, 12 s of it:

| Number | Value | What it is |
| --- | ---: | --- |
| `emu_ms` | 9 254.4 (94.6 %) | Guest execution |
| `handler_ms` | 527.3 (5.4 %) | 501.0 of it one `Sleep`, 492.0 of it lock wait |
| VM runs | 8 760 868 in 8 074.2 ms | 0.92 µs per `hv_vcpu_run` |
| Unit entries | 5 819 453 | 1.50 runs per entry |
| Units translated | 967 in 90.1 ms | 0.77 % of wall |
| Cache | 345 444 words of 4 194 304 (8.2 %) | 16 MiB per slot |
| Evictions | 21 (~1.75/s) | Peer invalidation, not capacity |
| Demand faults | 975 | Only demand faults are counted |
| `host_stops` | 79 924 (34 742 noisy) | API stops |
| Exit mix (`WIE_VM_TRACE`, 14 s) | 159 663 exits = 95 187 `call` + 64 476 fault | |
| Shadow-guard faults | **64 189 (99.6 % of faults, 40.2 % of exits)** | all into one address |
| One `ret` site | 0x14013cc34, 29 063 faults | plus 12 541 and 12 118 at two others |

### Where the time goes

1. **The exit path, not translation.** 30.8 % of guest-thread samples are Rust
   between runs (`enter_host` and friends) and 5.6 % is the `WIE_VM_STATS`
   clock read (`vm/hv.rs:1173`), so ~0.33 µs of each 0.92 µs run is host and
   ~0.59 µs is inside `hv_trap`. Translation is 0.8 % of wall.
2. **A `ret` that misses the shadow stack costs a hypervisor round trip.** The
   emitted `ret` finds the sentinel by *faulting*, so the guard is an exit:
   `is_shadow_guard` (`vm/hv.rs:1017`) then `reset_shadow_stack`
   (`vm/hv.rs:988`) then a retry, per occurrence (`vm/cpu_engine.rs:1214`).
   64 189 of these in 14 s is 40 % of all exits.
3. **After ~15 s a single run stops returning.** One `hv_trap` lasting ≥2 s with
   zero exits: the guest spins inside one translated unit and nothing cuts it
   short. That is the item
   [next.md](next.md) already lists — a loop with no exit cannot be interrupted —
   and it is why SIGINT goes unhonoured for 25 s and a 9-minute run needs
   `kill -9`.
4. **Boot is exit-bound, and a warm loop is not.** One run covers ≤ one unit,
   ~357 words, ≤240 guest instructions (*inferred* from cache words ÷ units),
   which is what makes the 1.50 runs per entry expensive.
5. **The 21 evictions are the wrong kind.** 8.2 % of the cache is in use, so
   these are full drops from a peer's invalidation generation
   (`vm/cpu_engine.rs:642` → `evict`), not capacity recycles — ~90 ms of
   re-translation in total.
6. **Two guest stubs are half the call exits.** 0x…b0 and 0x…c0 are 53 521 of
   95 187; the counts line up with `Enter/LeaveCriticalSection`,
   `SetFilePointerEx` and `ReadFile` (*inferred* — the binary is stripped).

### What to fix, in order

The 492 ms lock wait in the table above was the `Sleep`-under-the-lock shape and
went with `e27fbff`, so a parked guest no longer stalls the presenter; the
`handler_ms` figure is now that much smaller. Everything below is still open.

1. ~~**Get a frame.**~~ — **LANDED, and the cause was item 3**: the guest was
   not stuck in the video handlers, it was stuck inside one uninterruptible
   run, so the pump never serviced the present path. With slice deadlines the
   same command publishes **47 frames in 11.9 s** (`present_ms_last` 0.791 ms)
   and exits on Ctrl+C. The Dock tile test is now a real one too: the guest's
   icon has always been applied at startup (`gui/identity.rs`, logged as
   `Dock tile set … read back at the icon's size`, 256×256 for DOOM)، but the
   window that makes the tile worth looking at only existed once the guest
   stopped being wedged.
2. ~~**Inline the `ret` sentinel test** so an unmatched `ret` is a branch, not a
   fault~~ — **LANDED (`60c4ae4`)**, and confirmed here: **0 guard faults** in
   the run that measured 64 189 of them.
3. ~~**Make a step preemptible.**~~ — **LANDED**: every leg arms the vCPU's
   virtual timer for a 50 ms deadline (`Vm::arm_slice`, `vm/hv.rs`) and its
   activation ends the run as `Exit::Slice` with the vCPU parked on the next
   instruction; the next leg of the same guest address resumes there instead of
   re-entering the unit from its top. **Measured**: a guest whose whole body is
   `for(;;){}` took Ctrl+C in **0.13 s** and dumped its profile (21 slices in
   1.05 s) — under `WIE_VM_PREEMPT=0` the same run is unkillable without
   `-9`. `long_loop` is unchanged (~109 ms), so arming costs nothing. The
   deadline is wall clock, not an instruction budget: it bounds how *long* a
   run lasts, not how much guest code it retires.
4. **Chain unit to unit in translated code** — **already there, measured**.
   A translated unit emits a direct `b`/`bl` to any target it already knows
   (`a64/translate.rs:781`, `spec.known`) and an inline 64 K-slot lookup probe
   plus `br`/`blr` for the ones it does not, so the host loop only services
   edges that need it (translate, interpret, fault, hook, budget). The one
   host-side saving left — translate a lookup miss and re-run the same leg
   instead of returning to the loop — was implemented and A/B'd: **no
   measurable change** (a miss happens once per *unique* indirect target, so
   `runs`/`entries` do not move on `7za h -scrcsha256` or the micro guests) and
   reverted. The 1.50 runs per entry is stub runs (register-file uploads,
   TLB flushes) plus the `ret`-sentinel storm that `60c4ae4` removed, not unit
   boundaries.
5. **Make the two hot stubs cheap** — 53 521 of 95 187 call exits are two guest
   stubs around critical sections and file reads
   (`kernel32` handlers; the 15 362 `Enter`/`LeaveCriticalSection` calls in the
   profile are the same traffic from the guest side).
6. **Scope the invalidation, and share translations between threads** — the
   scoping landed (`d06dd6e`); the sharing is **measured and not yet worth
   it**: each `mt_stress` worker translates 2566 units in 0.05–0.08 ms, so the
   duplicate work is ~0.2 ms of a 20 ms run (see
   [perf-backlog.md](perf-backlog.md) §7).

## VM-wide, from both guests

| Item | Why it matters | Where |
| --- | --- | --- |
| Preemptibility | A step that never yields defeats budgets, Ctrl+C and profiling — **landed** (vtimer slices, §"What to fix" 3) | `vm/hv.rs` `arm_slice`, `vm/cpu_engine.rs` |
| `ret` sentinel as a fault | 40 % of DOOM's exits are one guard miss | `vm/cpu_engine.rs:1214` |
| Unit chaining | already in translated code; the host-side remainder measured at zero (§"What to fix" 4) | `a64/translate.rs:781` |
| Range-scoped invalidation | A peer drops its whole cache for one page's worth of change | `vm/cpu_engine.rs:631,642` |
| Instrumentation | `faults` counts demand faults only (`vm/cpu_engine.rs:1249`); `cpu_stats()` is `None` (`:1039`); the stats clock costs 5.6 % of a run | `vm/hv.rs:1173` |

The guard-fault storm was invisible until `WIE_VM_TRACE` was read: it is 0 in
`WIE_VM_STATS` because only demand faults are counted. Counting it, and putting
guest instructions per run in the report, is the cheapest fix here — it is what
turns the next investigation from a trace into a number.
