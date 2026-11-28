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
- **Two bugs found in today's emulator, since fixed.** A 32-bit `cmov` that was
  not taken kept the upper half, and a `movsd`/`movss` load kept the upper XMM
  bits, in both the interpreter and the JIT. The interpreter also skipped the
  memory read of a `cmov` not taken. Tests: `jit/tests/upper_bits_tests.rs`.
  The three VM cases returned to the differential run, now 185 cases and 24
  written-out results.

### The memory authority is `GuestMemory` (2026-11-27, third session)

The VM moved from the harness into the library, so the backend and the harness
run the same machine: `wie_cpu::vm::hv` is the VM, and `examples/vm/hv.rs` is
now only a re-export of it (the harness's 185 cases and 24 written-out results
pass unchanged, which is the proof the move was a move).

`wie_cpu::vm::Mirror` is the piece the last section said was missing. It is a
stage-1 projection of `GuestMemory`: for a guest range it reads each page's
host address and write bit (`GuestMemory::page_host`, new), attaches the
host-contiguous runs into the VM's intermediate-physical window with one
`hv_vm_map` per run, writes the page descriptors whose target or `AP[2]`
changed, and flushes the TLB once if anything moved. Nothing else owns guest
memory, so the iced interpreter and the translated code are looking at the same
bytes — which is what the fallback needs.

`./scripts/vm.sh pe` is now the end-to-end check of that, and it asserts it: the
image is loaded into an `IcedCpu`'s `GuestMemory`, mirrored into stage 1, the
guest stores at EL1, and the value is read back **through the interpreter's
memory handle**; a store to the neighbouring read-only page still takes
`esr 0x9600004f`. `crt_hello.exe`: 39 pages in stage 1. `notepad.exe`: 133.
Both gates and both image sizes still hold, so this replaced the harness's own
flat arena without weakening anything it proved.

Two notes that save a repeat:

- **The register surface needed nothing.** The plan's previous entry said the
  trait would need `read_gpr`/`write_gpr` and friends. It does not:
  `CpuEngine::snapshot_thread_context`/`restore_thread_context` already carry
  all 16 GPRs, 16 XMM registers, `RIP`, `RFLAGS`, `MXCSR` and the GS base, and
  both engines implement them. A fallback is `snapshot` out, one iced step,
  `restore` back.
- **Do not set the 4 KiB IPA granule.** `hv_vm_config_set_ipa_granule` makes
  the guest's own faults 4x dearer (150–160 ns against 31–46 ns) because stage
  2 then resolves at 4 KiB. The default 16 KiB stays, and `Vm::attach_host`
  rounds a host run up to it — the kernel already rounded the mapping up to a
  page, so the slack is inside the same mapping.

### `WIE_CPU=vm`: the translator runs a real guest (2026-11-27, fourth session)

[`VmCpu`] is the `CpuEngine` over the VM: guest registers live in the vCPU
(`x0`..`x15`, NZCV, `v0`..`v15`), a miss translates the unit and publishes its
inline-cache slot, a lookup exit is a hook stop when it lands in the fake-API
window, a data abort becomes `InvalidMemoryAccess` with `ESR`'s access type and
size, and `EXIT_UNSUPPORTED` runs **one iced instruction** on the shared
`GuestMemory` before the run continues. `open_cpu` gained `CpuBackend::Vm`, so
`WIE_CPU=vm ./wie run <exe>` works once the binary is signed with the
hypervisor entitlement.

Same-binary comparison against `WIE_CPU=iced`, one process each, exit codes and
stdout, over the 67 micro exes that are neither GUI nor interactive: **60
identical, 7 not**. That includes the fallback path: `rep_lengths` runs string
operations the translator refuses, and `cpu_string`, `cpu_fp` and
`ucrt_coverage` all exercise it.

`cpu_string.exe` used to exit 33 on `test_scas`, and the cause was not the flags
bridge. The failing loop is `cmpb $0x7,(%rax)` over an array built with
`movdqa`/`movaps`; the translator refuses `movdqa`, so the value crossed the
boundary through the fallback bridge — and `LOAD_ONLY_VECTORS` was `0xa00`,
which is `Vm::TLBI_STUB`. Both stubs end in `hvc`, so `set_xmm` ran the TLB flush
and returned `Ok`, leaving the XMM file untouched. The stub slots are now
disjoint (`LOAD_ONLY_VECTORS = 0xb00`, `VECTORS_LOADED = 0x12`), every stub is
entered through `Vm::enter_stub` (which pins EL1h + SSBS; `set_xmm` could run
before any `enter_host`, when PSTATE was still unset and the stub faulted as
EL0), and two guards keep it from coming back: a unit test that every stub slot
and every `hvc` immediate is distinct, and `roundtrip_vectors()` at the start of
`./scripts/vm.sh check`, which loads each vector and reads it back.

**Those seven are fixed** (`cpp_dtor`, `cpp_types`, `cpp_throw`,
`cpp_threads`, `cpp_multi_catch`, `ucrt_coverage`, `spawn_child`); the sweep over
the 65 non-GUI, non-network micro exes is now 65 identical to `WIE_CPU=iced`, 0
different. The failure was a one-line omission, and the trace that found it is
worth keeping in mind because the symptom pointed the wrong way:

```
exit from 0x1400175f8: call x16=0x700000380c30        hook (malloc)
exit from 0x140017626: fault esr=0x96000007 far=0xffff800000211000
  shadow fault: sp_el1=0xffff800000211000 x16=0x1400013ab rsp=0x207fef30
exit from 0x140017626: lookup x16=0x0                 → fetch_code(0) fails
```

`SP_EL1` sitting exactly on `SHADOW_HIGH_GUARD` made it look like the retry
resumed one instruction early. Dumping the faulting unit's words settled it
(`ldr x16,[x4],#8` / `ldp x30,x17,[sp],#16` / `eor` / `cbnz` / `ret` / lookup),
and showed the retry was exact. What was missing is `resume_in_place = true` in
the shadow-guard arm of `VmCpu::run_until_stop`: the flag was declared and
consumed but never set, so the loop called `enter_host` again and re-ran the
unit from its *first* instruction — which popped the guest return address a
second time and made `x16 = 0`. The trace now also prints the faulting word and
the words around it, which is what makes this class of bug a minute's work
rather than an afternoon's.

### The checkers run against the VM (fifth session)

`gpr_check.py` and `sse_check.py` grew a `vm` arm (they also sign
`target/release/wie` with the hypervisor entitlement first) and both run to
completion:

- `sse_check.py`: **471 of 471 results identical** to Rosetta, including the
  forms the translator refuses and the fallback executes.
- `gpr_check.py`: 1335 results, **626 still different, every one of them `PF` or
  `AF`** — `cmpq@1` differs by `0x10`, `cmpq@3` by `0x4`, and the affected names
  are exactly the flag-setting integer ops. Those two flags are not carried by
  the translator at all, so this is the `PF`/`AF` item below, measured rather
  than assumed.

Two bugs came out of running them, and both mattered:

**`inc`/`dec`/`neg`/`not` were not translated**, which made the VM path look
hung: `gpr_check`'s guest recurses through `gc_fib`, whose body is
`cmp/jbe/push/dec/call` — every recursive call hit the unsupported `dec rcx` and
paid a VM exit plus a single iced step, so a guest that takes 10 s under
`WIE_CPU=iced` blew the checker's 600 s timeout. They are translated now:
`inc`/`dec` save `NZCV` into a scratch register and put `C` back with `rmif`
(x86 keeps `CF`; `adds` does not), `neg` is `subs` from zero with no `cfinv`
(`subs` from zero already leaves `C = (src == 0)`, which is `!CF`), and `not`
is `mvn`. Ten differential cases were added to `./scripts/vm.sh check`, which
had no coverage for any of the four; `rmif`'s rotate is 28, not 29 — it rotates
right and the mask picks `N`/`Z`/`C`/`V` from bits 3..0, so a 29 sent `Z` into
`C` and the case list caught it.

**The flags bridge did not invert `CF`.** The translator stores `!CF` (that is
what lets `subs` produce x86 `CF` for free), and both `flags_to_rflags` and
`rflags_to_flags` copied the bit across unchanged, so any `CF` read across a
boundary — `pushfq` in the fallback, a hook, a dispatched fault — saw it
flipped. With the inversion in place `gpr_check`'s difference count halved
(1094 → 626) and the rest is `PF`/`AF`.

### `PF` and `AF` (sixth session)

`gpr_check.py` now reports **1335 of 1335 results identical** to Rosetta under
`WIE_CPU=vm`, which needs both of the flags `NZCV` has no room for. They live in
a host register of their own (`translate::FLAGS`, `x20`): bit 0 is the *odd*
parity of the low byte — the bridge inverts it — and bit 1 is `AF`, bit 4 of
`dst ^ src ^ result`, which is the x86 nibble carry *and* borrow for every
arithmetic form. `inc`/`dec` feed it a source of 1, `neg` a source of 0, and the
logic ops and shifts store `AF` clear, which is what the JIT's tier 0 models.

Three things this cost, all worth knowing:

- **Scalar `cnt` does not exist on these cores** — it is `FEAT_CSSC`, ARMv8.9,
  and the assembler rejects it. Parity is a mask to the low byte and three
  `eor ... lsr #4/#2/#1` folds instead. The wrong first attempt (`cnt`'s slot
  under a guessed encoding) assembled fine as `rbit` and produced inverted
  parity for every all-ones result, which is exactly the shape a differential
  test catches and a unit test would not.
- **`cmp` and `test` had nowhere to keep their result.** They wrote `NZCV` from
  `x31` and discarded the value; `PF` is a property of the result, so a
  discarded result now lands in `AUX`.
- **`narrow_compare` shifts its operands to the top of the word**, so the result
  byte starts at bit 24 (or 16, or 8), not 0. The shadow emitter takes a `base`
  for that reason. `cmpb` was the last case to fall and it fell for a different
  reason: `AF` XORed a `TAIL` that had never been loaded with the minuend.

The cost is per instruction, not per unit: `flags_live` decides, and it is the
existing whole-unit liveness, so an ALU op whose flags something later reads now
pays 7 extra words. Splitting the liveness per flag (`PF` is read only by
`pushf`/`lahf`/`setp`/`jp`, which compiled code never uses) would make it free;
that is not done, and the sweep below says the cost does not show up in guest
behaviour.

The micro suite also runs under the VM now: `WIE_CPU=vm ./scripts/run-micro-suite.sh
all --short` gets through 42 guests and stops at `mt_worker_fault.exe`, the
documented expected-failure exe, and the 24 guests after it were run one at a
time and compared against the JIT — all identical. That is item 2 of the list
below done apart from `run.py` and `instr_bench`.

### The coverage queue, measured (seventh session)

`WIE_VM_STATS=1` tallies the mnemonics the fallback executes and prints the top
of the list when the engine drops, so the instruction work is ordered by what
guests actually run rather than by guesswork. Across the 65 micro exes:

```
1200000 Rol     56000 Stosb   56000 Movsb   56000 Cld    265 Movsxd
    138 Xchg       89 Mov         64 Pshufd     64 Movd      62 Cdqe
     60 Shr        60 Movss       56 Cmpxchg    44 Imul      32 Sbb
     32 Fninit     26 Divss       26 Cvttss2si  26 Cvtsi2ss  10 Movdqa
      8 Stosd       7 And          5 Or          2 Movq       2 Movhps
      1 Movsx
```

Rotates, `Movsxd`, `Movsx`, `Cdqe`/`Cwde` and `Xchg` are translated now, and all
of them are gone from the tally. What is left after that pass:

```
56000 Stosb   56000 Movsb   56000 Cld   89 Mov   64 Pshufd  64 Movd
   60 Shr        60 Movss      56 Cmpxchg  44 Imul  32 Sbb     32 Fninit
   26 Divss      26 Cvttss2si   26 Cvtsi2ss 10 Movdqa 8 Stosd    7 And
    5 Or          2 Movq        2 Movhps
```

So the next bucket is the string operations (`rep movs`/`stos` plus `cld`, which
also means `DF` is not carried at all today), then the SSE moves and
conversions, then `Cmpxchg`/`Imul`/`Sbb` and shifts by `cl`.

Two details from this pass worth keeping: `cdqe`/`cwde` have an *implicit*
operand, so there is no register to read from the instruction (guest `rax` is
host `x0`), and the width comes from the mnemonic rather than from the code size
— bare `0x98` in 64-bit code is `cwde`, which sign-extends 16 into 32 and zeroes
the top half. And a 32-bit `xchg` has to zero both upper halves, so its three
moves take the operand width, not 64 bits.

`rol`/`ror` by an immediate are `extr` on the same register (one instruction) and
**only `CF` changes**, plus `OF` for a count of one — x86 rotates are the only
integer ops that leave `SF`, `ZF` and `PF` untouched. The first version got that
wrong the obvious way (flags from the result, `PF` folded like a shift) and the
case list passed against iced while `gpr_check.py` disagreed by 45 results. That
is the argument for the Rosetta arm: our iced interpreter *is* the oracle in
`./scripts/vm.sh check`, and it was right here, but it has been wrong before.

`instr_bench` (`micro-exes/instr_bench/run.py`) runs against the VM by pointing
its `--ab` arm at a wrapper script that sets `WIE_CPU=vm`. The numbers are the
argument for the rest of this section:

```
case               jit ns     vm ns     vm/jit      what the VM did
add_rr              0.217     0.212       0.98x    translated
inc                 0.215     0.233       1.08x    translated
xor_rr              0.214     0.235       1.10x    translated
shl_ri              0.460     0.233       0.51x    translated
movzx_rr            0.461     0.234       0.51x    translated
load64              0.292     0.057       0.19x    translated, no bounds check
load_stack_rgn      0.567     0.055       0.10x    translated
call_ret            6.628     0.439       0.07x    shadow stack, no host call
call_leaf2          5.377     0.303       0.06x    shadow stack
jmp                 0.149     0.249       1.67x    translated
adc_rr              1.633  2524.099    1545.54x    fallback
imul_rr             2.645  2535.535     958.58x    fallback
shl_cl              0.461  2535.219    5503.00x    fallback
div_r32             2.917  1252.945     429.48x    fallback
movdqu_load         0.281  2617.007    9311.47x    fallback
paddd               0.466  2483.529    5331.01x    fallback
```

Translated code is at parity with the JIT and, where the JIT checks bounds or
chains calls, an order of magnitude ahead. A fallback costs **~2.5 us**, which
is not the iced step but the round trip around it: the vector stub, sixteen GPR
reads, sixteen vector writes, and the matching restore. So coverage is not a
correctness chore here, it is *the* performance lever — one untranslated
instruction in a hot loop is a 10,000x cliff, which is exactly what `gc_fib`'s
`dec` did to the checker earlier. That is item 2 of the list done, and it sets
the order for item 3.

### The 2.5 us fallback, cut down (eighth session)

Two things followed from the cost model above.

**`rep` string ops now run to completion inside one fallback.** A `rep movsb`
repeats *inside* a single iced step, so the fallback asks for `until = next_ip`
with an unbounded step budget instead of exactly one step (`rep_extent`, gated
on `has_rep_prefix` and a non-branching `flow_control` so `until` is always
reachable). `rep_lengths.exe` went from a per-byte 2.5 us to one round trip per
instruction: **1.00 s under the VM against 31.17 s under `WIE_CPU=iced`**, and
the tally shows `Movsb=28000 Stosb=28000` where it used to show 56000 of each
(the count was per iteration). String ops are still not *translated* — `DF` is
not carried — but the cliff is gone.

**The SSE moves and the integer-lane adds are translated**, which is worth far
more than their frequency in the tally suggests:

```
                       before        after      jit
movdqu_load         2617.0 ns     0.058 ns    0.268 ns
movdqu_store        2530.7 ns     0.095 ns    0.262 ns
movdqu_rip          2539.3 ns     0.107 ns    0.275 ns
movdqu_load_rgn     2498.0 ns     0.055 ns    0.399 ns
paddd               2483.5 ns     0.493 ns    0.477 ns
```

`movdqu`/`movdqa` ride the existing full-width vector path; `paddb/w/d/q` are
`add v.16b/8h/4s/2d`, one instruction each, with the lane width from the suffix.
That is a 45,000x and a 5,000x improvement on the two worst cases in the
benchmark, and both are now at or ahead of the JIT.

**`adc`/`sbb`/`imul` are translated**, which retired two more members of the
2.5 us club:

```
              before        after      jit
adc_rr      2524.1 ns     0.815 ns    1.395 ns
imul_rr     2535.5 ns     0.707 ns    0.711 ns
```

`adc`/`sbb` are one `adcs`/`sbcs` plus a `cfinv` on each side of the `adc` (the
carry is stored inverted, and `sbcs` already takes `1 - C`, so `sbb` needs
none). They also taught the liveness pass something: `adc`/`sbb` take `CF` as an
*operand*, so they are flag readers no matter what follows, and they must not be
listed in `overwrites_all` — otherwise a `sbb` with dead flags afterwards
subtracts a stale carry and computes the wrong *value*.

`imul` is `mul` for the low half, and `CF`/`OF` come from comparing the
sign-extended low half against the full product (`smulh` for 64-bit, `smull`
plus `sxtw` for 32-bit). The first version read the multiplicand *after* the
product had landed in the destination register, which is only right when the
destination is not an operand — the 3-operand forms passed and the 2-operand
ones did not, which is exactly the shape a differential case list shows.

**`fs:`/`gs:` operands work**, which is the TEB. The interpreter folds both
segments onto one `gs_base`, so the translator does the same: the base lives in a
host register (`translate::SEG`, `x22`), kept by `set_gs_base`, and a prefixed
operand computes its address through `ADDR` — displacement into `ADDR`, add base,
add index shifted, add the segment base, one unscaled access. Prefixed operands
pay four extra instructions; nothing else changes, and `x22` survives the fallback
round trip because that only touches `x0`..`x17`.

The example harness needed a TEB to test it against: `iced`'s `gs_base` and the
translator's `x22` both point at the case buffer now, which is why the four new
cases (`mov eax,gs:[0x68]`, `mov fs:[rbx+8],ecx`, `add rax,gs:[rbx*8+0x10]`,
`mov gs:[0x30],rax`) have somewhere real to read and write. `cpp_dtor` went from
21 fallback instructions to 5, `ucrt_coverage` from 3 to 1.

**`cmpxchg` is translated**, with two paths and a branch. Folding it into one
branchless path was tempting (store the source on a match, store the value just
read on a mismatch) and passes every 64-bit case, but x86 only clears the upper
half of a 32-bit *register* destination when the comparison succeeds, so a
conditional store is not avoidable. Two bugs came out of writing it: the
conditional branch has to jump *to* the mismatch block rather than past it (the
first version skipped both paths and left `rax` untouched — four cases failing on
`r0` at once), and the comparison must use the operand width, because a 32-bit
`cmpxchg` compares `eax` alone.

The stats tally now keys on the iced *encoding* rather than the mnemonic, which
is what made the remaining `mov` entries legible: they are `Mov_r32_rm32` and
`Mov_rm32_r32` carrying an `fs:`/`gs:` prefix — TEB access. The interpreter
folds `FS` and `GS` to the same `gs_base`, so the translator needs a segment base
in a register plus an `add` for prefixed operands; that is the next item.

**`DF` is carried now**, in bit 2 of the shadow flag register next to `PF` and
`AF`, with `cld`/`std` translated as a one-bit `bfi`. That was the tally's top
entry once `rep` became cheap — 56,000 fallbacks, 140 ms of round trips, in a
guest whose `memcpy` loop clears the flag on every call. Making it correct also
means the bridge carries DF, which is what lets an untranslated `rep movsb`
still see the right direction: `rep_lengths.exe` checks its buffers and stays
green, so the flag survives the boundary in both directions. It is now **0.69 s
against iced's 31.17 s**.

Also missing, and known: guest threads (a vCPU belongs to its thread), code
cache eviction (16 MiB, then the run stops with an error), self-modifying code
beyond `FlushInstructionCache`, 32-bit mode, and `PF`/`AF` at any boundary.

### The VM backend: what blocks it (2026-11-27, second session)

Loading a PE into the VM is done (§3 gate 2) and so is the in-VM fault
(§3 gate 4): `./scripts/vm.sh pe [exe]` maps an image with its own page
protections, splits an adjacent writable/read-only pair and times the fault the
EL1 vector handles. The page tables, the vector handler and the 4 KiB
protection path are the parts the real memory layer needs, and they work.

The next step is **not** a `CpuEngine` wrapper around the harness, because the
interpreter fallback decides its shape. `exec::step` — the iced interpreter —
takes a `&GuestMemory`, and `GuestMemory` is the authority for regions, page
rights, `VirtualAlloc`/`Protect`/`Query` and the mapping generation. The VM
harness owns its guest memory instead (a flat arena plus hand-built stage-1
tables), so iced cannot run on it, and an unsupported instruction has no way to
execute. Two decisions follow, and they must land before any of the runtime can
be pointed at the VM:

- **Memory authority is `GuestMemory`, not the harness.** Guest pages stay
  `GuestMemory`'s mmap arenas; the VM mirrors them into stage-1 tables, one
  4 KiB page at a time, with the IPA chosen per arena when the arena is
  attached (`hv_vm_map`), and `AP[2]` taken from the page's rights. Every
  map/protect/free has to re-sync the affected pages and issue a `tlbi`.
- **The fallback is one iced step on that shared memory.** `EXIT_UNSUPPORTED`
  already names the instruction and is only raised when reached, so the driver
  translates from the new `rip` afterwards; nothing in the translator changes.

After that the `CpuEngine` impl is register plumbing (the vCPU and `RegFile`
both hold 16 GPRs, 16 XMM, NZCV and a `rip`), plus the run loop the harness
already has, plus mapping `Exit::Fault` onto
`InvalidMemoryAccess`/`dispatch_hardware_fault`. One gap to close first: the
trait exposes only `rax`, `rcx`, `rdx`, `r8`, `r9`, `rsp` and `rip` by name, and
a fallback has to move all sixteen GPRs, `NZCV` and the XMM file in and out of
the interpreter. That is a small trait addition (`read_gpr`/`write_gpr`, flags,
XMM), but it is a change to `wie-cpu`'s published surface, which `wie-runtime`
and `wie-winapi` both build on.

Not built, in the order they block progress:

1. `run.py` and `instr_bench` against `WIE_CPU=vm`. `gpr_check.py` (1335 of
   1335), `sse_check.py` (471 of 471) and the micro suite already run there.
   `PF`/`AF` are done, but only whole-unit liveness gates them.
2. `rcl`/`rcr`, shifts by `cl`, `div`, the rest of SSE. 8- and 16-bit `and`/
   `or`/`xor` and `shl`/`shr`/`sar` are translated, and so is `mov word [m],
   imm16` (which was only a missing `OpKind::Immediate16`). The whole micro
   suite is now at **one** fallback per process, `Fninit`, and that one stays:
   there is no x87 state to reset, so translating it as a no-op would be wrong
   as soon as a guest sets the control word (through the fallback) and reads it
   back. `WIE_VM_STATS=1` ranks what is left.
   Already translated: `inc`/`dec`/`neg`/`not`, `rol`/`ror`, `movsx`/`movsxd`/
   `cdqe`/`cwde`, `xchg`, `cmpxchg`, `cld`/`std`, `movdqu`/`movdqa`, `padd*`,
   `adc`/`sbb`, two- and three-operand `imul`, `fs:`/`gs:` operands, and
   `rep movs`/`stos` as an inline loop, `movd`/`movq`/`movss`/`movhps`,
   `pshufd`, `divss`, `cvtsi2ss`, `cvttss2si`, 8/16-bit `and`/`or`/`xor` and
   `shl`/`shr`/`sar`. `./scripts/vm.sh check` is at 290 instruction cases.

   Narrow forms are a merge, not a move: the operand is zero-extended with
   `ubfx`, the operation runs in a 64-bit register, and `bfi` puts the low byte
   or word back. Two things the harness caught: `SF` has to come from the
   narrow result's top bit (shift it to the top of a word, then `ands`, or the
   sign is always the 64-bit one), and `shl`'s `OF` is `(2*x) ^ x`, not
   `(2*x) ^ result` — the same expression the wide path uses, which is easy to
   get wrong when the result is the value in hand.

   Two notes from that batch, both about where the bits live. `pshufd` is a
   `tbl` over a byte-index vector built from the immediate (two `movz/movk`
   chains, `fmov d`, `ins`), which is why it carries its own scratch (`v17`)
   instead of `TEMP`: the table may already be there. And `cvtsi2ss` reads its
   memory operand with a **word** load into `w17`, not `ldr s16`: an `ldr s`
   into the vector scratch and then reading it back through the general-register
   alias gave the wrong value under the VM (a stale-looking integer), while every
   `movd`/`movss` load of the same shape inside the harness passed.

   The string loop is the translator's first backward branch. It needs no
   `NZCV` save: the counter is decremented with a plain `sub` and the loop
   closes with `cbnz`, so nothing writes a flag. `DF` is bit 2 of the shadow
   register, and the step is `size * (1 - 2*DF)`. Two things that cost a round
   each: iced spells the destination operand `OpKind::MemoryESRDI`, not
   `Memory` (that is what tells the string `movsd` from the SSE one, which has
   zero-or-register operands), and the empty-count `cbz` has to be patched to
   the end of the loop, not to its body — patching it to the body ran the
   store once for a zero count and then wrapped `rdi` around 2^64 bytes.
3. Code-cache eviction is in (`VmCpu::evict`), so a long guest no longer dies
   at the 16 MiB limit. Dropping the whole cache is the policy: flush-and-retry
   rather than an LRU, because the guest is stopped in the host when the
   decision is made and any finer policy needs a cost model nobody has measured.
   Three things have to go with it, and each of them is a stale address that
   would otherwise be reused:

   - the translation map, which is the cache's own index;
   - the inline lookup table, whose slots are tagged with the guest address and
     would otherwise match and jump into a reused word;
   - the shadow return stack, whose pairs hold host addresses of translations
     that no longer exist.

   The unit is translated *again* after the flush, not moved: it was built with
   offsets of neighbours that just went away. `flush_instruction_cache` (the
   self-modifying path) had the same stale-table/stale-pair bug and now goes
   through the same routine.

   Verified by shrinking the cache rather than by finding a 16 MiB guest:
   `WIE_VM_CACHE_WORDS` sets the limit, `WIE_VM_STATS=1` reports how many
   evictions happened. At 5000 words `crypt_hash` evicts 5 times and exits 0,
   and the whole 65-exe sweep with that cap is still 65 identical to
   `WIE_CPU=iced`, 0 different — which is the check that eviction does not
   execute a stale translation. A working set bigger than the cache thrashes
   (every miss flushes); that is the policy's known cost.

4. Guest threads. `cpp_threads` and `mt_contention` pass under `WIE_CPU=vm`
   today for a reason that is worth writing down before touching anything:
   `mt_runtime` gives a spawned worker a `JitCpu` when the JIT shares a cache,
   else a shared `IcedCpu` — **never a VM engine** — so guest threads under the
   VM backend are interpreted while the main thread is translated. That is
   correct and quiet, and it is why the thread tests pass.

   Giving workers the VM needs the vCPU/VM split: Hypervisor.framework allows
   several vCPUs per VM but binds each to the thread that created it, and `Vm`
   today owns both the process-wide parts (`hv_vm_create`, the stage-1 tables,
   the code cache, the lookup table, the vector page) and the thread part
   (`hv_vcpu_create`, the registers, `SP_EL1` = the shadow stack pointer). The
   shared parts have to move behind an `Arc` that each worker's `VmCpu` uses,
   with its own vCPU. Two things then need a second look: the code cache is
   written by whichever thread translates (fine, it is between units), and the
   shadow return stack must be **per thread** — a pair from another thread
   only costs a lookup, because `ret` compares guest addresses, but a shared
   `SP_EL1` would let one thread pop another's frame and skip its own.

   The first increment is the split with one vCPU, so every existing check still
   passes before any second vCPU exists. **That is done**: `Vm` is now
   `{ shared: VmShared, vcpu, exit }`, where `VmShared` holds the two stage-2
   mappings, the image window, the stage-1 tables inside them, and the
   allocation counters for guest pages, image pages and `GuestMemory` pages.
   It is a move, not a behaviour change: `./scripts/vm.sh check` (290 cases, 25
   scenarios), `./scripts/vm.sh pe`, the 65-exe sweep and `a64::`/`vm::` tests
   are unchanged.

   The next increment is what the split is for, and it costs more than it
   looks. `VmCpu` also owns per-engine state that has to become shared — the
   translation map, the cache word cursor and the lookup table are one machine,
   not one thread — so the shape is `Arc<Mutex<Shared>>` over both, with a
   `Vm::attach` that creates a vCPU, programmes its `TTBR0/1`, `TCR`, `MAIR`,
   `VBAR`, `SCTLR`, `CPACR`, `FPCR`, `ACTLR` and gives it its own `SP_EL1`.
   The blockers, in order:

   - `bytes()`/`upper_bytes()`/`bytes_at()` return `&mut [u8]` borrowed from
     memory that a mutex would own. They have to become a copy or a closure
     before the machine can be locked.
   - the shadow stack is one region with a guard page at each end, so
     per-thread stacks mean carving it into several, each with its own sentinel
     and guard.
   - `mt_runtime` has to ask the backend for a *second* engine on the same
     machine rather than falling back to iced, and the vCPU has to be created on
     the worker thread that will run it.

   **A probe settled the scheduling question** (`/tmp/probe/two.rs`, 60 lines of
   raw FFI, signed with the same entitlement): one `hv_vm_create`, one mapping,
   `mov x0,#7; hvc #1` at that IPA. The first `hv_vcpu_create` succeeds and the
   vCPU runs (`x0=7`, `hvc` syndrome `0x5a000001`). A second one *on the same
   thread* fails with `0xfae94002`, which is `HV_BUSY`. Created from a second
   thread it succeeds and runs the same code, same result. So:

   - it is **one vCPU per thread**, not one per process — which is why the
     current code's "one VM, one vCPU" works at all, and why workers falling
     back to iced was never a mapping problem;
   - a two-vCPU test has to be two threads. My previous note said to create both
     on one thread and was wrong: that is exactly the case the framework
     rejects.
   - nothing needs to move off the vCPU to gain threads except the three things
     above; the mappings, the tables and the vector page are genuinely shared
     and the probe proves a second vCPU reads them.

   Per-thread code means **per-thread slices**, because the code cache, the
   lookup table and the shadow stack all hold addresses from one vCPU's
   translations and none of them can be shared without a lock. The upper window
   is 32 MiB of virtual space (`UPPER_SIZE`), and the parts cost:

   | part | today | per vCPU |
   |---|---|---|
   | lookup table (`TABLE_BITS` 16, 16-byte slots) | 1 MiB | 1 MiB |
   | shadow stack | 1 MiB | 256 KiB is plenty: a frame is 16 bytes |
   | code cache | 16 MiB | 4 MiB at four vCPUs, 2 MiB at eight |

   Eight vCPUs therefore want 8 MiB of tables + 2 MiB of shadow + 16 MiB of code
   = 26 MiB, inside the 32 MiB window, with the vector page and the stub area
   taking the rest. Four vCPUs leave 14 MiB of headroom. The page tables are not
   in this budget: they live beyond `UPPER_SIZE`, outside the virtual window.

   The one thing slices cannot do is guard: the shadow stack has an unmapped
   page at each end of the *region*, not per slice, so a slice that overflows
   writes into its neighbour. That is survivable rather than safe — `ret`
   compares guest addresses, so a foreign pair costs a lookup — but it is why
   the slice count should stay modest until there is a reason for more.
4. Guest accesses to upper-half addresses. What is blocked: `Vm::build_tables`
   maps the code cache, the vector page and the lookup table **read-only** to
   the guest, so a stray store faults instead of patching code, and the page
   tables themselves are not mapped at EL1 at all. The shadow stack and the
   vector area stay writable, because `ret` pops its pair and the stubs write
   through them.

   The shadow stack was the way out: `ret` compares the guest address in the
   pair with the one it pops from the guest's own stack, so a random overwrite
   only forces a lookup, but a guest that writes a *matching* pair chooses
   `x30` — an arbitrary host address — and the guest can read the stack to find
   the layout. `ret` now range-checks that target against the code cache
   (`x23`/`x24`, base and length, set once when the vCPU is created, never
   written by emitted code). The check must not touch `NZCV`, because `ret`
   leaves the flags alone: it is `t = x30 - base`, `t - length`, `eor`, `tbz`
   on the sign bit — `t` and `t - length` disagree in sign exactly when `t` is
   inside the range. Three instructions, and `call_ret` is unchanged within
   noise (39.0 ns before, 40.0 ns after, one `instr_bench` run each).

   `check::scenarios::forged_return_pair` is the proof, and it has teeth: it
   fills the whole shadow stack from guest code with pairs whose guest address
   matches the real return address and whose host target is
   `0xdead_beef_0000_0000`, then executes the `ret`. With the guard the address
   is resolved properly and the pad runs; with the `tbz` replaced by a `nop`
   the run dies with `esr 0x86000004 elr 0xdeadbeef00000000`. That is the one
   test in the suite that fails if the guard is removed.

   Still open: reads. A guest can read the code cache and the shadow stack (it
   learns host addresses, which the guard now makes useless for a jump, but
   they are still a leak), and there is no guard on ordinary loads and stores.
   Adding one (`tbnz` on bit 47 of the effective address) costs an instruction
   on every access — the one place this translator is at parity with the JIT —
   so it is not in yet.

### A cross-session decode bug in the current engine, found and fixed

`wie-runtime`'s `n2_write_and_read_file_in_bottle` failed with an access to
`[0x1]` at `rip 0x14000108b`, in the second guest of one process and under every
backend (`jit`, `WIE_CPU=iced`, `WIE_JIT_MEM=slow`). The rip is not an
instruction boundary in the guest that was running: it is one in the guest that
ran *before* it, and the cache gave the second guest the first guest's decode.
`exec::cache`'s direct-mapped cache is thread-local, so it outlives the engine
that filled it, and it was tagged with `GuestMemory::generation` alone — which
starts at 0 in every instance and reaches the same value after the same mapping
sequence, so a later session's tag matched. The tag is now
`(space_id, generation)`, with `space_id` a process-unique counter per
`GuestMemory`; the regression test is
`exec::cache::tests::a_second_address_space_does_not_inherit_cached_decodes`.
The same signature — `addr=0x1 size=1` reported on a rip that is a boundary in
some *other* guest — is what the one unexplained record in the `mt_contention`
note in `docs/RUNBOOK.md` looks like; that record is not explained by this yet,
because its threads share one address space.

