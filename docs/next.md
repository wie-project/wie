# What is missing next

The open work, as of the switch to the VM backend as the default (2026-11-29).
What exists today is in [status.md](status.md) and
[architecture/vm.md](architecture/vm.md). The WinAPI gaps are listed in
[missing-winapi-handlers.md](missing-winapi-handlers.md).

## VM backend: correctness

- **Changed code is not detected.** Translations drop only on
  `FlushInstructionCache`, and only for the calling thread. `VirtualFree` and
  `VirtualProtect` do not drop them.
- **A loop with no exit cannot be interrupted**, so instruction budgets do not
  stop it.
- The interpreted form of a misaligned `lock` is not verified atomic against
  translated atomics on other threads.
- `MXCSR` rounding is ignored. `popfq` drops `AC` and `ID`.
- Flags that every later path overwrites can be stale in an exception `CONTEXT`.

## Missing from every backend (a guest that uses one stops)

- x87 transcendentals (`fsin`, `fcos`, `fyl2x`, `fyl2xp1`, `f2xm1`, `fscale`,
  `fprem1`), `fxam`, `fcmov`, BCD and environment saves.
- SSE3 and later, AVX, AES, SHA.
- C library: `fminf`, `sqrtf`, `localeconv`, `printf("%llx")`.
- `AddVectoredExceptionHandler`. No guest test resumes after a fault.

## Verification

- **Games are not verified on the VM.** DOOM Retro exits at once headless; it
  needs a run in a real window.
- **In-process tests run on the JIT.** Only the signed `wie` binary can open the
  VM, so `cargo nextest` test binaries fall back. The micro-suite is the VM's
  end-to-end gate. CI runners without a hypervisor fall back too.
- The harness has its own run loop, so eviction, demand faults and fallbacks in
  `VmCpu` are exercised only by running guests.

## Performance and limits

- Translations are not shared between threads.
- A misaligned atomic costs an exit each time.
- MMX, and string instructions with a segment prefix, are interpreted.
- `WIE_RUNTIME_PROFILE` has no VM counters (`WIE_VM_STATS=1` is separate).
- `call`/`ret` runs at about 1.5x Rosetta 2, the price of a verified shadow
  stack.
- Limits: 64 vCPUs (further threads are interpreted), 2 GiB of attached guest
  memory.

## Known failures in the gate

- `mt_runtime::tests::drain_spawns_initializes_distinct_worker_tebs_and_reuses_after_exit`
  fails.
- `check.sh --only file-sizes` fails: five files exceed 2000 lines
  (`a64/int.rs` and four under `jit/`).
- `cargo clippy` reports three warnings (`vm/hv.rs`, `a64/translate.rs`,
  `wie-runtime/src/mt_runtime.rs`).

## Later

- Retire the Cranelift JIT once the VM covers CI and the test binaries.
- Reuse Wine or DXMT components for the WinAPI and graphics surface.
- 32-bit guests, after a stable version.
