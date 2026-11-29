# Redesign for speed: plan

Date: 2026-11-27. Status: **phase 1 gate passed** (§10), phase 2 started
(§11). Probes in
`tools/hv-probe/`, translator in `crates/wie-cpu/src/a64/`.

## 1. Goal, as numbers

"As fast as the best" needs a test, so:

- Every row of `scripts/rosetta-compare.sh` and `micro-exes/instr_bench/run.py`
  at **≤ 1.0× Rosetta 2**.
- `gpr_check.py`, `sse_check.py` and `run.py` checksums with **zero differences**.
- Games: a frame-time target per title, set when the first one runs.

The bar moves soon. Apple says macOS 27 is the last release with full Rosetta,
with a games-only subset afterwards
([Apple developer news](https://developer.apple.com/news/?id=w5ngl9k2)). The
comparison that will matter then is FEX on macOS, which
[mach9](https://github.com/athei/mach9) already packages with ARM64EC Wine.
CodeWeavers announced a similar preview (their post could not be read; this rests
on search summaries).

## 2. Where we are, and why it plateaued

| kernel | start of this work | now |
| --- | --- | --- |
| `chase` | ≈1× | ≈1× |
| `branch` | 7.6× | 2.1× |
| `alu` | 2.2× | 2.3× |
| `fp` | 6.3× | 3.2× |
| `sib` | 11× | 3.7× |
| `bytes` | 19× | 6.0× |
| `indirect` | 16× | 9.1× |
| `fib` | 29× | 18× |

The rest is structural (`rosetta-speed-plan.md` §12):

- One Cranelift function per block or loop. Guest registers return to `JitCtx`
  between them, and Cranelift cannot keep them resident (ADR 0010).
- Flags are rebuilt at exits.
- `call`/`ret` is a block-to-block hand-off. Two redesigns on this base failed.
- Every memory access is translated and checked in software.

## 3. Decision 1: the platform (Phase 0)

The soft translation exists because a macOS process has 16 KiB pages and Windows
needs 4 KiB. macOS 26 changes the options. Measured on this machine
(Apple M3, macOS 26.5.2):

| probe | result |
| --- | --- |
| `posix_spawnattr_set_4k_page_size_np`, `thread_set_x86_64_compat` | both exported |
| unsigned: `thread_set_x86_64_compat(1)` | returns 5 (failure) |
| unsigned: spawn with the 4K attribute | `posix_spawn` 88, "Malformed Mach-o file" |
| ad-hoc signed with `com.apple.developer.cross-architecture-support` | killed (exit 137) |
| code-signing identities installed | 0 |
| ad-hoc signed with `com.apple.security.hypervisor`: create VM and vCPU | works |
| `ACTLR_EL1.EnTSO` (x86 memory ordering) in that vCPU | set, reads back 1 |
| guest exit and re-entry (`hvc`, bare loop) | **670 ns** |
| `FEAT_FlagM`, `FlagM2`, `LRCPC`, `LRCPC2`, `AFP` | all present |

Hypervisor.framework also offers a 4 KiB intermediate-physical granule
(`HV_IPA_GRANULE_4KB`; the default is 16 KiB).

Not proven: that the TSO bit is *enforced* (a read-back is not a memory-model
test), and that Apple would grant the cross-architecture entitlement to this
project.

| | A. Native process | B. Inside a VM (Hypervisor.framework) |
| --- | --- | --- |
| Needs | Apple developer account, provisioning profile, entitlement | ad-hoc signature, works today |
| 4 KiB pages, x86 ordering | yes ([wine-devel](https://list.winehq.org/hyperkitty/list/wine-devel@list.winehq.org/thread/CKG5CEN2BE5VRXZ7O7NX4YUSBH3247WH/)) | yes (our own page tables; [TSO example](https://github.com/momo5502/sogen/pull/2086)) |
| Cost of a Windows API call that runs on the host | function call | a VM exit, 670 ns plus the handler |
| macOS APIs (Metal, AppKit) | direct | host side only |
| Debugging | ordinary tools | harder |
| Who does it | CrossOver preview, mach9 | community CPU backends |

**Decided: path B.** The owner will not request the entitlement. The rest of
this section is how to make path B cheap. Measured with
`./tools/hv-probe/run.sh` (M3, macOS 26.5.2; 16 KiB and 4 KiB intermediate
granules gave the same results within noise):

| measurement | result |
| --- | --- |
| VM exit and re-entry | 645 ns |
| call through shared memory, host thread already spinning | 66–84 ns |
| one-way post into a ring | 19 ns |
| call to a host thread that went to sleep (after 1 ms idle) | **25 000 ns** |
| spinning server's CPU use | 100 % of a core |
| TSO off / on, message-passing litmus, 5 x 20 M messages | reorderings observed / **none** |
| 64 MiB random chase, VM / native | ~100 / ~84 ns per load (**about 18 % slower**) |
| largest guest-physical address size | 40 bits |

So x86 memory ordering is enforced, and a Windows call does not have to cost an
exit.

### The cost of a Windows call: four tiers

| tier | mechanism | cost | what belongs here |
| --- | --- | --- | --- |
| 0 | the API runs **inside the VM** as native ARM64: a function call | a few ns (not measured) | heap, `memcpy`/string/UCRT math, TLS, last-error, critical sections, interlocked, clocks (`cntvct`), uncontended waits, most of GDI state |
| 1 | one-way post into a shared ring | 19 ns | Direct3D / GDI command streams, audio buffers, logging |
| 2 | request and reply through shared memory | ~70 ns | frequent calls that need macOS and return a value, **only while the server is spinning** |
| 3 | VM exit, handled on the vCPU's own host thread | 645 ns | everything infrequent: files, windows, process and thread creation, blocking waits |

Rules that follow from the 25 µs figure:

- **Never wake a sleeping server for a call.** Take the exit; it is 40 times
  cheaper. The exit handler starts the server when it sees a burst, and the
  server stops after a short idle spin.
- The server costs a whole core while it spins, and this machine has four
  performance cores. One server must poll every guest thread's ring.
- **Tier 0 is the real lever.** WIE's in-guest stubs and accelerators are its
  start. It means building the pure part of `wie-winapi` for a bare AArch64
  target that runs inside the VM (`no_std` or a small runtime of our own).

Estimate for 300 k host calls per second (5 000 per frame at 60 fps): about 20 %
of a core as exits, 2 % through shared memory, under 1 % as posts.

### The cost of memory inside the VM

Nested translation makes a TLB miss walk two sets of tables. The chase above is
the worst case. Not yet tried: 2 MiB block mappings in the guest tables wherever
protection is uniform, which shortens the walk and covers more per TLB entry.

Phase 0 gates (1 and 3 are open; 2 and 4 landed 2026-11-27, `./scripts/vm.sh pe`):

1. Chase with 2 MiB blocks: how much of the 18 % comes back.
2. **Done.** A PE is mapped at its preferred base with its own page
   protections, one 4 KiB page at a time. `crt_hello.exe` (38 pages, 3
   writable) and `notepad.exe` (132 pages, 4 writable) load; a store to the
   writable page of an adjacent writable/read-only pair lands, and the same
   store to its neighbour takes `esr 0x9600004f` — data abort from EL1, write,
   permission fault at level 3, `FAR` on the page. The pair is split inside
   the image, so two sections sharing one host page still get different
   protections.
3. Host calls per second on the heaviest real guest available, split by the
   tier each API would take.
4. **Done.** The synchronous vector entry taken from EL1h handles the fault
   without an exit: it reads `FAR_EL1`/`ESR_EL1`, steps `ELR_EL1` past the
   faulting store and returns with `eret`. A 65 536-iteration store loop costs
   **31–57 ns per fault** against 0.3–0.5 ns for the same store to a writable
   page; repeated runs of the same image land anywhere in that band, so it is
   a range and not a per-image figure. The fault is four times cheaper at the
   default 16 KiB intermediate-physical granule than at 4 KiB (150–160 ns):
   stage 2 then resolves every walk at 4 KiB. Guest stage-1 pages stay 4 KiB —
   it is the IPA granule that is coarse. For comparison, a VM exit and re-entry is 645 ns: handling a
   guard-page hit or a self-modifying-code probe inside the VM is an order of
   magnitude cheaper than round-tripping it to the host, which is what the
   §5 exceptions and SMC paths need.

## 4. The translator

Replace Cranelift on the hot path with an AArch64 emitter written for x86-64
guests.

| design point | choice |
| --- | --- |
| Guest general registers | fixed in host x-registers, never spilled between blocks |
| XMM registers | fixed in v-registers |
| Flags | host NZCV, using FlagM/FlagM2; PF and AF computed only when read |
| Float behaviour | `FEAT_AFP`, subject to a measurement of its mode-switch cost |
| Block linking | patched direct branches |
| `call`/`ret` | host `bl`/`ret`, with a check of the return address |
| Indirect branches | inline cache plus a lookup that stays in generated code |
| Translation unit | multiple blocks per unit; one-pass register-less emission for cold code |

Reuse: `jit/tier0.rs` (code buffer), `jit/baseline.rs` (shape classifier),
`jit/tests/tier0_diff_tests.rs`. Keep `iced` as the interpreter oracle and as the
decoder.

**Cranelift:** do not keep it as a second tier by default. In the first DOOM
runs measured here, compile time on background threads was about 39 s against a
75 s run (cut to 6 s by loop regions). Add an optimising tier only if profiles show hot code the
template emitter handles badly.

`x18` is reserved by macOS except through the new custom-`x18` mode. Plan the
register map without it.

## 5. Memory

- One guest access is one host load or store.
- Page protection and guard pages are real; an access violation is a host fault
  turned into a Windows exception with the guest register state, which the fixed
  register map makes direct.
- Self-modifying code is caught by write-protecting translated pages.
- Hardware TSO also clears an existing correctness debt: plain guest stores are
  not ordered as x86 requires today.

## 6. What "run anything, including games" adds

Speed is one part. Each of these is a separate track.

| gap | note |
| --- | --- |
| 32-bit (WOW64) | a stated non-goal today; many games are 32-bit |
| AVX and AVX2 | needed by current games; the emitter should be designed for them from the start |
| Direct3D 9–12 on Metal | as large as the CPU work. Reuse DXMT / vkd3d, or extend the in-tree D3D9 |
| Windows API coverage | `wie-winapi` is hand-written. Wine covers far more; adopting it would change what WIE is |
| Correctness | this session found wrong results in pack, shift, shuffle, `adc` and flag handling. Every new instruction gets a Rosetta check |

**One caveat to settle before Phase 1.** If the aim is "run any game on a Mac",
Wine plus FEX already does most of it. WIE's reason to exist would have to be
something else: a smaller codebase, a Rust implementation, or beating FEX on
speed. That choice shapes the API and graphics rows more than the CPU design.

## 7. Phases

Durations are rough judgment for one experienced engineer, not measurements.

| phase | content | gate | rough size |
| --- | --- | --- | --- |
| 0 | platform probe (§3) | the four gates | days |
| 1 | vertical slice: new emitter runs `alu`, `sib`, `fib` **inside the VM** with resident registers and direct memory | each ≤ 1.5× Rosetta, checkers clean on the instructions used | weeks |
| 2 | full integer and SSE coverage, exceptions, SMC, threads; old JIT removed | all kernels and `instr_bench` ≤ 1.2×; `micro-suite`, 7-Zip, `cpp_exes` pass | months |
| 3 | tuning to parity, AVX | §1 | months |
| 4 | graphics and game compatibility | first target title playable | open-ended |

If Phase 1 does not reach 1.5× on `fib` and `sib`, stop and reassess: those two
stand for the call and memory costs that motivate the redesign.

**Kept:** `wie-pe`, `wie-winapi` handlers, `wie-runtime`, the CLI, the three
Rosetta checkers, `iced`. **Replaced:** `wie-cpu`'s JIT and the soft-translate
memory layer.

## 8. Decisions (owner, 2026-11-27)

1. **Platform:** no entitlement. Run inside a Hypervisor.framework VM.
2. **Rules:** drop any rule that stands in the way of speed, including
   soft translation. `CLAUDE.md` keeps describing the current code until the new
   memory layer exists.
3. **32-bit:** not now; maybe once there is a stable version.
4. **Graphics and APIs:** reuse Wine / DXMT components where it helps.

## 9. How the claims were checked

The native-path probes (`posix_spawnattr_set_4k_page_size_np`,
`thread_set_x86_64_compat`) were small `clang` programs in a scratch directory.
The VM measurements are `tools/hv-probe/` (`run.sh`). Web sources:
[Apple developer news](https://developer.apple.com/news/?id=w5ngl9k2),
[wine-devel thread](https://list.winehq.org/hyperkitty/list/wine-devel@list.winehq.org/thread/CKG5CEN2BE5VRXZ7O7NX4YUSBH3247WH/)
(search summary),
[sogen TSO pull request](https://github.com/momo5502/sogen/pull/2086),
[mach9](https://github.com/athei/mach9),
[FEX 2404 notes](https://github.com/FEX-Emu/FEX/releases/tag/FEX-2404).

## 10. Phase 1 result, kept for the numbers (2026-11-27)

`crates/wie-cpu/src/a64/` translated whole functions ahead of time, with guest
registers fixed in `x0`..`x15` and flags in `NZCV`. Against Rosetta on the three
kernels it started with: `alu` 1.01×, `sib` 0.97×, `fib` 1.15× — where the JIT of
§2 was 2.3×, 3.7× and 18×. Same instructions run natively took 46 ms.

**`PSTATE.SSBS` must be set** (`CPSR` bit 12): with it clear, loads do not run
ahead of older stores and `alu` took 2.3× Rosetta instead. `x18` keeps its value
across a VM run, so the §4 register limit does not apply inside the VM.

## 11. State (2026-11-28)

`WIE_CPU=vm` runs real guests: `VmCpu` is a `CpuEngine` over the VM, a miss
translates the unit and publishes its inline-cache slot, a lookup exit is a hook
stop when it lands in the fake-API window, a data abort becomes
`InvalidMemoryAccess`, and `EXIT_UNSUPPORTED` runs one iced instruction through
the shared `GuestMemory`.

| what | how |
| --- | --- |
| Translation | one unit per missed address: what it reaches directly and is untranslated, up to 2048 instructions; flags canonical at unit boundaries; far conditional branches go through a veneer |
| Indirect branches | inline probe of a 64 K-slot table; only a miss exits |
| `call`/`ret` | the call site pushes (host, guest); a `ret` whose pair does not match the guest stack, or whose host target is outside the code cache, is looked up |
| Shadow stack | per-vCPU slice between guard pages; over- or underflow empties it |
| Translator memory | upper half (`TTBR1`); code, table and vectors read-only to the guest |
| Guest threads | a worker joins the machine with a vCPU of its own, in a slot of its own (`SLOTS = 4`: primary plus three); a worker past the last slot runs interpreted on the same memory |
| Code cache | 4 MiB per vCPU, flushed and re-translated when full |
| Flags | `NZCV` for the four x86 sets, plus `x20` for `PF`/`AF`/`DF` |
| Floating point | scalar double and single on `v0`..`v15`, `FPCR.{AH,NEP}`, `AXFLAG`, `FRINT32Z`/`FRINT64Z` |

Measured now, all on this branch:

- `./scripts/vm.sh check`: 396 instruction cases × 300 random states and 34
  written-out scenarios, 0 failing, against the iced interpreter, with the guest
  at EL0 (the default); 35 scenarios with `WIE_VM_GUARD=1`, 33 at
  `WIE_VM_EL0=0`, all 0 failing.
- `./scripts/vm.sh throughput 1`: iced vs the VM on the same fixed guest work,
  host-timed, checksums equal on every kernel — see §13 item 7 for the table.
- `./scripts/vm.sh compare 3`: `alu` 1.00–1.01×, `sib` 1.08–1.11×, `fp`
  1.00–1.01×, `bytes` 1.17–1.18×, `indirect` 0.78×, `branch` 1.10×, `chase`
  1.09–1.16×, `fib` **1.17–1.18×**, all values `same` against the reference.
  Every kernel is inside the 1.2× target for the first time; `sib` and `bytes`
  are the two that moved up to get there (§13 item 8).
- `gpr_check.py` 1335 of 1335 with 0 differences and `sse_check.py` 471 of 471
  against `WIE_CPU=vm`, and `/tmp/sweep3.sh` `same=64 differ=1` where the one is
  the iced arm hitting the 20 s cap (`long_loop`).
- `./scripts/vm.sh pe`: a real PE loaded with its page protections, 39 pages in
  stage 1 shared with the interpreter, 65 536 fault stores at 50–69 ns each
  (three runs spanned 54.8–68.9 ns: the fault path is noise-sensitive, and the
  gate is the shape of the number, not its last digit).
- Micro suite: **61 identical, 4 not, out of the 65 exes the sweep runs** — and
  the earlier "65 same, 0 differ" line that stood here was wrong: that sweep
  ran `$D/wie.new` against `target/debug/wie` without `WIE_CPU` set on either
  arm, so it compared iced against iced. Re-measured with the env var per arm
  (`/tmp/sweep3.sh`, 20 s cap):
  - `vm=0, iced=137`: `long_loop`, `rep_lengths` — the cap killed the *iced*
    arm; the VM finished both, so these are not VM failures.
  - `vm=1, iced=0`: **`chain_hops`, `dir_watch`, `mt_contention`, `pt_basic`**
    were the four. Two are fixed (below); `chain_hops` and `mt_contention`
    still differ and are now narrowed to their own phases (§13 item 1).
    The cause of all four was **not** a worker register: the two addresses
    belonged to zero readable code, and the VM engine answered that with a hard
    `CpuError` where iced answers with `InvalidMemoryAccess(Fetch)`.
    `0x700000000000ff00` is `callback_return_trampoline_va()` — a fake-API
    `Special(0)` VA that the runtime intercepts as a *host stop*, so a worker
    that returns into it exits its thread. Only the primary engine gets
    `install_runtime_hooks`, so a worker never sees that stop and falls through
    to a fetch. Reporting the failed fetch the way iced does
    (`CpuEngine::unreadable`, `access_type` 16 = fetch) hands the decision back
    to the runtime, which is what makes `pt_basic` and `dir_watch` pass.
- **A memory rotate whose flags are dead never stored.** `a64::int::rotate`
  returned early when `flags_live` was false — before the write-back — so
  `rolq $3, 0x20(%rsp)` in a loop with nobody reading its flags rotated a
  register copy and dropped it. That is why `chain_hops` was the only guest
  affected: its C reference loop compiles `(a << 3) | (a >> 61)` to exactly
  that form, while its inline-asm ring uses `rol %rax,3`. Found by bisection
  (a build that refused rotates passed the guest) after the four rotate forms
  added to `cases.rs` (`rol rax,3`, `rol rdx,17`, `ror rax,3`, `rol rax,33`)
  all passed — they cannot catch it, because a single-instruction unit's exit
  reads the flags. The store now happens on both paths, and
  `check::scenarios::rotate_memory_dead_flags` loops that instruction with dead
  flags and checks the slot: it fails with the early `return` restored
  (`got 0x123456789abcdef, want 0xa2b3c4d5e6f78091`) and passes with the fix.
  `shift`, `shift_by_cl`, `narrow_{alu,logic,shift}` and `unary` were checked
  for the same shape; `rotate` was the only one.
- **`AF` on narrow `add`/`sub` was wrong in both translators, and is fixed.**
  `narrow_alu` shifts both operands to the top of the word so `adds`/`subs`
  report the narrow flags, then passed the *shifted* source into `shadow_flags`,
  so `AF`'s `bit4(dst ^ src ^ result)` lost the source's bit 4: `sub %cl,%al`
  with `al=1, cl=0xff` reported no borrow out of the low nibble
  (`gpr_check subb@1`: native `0x11`, WIE `0x01`). One extra `ubfx` brings the
  source back down. `gpr_check.py` is **1335 of 1335, 0 differences in all three
  arms** (iced, vm, jit) where the vm and jit arms each had 8; the affected cases
  were `addb/addw/subb/subw` at both input pairs. The differential suite could
  not have caught it — see §13 item 2.
- **The differential suite now compares all six flags.** `Case::defined` was a
  mask over the host `NZCV` field only, so `PF`/`AF` were never checked on
  either side — which is how the narrow-`add`/`sub` `AF` bug below survived 351
  cases × 300 random states. Arithmetic rows now carry `cases::PF_AF` (a bit
  outside the `NZCV` field), and `check.rs` builds the expected shadow value
  from iced's `Rflags` (`PF` inverted into bit 0, `AF` → bit 1, `DF` → bit 2) to
  compare against the vCPU's `SHADOW_FLAGS` register. Verified both ways: with
  the narrow-`AF` fix reverted the suite fails (`sub al,cl`, `add ax,0x1234`,
  `add word [rsi+2],cx`, …), and it passes with it.
- **Two `cmpxchg` `PF`/`AF` bugs, found by that comparison the moment it was
  switched on.** The lowering threw the `subs` difference into `ZR` and passed
  `rax` to `shadow_flags`, so `PF` came from the minuend and `AF` from the
  destination alone; and the operand order into `shadow_flags` then made `AF`
  the difference alone. The difference now lands in `AUX` and `AF` is
  `bit4(acc ^ dst ^ difference)`.
- **`ret`'s range guard is gone; `XN` does the job instead.** The guard was four
  words on every return (`sub`/`sub`/`eor`/`tbz` against the cache bounds kept in
  `x23`/`x24`) because the guest can write the shadow stack and a forged `x30` is
  then an arbitrary host address. The upper half is now mapped with `XN`
  everywhere but the code cache — table, shadow stack and vector arena — so the
  same forged return *faults* rather than running, and `ret` is
  `ldr ADDR,[RSP],#8; ldp x30,VALUE,[SP],#16; eor AUX,VALUE,ADDR; cbnz; ret`.
  A fault whose ESR says instruction abort *at the address `x30` held* is now
  recognised as a wild return (`Vm::is_wild_return`) and resolved by looking up
  the guest address the pair still carries in `x17` — the same resolution the
  mismatch path does — in both the harness and `VmCpu`. Measured:
  `fib` 1.64→**1.58×**, `instr_bench call_leaf2` 1.95→**1.72×**, `call_ret`
  1.90→1.68×. `x23`/`x24` are no longer reserved or written.
- `check` is 351 cases (347 + the four rotates) and 29 scenarios, 0 failing.
- The seven guests the loop started from (`cpp_dtor`, `cpp_types`, `cpp_throw`,
  `cpp_threads`, `cpp_multi_catch`, `ucrt_coverage`, `spawn_child`) now report
  the same exit code on both backends: six pass, and `spawn_child` fails on
  *both* with `CreateProcessW failed: 2` — the child executable is not where the
  guest looks, which is the harness's environment, not a backend.
- `7za b -mmt=1 -md=64k` still completes identically after this session's five
  fixes (one result row, `Tot:` line), which is the real-guest check that
  matters for them: 7za leans on `cmpxchg` locks, `VirtualFree` and narrow
  integer flags.
- Micro suite: **63 identical, 2 not — and both of those are the 20 s cap
  killing the *iced* arm** (`long_loop`, `rep_lengths`, exit 137) while the VM
  finished them. So every guest the sweep runs now behaves the same on the VM as
  on the interpreter; `pt_basic`, `dir_watch`, `chain_hops` and `mt_contention`
  all went from failing to passing (§11).
- **`VirtualFree(MEM_RELEASE)` failed under the VM.** `mt_contention`'s
  `va_churn` phase reported a failure, and it reproduced with a *single* worker
  thread, so it was never the thread slots. The engine's `virtual_free`
  rewrote `size = 0` (which is what `MEM_RELEASE` means) into the VAD's
  `region_size` before calling `GuestMemory`, which rejects a release that names
  a size — `win32(87): VirtualFree MEM_RELEASE requires size 0`, visible only
  after instrumenting the call. iced's engine passes `size` through, which is
  why the interpreter ran the phase. The rewrite now only feeds the mirror
  resync, and the guest passes on 1, 4 and 8 threads with every phase enabled.
  `UnmapViewOfFile` takes the same path (`virtual_free(base, 0, MEM_RELEASE)`),
  so it was failing under the VM for the same reason.
- `gpr_check.py` **1335 of 1335, 0 differences in all three arms** (iced, vm and
  the JIT), `sse_check.py` 471 of 471, 0 differences.
- `instr_bench/run.py` under `WIE_CPU=vm` (it inherits the environment, and
  `target/release/wie` has to be ad-hoc signed first): every case it can finish
  reports **"results identical in all arms"**, so it is both a cost table and a
  correctness check. Against Rosetta 2, ns per instruction:
  `load32/load64/load_stack/store*/add_mem_r/imul_rr/lea/adc_rr/cmp_jcc/
  cmp_cmov/cmp_set/addsd/paddd/shl_cl` 0.99–1.02×, `load8` 1.10×, `load_idx`
  1.11×, `cmp_rr` 1.09×, `movdqu_load` 1.09×, and three above the target:
  **`movdqu_rip` 1.55×** (a constant-pool load costs a 4-word `mov_imm` of the
  absolute address because the folded form has no base register),
  **`call_leaf2` 1.96×** (0.177 → 0.347 ns; `call`+`ret`, the same cost that
  makes `fib` 1.62×), and **`div_r32`, which does not finish**: `div` is a
  deliberate fallback, so 16 M of them at 2.5 µs each is 40 s a pass, against
  20.4 ns per `divl` for the iced engine stepping it natively (18.4× Rosetta).
- **7za no longer faults.** `7za b -mmt=1` used to die after ~2 s with
  `invalid memory access` at `0x215fc3de78`; it now runs the benchmark to
  completion. Measured with `-md=64k -mmt=1` (the only size that finishes in a
  sitting): **74.15 s under `WIE_CPU=iced`, 74.69 s under `WIE_CPU=vm`**, same
  one-row table out of both. The default dictionary exceeds 5 minutes on *iced*
  too (300 s cap, not one row printed), so the old "no completion time" was
  never a VM-only symptom — see §12 for why the two runs print speeds that
  differ by 4000× while taking the same wall time. Two translator bugs were in
  the way, both found by the cross-engine state diff described in §12, not by
  reading code:

  1. **8/16-bit `add`/`sub` with dead flags.** The emitter shifts both operands
     to the top of the word so `adds`/`subs` report the narrow flags, and shifts
     the result back down. The shift *up* only happens when the flags are live,
     but the shift down was unconditional, so with dead flags the result byte
     was shifted out of the word and the destination's low byte became zero:
     `add %cl,%cl` in 7za's itoa loop turned `rcx` from `0x178` into `0x100`.
     Covered by `add cl,cl; cmp eax,ecx` and two siblings — the trailing `cmp`
     is what makes the flags dead, which no single-instruction case could.
  2. **A store of an immediate with a large displacement.** `mov` put the value
     in `IMM` and then computed the address, and an address the addressing mode
     cannot fold is built through `IMM` too, so the store wrote the
     displacement: `movl $1,0xf5b0(%rdi)` wrote `0xf5b0` into the range
     decoder's state, which is what the wild pointer came from. The same hole
     existed in `setcc [mem+disp32]`. The value now lives in `VALUE`; three
     cases with a `0x1001` displacement cover both (the case buffer had to grow
     to 8 KiB for them to have somewhere to write).
- `./scripts/vm.sh compare`, VM against Rosetta 2, kernel result identical to
  Rosetta's in every row. After the `PF`/`AF` liveness fix below: `alu` 1.00×,
  `sib` 0.97–1.01×, `bytes` 0.99–1.01×, `indirect` 0.85–0.89×, `fp` 1.00–1.01×,
  `chase` 1.11×, `branch` 1.19–1.20×, `fib` 1.62×. Each kernel is one unit with
  zero lookup misses, so these measure translation quality, not boundary cost.
  Before the fix the same command gave 1.19/1.78/2.28/1.02/1.01/1.10/1.31/1.80 —
  and a worktree at `d7ca68e` gave 1.20/1.79/2.31/1.02/1.00/1.11/1.26/1.81, so
  the old "0.88×–1.15×" claim in this plan was never reproducible; it is now.
  What is left is `fib` (1.62×, recursion: `call`/`ret` plus the shadow stack)
  and `branch` (1.19×).
- `instr_bench`, VM against the Cranelift JIT: `add_rr` 0.98×, `imul_rr` 0.99×,
  `paddd` 1.03×, `adc_rr` 0.58×, `shl_ri` 0.51×, `load64` 0.19×, `movdqu_load`
  0.058 ns (0.18×), `call_ret` 0.07×. Translated code is at parity or ahead.
- `7za` listing its usage is down to **5 fallbacks, all `Cpuid`** (it was 53
  with 8- and 16-bit arithmetic, 3 144 before that). What got it there:
  one-operand `mul` (`umull`/`umulh` into `rdx:rax`, `CF`/`OF` from the high
  half), `cvtsi2sd` (`scvtf dd, wn|xn`, then a 64-bit lane insert — a 32-bit
  insert truncates the double, which is what `cvtsi2ss` wants and this does
  not), and `movlpd` (`ldr d`, then a lane insert that leaves the upper half
  alone where `movsd` clears it), one-operand `imul` (`smulh`/`smull`, `CF`/`OF`
  from the product against the sign extension of its low half), and `ret imm16`
  (the pop, then the immediate off `rsp` — iced gives that form an operand, so
  it slid past the plain-`ret` arm and fell back).
- 7za's `b` benchmark — 20 seconds of LZMA — went from 3 377 414 fallback
  instructions to 8 787 once `shl`/`shr`/`sar r,cl` were translated (its inner
  loop, and to 3 732 once 8- and 16-bit `add`/`sub` were, then to **75** once
  high-byte sources (`movzx ecx,ah`) and `bt`/`bts`/`btr` were translated. The
  3 165-step "movzx" loop at `0x4eee44` is a byte-at-a-time mixer reading `ah`,
  `al` and `ah >> 8`: one bitfield move each. What is left: `Cvtsi2sd_xmm_rm64`
  (21), `Mul_rm32` (17), `Mul_rm64` (11), `Cpuid` (9), `Div_rm64` (8),
  `Movlpd_xmm_m64` (7), `Retnq_imm16` (2). `WIE_VM_STATS` counts *iced steps*
  per name, so a name there is the instruction that ran interpreted, not
  necessarily the one the translator refused; `WIE_VM_TRACE` with
  `grep 'iced step'` gives the addresses.
- 7za.exe listing its usage, a real guest, went from 3144 fallback instructions to 53
  (`Shl_rm32_CL` 47, `Cpuid` 5, `Add_rm8_imm8` 1) after the 8- and 16-bit forms
  landed, with the same exit code as the interpreter.
- Every **fallback** still costs ~2.5 µs, and that is the whole cost model: the
  round trip is not the iced step, it is the vector stub plus 16 GPRs and 16
  XMM registers. Coverage is the performance lever, which is why the micro suite
  is now down to one fallback per process, `Fninit`.
- **Eviction is one segment, not the whole cache.** The cache is split into
  segments of `WIE_VM_CACHE_WORDS / WIE_VM_SEGMENTS` words (default: enough
  segments that each holds at most 16384 words, clamped to 64). When the segment
  being filled runs out, the *next* segment is recycled: its guest addresses are
  unpublished from `translated` and from the inline lookup table (tag
  `u64::MAX`), the shadow return stack is reset (its pairs may hold host
  addresses in the reused words, and a stale pair only costs the mismatch path,
  which looks the guest address up), and the unit is translated again — it has
  to be, because it points at neighbours, and a recycled segment may have held
  some of them. Everything in the other segments stays live. `WIE_VM_SEGMENTS=1`
  gives back the old flush.
  - Correctness: 65 micro exes run under `WIE_CPU=vm` in five cache layouts —
    default, 20000×2, 40000×4, 18400×2, 20000×1 — and **exit code and stdout
    are identical in all five**, the only differences being `ws2_echo`'s
    ephemeral port. `cpp_threads` overflows a 20000×2 cache and recycles four
    times in a 0.3 s run, `cpp_types` twice.
  - Red proof: with the recycled addresses left in `translated`, `cpp_types`,
    `cpp_threads` and `cpp_dtor` all exit 1 at the same caches they exit 0 with,
    so the A/B does detect a broken recycle.
  - A degenerate layout was found and guarded by that sweep: when a unit is
    nearly as long as a segment (measured: `cpp_threads`' 9170-word unit against
    a 9200-word segment at `18400×2`), every new unit recycles the one before
    it, nothing is ever `known`, and the guest re-translates in full at every
    entry — **40 s against 0.3 s**, i.e. worse than the flush it replaced.
    Recycling is now only taken when a segment holds **two** of these units;
    otherwise the unit falls through to the old flush, which at least keeps two
    units alive. That layout now takes 1 s.
  - The check harness is not a witness here: `examples/vm/engine.rs` has its own
    translate-on-demand loop with no eviction at all (it errors when the cache
    is full), and its cases are far too small to fill even a 16 KiB cache.
- **The address guard exists, is correct, and is opt-in (`WIE_VM_GUARD=1`).**
  Every guest access now tests the register that forms its address before the
  access runs: `ubfx x23, <reg>, #63, #1` then `cbnz x23, <fault stub>`, with one
  `hvc EXIT_INVALID_ACCESS` stub per (register, size, store) pair. The stub
  immediate carries the size and the direction, `x16` carries the address, and
  the engines turn it into the same `InvalidMemoryAccess` iced reports (the
  harness into `invalid memory access at …`). Sites: `access` (both the folded
  and the materialised paths, plus `fs:`/`gs:`), `push`/`pop`, `call`/`ret` (the
  guest stack), the string-op loop body, and the three SSE paths that load
  through `ADDR` (`cvtsi2ss`, `cvtsi2sd`, `movlpd`). Sound because every address
  the guest may name has bit 63 clear: with `|disp| < 2^31` a clear-top-bit base
  cannot reach `0xFFFF_8000_0000_0000`, and an *indexed* access materialises the
  sum first (a scaled index can wrap into the upper half, so the sum is what is
  tested). A fixed address is checked at translation time and becomes an
  unconditional exit.
  - It is **off by default** because of what it costs: two words and two µops in
    front of every access, and the `rosetta_bench` kernels are one access per
    instruction. `compare` with the guard on: `alu` 1.00× → 1.36×, `sib` 1.01× →
    1.33×, `bytes` 0.99× → 1.97×, `fib` 1.58× → 1.78×. With it off the same
    command is back to 1.00/1.01/0.99/1.58. The folded `[base, index, lsl #3]`
    form now survives only when no guard is emitted, which is what keeps `sib`
    at 1.01× in the default build.
  - Correctness with the guard on: `./scripts/vm.sh check` 351 cases × 300 rounds
    0 failing and **35** scenario results 0 failing (33 by default), the extra
    three being `upper_half_access`. That scenario loads from, stores to and
    indexes off the translation of the first guest instruction — a real
    translator address on every run — and asserts the fault names it and that
    the instruction after the access did not run. Proven red before the guard
    existed: the same scenario read `0xab010000aa0003f2` out of the code cache.
  - The scenario that used to forge a shadow pair (`forged_return_pair`) still
    runs by default and is skipped when the guard is on, since the guard refuses
    the stores it needs; `mismatched_return_pair` was added because a `ret` whose
    pair disagrees with the guest stack is now the only way to reach the mismatch
    path from guest code.
- **The packed-integer SSE2 ops a real guest runs are translated**, one
  instruction each: `pand`/`pandn`/`por` (`and`/`bic`/`orr v.16b`), the four
  `psub*` (`sub v.T`), the eight `punpck*` (`zip1`/`zip2` — the halves the
  interleave works on are the 8-byte lanes, so the element size is the *suffix*,
  not 64 bits), `pcmpeq*` (`cmeq v.T`), `packuswb` (`sqxtun` + `sqxtun2`) and the
  eight immediate shifts (`shl`/`ushr`/`sshr`), including the counts at or past
  the lane width — x86 clears the lane shifting *left* that far and fills it with
  the sign shifting *arithmetically* right, and `shl` cannot encode a shift by
  the whole lane, so that case is an explicit clear.
  - Measured on `micro-exes/rosetta_bench`'s PE: its fallback list is now
    **1 instruction, `Fninit`** (was 71 941, all SSE after the divide fix), and
    `./scripts/vm.sh throughput 1` drops `alu` 349 → **161 ms**, `sib` 285 →
    **100 ms**, `fib` 391 → **202 ms**, `bytes` 313 → **130 ms**, checksums
    equal on every row.
  - Coverage is 30 new differential cases (387 total, 300 rounds each against
    iced, one round trips every lane and every edge count) plus `sse_check.py`,
    which is what caught the first version: it shifted by an immediate computed
    from the lane width in *bytes* instead of *bits*, and `psrad_17` came back
    with `80000000` in each lane instead of `ffffffff`. `check` had passed.
- **64-bit `div`/`idiv` are translated, in the two shapes compiled code makes.**
  The dividend is the whole of `rdx:rax`, and a 128-by-64 division is not
  something AArch64 has, so what is lowered is `rdx` zero (`xor edx, edx`) and
  `rdx` holding the sign extension of `rax` (`cqo`) — plus, for `div`, any `rdx`
  below the divisor. A genuine 128-bit dividend leaves through
  `EXIT_UNSUPPORTED` and runs as one iced instruction. The three fault cases are
  the same three the 32-bit form routes through `EXIT_DIVIDE`: a zero divisor,
  `div` with `rdx >= divisor`, and `idiv` with `INT64_MIN / -1` (the `negs`
  overflow test, *not* `adds rax, rax`, which also overflows past 2^62).
  - Measured on `micro-exes/rosetta_bench`'s own PE (host wall time, `wie run`):
    the permutation `main` runs before any kernel is 8.4 million `x % i`, and it
    was **21 606 ms on the VM against 4 874 ms on iced** — every one of them a
    `Div_rm64` fallback at 2.5 µs. After the change the same setup is **710 ms**
    on the VM (0.15× iced) and the fallback list no longer contains `Div_rm64`
    at all (`WIE_VM_STATS`: 8 460 548 → 71 941 fallbacks, and what is left is
    SSE). End to end, `alu` 42 237 → **352 ms** and `fib` 27 114 → **398 ms**
    against iced. The instruction itself, in `instr_bench`: the new `div_r64`
    case is **1.00× Rosetta** (0.861 ns against 0.861), where the same shape
    through the fallback was >2.5 µs.
- **Translated code runs at EL0, and the page tables are the upper-half fence.**
  `WIE_VM_EL0` (on by default, `=0` for the old behaviour) drops the guest to
  EL0t, marks the translator's pages `EL1` only and the guest's `EL0` — so a
  translated **store** at an upper-half address is refused by the hardware, with
  no test emitted and nothing paid per access. What a guest can still `ldtr` its
  way into is what translated code must itself reach: the code cache is `EL0`
  read-only and executable (it is fetched), the lookup table `EL0` read-only (the
  inline probe reads it), the shadow stack `EL0` read-write (the pair push writes
  it, and forging a pair is already caught by the guest-stack comparison). The
  vectors page and the per-vCPU vector area stay `EL1`.
  - Two things follow from being at EL0 and both are wired: `hvc` is *undefined*
    at EL0 in this VM (EC 0 at the instruction), so every exit is `svc`, and the
    host's synchronous-from-lower-EL vector entry relays it —
    `hvc #FAULT_HVC; eret` — which the host decodes by `ESR_EL1`: `EC` 0x15 is
    the guest's trap and its immediate is the kind, anything else is a real
    fault, named from `ESR_EL1`/`ELR_EL1`/`FAR_EL1` exactly as before. The
    `eret` is what lets a resumed guest continue after its own `svc`; the
    exception is taken from EL0, so aborts now read `EC` 0x24/0x20 (from a lower
    EL) rather than 0x25/0x21.
  - **Nothing measurable is paid**: `./scripts/vm.sh compare 2` at EL0 gives
    `alu` 1.00–1.09×, `sib` 0.98–1.02×, `bytes` 1.00×, `fp` 1.00–1.01×,
    `indirect` 0.72–0.82×, `branch` 1.17×, `chase` 1.10–1.16×, `fib` 1.60–1.62×,
    all `same` — the same numbers as EL1. `vm.sh pe`'s fault inside the VM is
    37.1 ns per fault at EL0 against 38.2 ns at EL1.
  - `check` at EL0: 354 cases × 300 rounds and **34** scenario results, 0
    failing; `WIE_VM_EL0=0` still gives 354/0 and 33/0.
  - The red proof is one bit: with the code cache left `EL1`-only while the
    guest runs at EL0, translated code cannot even be fetched (`check` stops with
    `esr 0x9200000f` at the first unit). With the bit back, `upper_half_access`'s
    store half passes on the page permission alone (no `WIE_VM_GUARD`), and its
    load half still runs only under the guard.
- **Each unit ends with a literal pool, and `call`/`lookup` load from it.** A
  direct `call` needs the guest return address in a register and a lookup needs
  the table address: both were three-word `movz`/`movk` constant loads, and both
  constants are fixed for the life of the unit, so `Emitter::literal` emits one
  `ldr` and the pool is appended after every stub (padded to an even word, 8
  bytes per distinct value, never fallen into). A unit whose instruction failed
  to translate drops its own pool sites with the rest of its half-emitted words.
  Measured: `instr_bench call_ret` 1.68× → 1.53× (0.444 → 0.408 ns against
  Rosetta's 0.266), `call_leaf2` 1.72× → 1.52×, `fib` 1.58× → 1.56×, and the
  other kernels are unmoved (`alu` 1.00×, `sib` 0.99–1.03×, `bytes` 0.99–1.01×,
  `fp` 1.00–1.01×, `indirect` 0.71–0.74×, `branch` 1.18×, `chase` 1.09–1.13×).
  The win is smaller than the word count suggests because the pool load is a
  cache access on the same line as the code that is running, and `fib`'s cost is
  the pair push/pop, not the constant.
- **The shadow stack had no guard page above it; the code cache started at the
  first address past the block** (§12). An underflow — a `ret` past the sentinel
  — therefore popped the code cache as saved pairs, and one whose guest half
  matched the guest's own return address jumped to two instruction words read as
  an address. `CODE_BASE` now leaves one unmapped page between the two
  (`0x510000` → `0x511000`), which is the page `Vm::is_shadow_guard` already
  named. `check`'s `recursion past the shadow stack` scenario is the witness: it
  faulted with `esr 0x8a000000 elr 0x17fffff7d4000022` (two code words packed)
  before the page existed and is green after.
- **32-bit `div`/`idiv` are translated, including the two `#DE` cases.** The
  divisor goes to `IMM` (zero-extended, or `sxtw` for `idiv`), the dividend is
  `rdx:rax` folded into `TAIL` with `bfi`, and `udiv`/`sdiv` produce the
  quotient; the remainder is `msub`. AArch64 divides where x86 faults, so both
  fault cases are checked and leave through a new out-of-line stub kind
  (`EXIT_DIVIDE`, immediate bits 4-5: 1 zero divisor, 2 unsigned quotient that
  does not fit, 3 signed): a zero divisor is `cbz`, the unsigned overflow is
  “anything left above bit 31”, and the signed one is “sign-extending the
  quotient's low half must give it back”, which also rejects `INT64_MIN / -1`.
  `VmCpu` reports `CpuError::DivideByZero(rip)` and the two overflow messages —
  the same three things `exec::exec_div` gives iced.
  - **`instr_bench/run.py div_r32` now finishes**: 1.870 → 1.869 ns against
    Rosetta's ~1.2 ns (`1.68x`), where before it could not complete at all
    (§13 item 3 recorded `>2.5 µs` per instruction through the fallback, so the
    case used to hit the time cap). The remaining gap is throughput of an
    eleven-word sequence, not the divide: Rosetta's ~4 cycles per `divl` are what
    a dependency-free loop can do.
  - The check harness learned to compare **fault against fault**: iced's error is
    now the expectation for a case that faults, and the two engines' messages are
    matched by kind (`fault_kind`). Three new cases (`div ecx`, `idiv ecx`,
    `div dword [rsi+4]`) run with operands set up on purpose — every eighth round
    a zero divisor, every eighth a quotient that cannot fit, one round
    `INT32_MIN / -1`, the rest the sign-extended shape compiled code uses; the
    memory form takes whatever the buffer holds, with iced as the authority on
    both the value and the fault. Proven red three times: dropping the zero-divisor check
    gives `iced integer divide by zero …, vm no fault`, dropping the unsigned
    overflow check gives `iced div overflow, vm no fault`, and dropping the
    signed one gives `iced idiv overflow, vm no fault`; restoring each is green
    at 353 cases × 300 rounds.
  - The 8- and 16-bit forms and the 64-bit form stay on the fallback: the last
    one needs a 128-by-64 division the CPU does not have (§13 item 3).
- **A packed shift by a count in an `xmm` is translated** (§13 item 4). x86
  takes the low 64 bits of the source as one count for every lane and saturates
  at the lane width, which is exactly what `ushl`/`sshl` do with a signed count
  byte, so the count is broadcast to every lane's low byte (`fmov` to `AUX`,
  `dup .16b`), clamped there with a flag-free `umin` against `movi #0x7f`, and
  negated per lane (`sub` from a zero vector) for the three right shifts — five
  words, seven for a right shift, against ~2.5 µs through the fallback.
  `dup`/`umin`/`sub` leave `NZCV` alone, which matters because the packed shifts
  are the one SSE family that does not set flags: a `cmp`-based clamp wrote `SF`
  and `ZF` and the first version failed `check`'s nine new cases on `nzcv`
  alone. `sse_check`'s 24 `*_r*` cases now run translated, still 471 of 471.
- **Base plus scaled index plus a displacement is two words, not three.** The
  register-offset addressing mode takes no displacement, so the old path summed
  the whole address (`add` + `add` immediate) and then loaded; folding the
  displacement into a copy of the base leaves the access free to use
  `[ADDR, index, lsl #scale]` for its own size: `add x16, x6, #0x10` then
  `ldr x0, [x16, x3, lsl #3]`. It is only sound where the guard is not emitted
  (the EL0 default), because a guard cannot test an address the access computes;
  with `WIE_VM_GUARD` the sum still goes through `ADDR`. `instr_bench load_idx`
  went **1.14× → 0.98×** (0.076 ns against Rosetta's 0.078), the same fold
  carries over to `vector_indexed` for a 16-byte access, and three cases pin it
  (`mov rax,[rsi+rbx*8+0x10]`, `mov [rsi+rbx*8+0x18],rdx`,
  `mulsd xmm0,[rsi+rbx*8+0x10]`) — 399 cases now.
- **The unsigned 32-bit `div` never assembles its dividend.** x86 faults exactly
  when `edx >= divisor`, which is one `cmp` on the 32-bit halves, so the whole
  `rdx:rax` build (`mov` + `bfi`, then a 64-bit divide and a 64-bit `msub`) is
  unnecessary: the sequence is `mov w19` (zero-extend the divisor), `cbz`,
  `cmp edx`, `b.hs`, `udiv w`, `msub w`, `mov w0` — seven words with a 32-bit
  divide, where it was ten with a 64-bit one. Signed keeps the wide path,
  because its overflow condition is not a compare on the halves, but it lost two
  words too: one `cmp x, w, sxtw` replaces the sign-extend plus `subs`, and the
  remainder goes straight to `rdx`. `instr_bench div_r32` went **1.45× → 0.89×**
  (0.985 ns against Rosetta's 1.111) and `div_r64` stayed 1.00×.
  - Red proof: the first version kept the 64-bit `msub`, so the remainder was
    computed from rax's *upper* half, which `div r32` ignores. `gpr_check`'s
    `divl@0/@1/@2/@4` failed in both arms (8 differences, `rdx` holding
    `0123456713579bde` where iced gives `0000000013579bde`); green with
    `msub w2, w21, w19, w0`.
- **A constant address is cheaper as `movz`/`movk` than as a literal-pool load**
  (§12). Replacing the four-word immediate in `lea` with one `ldr` from the pool
  — the trick that pays for `call` and the lookup table — took `movdqu_rip` from
  1.47× to **3.75×**, because the pool load is a dependent load feeding the
  access while the immediate chain has no memory in it. Reverted; the reason a
  RIP-relative load stays at 1.51× is that the constant needs three words where
  a JIT at a known address spends two on `adrp`+`add`, and `adrp` cannot reach a
  guest image at `0x140000000` from a code cache at `0x511000`.
- **`PF`/`AF` are no longer computed where the flags are written.** A flag
  writer now stores two words — `PRES` (`x24`) = its result, `PTMP` (`x25`) =
  `dst ^ src` — and the **host** turns them into `FLAGS` bits 0 and 1 when the
  guest stops (`a64::materialise_flags`, called from `snapshot_thread_context`
  and from the check harness's exit; `a64::seed_record` puts the record back in
  step whenever the host writes `FLAGS` itself, which is what the fallback
  interpreter's `RFLAGS` round trip and a restored thread context do). This is
  possible because no *translated* instruction reads either bit: `jp`/`setp`/
  `cmovp`/`pushf`/`lahf` are all refused, so every reader is host-side.
  The soundness rule is `flags::traps`: a write whose `PF`/`AF` can be observed
  has to keep the record, and "observed" includes every way control can leave a
  unit *without* a flow-control change — any memory operand (the guard can
  fault) and `div`/`idiv` (`#DE`) — plus any instruction the translator
  refuses, which the analysis cannot see, so `translate` re-emits such a unit
  with every write live (`emit_unit` returns whether it refused anything).
  Measured: `fib` 1.45× → **1.17–1.18×** (its inner loop was paying the nine-word
  sequence on every compare), `branch` 1.16–1.17× → **1.10×**, `alu`/`fp`/
  `indirect` unmoved; `sib` 1.00× → 1.08–1.11× and `bytes` 1.00× → 1.17–1.18×
  because their loops write flags right before a load or store, which now has to
  keep the record. Two red proofs: the fold's scratch first went in `AUX`, which
  is a *result* register for half the call sites (26 cases failed on `AF`), and
  `narrow_compare`'s operands live at the top of the word, so `PTMP` has to be
  brought down with `PRES` (`cmp ax,cx` failed on 4 rounds until it was).
  `a_write_before_a_memory_operand_keeps_the_record` pins the rule (red with
  `traps` removed) and `a_seeded_record_materialises_back_to_the_same_flags` pins
  the pair.
- **The measurement that made the `PF`/`AF` deferral worth doing.** Dumping the
  `branch` kernel's unit one guest instruction at a time — a throwaway test
  printing `Unit::entries` and the words, disassembled with `llvm-objdump` over
  `.inst`-ed words — showed its two `cmp`s per iteration at **12 words each, 10
  of them the `PF`/`AF` sequence**, out of a 31-word loop, and that the sequence
  could lose two of those words for free: the mask in front of the parity fold
  and the extract behind it were both unnecessary (three `eor`-shifted folds on
  the raw result leave the odd parity of the low byte in bit 0 by themselves),
  and `AF` needs no copy of `dst` when the fold runs in the caller's own `TAIL`
  copy. Nine words was still the wrong answer, so §13 item 8 removed the rest.
- **A unit could be emitted without its own entry.** `discover` starts at the
  entry, but emission walked the instructions in *address* order and stopped at
  `UNIT_WORDS`; for a backward `call` whose callee fills the budget first (a
  unit whose entry is not its lowest address) the entry block was simply never
  emitted, so the host had no word to jump to and `VmCpu` reported `vm: no
  translation for …`. That was the whole of the four `cpp_*` guest failures the
  micro sweep kept showing (`cpp_dtor`, `cpp_types`, `cpp_throw`,
  `cpp_multi_catch`, all four passing through `__pthread_self_lite`), and the
  sweep is now `same=64 differ=1`, the one being the iced arm's 20 s cap. The
  entry's fall-through chain is emitted first and the rest follow in address
  order;
  `a64::translate::tests::a_unit_always_holds_its_entry` is the witness — red on
  the old order, and the rewrite was re-measured rather than assumed: `branch`
  1.22–1.23× with the address order and 1.20–1.22× with this one, identical word
  counts, so the cheaper-looking order does not cost anything.
- **`bswap` was the last hot fallback a real guest hits, and it cost 21× the
  whole run.** A deterministic A/B — `real_exes/7za.exe h -scrcsha256` over a
  32 MiB file, `--root /tmp/7zh --max-api 50000000` — returns the same digest on
  both engines, `eaf8abf2…66f70`, and the VM's fallback tally named the
  instruction rather than leaving it to guesswork: `Bswap_r32=8388676
  Cmove_r16_rm16=8 Cpuid=5`, i.e. exactly 32 MiB / 64 B × 16 words, which is
  SHA-256's message load. At the 2.5 µs round trip that is all of the 21.9 s the
  VM spent; `bswap r32/r64` is now one flag-free `rev` (`asm::rev`; the W form
  zero-extends, so the 32-bit guest instruction needs nothing else, and a 16-bit
  `bswap` never reaches it because `gpr` refuses size-2 registers). After it the
  same digest in **1.05 s** — three runs on the same 32 MiB — against iced's
  **81.0 s**, 77×, with the tally down to 13 fallbacks; the scaling is
  hash-bound, not launch-bound (4 MiB → 0.27 s). The unit test
  `bswap_is_a_single_rev` pins both encodings and is red with the dispatch line
  removed, and the existing `bswap` row in `gpr_check` (1335/1335, unchanged) is
  what now covers the translated path. Kernels unmoved, as expected: none of
  them byte-swaps.
- **`cdq`/`cqo` were on the fallback, next door to the `cdqe`/`cwde` that were
  not.** The compressor path of the same guest named them: `7za a -mmt=1 -mx1`
  over a 1 MiB tree reported `Sbb_r8=6 Sbb_r16=6 Cpuid=5 Cdq=1`, and `cdq` is
  the first instruction of every 32-bit signed divide. Both forms *write* `rdx`,
  so one arithmetic shift at the width that holds the sign is the whole
  instruction (the W form zero-extends, which is what writing `edx` does): one
  word, no scratch, no flag. The tally is now `Sbb_r16=6 Sbb_r8=6 Cpuid=5`, and
  the archive is byte-identical between the engines (`9cde1395…91f7`) with iced
  at 9.82 s and the VM at 0.13 s.
  - `cwd` is deliberately *not* translated: it writes `dx` alone, so the sign has
    to be inserted into `rdx`, and the only sequence that contains it is a 16-bit
    `idiv`, which is a fallback. A trial lowering, `asr w19, w0, #15` then
    `bfxil x2, x19, #0, #16`, failed `check` because the lowering was wrong:
    `asr` shifts bits 15..30 of `eax` down, which is the sign of `ax` only when
    `eax` already sign-extends it. `sbfx w19, w0, #15, #1` replicates bit 15
    alone, and with it the same `cwd` case passes (402 cases × 300 rounds,
    0 failing). An earlier note here said the executed words differed from the
    emitted ones. That was wrong: the harness stops a case at its first failing
    round, so "1 failing" counts cases, not rounds.

## 12. Gotchas, each of which cost a session

- **`check`'s "N failing" counts cases, not rounds.** A case stops at its first
  bad round, and the `(round k)` in the `FAIL` line says which. "1 failing" says
  nothing about the other 299 rounds.
- **A constant address is not a literal-pool load.** `call` and the lookup
  table got a word cheaper per use by loading their fixed value with `ldr` from
  the unit's pool, so the same was tried for the constant iced folds into a
  RIP-relative operand: one word instead of `movz`/`movk`'s three or four. It
  made `movdqu_rip` **1.47× → 3.75×**. The pool load is a *dependent* load in
  front of the very access being computed, and it serialises against it, where
  the immediate chain has no memory in it at all. Keep the pool for values that
  are stored, compared or passed on, and keep `mov_imm` for an address that the
  next instruction loads through.

- **`tbz`/`tbnz` do not test the bit they name, once the bit number is 32 or
  more.** The address guard wants one instruction ("is bit 63 clear?") and the
  encoding of `tbz x4, #63` is what `llvm-mc` produces, but this vCPU takes the
  branch for values whose bit 63 is *set* as well: it appears to test `b40`
  (bit 31) and ignore `b5`. A scenario now pins it with hand-assembled words
  (`tbz_bit_63_is_not_tested`), and the guard spends `ubfx` + `cbnz` instead.
  Cheap to re-check if the guard ever needs to be a word shorter.


- **Diffing the two engines' state is what finds translator bugs.** Both
  backends can dump `R <rip> <16 GPRs>`: `WIE_VM_REGS=1` at every unit entry,
  `WIE_ICED_REGS=1` with `WIE_REGS_RIPS=<file>` of hex rips before every step at
  a listed rip (the filter is what keeps a minutes-long guest from writing
  gigabytes). Compare streams in order, aligning on `(rip, rsp)` — plain `rip`
  misaligns the moment a recursive function is on the stack. `WIE_VM_UNIT=1`
  gives per-instruction VM dumps, but it changes what is translated, so it can
  hide a bug that only exists mid-unit; use it to *reproduce* (`7za b` faults
  at the true rip `0x4d40fc` that way), not to conclude. `WIE_VM_WATCH_MEM=<hex>`
  adds the 8 bytes at a guest address to every unit entry, which names the unit
  that wrote a corrupt word.
- **`PF`/`AF` are only materialised when something reads them**, via
  `live_shadow_flags` (`a64/flags.rs`): the same backward dataflow as
  `live_flags`, narrowed to those two flags, with a unit exit counting as a
  reader. Computing them costs ten host instructions per flag write, which was
  the entire gap on `bytes` (2.3×) and `sib` (1.8×) — and the analysis silently
  never fired for a whole session because iced's `RflagsBits` are *not* `RFLAGS`
  bit positions: `OF`=1, `SF`=2, `ZF`=4, `AF`=8, `CF`=0x10, `PF`=0x20. A mask of
  `(1<<2)|(1<<4)` therefore matched `ZF|CF`, so every conditional branch looked
  like a parity read.
- **The clock is not deterministic**, so a divergence at a register that came
  back from a fake API (`QueryPerformanceCounter`, `GetTickCount`) is noise.
  Filter the dump to the region you are chasing instead of trusting the first
  mismatch in a whole-run stream.
- **`PSTATE.SSBS`** — see §10. Clear it and store/reload code runs at half speed.
- **One vCPU per thread, one VM per process.** A second `hv_vcpu_create` on the
  same thread returns `HV_BUSY` (`0xfae94002`); from another thread it succeeds.
  The binary needs the hypervisor entitlement, which `scripts/vm.sh` signs in,
  and VM tests stay out of `cargo test` for that reason.
- **The upper half is mapped `XN` except the code cache**, and that, not a
  range check, is what confines a `ret`. It also means an instruction abort at an
  address no guest owns is a forged shadow pair, not a guest access violation —
  `Vm::is_wild_return` keys on ESR `EC` = 0x21 plus `far == x30`. The vector page
  keeps execute permission because the host runs its register stubs there.
- **iced caches decoded instructions by address, process-wide.** Differential
  cases must use a fresh guest address each, or a case inherits another's decode.
- **iced spells a string destination `OpKind::MemoryESRDI`, not `Memory`** —
  that, not the mnemonic, is how `movsd` the string op is told from the SSE one.
- **`rep` as an inline loop** is the translator's only backward branch. The
  empty-count `cbz` must be patched past the loop, not to its body (patching it
  to the body ran one store for a count of zero and wrapped `rdi` 2^64 bytes).
  `DF` is bit 2 of `x20` and the step is `size * (1 - 2*DF)`; `stos` must not
  advance `rsi`. Nothing writes a flag: the counter decrements with a plain
  `sub` and the loop closes on `cbnz`.
- **Narrow forms** (`and dl,al`, `shr byte [m],imm`): `SF` has to come from the
  narrow result's top bit, so shift it to the top of a word before `ands`, and
  `shl`'s `OF` is `(2*x) ^ x`, not `(2*x) ^ result`.
- **`cvtsi2ss` from memory** loads with a *word* load into `w17`. An `ldr s` into
  the vector scratch and reading it back through the general-register alias gave
  the wrong integer under the VM, while every `movd`/`movss` load of that shape
  passed.
- **The shadow stack is guest-writable**, so a self-consistent pair is not a
  trustworthy jump target: `ret` range-checks the host target against the code
  cache with a test that must not touch `NZCV` (`t = x30 - base`, `t - length`,
  `eor`, `tbz` on the sign bit). `check::scenarios::forged_return_pair` fails if
  that check is removed, with `esr 0x86000004 elr 0xdeadbeef00000000`.
- **Cache eviction has three stale-address holders**, not one: the translation
  map, the inline lookup table (slots are tagged by guest address, so a stale
  slot matches and jumps into a reused word) and the shadow stack (pairs hold
  host addresses of translations that no longer exist). The unit is re-translated
  after the flush, never moved.
- **Scalar `cnt` does not exist on these cores** (`FEAT_CSSC`, v8.9). Parity is
  a mask to the low byte and three `eor`/`lsr` folds.
- **A fault names a host address.** `Exit::Fault` carries `ELR_EL1`, which is a
  word in the code cache, so "which guest instruction faulted" needs the map
  from host word to guest IP. Three knobs make that answerable: `WIE_VM_TRACE`
  now prints all sixteen general registers on a fault and dumps the words of
  any unit under 120 words, `WIE_VM_UNIT=n` shrinks a unit (at 16 the trace's
  `entries` line names each guest IP with its word), and `WIE_VM_WATCH=<reg>`
  appends one register to every `enter` line. Without them the fault is a
  host address and a guess.
- **The harness must reset the shadow-flags register per run**, or a `std` case
  leaks `DF` into every later case and the direction flips silently.
- **Stage 1 has one owner per machine, not per vCPU.** The `Mirror` — what the
  tables currently point at — lives in `VmShared` behind a mutex, because two
  engines each judging "did this page change?" against their own copy of it is
  how a page stays writable after another thread protected it. The counters that
  hand out table pages, image pages and `GuestMemory` IPAs are atomics: they
  only ever grow, so two threads racing get different pages and it does not
  matter which one wins.
- **A TLB belongs to a vCPU, so a page moved by one thread cannot be shot down
  from another.** `VmShared.stage1` is a generation counter: whoever changes a
  descriptor bumps it and flushes only itself, and every vCPU compares it at its
  next `resume` and flushes then. That flush runs a stub, which moves `PC` and
  spends `x16`, so it has to put both back — flushing naively from inside
  `resume` sent the vCPU back into the stub it had just run, which is a hang, not
  a fault. `check::scenarios::stage1_invalidation` fails if the check is removed
  ("store to a page a peer made read-only went through").
- **A vCPU belongs to the thread that created it.** `hv_vcpu_create` returns
  `HV_BUSY` for a second one on the same thread, so a worker's engine and its
  TEB initialisation both happen *inside* the thread — building the engine on
  the main thread and moving it in cannot work for the VM, the way it does for
  the JIT and the interpreter. A full machine is not an error: the worker falls
  back to iced on the same memory.
- **`alu` is bimodal, 1.0–1.4× Rosetta**, and `chase` has slow passes up to
  ~1.6×. Cause unknown in both; not `SSBS`, not `SCTLR_EL1.DSSBS`.
- **The guest's clock only advances on an API stop**, so a guest that measures
  itself gets a resolution of one host-API call and the *numbers it prints* are
  not comparable across engines. `QueryPerformanceCounter` / `GetTickCount` /
  `timeGetTime` are guest stubs that read a clock table (`layout.clock_table`)
  which `SessionPumpHooks::prepare_quantum` rewrites before each quantum, i.e.
  per API stop, deliberately, so an in-guest spin sees time move without a
  stop. `7za b -md=64k` demonstrates the consequence: 74.15 s on iced and
  74.69 s on the VM, but iced prints `Tot: 0 0 2` and the VM `Tot: 0 0 4169`
  MIPS. Both are honest — a time-bounded loop does 4000× more work per stop
  interval on the faster engine — which makes 7za's table a poor A/B and the
  reason a `Slower`/`MIPS` comparison between backends needs a fixed work
  count, not a fixed duration.

- **`hvc` at EL0 is undefined here, and `svc` shares the fault vector.** With
  the guest at EL0, `hvc #n` raises `EC` 0 with `ISS` 0 instead of a hypervisor
  call, so the exit has to be `svc #n`, which traps to EL1 rather than to EL2:
  the synchronous-from-lower-EL entry has to relay it (`hvc #FAULT_HVC; eret`)
  and the host has to dispatch on `ESR_EL1`. Anything that installs its own
  handler at that entry — `vm.sh pe`'s timed fault loop did — now shares it with
  the exit and must dispatch on `EC` 0x15 too.
- **An AArch64 shift immediate counts bits, and the lane width is not the
  `size` the rest of the emitter passes around.** `vector_shift` took the same
  log2-bytes `size` as `add`/`sub`/`zip`, computed `1 << size`, and produced an
  immediate from `2 * 4 - 17` for `psrad $17` — a wrapped negative, which
  decoded as some other opcode entirely. `check` was green; `sse_check.py` was
  not (`psrad_17` gave `80000000` per lane against Rosetta's `ffffffff`), which
  is the argument for keeping it in the gate.
- **An exception taken to EL1 from EL0 sets `PSTATE.PAN`** (`SCTLR_EL1.SPAN`), so
  an EL1 handler that logs through a *guest* pointer faults on its own first
  store: `vm.sh pe`'s handler had to switch its two log stores to `sttr`. This
  is the same reason the translator's own EL1 accesses to guest memory have to
  stay unprivileged if they are ever added.
- **A guard page only guards the direction you put it in.** The block of
  per-vCPU shadow stacks was unmapped below and immediately followed by the code
  cache above, on the reasoning that the stack grows *down*, so only the bottom
  needed a page. `ret` pops *up*: an underflow walked from the block's last slot
  straight into the first translation, read two instruction words as a (host,
  guest) pair, and — once the pair's guest half happened to equal the guest's
  own return address — jumped to `0x17fffff7d4000022`, which is `b` and
  `hvc #1` packed. Both ends need the page; the check suite's 200 000-deep
  recursion is what reaches it.

A past bug worth remembering: `exec::cache`'s direct-mapped decode cache is
thread-local and outlived the engine that filled it, tagged with
`GuestMemory::generation` alone — which starts at 0 in every instance and reaches
the same value after the same mapping sequence. A later session inherited a
previous guest's decode and reported an access at `0x1` on a rip that was not an
instruction boundary in the running guest. The tag is `(space_id, generation)`
now, with `exec::cache::tests::a_second_address_space_does_not_inherit_cached_decodes`.

## 13. Open

(§14 is the summary of where all of this stands; this section is the work list.)

1. **Reads of the upper half: half closed, and the other half is a wall.**
   A guest **store** at any upper-half address is now refused for free: the guest
   runs at EL0 and the translator's pages are `EL1`-only, so the stage-1 `AP[1]`
   bit faults it exactly as it faults a store into a read-only section (§11). The
   opt-in word test (`WIE_VM_GUARD`) is still the only thing that refuses a
   **load**, and it costs 36–98% on access-dense kernels.
   - The wall is real, not a shortcut: an AArch64 stage-1 entry can only be
     `EL1`-only or `EL0`+`EL1` — there is no EL0-excluded *read* — so to refuse a
     load of the upper half while translated code still has to (a) be fetched
     from the code cache, (b) read the lookup table, and (c) push the shadow
     stack, those three regions have to stay `EL0`-readable. What a guest can
     read there is its own translations, the host addresses of its own
     translations, and its own shadow pairs; it cannot write any of them except
     the shadow stack, and a forged pair is already resolved by the guest-stack
     comparison.
   - Which leaves only these ways to close the read: unmapped/`EL1` code cache
     with the translations in a *separate* `EL0`-executable page per unit and a
     `TLBI`-per-eviction cost (not measured, and the fetch has to be readable for
     the `ldr`-literal pool anyway), or a lookup and shadow-pair path that runs
     at EL1 through a stub (an extra trap per indirect branch and per `ret` —
     the exact cost §13 item 6 is spending this branch trying to remove). Neither
     is worth it for a leak of the guest's own code, so this stays a documented
     boundary rather than an open bug: `WIE_VM_GUARD=1` remains the way to have
     the property.
2. **`Fninit` stays on the fallback** on purpose: there is no x87 state to reset,
   so translating it as a no-op would be wrong once a guest sets the control word
   through the fallback and reads it back.
3. ~~**Translate the 32-bit `div`/`idiv`**~~ and ~~**the 64-bit form**~~ Closed
   (§11): all three fault cases of both sizes route through `EXIT_DIVIDE`, and
   `div_r32` in `instr_bench` completes at 1.68× where it used to time out. The
   64-bit form is the `xor edx, edx` / `cqo` shapes; the one that stays a
   fallback is a *genuine* 128-bit dividend (`hi != 0` for `div` with `hi <
   divisor`, or a `hi` that is neither 0 nor the sign extension for `idiv`),
   because dividing it needs a 128-by-64 routine AArch64 does not have. Not
   worth writing until a guest shows it: the hot shape was `rdx == 0` (8.4
   million of them in one benchmark, §11) and that one is now two words plus the
   divide. Still on the fallback: the 8- and 16-bit forms (rare, and `ax`/`dx`
   shuffling for the byte case), and with them `cwd`, which only ever opens a
   16-bit `idiv` — §11 records the two-word lowering to use if one is needed.
4. **What else still falls back on a guest.** `7za` listing its usage is down
   to `Cpuid` alone (5), and `7za h -scrcsha256` over 32 MiB — which used to
   spend 21.9 s there — is down to 13: `Cpuid` five times and eight 16-bit
   `cmov`s, after `bswap`, one per SHA-256 message word, became a single `rev`
   (§11). `Cpuid` is a deliberate stop: its values describe the
   host CPU, so a translation would have to reproduce iced's table rather than
   lower an instruction. `Fninit` is the other deliberate one (item 2). What
   remains on the list after the packed-integer work in §11 is: the x87 state
   (`Fninit`), `Cpuid`, `div`/`idiv` with a genuine 128-bit dividend, the 8-
   and 16-bit divides, and a 16-bit `cmov`, which eight dynamic executions do not
   justify. The shift forms whose count is *not* an immediate
   (`psrad %xmm1, %xmm0`) are closed (§11): one broadcast count, clamped per
   lane, in five words.
5. ~~**Eviction policy** is flush-everything~~ Closed (§11): the cache is
   recycled a segment at a time, which keeps the rest of the working set. What
   is not done is a *cost model*: the segment being recycled is the next one,
   round-robin, not the least recently used, so a working set that misses one
   segment still drops the translations in it. Nothing has been measured where
   that matters — 60 s of `7za b -mmt=1` logged zero evictions, so the 4 MiB
   cache holds the real guest; the policy only bites on a deliberately small
   cache. The harness's own engine (`examples/vm/engine.rs`) still has no
   eviction and no segments, which is worth folding into `VmCpu` if the check
   suite ever needs to grow past one case per translation.
6. ~~**`fib` and `branch` are above the target**~~ Closed (§11, item 8): the
   eight kernels are 0.78×–1.18×, with `fib` at **1.17–1.18×** and `branch` at
   **1.10×**. Neither was the shadow pair: `fib`'s inner loop and `branch`'s
   loop were both paying the nine-word `PF`/`AF` sequence at every compare, and
   deferring it took `fib` from 1.55× to 1.18× and `branch` from 1.22× to 1.10×.
   What the pair *does* cost is still visible one level down, in `instr_bench`:
   `call_leaf2` 1.45× and `call_ret` 1.50× (a direct `call` is an `ldr` of the
   guest return address from the pool, a stack push, `adr` and a pair push — 5
   words; `ret` is a stack pop, a pair pop, `eor`+`cbnz` and `ret` — 5 words,
   against about 4 for Rosetta). `div_r32` is now **0.89×** (§11) and the last
   one is `movdqu_rip` at 1.51×, whose cost is the three-word constant a guest
   image at `0x140000000` needs where a JIT working at a known address spends
   two on `adrp`+`add` — the pool is worse (§12), and `adrp` cannot reach. What
   the rest of `instr_bench` measures is one instruction in a loop with nothing
   to amortise the bookkeeping; closing `call_ret`/`call_leaf2` would mean
   dropping the pair's guest half or its mismatch check, a `setjmp`/`longjmp`
   correctness trade that is still not worth it.
   `chase`'s 1.6× "bimodal pass" did not reproduce: 1.09–1.16× across runs, so
   that note stays dropped.
7. ~~**`7za b` has no completion time.**~~ Closed: `-md=64k -mmt=1` finishes in
   74.69 s on the VM against 74.15 s on iced (§11), and the default dictionary
   does not finish in 5 minutes on either engine, so there was nothing
   VM-specific to find. The fixed-work-count throughput the item asked for now
   exists and is a hash: `7za h -scrcsha256` over 32 MiB, the same digest on both
   engines, 1.05 s on the VM against 81.0 s on iced (§11, §14) — wall clock over
   a fixed amount of guest work, which is exactly what the per-API-stop guest
   clock cannot supply.
8. ~~**Deferred `PF`/`AF`**~~ Closed (§11): a flag writer stores its result and
   `dst ^ src` in two registers and the **host** materialises both bits when the
   guest stops. It is sound because every reader is host-side — `jp`/`setp`/
   `cmovp`/`pushf`/`lahf` are all refused, so no translated instruction reads
   either bit — and because `flags::traps` makes the analysis treat anything
   that can stop the guest *without* a flow-control change as a reader: a memory
   operand (the guard can fault), a divide (`#DE`), and, through a re-emit of the
   unit with every write live, an instruction the translator refuses.
   - The earlier attempt was reverted for being unsound *as stated*: a unit that
     called an eager unit and then continued could not tell whether its own
     record still described `FLAGS`. That is what the "host materialises, the
     analysis decides where the record must be current" split fixes — the record
     is shared by all translated code, so a callee's write *is* the caller's.
   - What it costs: a write that is last before a memory operand now keeps the
     record, so `sib` went 1.00× → 1.08–1.11× and `bytes` 1.00× → 1.17–1.18×.
     That is the price of reporting `PF`/`AF` correctly at a fault the guest can
     see; materialising only at the exit edge cannot be sound, because a guard
     fault leaves the unit with the operands already gone.

## 14. Status: instruction coverage and cost (2026-11-29)

Where the translator stands, measured on this branch with the machine quiet
(load average ≈ 2: the `compare` and `instr_bench` ratios move by 10–20% under
load, which is why several numbers in §11 say "re-measured"). Everything here is
`WIE_CPU=vm` against Rosetta 2, or against the iced interpreter where a
correctness gate is named.

### What is gated

| gate | result |
| --- | --- |
| `./scripts/vm.sh check` | 403 instruction cases × 300 random states + 34 scenarios, 0 failing |
| the same at `WIE_VM_GUARD=1` / `WIE_VM_EL0=0` | 35 / 33 scenarios, 0 failing |
| `./scripts/vm.sh pe` | a real PE with its page protections, 39 pages in stage 1, ~35–46 ns per fault |
| `gpr_check.py` (`WIE_CPU=vm`) | 1335 of 1335, 0 differences against Rosetta |
| `sse_check.py` (`WIE_CPU=vm`) | 471 of 471, 0 differences |
| `instr_bench/run.py` | every arm identical; table below |
| `/tmp/sweep3.sh` (65 guests) | `same=64 differ=1`, the one being the iced arm hitting its 20 s cap |
| `vm.sh compare` | all eight kernels `same`; table below |

### Instruction coverage

Translated and gated: 8/16/32/64-bit integer moves, arithmetic, logic, shifts and
rotates (immediate and `cl`), `inc`/`dec`/`neg`/`not`, `adc`/`sbb`, `imul` (both
forms), 32- and 64-bit `div`/`idiv` with all three `#DE` cases (`EXIT_DIVIDE`),
`movzx`/`movsx`, `lea`, `cmp`/`test`/`setcc`/`cmovcc`, `jcc`/`jmp`/`call`/`ret`
(including the shadow return stack), `push`/`pop`, `bswap` (one `rev`), the
accumulator sign-extends `cdq`/`cqo` (one shift each, the `cwd`/`cdqe`/`cwde`
family with `cwd` left out for the reason in the table below), string ops
(`rep` runs to completion in the fallback, one step otherwise), the scalar
double/single SSE set, and the packed-integer set through
`padd*`/`psub*`/`pand*`/`por`/`punpck*`/`pcmpeq*`/`packuswb`/`pshuf*`/`shufps`
plus shifts by an immediate **or** by an `xmm` count.

Still on the fallback, with the reason:

| instruction | why |
| --- | --- |
| `Fninit` | deliberate: there is no x87 state to reset, and a no-op would be wrong once a guest sets the control word through the fallback |
| `Cpuid` | deliberate: the values describe the host CPU, so the right thing is iced's table, not a lowering |
| `div`/`idiv` with a genuine 128-bit dividend | needs a 128-by-64 division AArch64 does not have; the `rdx == 0` and `cqo` shapes compiled code emits are translated |
| 8- and 16-bit `div`/`idiv` | rare, and the byte case needs `ax`/`dx` shuffling |
| `cwd` | it writes `dx` alone, so the sign must be inserted into `rdx`, and the only sequence containing it is a 16-bit `idiv`, which is the row above (§11) |
| `jp`/`jnp`/`setp`/`pushf`/`lahf` | refused on purpose: `PF` and `AF` are only materialised at a host stop (§11, §13 item 8), so nothing in translated code may read them |

`7za l` reaches `Cpuid` alone. A heavier real guest reaches the same place:
`7za h -scrcsha256` over 32 MiB reports 13 fallbacks — `Cpuid` five times and
eight 16-bit `cmov`s — after `bswap`, which SHA-256 runs once per message word,
was translated (§11). Both engines return the same digest, the VM in 1.05 s and
the iced interpreter in 81.0 s. The other half of 7-Zip is just as thin now:
`7za a -mmt=1 -mx1` over a 1 MiB tree lands on 17 fallbacks (`Sbb` r8/r16, six
each, plus `Cpuid`) for a byte-identical archive, 0.13 s against iced's 9.82 s.

### What each lowering costs

Host words per guest instruction, from `Unit::entries` × `Unit::code.len()` on
single-instruction units (the scaffolding — the `ret` body, the lookup-miss trap
and the literal pool — is common to all of them and subtracted):

| guest instruction | host words | notes |
| --- | --- | --- |
| `add`/`sub`/`and`/`xor`/`cmp`/`test` (registers) | 4 | one ALU word, `cfinv` where the carry convention differs, and two for the `PF`/`AF` record |
| the same with a folded memory operand | +1 | the access, plus a guard word unless the guest runs at EL0 (the default) |
| `mov r, [m]` / `mov [m], r` | 1–2 | the access, and `mov_imm` for a constant address |
| `shl`/`shr`/`sar` by an immediate | 3–4 | including `CF` from the last bit shifted out |
| `imul r, r` | 3 | `mul` plus the `CF`/`OF` test |
| `lea` | 1–3 | folded into the addressing mode when the next access uses it |
| `mov r, [b + i*s + disp]` | 2 | one `add` for the displacement, then `[ADDR, i, lsl #scale]` (guard-free EL0 path only) |
| `div r32` (unsigned) | 7 | `mov` the zero-extended divisor, `cbz`, `cmp edx`, `b.hs`, `udiv w`, `msub w`, `mov` |
| `idiv r32` | 9 | the wide path, with one `cmp x, w, sxtw` for the fit test |
| `call` (direct) | 4 | `ldr` the guest return address from the pool, the guest push, `adr`, the shadow pair push |
| `ret` | 5 | the guest pop, the pair pop, `eor`+`cbnz` for the mismatch, `ret` |
| `movdqu const(%rip), %xmm` | 4 | three words for a constant address no `adrp` can reach, then the load |
| `psllw %xmm1, %xmm0` (count in a register) | 4 | broadcast the count, clamp it, per-lane shift, one per direction |

A whole kernel is a single unit: `alu` 54 words, `sib` 54, `fib` 78, `indirect`
132 in three units, `branch` 88, `fp` 86, `bytes` 52, `chase` 52 — down from
58/66/96/154/106/90/64/64 before the `PF`/`AF` record landed.

### Where the time goes

`./scripts/vm.sh compare 2`, VM against Rosetta 2, checksums equal on every row:

| kernel | ratio | what bounds it |
| --- | --- | --- |
| `alu` | 0.98–0.99× | — |
| `sib` | 1.08–1.11× | the addressing-mode fold covers `[b + i*s]` but not the extra displacement |
| `fib` | 1.17× | the shadow return pair (`call` 4 + `ret` 5 words against Rosetta's ~4 for the two) |
| `indirect` | 0.87–0.88× | — |
| `branch` | 1.11–1.12× | flag lowering: a narrow `testb` costs two shifts, and every write keeps the record |
| `fp` | 1.02–1.03× | — |
| `bytes` | 1.17–1.18× | the record has to be current before each load/store, by 2 words per write |
| `chase` | 1.14–1.16× | bound by the data-cache misses it measures, not by translation |

`instr_bench/run.py` per instruction, on a quiet machine — every arm identical:

- 1.00× ± 0.02 in the middle: `add`, `adc`, `inc`, `xor`, `imul`, `shl`, `lea`,
  `movzx`, `cmp`/`jcc`/`cmov`/`set`, every load and store shape, `push_pop`,
  `jmp`, `addsd`/`mulsd`/`divsd`, `movdqu` load/store, `paddd`, and the
  region-and-register variants.
- Below 1.00×: `div_r32` **0.89×**, `call_ind` 0.62×, `mov_rr` 0.60× (below the
  measurable floor).
- Above 1.15×: `movdqu_rip` 1.51–1.57× (a constant address no `adrp` can reach,
  and the literal pool is worse — §12) and `call_ret` 1.50× / `call_leaf2` 1.45×
  (the shadow pair, below). `add_mem_r`'s 1.07× is the ISA: AArch64 has no
  memory-operand ALU form, so a folded `add r, [m]` is a load plus an add where
  x86 is one instruction.

End to end on a real guest, and the only number here whose work is a fixed count
rather than a duration: `7za h -scrcsha256` over a 32 MiB file returns the same
digest on both engines, **1.05 s** on the VM and **81.0 s** on iced (§11). It
says nothing about Rosetta, which has no matching arm; it measures one
instruction that reaches the interpreter against one that does not, on a guest
whose per-instruction profile is SHA-256 plus 7-Zip's own startup.

### What is left, and what it would cost

1. **Reads of the upper half** (§13 item 1): the write half is closed for free by
   EL0 + stage-1 permissions; the read half is a wall, because an AArch64
   stage-1 entry cannot be EL1-only for reads while the code cache stays
   EL0-fetchable, the table readable and the shadow stack writable.
2. **The shadow return pair** (§13 item 6): ~5 words per `call` and 5 per `ret`
   is what buys a verified return. Dropping the pair's guest half, or the
   mismatch check, would put `fib` and `call_ret` under 1.2× at the price of
   non-LIFO returns (`setjmp`/`longjmp`). Owner's call; not taken.
3. **The `PF`/`AF` record before a memory operand** (§13 item 8): 2 words per
   such write, which is most of `bytes`' 1.17×. Removing it needs the record to
   be current at a fault without being written there, which no register set can
   express.
4. **A constant address** (§12): 3 words where a JIT at a known address spends 2.
   The obvious fix — moving the code cache within `adrp` range of the guest
   image — is impossible here, and that is worth writing down because it looks
   like a layout tweak: the cache has to sit in the **upper half**, which is
   exactly what makes the address guard free (§11 item 1), and `adrp` reaches
   ±4 GB where the guest image is 5.4 GB and up from there. What remains is to
   keep such a constant in a scratch register across a straight-line run, which
   no scratch register survives today.

## 15. The boundary and start-up (2026-11-29)

The kernels in §14 are one unit each and never leave the VM, so they could not
show where real guests spent their time. `WIE_VM_STATS=1` now prints it: VM open,
entries, `hv_vcpu_run` count and time, translation, stage-1 sync, fallback steps
and demand faults.

| cost found | change |
| --- | --- |
| 25–48 ms of stage-1 sync per process: the guest heaps commit 1 GiB, and every page got a descriptor | demand mapping. `Mirror::refresh` touches mapped pages only; a data abort maps 256 KiB around the fault (`Mirror::fault_in`) |
| 70 % of translation in the two flag liveness passes | one fixed point over a resolved array (`a64::flags::backward`) |
| up to 1 MiB of guest code copied per unit | `translate_from` reads 15 bytes per decoded instruction |
| 370 903 fallbacks in `7za t`: `lea r32` with a 32-bit address size | translated |

Two bugs of the old mirror came out on the way:

- **Arenas were known by host address.** `mmap` returns a released arena's
  address to the next one, so the guest could read the dead arena's pages.
  `7za a -mx1` over a 4 MiB tree wrote a wrong archive in about half the runs
  once the attach windows grew. Arenas now carry a serial, dead ones are
  `hv_vm_unmap`ed and their guest-physical ranges reused. `vm.sh pe` runs 64
  rounds of allocate, store, release; it fails at round 2 without the fix.
- **The engine had the harness's flat window**: 128 MiB at guest address 0, so
  an unmapped low address (a null pointer included) read zeroes. It is now
  `Vm::map_flat`, which only the harness calls.

Measured, wall time for the whole process, VM against the Cranelift JIT, same
digest, archive or extracted bytes in every run (JIT: one run per job; VM: best
of 5, of 8 for the threaded job):

| `7za` job | JIT | VM |
| --- | --- | --- |
| `h -scrcsha256`, 32 MiB | 1.5 s | 0.13 s |
| `a -mmt=1 -mx1`, 4 MiB | 4.2 s | 0.22 s |
| `a -mmt=1`, 4 MiB | 27–30 s | 1.1 s |
| `a -mx1`, 36 MiB, threaded | 58–67 s | 2.3 s |
| `x`, `t` | 0.75 s | 0.06–0.07 s |

Micro guests start in 8–13 ms against the JIT's 9–19 ms (`crt_hello` was 27 ms on
the VM before). The kernels of §14 are unchanged.

Open:

- `mt_contention` is still slower than the JIT, 44 ms against 32 ms; not
  explained.
- A fault inside a unit reports the unit's entry as `rip`, with size 0
  (`mt_worker_fault`: `0x140001000`, iced says `0x14000101a`). An SEH guest needs
  the faulting instruction.
- `PAGE_NOACCESS` pages are mapped readable: the mirror only looks at write.
- `WIE_VM_EL0=0 ./scripts/vm.sh pe` hangs in the timed fault loop, here and at
  `f65c972`.
- iced's `effective_address` does not wrap a 32-bit address size, so the
  differential harness cannot check `67h` forms with a 64-bit destination.
