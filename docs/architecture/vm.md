# The VM backend (default; `WIE_CPU=vm`)

What the backend does today, and where it touches the rest of the emulator. The
open work is in [../next.md](../next.md).

**Status:** the default backend on Apple silicon. If it cannot open, `wie` warns
and runs the Cranelift JIT; an explicit `WIE_CPU=vm` fails instead. It needs macOS on Apple silicon and the
`com.apple.security.hypervisor` entitlement, which `scripts/cc-sign.sh` adds
when it links `wie`.

## The idea

The Cranelift JIT runs in the host process, so every guest memory access is
translated from a guest address to a host address in software. The VM backend
runs translated code inside a Hypervisor.framework virtual machine instead.
There, the machine's page tables make a guest address *the* address, so one x86
access is one ARM64 load or store.

## Layout of the code

| Path | Role |
| --- | --- |
| `crates/wie-cpu/src/a64/` | Translator: x86-64 to ARM64. No dependency on Hypervisor.framework |
| `a64/translate.rs` | Unit discovery, dispatch, branches, exits |
| `a64/int/`, `a64/sse.rs` | The specialised integer and SSE lowerings, tried first; `int/` is split by form (arith, shift, mov, bits, string, operand) |
| `a64/general.rs` | Integer forms of any width and operand, `cl` shifts, bits, strings, wide divides |
| `a64/vector.rs`, `a64/neon.rs` | The rest of SSE/SSE2, one NEON instruction each for most |
| `a64/state.rs` | x87, `MXCSR`, `cpuid`, `rdtsc` |
| `a64/rmw.rs` | Read-modify-write on memory, `lock`, `xchg`, `xadd` |
| `a64/flags.rs` | Which flag writes something later can observe |
| `a64/asm.rs` | ARM64 encodings |
| `crates/wie-cpu/src/vm/hv.rs` | The machine: VM, vCPUs, vectors, page tables, registers |
| `vm/mirror.rs` | Projects `GuestMemory` into the machine's page tables |
| `vm/cpu_engine.rs` | `VmCpu`, the `CpuEngine` the runtime drives |
| `crates/wie-cpu/examples/vm/` | The harness: differential checks, benchmarks, PE probe |

## How it plugs into the emulator

The crate chain is unchanged: `wie-pe`, `wie-cpu`, `wie-winapi`, `wie-runtime`,
`wie-cli`. The VM is a third implementation of one trait, `CpuEngine`.

```text
wie-runtime  (load PE, run loop, threads)      wie-winapi  (API handlers)
        |                                               |
        +--------------------- CpuEngine ---------------+
                  /                |                \
            JitCpu            IcedCpu             VmCpu
          (Cranelift)      (interpreter)      (a64 + Hypervisor)
                  \                |               /   \
                   +--------- GuestMemory --------+     +-- owns an IcedCpu
                          (the one memory authority)        for fallbacks
```

| Seam | What happens |
| --- | --- |
| Selection | `active_backend_name` reads `WIE_CPU`; `open_cpu` builds `CpuBackend::Vm { engine, guest_mem, shared }` (`wie-cpu/src/lib.rs`) |
| Memory | `VmCpu` holds the same `Arc<RwLock<GuestMemory>>` an `IcedCpu` would. Allocation, protection, `VirtualQuery` and regions stay in `GuestMemory` |
| API calls | The runtime installs a stop bitmap over the fake API range. When translated code branches there, `VmCpu` returns a code-hook stop, and the usual dispatch runs |
| Handlers | `wie-winapi` handlers read and write registers and memory through `CpuEngine`. They are unaware of the backend |
| In-guest stubs | Stubs and accelerators the runtime plants are x86 code, so they are translated like any guest code |
| Faults | A refused access returns `InvalidMemoryAccess`, the same value iced returns, with `rip` at the faulting instruction |
| Threads | `wie-runtime/src/mt_runtime.rs` builds `WorkerEngine::Vm` inside the new thread, because a vCPU belongs to the thread that creates it |
| TEB | `set_gs_base` writes the register translated code adds for `gs:`/`fs:` operands |

### Shared with the other backends

- `GuestMemory`, its arenas and its page map.
- The PE loader, the runtime, the WinAPI handlers and the guest stubs.
- The iced interpreter, as the VM's fallback and as the harness's oracle.
- The `iced-x86` decoder, which the translator uses.

### Not used by the VM

- The Cranelift JIT, `JitShared`, its software TLB and its code cache.
- The JIT's fast-API path. `precompile_at` and `on_thread_switch` do nothing.
- `cpu_stats` returns `None`, so `WIE_RUNTIME_PROFILE` has no JIT counters.

### Changes made to the original code for the VM

| Where | Change |
| --- | --- |
| `mem/` | `page_host`, `committed_ranges`, `host_extent`; every arena has a serial number |
| `exec/` | Interpreter bugs the harness found once it covered these forms: 32-bit address wrap, default-NaN sign, `movmsk`, `unpcklpd` from memory, `rcl`/`rcr`, rotate `CF`, 16-bit `push`, `lodsw`, 8-bit `idiv` overflow, `bt` with a register offset into memory, `xadd r, r`, x87 integer loads and stores and register operands, missing fences and `wait` |
| `jit/lower/gpr.rs` | The same 32-bit address bug, in the default backend |
| `wie-runtime` | The `Vm` variant of backend and worker engine |
| Build | `.cargo/config.toml` links through `scripts/cc-sign.sh`; the release profile no longer strips (the script does) |

## Execution

1. The runtime calls `run_until_stop` with a guest address.
2. `VmCpu` looks for a translation. On a miss it translates a **unit**: that
   address and everything it reaches by direct branches, up to 2048 instructions.
3. The vCPU runs. Guest registers stay in ARM64 registers between units.
4. The vCPU exits for one of these reasons:

| Exit | `VmCpu` does |
| --- | --- |
| Lookup miss | Translates the target and publishes it in the lookup table |
| Fake API address | Returns to the runtime |
| Unsupported instruction | Runs that one instruction in iced, on the same memory |
| Page fault on a committed page | Maps it and retries |
| Page fault otherwise | Reports `InvalidMemoryAccess` |
| Misaligned atomic | Runs the instruction in iced |
| Divide error | Reports the error iced would |

A fallback costs about 2.5 µs, almost all of it moving the registers. Coverage is
therefore a performance property (see below).

### Register map

| x86 | ARM64 |
| --- | --- |
| `rax`..`r15` | `x0`..`x15`, never spilled |
| `xmm0`..`xmm15` | `v0`..`v15` |
| `CF` `ZF` `SF` `OF` | `NZCV`, with carry stored inverted |
| `PF` `AF` `DF` | `x20`, plus a two-register record that `jp`, `pushf` and the host read |
| x87 `st(0)`..`st(7)` | `v24`..`v31`, rotated on push and pop |
| x87 status and control words, `MXCSR` | lanes of `v20` and `v21` |
| `gs` base | `x22` |
| Shadow return stack | `sp` |

### Calls, returns, indirect branches

- `call` writes the x86 return address to the guest stack and pushes a
  (host, guest) pair on a per-vCPU shadow stack.
- `ret` uses the host return when the guest address still matches the pair.
- Indirect branches probe a 64 K-slot table inside the VM. Only a miss exits.

## Memory

`GuestMemory` decides what exists and with which rights. `Mirror` copies that
into the machine's page tables.

- **Demand mapping.** A committed page gets a descriptor when translated code
  first touches it. One fault maps up to 256 KiB.
- **After a change.** `virtual_alloc`, `virtual_free`, `virtual_protect` and
  `mem_map` on `VmCpu` refresh the pages already mapped. A change made to
  `GuestMemory` without going through the engine is not seen by pages already
  mapped.
- **Host memory.** Arenas are attached to the machine in 16 MiB windows and
  detached when the arena dies. They are identified by serial number, because
  `mmap` reuses addresses.
- **Rights.** Read-only and `PAGE_NOACCESS` are enforced. Execute rights are
  checked when code is translated.
- **Ordering.** The vCPU runs with x86 memory ordering (`EnTSO`).

Guest code runs at EL0. The translator's own memory is in the upper half of the
address space. Guest stores there fault; the code cache, lookup table and shadow
stack remain readable.

## Threads

- One VM per process, one vCPU per guest thread, at most 64.
- Each vCPU has its own code cache (4 MiB), lookup table, shadow stack and
  fallback interpreter. Translations are **not** shared between threads.
- Page tables and the mirror are shared, behind one mutex.
- A thread past the limit runs interpreted on the same memory.
- A page-table change reaches another thread's TLB at that thread's next exit.

## Instruction coverage

The target is that nothing a guest can run reaches the interpreter. The lowerings
are tried in order (`instruction`, `vector`, `general`, `state`); only an
instruction all four refuse exits.

| Command | Shows |
| --- | --- |
| `./scripts/vm.sh coverage <exe>...` | Static: forms in a binary's code that the interpreter runs and the translator refuses |
| `WIE_VM_STATS=1` | Dynamic: what a running guest actually sends to the interpreter |

Over 1.46 million instructions of DOOM Retro with SDL, Notepad, 7-Zip, the micro
guests and a float program, 4 are refused, and they look like data decoded as
code. Over 72 guest runs, the only interpreted instruction is the deliberately
misaligned `lock inc` of `mt_atomics`. DOOM Retro itself exits at once in a
headless run, so it has no dynamic witness.

Still interpreted:

- an atomic whose operand crosses a 16-byte boundary, at the price of an exit;
- MMX, and string instructions with a segment prefix.

**Missing from every backend**, so a guest that uses one stops: the x87
transcendentals (`fsin`, `fcos`, `fyl2x`, `fyl2xp1`, `f2xm1`, `fscale`,
`fprem1`), `fxam`, `fcmov`, BCD and environment saves; AVX, AES, SHA and SSE3 or
later (`cpuid` reports none).

Choices that differ from hardware:

- x87 computes in 64 bits. 80-bit loads and stores convert exactly.
- `MXCSR` is stored and ignored, and `cpuid` returns zeros.
- `popfq`/`pushfq` keep the arithmetic flags and `DF` only: not `AC` or `ID`.
- `rdtsc` is the virtual counter. It differs from the interpreter in unit and
  base, which a thread past the 64th would see.

## Known gaps

- **Changed code is not detected.** Translations are dropped only on
  `FlushInstructionCache`, and only for the calling thread. A guest that writes
  or reallocates code without it runs stale translations. `VirtualFree` and
  `VirtualProtect` do not drop them either.
- **A loop with no exit cannot be interrupted.** Instruction budgets are counted
  at exits only, and the VM never forces one.
- A misaligned `lock` costs an exit each time. Its interpreted form has not been
  verified atomic against translated atomics on other threads.
- Flags that every later path overwrites may be stale in an exception `CONTEXT`.
- Guest memory attached to the machine is limited to 2 GiB.
- No guest test resumes after a fault, because
  `AddVectoredExceptionHandler` is not implemented on any backend.

## Testing

| Command | Checks |
| --- | --- |
| `./scripts/vm.sh check` | Translated code against iced from random states, the state left at a refused access, and written-out scenarios |
| `./scripts/vm.sh pe` | A real PE with its protections, fault retry, memory reuse |
| `./scripts/vm.sh compare` | Kernels against Rosetta 2 |
| `micro-exes/out/mt_atomics.exe` | Atomics under three threads |

The harness has its own small run loop (`examples/vm/engine.rs`). It tests the
translator, not `VmCpu`: eviction, demand faults and fallbacks are exercised only
by running guests. The knobs are in [../RUNBOOK.md](../RUNBOOK.md).
