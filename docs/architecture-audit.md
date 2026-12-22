# Architecture audit: what stands between WIE and native speed

Tree: `80959fde` on `feat/wine-primordial-dlls`, December 2026. Test program: VSCodium 1.143 (Windows x64).

## Status, 22 December 2026

The plan below is carried out, except where this section says otherwise. The rest of the document is the audit as it was written, so its "Today" paragraphs describe the tree before the changes.

VSCodium 1.143, optimisation level 1 build, AC power, medians with the range. "WIE now" alternated with native, with identical settings on both sides. "Before the plan" alternated with "now" in separate rounds; in those rounds "now" launched in 2.04 s.

| Scenario | Native | Before the plan | WIE now | Now / native |
|---|---|---|---|---|
| Launch to workbench | 0.66 s (0.65–0.68) | 2.48 s (2.44–2.51) | 1.74 s (1.71–1.78) | 2.6 |
| First Ctrl+N | 50 ms (31–51) | 205 ms (203–231) | 192 ms (160–202) | 3.8 |
| Later Ctrl+N | 34 ms | 81 ms | 64 ms | 1.9 |
| Key to paint | 20 ms | 19 ms | 21 ms | 1.0 |
| Scrolling 10,000 lines | 60 fps, worst frame 18 ms | 59 fps, 53 ms | 60 fps, 28 ms (one frame of 34 ms in six runs) | 1.0 |
| Idle CPU | 3.0% | 4.7% (two rounds) | 1.3% (two rounds) | 0.4 |
| Memory | 864 MB | 2785 MB | 1268 MB | 1.5 |

Typing, scrolling and idle match native. **Launch and Ctrl+N do not.** Earlier notes put launch at about 2x native; that was wrong, because the native profile showed the Welcome page and WIE's did not. The idle rounds still had that difference. WIE's window also has a quarter of the pixels (scale factor 1 against 2), which favours WIE in scrolling and memory.

### What each change did

| # | State | Result |
|---|---|---|
| 1 | done | Critical section pair 3.7 µs to 5 ns, `InitOnceBeginInitialize` 2.3 µs to 2 ns, `CharUpperW` 2.4 µs to 3 ns |
| 2 | done, differently | One cache per guest process. Launch 2.62 to 2.28 s, CPU 17.8 to 16.1 s, memory 2970 to 2542 MB |
| 3 | done in part | One lock acquisition per stop, or none; host file work runs without the lock. The state is **not** split into domains |
| 4 | done in part | One inbox per thread, no polling slice left. `WaitOnAddress` round trip 23 to 3.2 µs in one test program (the 490 µs below come from another), idle CPU 5.2% to 0.5% (battery, one build against the previous). The waker does **not** complete the call for the waiter |
| 5 | done | One handle table; speed unchanged, about 900 lines fewer |
| 6 | done | An import keeps its handler; no name is compared on a call |
| 7 | **not done** | See below |
| 8 | done, and more | Files are read through their descriptor, stored translations are used where their file is mapped, and guest processes share unwind tables and the program file. WIE's heap at launch went from about 949 to 410 MB |
| 9 | done | One run loop and one wait function, about 1,900 lines fewer |
| 10 | done in part | SIMD loops about 20% faster. Calls and branches are unchanged |

Two costs that the audit did not name turned up on the way. A code cache listed every instruction, and now lists units. `VirtualAlloc` moved a 40 KB diagnostic buffer on each call, and a commit now takes 3.4 µs instead of 13.

### Where the work left the plan

- **Change 2** uses one shared translation table and keeps the per-CPU data behind `tpidr_el0`, not one page table per CPU: names that differ per CPU were the only obstacle, and a register removes them more cheaply. There was no `WIE_` switch, because both designs side by side would have doubled the code to keep right. One hazard was not foreseen: a CPU can fetch a word before the write to it is visible, and stop on an undefined instruction. The host recognises that case, flushes the word and goes on.
- **Change 3, domain locks.** Most of the gain came from taking the lock less often. In a launch profile the lock is now held in many short pieces; the longest holder, `LoadLibraryExW`, accounts for about 60 ms per launch. The criterion "eight threads must beat one" is **missed by a little**: `SetEvent` reaches 0.87 M/s on one thread, 1.26 on two, 1.34 on four and 0.84 on eight (0.74, 1.00, 0.90 and 0.49 before). Giving the handle table its own lock is the way to pass it.
- **Change 4, direct completion.** A woken thread re-runs its call. That is one more stop, about 1.4 µs, against the 5 to 50 µs of the thread switch.
- **Change 7.** A launch makes about 268,000 stops at 184 ns each: 50 ms over all threads, out of about 13 s of CPU. That does not pay for a second way to reach guest memory which can outlive the page.
- **Change 10.** Removing the parity and carry record across calls gave nothing more, and hand-written assembly showed at most 10% to gain in call-heavy code. Every indirect jump and return needs a lookup, and that is where the rest goes.

### Correction: generated code against native

The table under change 10 compares gcc output for x86 with clang output for ARM. With clang on both sides (ms, lower is better; measured before the SIMD change, which took that row to about 85):

| Test | WIE | Native | Rosetta |
|---|---|---|---|
| Integer | 444 | 340 | 442 |
| Memory | 685 | 617 | 693 |
| Floating point | 646 | 687 | 635 |
| Indirect calls | 118 | 86 | 142 |
| `memcpy` | 468 | 370 | 534 |
| Branchy | 1007 | 527 | 900 |
| SIMD | 102 | 66 | 74 |
| Many small calls | 440 | 289 | 287 |

So WIE is level with Rosetta or ahead of it in five of eight tests. Rosetta stays ahead on small calls, SIMD and branches.

### What is left

- **Launch.** Over a 4 s launch window the renderer's main thread spends about 1.6 s in guest code, 0.6 s placing and translating, and 0.2 s each in handlers and VM entries. In one launch traced since, more than half of the placing was new code from V8 (4,500 units, about 55 µs each), which no earlier run can have stored. The 36,000 stored units took about 175 ms, 5 µs each. Placing them in batches of up to 256 took the VM exits down by about 20% and left the launch time where it was, because the time goes into comparing and indexing each unit and not into the exit. It was not kept.
- **Lock.** Threads wait 1.5 to 2.6 s in total during a launch, but the renderer's main thread only about 20 ms of it, so a split would save CPU rather than launch time.
- **Memory.** The code maps (123 MB) and the code caches (206 MB) are the largest parts that native does not have.

The 1.3x to 1.5x launch estimated below is not realistic with this design: guest code on that one thread alone takes longer than the whole native launch.

## Verdict

Compute-bound guest code is already close to native: 1.05x to 1.6x in most tests, 2.0x to 2.4x in the worst three. The time goes at the boundaries:

- each virtual CPU places its own copy of the same translated code;
- each Windows API call that leaves the guest costs at least 1.4 µs and takes one shared lock twice;
- each wait and wake between threads costs 10 to 100 times the native price.

Three changes matter most, in order of gain: **one code cache per process**, **splitting the WinAPI lock**, and **one wait primitive**. Do the in-guest critical sections first, because they are small and safe.

Matching native is realistic for typing, scrolling and later Ctrl+N. It is not realistic for launch, where new code must be mapped, checked and translated. My estimate for launch after all of this is 1.3x to 1.5x native, from about 2x today.

## How to read the numbers

- *Measured* numbers come from `wie snapshot`, a profiler, or small guest programs. The Mac was busy with Spotlight (load 10 to 20) during the audit, so trust the shares and ratios more than the absolute times.
- *Expected* numbers are my estimates. None of the changes below has been prototyped.
- Speed ratios compare gcc output for x86 with clang output for ARM, so part of each ratio is the compiler.

## Where a launch spends its time

CPU time of all threads over the first 4 s, about 16.0 s in total, 143 to 160 threads in 7 to 8 guest processes:

| Part | CPU | Share |
|---|---|---|
| Guest code | 5.2 s | 32% |
| Placing and translating code | 3.5 s | 22% |
| Waiting for the WinAPI lock | 2.7 s | 17% |
| Entering and leaving the VM, dispatch | 2.5 s | 16% |
| API handlers | 2.0 s | 13% |

The renderer's main thread, which the user waits for, differs: guest 1454 ms, placing and translating 962 ms, waiting for events 370 ms, VM and dispatch 279 ms, handlers 59 ms, lock 15 ms. **For launch time, code placement is the largest removable cost. The lock costs CPU and scaling more than launch time.**

The VM was entered about 848,000 times: 284,000 API stops, 345,000 code placements, and about 219,000 I have not explained (probably page faults and interpreter fallbacks).

Memory, 2401 MB in total:

| Part | MB |
|---|---|
| WIE's own heap | 1420 |
| — code-cache maps | 204 |
| — translation store | 152 |
| — everything else | 1064 |
| Guest memory | 609 |
| Per-CPU code caches | 190 |
| Graphics | 118 |
| Stacks and other | 64 |

## Cost of single operations

| Operation | WIE | Note |
|---|---|---|
| API answered inside the guest | 1 to 11 ns | `GetLastError`, SRW lock, `HeapAlloc` |
| Any API that stops the guest | 1.4 to 1.5 µs | about 0.7 µs is the hypervisor trap itself |
| Critical section, enter + leave | 3.3 µs | two stops |
| `CreateFileW` + close | 7.7 µs | runs under the lock |
| First touch of a 4K page | 0.65 µs | |
| Event round trip between threads | 54 µs | native semaphore: 4.6 µs |
| `WaitOnAddress` round trip | about 490 µs | 1 ms polling |

The trap is a floor that WIE cannot lower. A frequent API is fast only if it never leaves the guest.

Stops do not scale. With each thread setting its own event, so with nothing to share, throughput is 0.73 M/s on one thread, 0.85 on two, 0.76 on four and **0.43 on eight**, where 76% of the time is spent in the mutex.

## Changes, ranked

| # | Change | Speed | Memory | Lock | Simpler | Effort | Risk |
|---|---|---|---|---|---|---|---|
| 1 | Critical sections and three more APIs in the guest | medium | – | high | – | small | low |
| 2 | One code cache per process | **high** | **high** | – | yes | large | high |
| 3 | Split the WinAPI state and its lock | medium | – | **high** | yes | large | medium |
| 4 | One wait primitive | medium | – | medium | **yes** | medium | medium |
| 5 | One handle table | low | – | medium | **yes** | medium | low |
| 6 | Resolve handlers at bind time | low | – | low | yes | small | low |
| 7 | Lock-free guest memory access for the host | low | – | medium | – | medium | medium |
| 8 | Share file bytes instead of copying them | low | medium | low | yes | small | low |
| 9 | One run loop | – | – | – | **yes** | medium | medium |
| 10 | Better code for calls, branches and SIMD | medium | – | – | – | medium | medium |

### 1. Keep hot synchronisation in the guest

**Today.** `EnterCriticalSection` and `LeaveCriticalSection` always stop the guest (`wie-runtime/src/guest_stubs/classify.rs`). They are 60,000 to 81,000 of the 284,000 stops at launch, 21 to 26%. `CharUpperW` adds 24,500 and `InitOnceExecuteOnce` 17,000 to 22,000.

**Change.** Add stubs like the SRW ones: take a free or already-owned critical section with an atomic operation, and stop only when a thread must sleep or be woken. Do the same for an already completed `InitOnce` and for a single ASCII character in `CharUpperW`.

**Expected.** 3.3 µs down to about 10 ns per pair (the SRW pair measures 6 ns), and roughly 35 to 45% fewer API stops. That is about 100 ms of CPU per launch in stops alone, plus the lock traffic they cause. The SRW stubs took launch from 5.09 s to 3.58 s; I do not expect that much again, because far fewer stops are left to remove.

**Care.** The guest-visible fields of `RTL_CRITICAL_SECTION` must stay right, because Wine DLLs and debuggers read them. The host path and the stub must agree on one protocol.

### 2. One code cache per process

**Today.** Each virtual CPU has its own 32 MB code window and 1 MB lookup table (`wie-cpu/src/vm/hv.rs`), and its own map of what it holds (`vm/codemap.rs`). The shared store (`vm/store.rs`) avoids translating twice, but each thread still compares, copies and links every unit: 345,000 placements at launch, about 96% of them code that was already translated.

**Why it is possible.** Only two constants tie a unit to one CPU: the address of its lookup table and of its `ymm` upper halves (`Constant::Table` and `Constant::YmmHi`, `a64/translate.rs:87`). If each CPU has its own top-level page table that maps *the same* virtual address to its own page, the code becomes identical for all CPUs.

**Change.**
1. Map the table and `ymm` pages at one fixed address per CPU. This step stands alone and can be tested alone.
2. Give each session one code window and one map from guest address to code. Publish a unit once, under a session lock; read without a lock.
3. Free dropped code only after every CPU of the session has left the guest since the drop (epoch-based reclamation). `catch_up` in `vm/cpu_engine.rs` already tracks what each CPU has seen.

**Expected.** Most of the 22% goes, plus part of the VM entries. About 540 MB of caches, maps and store becomes about 100 MB. A new thread starts with warm code, which helps first Ctrl+N as well.

**Care.** This is the riskiest change:
- The order "mark the page as code, copy it, translate" and the byte comparison must hold for the session, not for one CPU.
- Linking patches a branch other cores may be running. ARM allows that for a plain branch, with the right cache maintenance.
- The shadow return stacks hold addresses of dropped code and must be cleared before that code is reused.
- Self-modifying code and guest JITs (V8) need their own stress test before this becomes the default.

### 3. Split the WinAPI state

**Today.** One `Arc<Mutex<WinApiState>>` serves a whole process. `step` in `wie-runtime/src/quantum.rs` takes it twice per stop: once to make the thread "active" and publish its last error, once for the call. Even calls with a lock-free path pay the first one. File opens and whole-file reads run inside it.

A text scan of about 2,570 handlers says how much really needs it: 674 use no shared state, 43 use only the last error, 789 pass the context on, 1,063 use the state.

**Change.**
1. Keep the last error only in the guest's TEB, and the thread's identity in the run loop. Delete the "active thread" slot. This removes one of the two acquisitions on every stop.
2. Let a handler declare what it needs: nothing, thread, or process. Handlers in the first two groups run without the lock.
3. Split the rest by domain: handles and sync, files, windows, GDI, modules. Fix the lock order in one place and check it in debug builds.
4. Never do host I/O under a lock: resolve the path, release, open, then store the handle.

**Expected.** Throughput that grows with threads instead of shrinking, and most of the 17% of CPU. Little on launch time by itself.

**Care.** Some handlers rely on the big lock without saying so. Move one domain at a time, starting with step 1.

### 4. One wait primitive

**Today.** Waits combine condition variables, re-running the call, and polling slices: 1 ms for `WaitOnAddress`; 8 ms for `select`; 50 ms for pipes, connects, sleeps and the general cap; 500 ms for completion ports and workers. A slice hides a missed wake-up, costs idle CPU, and adds latency. A parked call also re-takes the lock to look up its target and to ask whether the process is dying.

**Change.** Each thread gets one wake object. Each waitable thing keeps a list of waiting threads. The waker completes the wait and stores its result, so the waiter returns without re-running the call. `WaitOnAddress` gets a table keyed by address. "The process is dying" becomes an atomic flag plus a wake-up of every thread.

**Expected.** `WaitOnAddress` from about 490 µs to about 50 µs. Event round trips improve less, because most of the 54 µs is probably the host scheduler and two VM entries; measure before promising. Idle CPU falls. All seven slice constants go.

**Care.** Remove a slice only once every way of waking that wait is covered. Keep a debug mode that reports a wait which only its timeout ended.

### 5. One handle table

`CloseHandle` (`kernel32/file_io/mod.rs`) tries several tables in turn: two kinds of pipe, open files, directory watches, sync objects, sections. `os_floor.rs` alone holds more than ten maps keyed by handle. Replace them with one table from handle to a typed object with a reference count. `DuplicateHandle`, inheritance, `CloseHandle` and `WaitFor…` then each have one implementation. This also gives change 3 a natural "handles" domain, so do it with that step.

### 6. Resolve handlers at bind time

About 487 APIs dispatch by number. The rest go through `dispatch_kernel32_extra` (`kernel32/mod.rs:909`), which allocates a lowercase copy of the name and compares it with about 456 strings **on every call**, and through similar code in 131 files. Store a function pointer when the import is bound. Dispatch and handler together are only 6% of a stop, so this is mainly for simplicity: a missing handler would show at bind time instead of failing at run time.

### 7. Lock-free guest memory access for the host

Each host read or write of guest memory takes a read lock on `GuestMemory` and looks the page up. That is about 184 ns, 13% of a stop. Cache the host address of the thread's stack and TEB pages, and check the existing generation counter before use. A page must not be released while a cached address is in use, so tie the release to the epochs of change 2.

### 8. Share file bytes

Files up to 16 MB are read whole into a buffer for each handle (`resolve_guest_file_bytes`, `file_io/open.rs`), about 146 MB in VSCodium. Read with `pread`, or share one mapping per file. A mapping can fault if someone truncates the file, so prefer `pread` for files the guest may write.

The largest unknown is here too: about 1 GB of WIE's heap is not attributed to an owner. **Attribute it before designing anything else for memory.**

### 9. One run loop

The main thread (`session/pump.rs`, 2,540 lines) and the other threads (`mt_runtime.rs`, 2,727) use separate loops over a shared `quantum.rs` (3,231), joined by a trait with 16 hooks. After changes 3 and 4 most hooks have nothing left to do. Make the main thread a normal thread that also owns the window's event queue.

### 10. Generated code

| Test | WIE / native | Rosetta / native |
|---|---|---|
| Integer | 1.05 | 1.31 |
| Memory | 1.10 | 1.36 |
| Floating point | 1.17 | 1.74 |
| Indirect calls | 1.34 | 1.80 |
| `memcpy` | 1.57 | 1.57 |
| Branchy | 2.00 | 4.54 |
| SIMD | 2.20 | 1.64 |
| Many small calls | 2.37 | 1.04 |

Calls and SIMD are where Rosetta is ahead, so better code is known to exist. Start with calls: each one writes the guest stack *and* a shadow stack, and each return checks it.

## Suggested order

1. **Change 1**, and `WaitOnAddress` from change 4. Small, separate, easy to measure.
2. **Change 3, step 1**, then change 6. Each stop then takes one lock instead of two.
3. **Change 2**, one numbered step at a time, behind a `WIE_` switch until the stress test passes. Largest gain for launch and memory.
4. **Changes 5 and 3, steps 2 to 4**, one domain at a time.
5. **The rest of change 4, then 9.** The slices go first, then the second loop.
6. **Changes 7, 8 and 10** where a new snapshot still shows them.

Take a new `wie snapshot` after each step. The shares will move, and the order should follow them.

## How to check each step

- **Speed:** three alternating rounds against the previous binary, medians with ranges, runs that lost focus discarded.
- **Scaling:** the `SetEvent` test on 1, 2, 4 and 8 threads. Eight threads must beat one.
- **Correctness:** the micro-exe sweep, the signed `wie-cpu` tests, and looking at the pictures. Change 2 also needs a test in which several threads run code that another thread rewrites.
- **Budget:** `long_loop` stays under 0.55 s (0.10 s today).

## Not worth doing now

- **Several VMs, one per guest process.** Nothing measured here points to the VM itself as a shared bottleneck, and sharing memory between processes would get harder.
- **Batching instruction-cache maintenance.** Tried: under 0.5%.
- **Moving every handler into the guest.** Only a few APIs are called often enough to matter.

## Not covered

The cause of the 219,000 unexplained VM entries, the owner of about 1 GB of heap, GPU cost, network speed, and any program other than VSCodium.
