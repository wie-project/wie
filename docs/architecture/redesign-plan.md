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

- `./scripts/vm.sh check`: 299 instruction cases × 300 random states and 28
  written-out scenarios, 0 failing, against the iced interpreter.
- `./scripts/vm.sh pe`: a real PE loaded with its page protections, 39 pages in
  stage 1 shared with the interpreter, 65 536 fault stores at 50–69 ns each
  (three runs spanned 54.8–68.9 ns: the fault path is noise-sensitive, and the
  gate is the shape of the number, not its last digit).
- Micro suite: 65 exes identical to `WIE_CPU=iced`, 0 different — including
  `cpp_threads`, `cpp_throw`, `ucrt_coverage` and `spawn_child`. `cpp_threads`
  now runs its workers on vCPU slots 1 and 2, with one fallback in the whole
  process (`Fninit`).
- `gpr_check.py` 1335 of 1335, `sse_check.py` 471 of 471, both including the
  fallback path.
- `instr_bench`, VM against the Cranelift JIT: `add_rr` 0.98×, `imul_rr` 0.99×,
  `paddd` 1.03×, `adc_rr` 0.58×, `shl_ri` 0.51×, `load64` 0.19×, `movdqu_load`
  0.058 ns (0.18×), `call_ret` 0.07×. Translated code is at parity or ahead.
- 7za.exe, a real guest, went from 3144 fallback instructions to 53
  (`Shl_rm32_CL` 47, `Cpuid` 5, `Add_rm8_imm8` 1) after the 8- and 16-bit forms
  landed, with the same exit code as the interpreter.
- Every **fallback** still costs ~2.5 µs, and that is the whole cost model: the
  round trip is not the iced step, it is the vector stub plus 16 GPRs and 16
  XMM registers. Coverage is the performance lever, which is why the micro suite
  is now down to one fallback per process, `Fninit`.

## 12. Gotchas, each of which cost a session

- **`PSTATE.SSBS`** — see §10. Clear it and store/reload code runs at half speed.
- **One vCPU per thread, one VM per process.** A second `hv_vcpu_create` on the
  same thread returns `HV_BUSY` (`0xfae94002`); from another thread it succeeds.
  The binary needs the hypervisor entitlement, which `scripts/vm.sh` signs in,
  and VM tests stay out of `cargo test` for that reason.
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

A past bug worth remembering: `exec::cache`'s direct-mapped decode cache is
thread-local and outlived the engine that filled it, tagged with
`GuestMemory::generation` alone — which starts at 0 in every instance and reaches
the same value after the same mapping sequence. A later session inherited a
previous guest's decode and reported an access at `0x1` on a rip that was not an
instruction boundary in the running guest. The tag is `(space_id, generation)`
now, with `exec::cache::tests::a_second_address_space_does_not_inherit_cached_decodes`.

## 13. Open

1. **Reads of the upper half.** Writes are blocked (code, table and vectors are
   read-only, and `ret` validates targets), reads are not: a guest learns host
   addresses, which the guard makes useless for a jump but which is still a leak.
   A per-access check costs an instruction on every load and store.
2. **`Fninit` stays on the fallback** on purpose: there is no x87 state to reset,
   so translating it as a no-op would be wrong once a guest sets the control word
   through the fallback and reads it back.
3. **What still falls back on a real guest.** 7za's remaining list is
   `Shl_rm32_CL` (47) and `Add_rm8_imm8` (1); `Cpuid` (5) has no x86 answer on
   this host and stays. A variable-count shift needs `CF` from the last bit
   shifted out and `OF` only for a count of one, which is the reason it is
   still refused rather than a mistake in the emitter.
4. **Eviction policy** is flush-everything, so a working set larger than the
   cache thrashes. A cost model has not been measured.
5. `alu`/`chase` bimodality above.
