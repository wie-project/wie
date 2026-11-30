# What is missing next

The open work, as of the switch to the VM backend as the default (2026-11-29).
What exists today is in [status.md](status.md) and
[architecture/vm.md](architecture/vm.md). The WinAPI gaps are listed in
[missing-winapi-handlers.md](missing-winapi-handlers.md).

## VM backend: correctness

- **Changed code is noticed per thread, with two holes left.** `VirtualFree`, a
  `VirtualProtect` that takes execute away, and `FlushInstructionCache` drop the
  translations of the range they name; a generation counter makes a peer drop
  all of its own at its next unit entry. A unit already translated keeps any
  direct branch it compiled into a dropped address until it is re-translated,
  and the dropped words are not recycled, so a guest that flushes in a loop
  grows the cache until `recycle`.
- The interpreted form of a misaligned `lock` is not verified atomic against
  translated atomics on other threads.
- `MXCSR` rounding is ignored. `popfq` drops `AC` and `ID`.
- Flags that every later path overwrites can be stale in an exception `CONTEXT`.

## Missing from every backend (a guest that uses one stops)

- x87 transcendentals (`fsin`, `fcos`, `fyl2x`, `fyl2xp1`, `f2xm1`, `fscale`,
  `fprem1`), `fxam`, `fcmov`, BCD and environment saves.
- SSE3 and later, AVX, AES, SHA.
- C library: the `double` siblings of `fminf`/`sqrtf` (`fmin`, `fmax`, `sqrt`),
  and `log10` reads its argument from RCX instead of XMM0.
- `AddVectoredExceptionHandler`. No guest test resumes after a fault.

## Verification

- **One game is verified on the VM, the rest are not.** DOOM Retro runs in a
  real window: 47 frames in 11.9 s of `-iwad freedoom2.wad` under `--gui`, and
  Ctrl+C stops it. It used to publish nothing because it was wedged inside one
  uninterruptible run (see [where-time-goes.md](where-time-goes.md)).
- **In-process tests run on the JIT.** Only the signed `wie` binary can open the
  VM, so `cargo nextest` test binaries fall back. The micro-suite is the VM's
  end-to-end gate. CI runners without a hypervisor fall back too.
- The harness has its own run loop, so eviction, demand faults and fallbacks in
  `VmCpu` are exercised only by running guests.

## Performance and limits

Where the time actually goes in two real guests, with the ranked fixes, is in
[where-time-goes.md](where-time-goes.md).

- Translations are not shared between threads: measured at 2566 units per
  worker on `mt_stress` (0.06 ms each engine) and 565 units / 29.6 ms on a 7-Zip
  compress, so the duplicate work a shared cache would remove is ~1% of those
  runs. Re-measure before building it.
- A misaligned atomic costs an exit each time.
- MMX, and string instructions with a segment prefix, are interpreted.
- `WIE_RUNTIME_PROFILE` has no VM counters (`WIE_VM_STATS=1` is separate).
- `call`/`ret` runs at about 1.5x Rosetta 2, the price of a verified shadow
  stack. A translated unit already branches straight into any unit it knows,
  so unit-to-unit chaining is in the translator, not the host loop; what is
  left per entry is the exits that need the host (translate, interpret, fault).
- Limits: 64 vCPUs (further threads are interpreted), 2 GiB of attached guest
  memory.

## The gate

Green as of 2026-11-29: `check.sh` passes every step, and
`cargo clippy --workspace --all-targets -D warnings` reports nothing. The perf
step skips itself on a loaded host, so read its own line rather than assuming it
measured.

## Later

- Retire the Cranelift JIT once the VM covers CI and the test binaries.
- Reuse Wine or DXMT components for the WinAPI and graphics surface.
- 32-bit guests, after a stable version.
