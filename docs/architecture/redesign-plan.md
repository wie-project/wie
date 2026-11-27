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

Phase 0 gates (the litmus test and the call costs above are done):

1. Chase with 2 MiB blocks: how much of the 18 % comes back.
2. Map a PE image at its preferred base, set two adjacent 4 KiB pages to
   different protections, and take the fault.
3. Host calls per second on the heaviest real guest available, split by the
   tier each API would take.
4. A fault handled by an EL1 vector inside the VM, timed (guard pages and
   self-modifying-code detection depend on it).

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

## 10. Phase 1 result (2026-11-27)

`crates/wie-cpu/src/a64/` translates whole functions ahead of time, with guest
registers fixed in `x0`..`x15` and flags in NZCV. It covers only what the three
kernels need and refuses everything else. It is not connected to the runtime.

`./scripts/vm.sh compare 15`, same machine, medians:

| kernel | Rosetta ms | VM ms | VM / Rosetta | previous JIT (§2) |
| --- | --- | --- | --- | --- |
| `alu` | 44.6 | 45.2 | 1.01× | 2.3× |
| `sib` | 12.5 | 12.1 | 0.97× | 3.7× |
| `fib` | 40.9 | 47.2 | 1.15× | 18× |

- Results are identical to Rosetta's on all three.
- **`alu` is bimodal: 1.0× to 1.4× depending on the run.** Medians ranged from
  1.01× to 1.37×, and the slowest single run was 76.2 ms (1.7×). In 80
  back-to-back passes, 31 were over 50 ms. The cause is not known. It is not a
  lost `SSBS` bit (still set after slow passes), and also setting
  `SCTLR_EL1.DSSBS` did not remove the slow passes.
- The checkers named in §1 (`gpr_check.py`, `sse_check.py`, `run.py`) were
  **not run**: they need `wie run`, and the translator is not connected to it.
  The evidence is the two points above and below.
- `./scripts/vm.sh check` compares 133 instruction cases with the iced
  interpreter, 300 random states each: no differences.
- Translation took about 0.2 ms per kernel.

**`PSTATE.SSBS` must be set.** With it clear (`CPSR = 0x3c5`), loads do not run
ahead of older stores, and `alu` took 2.3× Rosetta. The same instructions run
natively took 46 ms. `tools/hv-probe` now sets it too; the 64 MiB chase and the
call costs in §3 did not change materially.

Not covered, and needed before this can replace the JIT: translation on demand,
indirect `call`/`jmp`, shifts, 8/16-bit arithmetic, `inc`/`dec`/`adc`, PF/AF,
SSE, exceptions from faults, self-modifying code, threads, and loading a PE into
the VM.

`x18` keeps its value across a VM run, so the §4 limit does not apply inside the
VM. The register map does not use it yet.

## 11. Phase 2, first part: all kernels, translated on demand (2026-11-27)

§10 describes the ahead-of-time version. Now:

| design point | what is built |
| --- | --- |
| Translation | one unit per missed address: what it reaches directly and is not translated yet, up to 2048 instructions. Flags are canonical at unit boundaries; far conditional branches go through a veneer |
| Indirect branches | inline probe of a 64 K-slot table; only a miss exits |
| `call`/`ret` | the call site pushes (host, guest) on the shadow stack; a mismatched `ret` looks the address up |
| Shadow stack | 64 K entries between guard pages; over- or underflow empties it |
| Translator memory | upper half of the address space (`TTBR1`); code and table read-only to the guest |
| Unsupported instruction | an exit naming it, raised only if reached |
| Floating point | scalar double on `v0`..`v15`, `FPCR.{AH,NEP}`, `AXFLAG`, `FRINT64Z` |

`./scripts/vm.sh compare 15`, medians, first and second pass alike:

| kernel | `alu` | `sib` | `fib` | `indirect` | `branch` | `fp` | `bytes` | `chase` |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| VM / Rosetta | 1.01× | 0.97–1.00× | 1.11× | 0.88× | 1.06× | 1.00× | 0.98–1.00× | 1.09–1.15× |
| previous JIT (§2) | 2.3× | 3.7× | 18× | 9.1× | 2.1× | 3.2× | 6.0× | ≈1× |

- All results equal Rosetta's.
- `chase` is uneven: 4 of 30 passes were above 1.2× in that run, and 4 of 14
  in a later 7-round run (worst 260 ms against 167 ms). The
  `alu` slow passes of §10 did not appear in two rounds (48 passes); nothing
  was done that is known to fix them.
- `./scripts/vm.sh check`: 182 instruction cases against iced, 300 random states
  each, and 28 written-out results (control flow across units, shadow stack
  limits, NaN and conversion corners). No differences.
- **Two bugs found in today's emulator**, not fixed here. A guest program shows
  both under the default JIT and under `WIE_CPU=iced`; Rosetta 2 does the x86
  thing. A 32-bit `cmov` that is not taken keeps the upper half (`exec_cmov`,
  JIT `lower_cmov`). `movsd xmm, m64` keeps the upper half of the register
  (`exec/mod.rs` `Mnemonic::Movsd`, JIT `lower_sse_mov`). An interpreter
  fallback for the VM would carry them over.

Not built, in the order they block progress:

1. Loading a PE into the VM, with its page protections (§3 gates 2 and 4).
2. A fallback to the interpreter for unsupported instructions, and a
   `CpuEngine` over the VM, so that `gpr_check.py`, `sse_check.py`, `run.py`
   (still **not run**), the micro suite and `instr_bench` can run.
3. Most instructions: 8/16-bit arithmetic, `inc`/`dec`/`neg`/`not`,
   `adc`/`sbb`, `imul`/`div`, `movsx`, shifts by `cl`, rotates, string
   operations, most of SSE, PF/AF, `fs`/`gs`.
4. Faults as Windows exceptions, self-modifying code, code cache flush (it
   stops with an error when the 16 MiB are full), threads.
5. Refusing guest accesses to upper-half addresses: code at EL1 can read them,
   and can write the shadow stack.

