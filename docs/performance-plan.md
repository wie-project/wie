# Performance plan: what recent research and new measurements change

26 December 2026, on `ce28aaa5` plus the uncommitted work on `feat/wine-primordial-dlls`. Apple M3, macOS 26.5.2. This follows [architecture-audit.md](architecture-audit.md), whose plan is mostly carried out.

**Status:** steps 1 and 2 are done, and step 0 in part, on `perf/code-mapping`. [Results](#results) gives the measured gains. Step 1 gained less than this plan expected, and the reason is a cost it had missed.

## Results

Measured on `56685e29` with and without the change, at optimisation level 1.

| Test | Before | After | |
|---|---|---|---|
| Call to a function that saves 4 registers (`call_save4`) | 2.7 ns | 1.6 ns | 0.59x |
| Call to a function that saves 8 registers (`call_save8`) | 4.8 ns | 1.6 ns | 0.34x |
| Recursive walk of a tree, 5 runs | 119.5 ms | 72.9 ms | 0.61x; Rosetta 49.5, native 43.1 |
| Recursive Fibonacci, 5 runs | 41.0 ms | 29.4 ms | 0.72x |
| Direct calls over 4,096 functions with cold code between them, 10 runs | 5.3 ns | 4.3 ns | 0.81x; native 3.0 |
| The same over 16,384 functions | 16.4 ns | 12.3 ns | 0.75x; native 9.5 |
| Indirect calls over 8,192 functions with cold code between them (`call_far`) | 19.7 ns | 18.3 ns | 0.93x |
| Indirect calls over 4,096 to 16,384 very small functions | 13.1 to 20.4 ns | 12.8 to 19.7 ns | within the noise; measured on `ce28aaa5` |

`long_loop` stayed at 0.10 s, and loads, single pushes and simple calls did not move.

**What the plan had wrong.** It put the whole gap on calls over 4,096 functions down to the page size. Most of it is the **lookup table** that turns a guest address into translated code. Native code that goes through a table of the same size and hash loses 3 ns per call at 4,096 functions and more, and nothing up to 1,024. Each target has a 64-byte cache line of the 2 MB table to itself, so the likely cause is cache misses; no counter was read. Direct calls are linked and skip the table: in the test with very small functions they cost 7.7 ns at any count.

**Next candidate:** a denser table, or the last target kept at each indirect call. Measure first how many indirect calls and returns of a real program reach the table.

**Memory pressure (step 0.3): no fault found.** [run.sh](../tools/memory-pressure/run.sh) ran the builds with and without the change side by side for 150 s, each with a guest that fills 1.5 GB and 8 MB of code, while another program took up to 8 GB. macOS reported its "warn" level throughout. Up to 1.64 GB of each process was compressed at a time, and came back in each of 38 rounds: no wrong page and no wrong code pass in either build. One page cleared on purpose is reported. This is one Mac and one macOS release, private memory only (not shared sections or mapped files), and it cannot rule out a rarer fault.

**Not done:** the split of the renderer's guest time (step 0.4). No large program was run with these changes.

## Verdict

**Keep the architecture.** Translated code in a Hypervisor.framework VM, with hardware TSO, x86 registers held in ARM registers, host-predicted returns, one code cache per process and a store on disk, is what the literature recommends or better. No paper found describes a design that would replace it.

**Change how code is mapped, and how function entries and exits are translated.** Two costs were not in the audit, and both have a small fix:

1. The code cache is mapped in 4K pages. Programs with a lot of code run at 1.85x native instead of 1.17x. (Only part of this is the page size; see [Results](#results).)
2. Each `push` and `pop` becomes its own ARM instruction, and each waits for the one before. A call that saves 8 registers takes 4.5 ns instead of 1.6.

## Measurements

### Large code and large data

The same C source, built with clang for all three targets. Median of five alternating rounds, in ns. The Mac was in light use (load 4 to 5), so trust the ratios more than the absolute times.

| Test | Native | Rosetta | WIE | WIE / native |
|---|---|---|---|---|
| Calls over 16 to 1,024 functions | 6.6 | 7.3 | 7.8 | 1.17 |
| Calls over 4,096 functions | 6.7 | 13.1 | 12.7 | **1.89** |
| Calls over 16,384 functions | 8.6 | 18.4 | 15.8 | **1.83** |
| Random loads over 4 MiB | 1.9 | 2.7 | 2.7 | 1.39 |
| Random loads over 16 MiB | 5.7 | 11.7 | 13.0 | **2.26** |
| Random loads over 64 MiB | 8.8 | 13.4 | 23.3 | **2.63** |
| Random loads over 256 MiB | 12.3 | 16.6 | 43.1 | **3.50** |
| One indirect call site, 1 to 64 targets | 4.8 to 6.5 | 5.2 to 7.4 | 5.7 to 8.0 | 1.2 |

Each load is on another 4K page, so the data rows are close to a worst case.

### The effect of the page size

A standalone probe ran the same pointer chase and branch chase in a bare VM, and changed only the page tables. Values are ns per step, from two passes.

| Guest mapping | Data, 16 MiB | Data, 256 MiB | Code, 16 MiB | Code, 64 MiB |
|---|---|---|---|---|
| 4K pages (WIE today) | 20 to 24 | 37 | 22 to 24 | 23 to 27 |
| 4K with the contiguous hint | 20 | 31 | 20 to 23 | 25 to 26 |
| **2M blocks** | **5** | **19 to 23** | **9** | **16** |
| 16K pages | 5 to 6 | 20 to 22 | 8 to 10 | 14 to 16 |
| Any of these, with 4K granules in the hypervisor | 22 to 26 | 33 to 52 | 23 to 26 | 28 to 32 |

- 2M blocks work as well as 16K pages, and can stand in the same table as 4K pages.
- The contiguous hint does not help.
- **The hypervisor's own granule must stay at 16K.** With 4K there, the whole gain is lost.

### Function entry and exit

A hand-written copy of WIE's call, function and return, including the shadow stack. Run in a host process, so without TSO. Best of nine, in ns per call.

| Registers saved | WIE's sequence | Saved in pairs | Native |
|---|---|---|---|
| 2 | 1.6 | 1.5 | 1.5 |
| 4 | 2.5 | 1.5 | 1.5 |
| 8 | 4.5 | 1.6 | 1.5 |

The shadow stack costs almost nothing. The audit said hand-written assembly showed at most 10% to gain in call-heavy code; that does not hold for functions that save four registers or more. Windows x64 has eight general registers that a function must save, more than Linux.

## What the research says

| Source | Finding | For WIE |
|---|---|---|
| [ElevatorII](https://arxiv.org/abs/2611.19577), November 2026 | Static translation through LLVM: 2.5x native on SPEC CPU 2026 integer, level with Box64. On large programs about half the cycles wait for instruction fetch; placing hot code together gave 6 to 43% | Code placement and TLB reach matter more than a better optimiser. Steps 1 and 4 |
| [Why is Rosetta 2 fast?](https://dougallj.wordpress.com/2022/11/09/why-is-rosetta-2-fast/), 2022 | Whole image translated in address order, one body per instruction, and **pushes and pops combined** at function entry and exit | WIE has the rest, not the combining. Step 2 |
| [Khayet and Morrison](https://www.cs.tau.ac.il/~mad/publications/asplos2026-TSO.pdf), ASPLOS 2026 | Apple's TSO mode typically costs 3% or less | Nothing to gain by avoiding it |
| [Nagarajan](https://arxiv.org/abs/2611.21406), November 2026 | 936 litmus tests on M1 and M2: TSO threads follow x86-TSO | WIE's memory ordering rests on tested behaviour |
| [Hawkins et al.](https://www.burningcutlery.com/derek/docs/dgc-CGO15.pdf), CGO 2015 | Dropping a whole page of translations when a JIT writes to it is the main cost for V8; a finer method was 6.3x faster than plain DynamoRIO | WIE drops whole pages too, but gets units back from its store. Step 3 measures it |
| [Risotto](https://research-repository.st-andrews.ac.uk/handle/10023/26704), ASPLOS 2023 | Verified placement of fences | Not needed with hardware TSO |
| [Partial cross-compilation](https://arxiv.org/abs/2512.00487), 2025 | Running library functions natively: about 3x over QEMU | QEMU is a slow baseline; see "Not worth doing" |

Two relevant papers were behind a paywall and only their abstracts were read: [flag speculation for x86 games](https://dl.acm.org/doi/10.1145/3711875.3729163) (MobiSys 2025) and [x86-64 emulation on RISC-V](https://dl.acm.org/doi/10.1145/3767295.3803574) (EuroSys 2026).

## Steps

| # | Change | Gain | Effort | Risk | Do it |
|---|---|---|---|---|---|
| 0 | Baseline and two safety checks | none by itself | small | low | in part |
| 1 | Map the code cache in 2M blocks | 20 to 25% on calls over much code | small | low | done |
| 2 | Save and restore registers in pairs | up to 3x on such calls | medium | medium | done |
| 3 | Keep translations when a JIT writes nearby | unknown | medium | medium | if measured |
| 4 | One translated file per image, mapped whole | memory; some launch time | large | high | if measured |
| 5 | Map guest data in 2M blocks | up to 2 to 4x on scattered loads | large | high | if measured |

### 0. Baseline and safety checks

1. **Add the two benchmarks** to `micro-exes/`, and the page-size probe to `tools/hv-probe/`, so that each step has a number to move.
2. **Read `EnTSO` back.** `Vm::configure` writes `ACTLR_EL1` and does not check it. If a macOS release ignored the write, threads would fail at random with no message. Read it back and refuse the VM if it is not set. It reads back correctly here today.
3. **Test for zeroed pages under memory pressure.** Three other projects report guest memory that reads as zeros when macOS compresses memory, with 4K guest pages on a 16K hypervisor granule, which is WIE's setup: [ArcBox](https://github.com/arcboxlabs/arcbox/pull/785), [msl](https://github.com/onexay/msl/issues/42), [OrbStack](https://github.com/orbstack/orbstack/issues/2815). All three run Linux kernels, and the cause is not established. **WIE is not known to be affected.** Write a guest that fills and re-checks memory while the host is short of it. Run it before steps 1 and 5, and again after. **Done for step 1**; see [Results](#results).
4. **Split the renderer's guest time.** The audit gives 1.6 s of guest code on the renderer's main thread at launch, and not what it waits for. Use CPU counters for instruction and data TLB misses. This says how much of steps 1 and 5 a launch can show.

### 1. Map the code cache in 2M blocks

**Today.** `Vm::build_tables` maps the 128 MB code window and the 2 MB lookup table once, in 4K pages, with one permission each. They never change afterwards.

**Change.**
- Align `CODE_BASE` to 2 MB. `TABLE_BASE` already is.
- Write block entries for both ranges in `build_tables`. Every other region keeps its 4K pages and guard pages.
- Assert that a session's guest-physical span is a multiple of 2 MB, which it is today.

**Expected** was 1.3x native on the 4,096-function row. **That was not reached**: the row is still at 2.0x, because of the lookup table. Direct calls over much code gained 20 to 25%. Step 5 rests on the same probe, so its estimate needs a trial inside WIE first.

### 2. Save and restore registers in pairs

**Today.** `Emitter::push` and `Emitter::pop` handle one instruction at a time. Each result depends on the `rsp` written by the one before, so eight pushes take eight cycles in a row.

**Change.** In `emit_unit`, where a compare and its branch are already joined, collect a run of register `push` or `pop` instructions into `stp` or `ldp` with one update of `rsp`. End the run at a branch target, at `push rsp` or `pop rsp`, and at anything else.

**Care.**
- **Faults.** A guest that touches its stack guard page must see `rsp` as it was at the push that failed. When a run faults and the fault belongs to the guest, run it again from its first instruction in the interpreter, one step at a time.
- **Entry points.** Only the first instruction of a run has an address in the code map. A jump to a later one gets its own unit, as already happens for a joined compare and branch.
- **Unwinding.** A thread stopped inside a run must report an address and `rsp` that match.

**Checked.** The checker has new cases for runs, and a unit test compares the VM with the interpreter for a fault at each position, a page crossing, an unaligned stack and an entry in the middle. The audit's "many small calls" program was not kept, so its 440 ms could not be measured again; the tree walk above stands in for it.

### 3. Keep translations when a JIT writes nearby

**Today.** A store to a page with translated code drops every unit on that page (`VmCpu::fault_in`, `drop_unmarked`). V8 puts many functions on one page. Units whose bytes did not change come back from the store at about 5 µs each. New code costs about 55 µs per unit, about 0.25 s of CPU per launch.

**Measure first.** Count the units dropped by such a store, and how many return with the same bytes. Split the 55 µs into marking the page, stopping other CPUs, translating and placing.

**Go on if** either part is over 5% of the renderer's main thread at launch. Then:
- for units that return unchanged, keep a page that is written often read-only, make the store from the host, and drop only the units it overlaps. Each such store costs a VM exit, so this pays only for small patches, not for whole functions;
- for new code, attack the largest of the four parts.

### 4. One translated file per image

**Today.** The store is mapped from disk, but each unit is compared, copied, indexed and linked on its own: 36,000 units and about 175 ms of CPU per launch. Units lie in the order in which they first ran. Each guest process has its own copy.

**Change.** Write one file per PE image, with its units in address order and already linked to each other. Map it into the code window as a whole. All guest processes then share the pages.

**The hard part** is trust. Today each unit's bytes are compared before it runs. A whole file needs a cheaper proof that the image's pages are unchanged since they were mapped, and a page the guest writes to must fall back to single units.

**Expected.** Most of the 175 ms, and part of the 206 MB of code caches and 123 MB of code maps. Fewer fetch misses too, though step 1 takes some of that gain. The time is spread over several processes, so launch will improve by less than 175 ms.

**Go on if**, after step 1, instruction fetch still costs over 15% of the renderer's guest time, or memory becomes the priority.

### 5. Map guest data in 2M blocks

**Today.** `Mirror` maps guest memory in 4K pages, because Windows protects memory in 4K units.

**Change.** Where a whole aligned 2 MB range is committed with one protection and holds no translated code, use one block. Split it back when part of it is protected, freed or translated. The guest-physical address must have the same offset within 2 MB as the guest address, so `Mirror::attach` has to choose it that way.

**Measure first.** Count how much of a running program's memory qualifies. Chromium's allocator puts guard pages inside each 2 MB region, so VSCodium may have little; a game with large buffers should have more.

**Go on if** over 30% of touched memory qualifies in a program that matters, and the counters in step 0 show data TLB misses there.

**Care.** Splitting a block while other CPUs use it needs the entry cleared and flushed first. They fault in between, and must retry.

## Order

Steps 0, 1 and 2, then new numbers with `wie snapshot`. Steps 3 to 5 depend on those numbers, and any of them may turn out not to be worth it. The audit's open item, a lock of its own for the handle table, is independent and can go in at any time.

Steps 1 and 2 do not touch the same code and can be done in either order. Commit and measure them separately.

## Not worth doing

- **A second, optimising translator (LLVM or an own IR).** ElevatorII uses LLVM across whole paths and is at 2.5x native. The benchmarks differ, but WIE's tests are between 0.9x and 1.9x. Steps 1 and 2 address known causes with far less code.
- **Translating everything ahead of time.** ElevatorII's output is 51 times the size of native code, and V8 needs a runtime translator anyway.
- **Caching the target at each indirect call**, for calls with few targets: WIE is at 1.2x native there, about 1 ns per call. With thousands of targets it is different; see [Results](#results).
- **More work on flags.** They already live in ARM's flags. The audit found nothing to gain from dropping the rest across calls.
- **Running threads without TSO.** At most a few percent, and unsafe as soon as memory is shared.
- **Wine's DLLs built for ARM64EC.** Wine's code would run without translation, but one developer measured [about 22 ns for each call into it](https://github.com/athei/mtld3d/pull/880) under another translator. Look at it again if a profile shows over 15% of guest time inside Wine DLLs.

## Not covered

GPU cost, the network, and any large program other than VSCodium. The gains given for steps 3 to 5 are estimates from the tests above. The launch figures come from the audit, which used a build at optimisation level 1, so the host's share would be smaller in a release build.
