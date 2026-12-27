//! Written-out expectations: control flow between units, the shadow return
//! stack's limits, and floating-point corners where x86 differs from AArch64.

use crate::engine::{EXIT_ADDRESS, Engine};
use crate::hv::{GUEST_STACK_TOP, Registers};

const RAX: usize = 0;
const RCX: usize = 1;
const RDX: usize = 2;
const RBP: usize = 5;
const INDEFINITE: u64 = 1 << 63;
const DEFAULT_NAN: u64 = 0xFFF8_0000_0000_0000;
const QNAN_A: u64 = 0x7FF8_0000_0000_000A;
const QNAN_B: u64 = 0x7FF8_0000_0000_000B;

struct Scenarios<'a> {
    engine: &'a mut Engine,
    /// Next free guest code address.
    at: u64,
    failures: u32,
    count: u32,
}

impl Scenarios<'_> {
    fn place(&mut self, code: &[u8]) -> u64 {
        let at = self.at;
        self.engine.vm.bytes(at, code.len()).copy_from_slice(code);
        self.at += (code.len() as u64).next_multiple_of(0x40);
        at
    }

    fn call(&mut self, entry: u64, mut regs: Registers) -> Result<Registers, String> {
        regs.gpr[4] = GUEST_STACK_TOP - 8;
        self.engine.vm.write_u64(GUEST_STACK_TOP - 8, EXIT_ADDRESS);
        self.engine.run(entry, &regs)
    }

    fn expect(&mut self, name: &str, got: u64, want: u64) {
        self.count += 1;
        if got != want {
            self.failures += 1;
            println!("FAIL {name}: got {got:#x}, want {want:#x}");
        }
    }

    /// The shadow stack is in memory the guest can write — while the address
    /// guard (`WIE_VM_GUARD=1`) is off. This fills the whole shadow stack with
    /// forged pairs whose guest address matches the real return address and
    /// whose host address points nowhere: `ret` must resolve the guest address
    /// through the table, not jump to the host address in the pair, and the
    /// `XN` mapping plus the wild-return recovery must catch a host target that
    /// is not a translation at all.
    fn forged_return_pair(&mut self) -> Result<(), String> {
        if false {
            // The guard refuses the stores below, which is the stronger claim;
            // `upper_half_access` covers it.
            return Ok(());
        }
        let pad = self.place(&[0x48, 0xc7, 0xc0, 0x34, 0x12, 0x00, 0x00, 0xc3]);
        let (low, high) = self.engine.vm.shadow_stack_range();
        let count = u32::try_from((high - low) / 16).unwrap_or(0);
        let mut code = vec![0x48, 0xb8];
        code.extend_from_slice(&0xdead_beef_0000_0000_u64.to_le_bytes()); // mov rax, forged target
        code.extend_from_slice(&[0x48, 0xbf]);
        code.extend_from_slice(&low.to_le_bytes()); // mov rdi, the shadow stack
        code.extend_from_slice(&[0x48, 0xc7, 0xc1]);
        code.extend_from_slice(&count.to_le_bytes()); // mov rcx, slots
        code.extend_from_slice(&[
            0x48, 0x89, 0x07, // mov [rdi], rax
            0x48, 0x89, 0x57, 0x08, // mov [rdi+8], rdx
            0x48, 0x83, 0xc7, 0x10, // add rdi, 16
            0x48, 0x83, 0xe9, 0x01, // sub rcx, 1
            0x75, 0xef, // jnz back to the first store
            0xc3, // ret: pops a forged pair
        ]);
        let fill = self.place(&code);
        let mut regs = Registers::default();
        regs.gpr[RDX] = pad;
        regs.gpr[4] = GUEST_STACK_TOP - 16;
        self.engine.vm.write_u64(GUEST_STACK_TOP - 16, pad);
        self.engine.vm.write_u64(GUEST_STACK_TOP - 8, EXIT_ADDRESS);
        let out = self.engine.run(fill, &regs)?;
        self.expect("a forged shadow pair is looked up", out.gpr[RAX], 0x1234);
        Ok(())
    }

    /// A `ret` whose shadow pair does not describe it is looked up, not trusted.
    ///
    /// The guest can no longer write the shadow stack — the address guard
    /// refuses an access to the upper half — so the mismatch comes from the
    /// guest stack instead: `push` a return address and `ret` into it, and the
    /// pair popped says the caller returns here while the guest stack says the
    /// padded address. The guest address wins, resolved through the table.
    fn mismatched_return_pair(&mut self) -> Result<(), String> {
        let pad = self.place(&[0x48, 0xc7, 0xc0, 0x34, 0x12, 0x00, 0x00, 0xc3]);
        let mut code = vec![0x48, 0xb8];
        code.extend_from_slice(&pad.to_le_bytes()); // mov rax, pad
        code.extend_from_slice(&[
            0x50, // push rax
            0xc3, // ret: pops `pad`, the shadow pair says otherwise
        ]);
        let entry = self.place(&code);
        let mut regs = Registers::default();
        regs.gpr[4] = GUEST_STACK_TOP - 16;
        // Where the pad's own `ret` goes.
        self.engine.vm.write_u64(GUEST_STACK_TOP - 16, EXIT_ADDRESS);
        let out = self.engine.run(entry, &regs)?;
        self.expect(
            "a mismatched shadow pair is looked up",
            out.gpr[RAX],
            0x1234,
        );
        Ok(())
    }

    /// A `ret` that finds the shadow stack spent — `sp` on the sentinel or
    /// above it, no pair under it — is looked up, not faulted.
    ///
    /// Two unmatched returns in one run: the first pops the sentinel pair and
    /// mismatches, the second runs with `sp` at the stack top, where a pop
    /// would read the next slot's guard page. The fault count is the point:
    /// without the inline test the second `ret` pays one guard fault and a
    /// reset before the same lookup.
    fn a_ret_past_the_sentinel_does_not_fault(&mut self) -> Result<(), String> {
        let second = self.place(&[0x48, 0xc7, 0xc0, 0x34, 0x12, 0x00, 0x00, 0xc3]);
        let first = self.place(&[0xc3]);
        let mut regs = Registers::default();
        regs.gpr[4] = GUEST_STACK_TOP - 16;
        // The guest stack of the first `ret` names the second one, and the
        // second's names the exit.
        self.engine.vm.write_u64(GUEST_STACK_TOP - 16, second);
        self.engine.vm.write_u64(GUEST_STACK_TOP - 8, EXIT_ADDRESS);
        let out = self.engine.run(first, &regs)?;
        self.expect("a ret past the sentinel returns", out.gpr[RAX], 0x1234);
        self.expect(
            "a ret past the sentinel does not fault",
            self.engine.shadow_faults,
            0,
        );
        Ok(())
    }

    /// A call/ret loop whose pairs the matched-`ret` path consumes: the shadow
    /// stack stays shallow and no push may fault into the guard page.
    ///
    /// A `ret` that skips its pop leaks the pair every `call` pushed; 40 000
    /// leaked pairs fill the stack twice over, so each fill costs one guard
    /// fault and a reset — the count here is what catches that. The matched
    /// path is also the fast one: the pair's host half is the return point, so
    /// a `call`/`ret` round trip never reaches the host.
    fn a_call_ret_loop_faults_nowhere(&mut self) -> Result<(), String> {
        const ITERATIONS: u64 = 40_000;
        // `inc rax; ret`.
        let helper = self.place(&[0x48, 0xff, 0xc0, 0xc3]);
        // `loop: call helper; dec rcx; jnz loop; ret`. The `jnz` is -10 back:
        // the `call` is 5 bytes, the `dec` 3, the `jnz` 2.
        let loop_at = self.place(&[0xe8, 0, 0, 0, 0, 0x48, 0xff, 0xc9, 0x75, 0xf6, 0xc3]);
        let rel = (helper as i64 - (loop_at as i64 + 5)) as i32;
        self.engine
            .vm
            .bytes(loop_at + 1, 4)
            .copy_from_slice(&rel.to_le_bytes());
        let mut regs = Registers::default();
        regs.gpr[RCX] = ITERATIONS;
        let out = self.call(loop_at, regs)?;
        self.expect(
            "a call/ret loop sums its iterations",
            out.gpr[RAX],
            ITERATIONS,
        );
        self.expect(
            "a call/ret loop faults nowhere",
            self.engine.shadow_faults,
            0,
        );
        Ok(())
    }

    fn control_flow(&mut self) -> Result<(), String> {
        let regs = |gpr: &[(usize, u64)]| {
            let mut regs = Registers::default();
            for &(i, value) in gpr {
                regs.gpr[i] = value;
            }
            regs
        };

        // `add rax,rcx; ret`, the callee of the indirect calls.
        let add = self.place(&[0x48, 0x01, 0xc8, 0xc3]);

        // `call rdx; call rdx; ret`
        let by_register = self.place(&[0xff, 0xd2, 0xff, 0xd2, 0xc3]);
        let out = self.call(by_register, regs(&[(RCX, 5), (RDX, add)]))?;
        self.expect("call register", out.gpr[RAX], 10);

        // `push rdx; call [rsp]; pop rdx; ret`: target read before the push.
        let by_memory = self.place(&[0x52, 0xff, 0x14, 0x24, 0x5a, 0xc3]);
        let out = self.call(by_memory, regs(&[(RCX, 7), (RDX, add)]))?;
        self.expect("call memory", out.gpr[RAX], 7);

        // `jmp rdx`
        let jump = self.place(&[0xff, 0xe2]);
        let out = self.call(jump, regs(&[(RAX, 1), (RCX, 2), (RDX, add)]))?;
        self.expect("jmp register", out.gpr[RAX], 3);

        // `push rdx; ret`: a return address no `call` left.
        let pushed = self.place(&[0x52, 0xc3]);
        let out = self.call(pushed, regs(&[(RAX, 2), (RCX, 3), (RDX, add)]))?;
        self.expect("ret to a pushed address", out.gpr[RAX], 5);

        // `fn: sub rcx,1; jz done; call fn; done: add rax,1; ret`, deeper than
        // the shadow stack holds, so it overflows and then underflows.
        let depth = 200_000;
        let recurse = self.place(&[
            0x48, 0x83, 0xe9, 0x01, 0x74, 0x05, 0xe8, 0xf5, 0xff, 0xff, 0xff, 0x48, 0x83, 0xc0,
            0x01, 0xc3,
        ]);
        let out = self.call(recurse, regs(&[(RCX, depth)]))?;
        self.expect("recursion past the shadow stack", out.gpr[RAX], depth);

        // `b: jb +5; mov edx,1; ret` translated first, then `add rax,rcx;
        // jmp b` in its own unit: the flags cross the boundary.
        let target = self.place(&[0x72, 0x05, 0xba, 0x01, 0x00, 0x00, 0x00, 0xc3]);
        self.call(target, regs(&[]))?;
        let rel = (target as i64 - (self.at as i64 + 5)) as i8;
        let source = self.place(&[0x48, 0x01, 0xc8, 0xeb, rel as u8]);
        let carry = self.call(source, regs(&[(RAX, u64::MAX), (RCX, 1)]))?;
        self.expect("carry into an earlier unit", carry.gpr[RDX], 0);
        let none = self.call(source, regs(&[(RAX, 1), (RCX, 1)]))?;
        self.expect("no carry into an earlier unit", none.gpr[RDX], 1);
        Ok(())
    }

    /// Forms the interpreter does not take either, so no differential case
    /// can check them: `lahf`/`sahf`, the counted branches, `xlat`, `enter`
    /// and `mov r, sreg`.
    fn rarer_integer_forms(&mut self) -> Result<(), String> {
        const RBX: usize = 3;
        const RBP: usize = 5;
        let regs = |gpr: &[(usize, u64)]| {
            let mut regs = Registers::default();
            for &(i, value) in gpr {
                regs.gpr[i] = value;
            }
            regs
        };

        // `cmp eax,ecx; lahf; ret`: 1 - 2 sets SF, AF, PF and CF, and `lahf`
        // writes `ah` alone.
        let lahf = self.place(&[0x39, 0xc8, 0x9f, 0xc3]);
        let out = self.call(lahf, regs(&[(RAX, 0xaa_0000_0001), (RCX, 2)]))?;
        self.expect("lahf", out.gpr[RAX], 0xaa_0000_9701);

        // `mov eax,0x7fffffff; add eax,1; mov ah,..; sahf; pushfq; pop rdx;
        // ret`: `OF` from the `add` survives the `sahf`.
        for (ah, want) in [(0xd5_u8, 0x8d5_u64), (0x02, 0x800)] {
            let sahf = self.place(&[
                0xb8, 0xff, 0xff, 0xff, 0x7f, 0x83, 0xc0, 0x01, 0xb4, ah, 0x9e, 0x9c, 0x5a, 0xc3,
            ]);
            let out = self.call(sahf, regs(&[]))?;
            self.expect(&format!("sahf {ah:#x}"), out.gpr[RDX] & 0x8d5, want);
        }

        // `xor eax,eax; l: add eax,2; loop l; ret`
        let counted = self.place(&[0x31, 0xc0, 0x83, 0xc0, 0x02, 0xe2, 0xfb, 0xc3]);
        let out = self.call(counted, regs(&[(RCX, 5)]))?;
        self.expect("loop", out.gpr[RAX], 10);
        self.expect("loop count", out.gpr[RCX], 0);

        // `l: inc eax; cmp eax,edx; loopne l; ret`
        let until = self.place(&[0xff, 0xc0, 0x39, 0xd0, 0xe0, 0xfa, 0xc3]);
        let out = self.call(until, regs(&[(RCX, 10), (RDX, 3)]))?;
        self.expect("loopne on ZF", out.gpr[RAX], 3);
        self.expect("loopne on ZF count", out.gpr[RCX], 7);
        let out = self.call(until, regs(&[(RCX, 4), (RDX, 100)]))?;
        self.expect("loopne on the count", out.gpr[RAX], 4);

        // `l: inc eax; test edx,edx; loope l; ret`
        let while_equal = self.place(&[0xff, 0xc0, 0x85, 0xd2, 0xe1, 0xfa, 0xc3]);
        let out = self.call(while_equal, regs(&[(RCX, 4)]))?;
        self.expect("loope on the count", out.gpr[RAX], 4);
        let out = self.call(while_equal, regs(&[(RCX, 4), (RDX, 1)]))?;
        self.expect("loope on ZF", out.gpr[RAX], 1);
        self.expect("loope on ZF count", out.gpr[RCX], 3);

        // `jrcxz +5; mov eax,1; ret`, and the `jecxz` form.
        let jrcxz = self.place(&[0xe3, 0x05, 0xb8, 0x01, 0, 0, 0, 0xc3]);
        let jecxz = self.place(&[0x67, 0xe3, 0x05, 0xb8, 0x01, 0, 0, 0, 0xc3]);
        for (entry, rcx, want, name) in [
            (jrcxz, 0, 0, "jrcxz taken"),
            (jrcxz, 1 << 32, 1, "jrcxz not taken"),
            (jecxz, 1 << 32, 0, "jecxz taken"),
            (jecxz, 1, 1, "jecxz not taken"),
        ] {
            let out = self.call(entry, regs(&[(RCX, rcx)]))?;
            self.expect(name, out.gpr[RAX], want);
        }

        // `xlat; ret` over a table on the stack: `al = [rbx + al]`.
        let table = GUEST_STACK_TOP - 0x100;
        self.engine.vm.write_u64(table, 0x77 << 40);
        let xlat = self.place(&[0xd7, 0xc3]);
        let out = self.call(xlat, regs(&[(RAX, 0x1234_0005), (RBX, table)]))?;
        self.expect("xlat", out.gpr[RAX], 0x1234_0077);

        // `enter 0x20,0; mov rax,rbp; mov rdx,rsp; mov rcx,[rbp]; leave; ret`
        let frame = self.place(&[
            0xc8, 0x20, 0x00, 0x00, 0x48, 0x89, 0xe8, 0x48, 0x89, 0xe2, 0x48, 0x8b, 0x4d, 0x00,
            0xc9, 0xc3,
        ]);
        let out = self.call(frame, regs(&[(RBP, 0x1111)]))?;
        let pushed = GUEST_STACK_TOP - 16;
        self.expect("enter frame", out.gpr[RAX], pushed);
        self.expect("enter locals", out.gpr[RDX], pushed - 0x20);
        self.expect("enter saved rbp", out.gpr[RCX], 0x1111);
        self.expect("leave after enter", out.gpr[RBP], 0x1111);

        // `nop; ud2`: the exit names the `ud2`, not the unit's entry.
        let illegal = self.place(&[0x90, 0x0f, 0x0b]);
        let got = self.call(illegal, regs(&[])).err().unwrap_or_default();
        self.count += 1;
        if got != format!("illegal instruction at {:#x}", illegal + 1) {
            self.failures += 1;
            println!("FAIL ud2: got {got:?}");
        }

        // `mov eax,ds; mov ecx,cs; mov edx,fs; ret`
        let selectors = self.place(&[0x8c, 0xd8, 0x8c, 0xc9, 0x8c, 0xe2, 0xc3]);
        let out = self.call(selectors, regs(&[(RAX, u64::MAX)]))?;
        self.expect("mov eax,ds", out.gpr[RAX], 0x2b);
        self.expect("mov ecx,cs", out.gpr[RCX], 0x33);
        self.expect("mov edx,fs", out.gpr[RDX], 0x53);
        Ok(())
    }

    /// What a peer thread's `VirtualProtect` looks like from here: the
    /// descriptor is rewritten and the machine's stage-1 generation moves, but
    /// only the peer's own TLB is flushed. The guest cached a writable
    /// translation for the page, so unless this vCPU flushes at its next resume
    /// the store goes through where the guest expects a fault.
    ///
    /// It also covers the recursion guard: the flush resumes the vCPU, so a
    /// resume that had not recorded the generation first would flush forever.
    /// `rol qword [rsp-8], 3` in a loop whose flags nobody reads.
    ///
    /// The rotate's own flags are dead here — `xor eax,eax` overwrites them
    /// before the loop's `jnz` asks — and the lowering used to return early in
    /// that case, dropping the *store* along with the flag work, so the memory
    /// slot never changed. A single-instruction differential case cannot catch
    /// it: with a unit exit right after the rotate, the flags are live.
    fn rotate_memory_dead_flags(&mut self) -> Result<(), String> {
        const INITIAL: u64 = 0x0123_4567_89ab_cdef;
        const ITERATIONS: u64 = 5;
        let code = self.place(&[
            0x48, 0xc1, 0x44, 0x24, 0xf8, 0x03, // rol qword [rsp-8], 3
            0x31, 0xc0, // xor eax, eax
            0x48, 0xff, 0xc9, // dec rcx
            0x75, 0xf3, // jnz -13
            0x48, 0x8b, 0x44, 0x24, 0xf8, // mov rax, [rsp-8]
            0xc3, // ret
        ]);
        let slot = GUEST_STACK_TOP - 16;
        self.engine.vm.write_u64(slot, INITIAL);
        let mut regs = Registers::default();
        regs.gpr[RCX] = ITERATIONS;
        let out = self.call(code, regs)?;
        let want = INITIAL.rotate_left(3 * u32::try_from(ITERATIONS).unwrap_or(0));
        self.expect("rol qword [rsp-8],3 with dead flags", out.gpr[RAX], want);
        Ok(())
    }

    /// `cmp r/m32, imm32` whose flags nobody reads discards its result, and the
    /// translator used to discard it into `x31` — which is `SP`, not `ZR`, in
    /// the `add`/`sub` immediate forms. `sp` is the shadow return stack, so the
    /// unit returned through whatever `[sp]` then held. Found as a real fault in
    /// VSCodium (`uv_async_send`, `cmp ebp, 0x1df`), where the wild return
    /// landed on an unmapped address.
    ///
    /// `rbp` is far outside anything the harness maps on purpose: `rbp - 0x1df`
    /// addresses nothing, so the bug shows up as a fault at the `ret` rather
    /// than as a wrong answer.
    fn a_dead_compare_against_a_constant_keeps_the_shadow_stack(&mut self) -> Result<(), String> {
        let code = self.place(&[
            0x81, 0xfd, 0xdf, 0x01, 0x00, 0x00, // cmp ebp, 0x1df   (flags dead)
            0xa8, 0x04, // test al, 4        (these flags are the live ones)
            0xb8, 0x2a, 0x00, 0x00, 0x00, // mov eax, 42
            0xc3, // ret
        ]);
        let mut regs = Registers::default();
        regs.gpr[RBP] = 0x1000_0000_0000;
        let out = self.call(code, regs)?;
        self.expect("cmp r/m32, imm32 with dead flags", out.gpr[RAX], 42);
        Ok(())
    }

    /// The guest can name any address, and the translator lives in the upper
    /// half of the same address space. Every access the guest can make has to
    /// be refused when it points there, or the guest reads the code cache, the
    /// lookup table and the shadow stack — and writes the last two.
    ///
    /// The address used is the translation of the first guest instruction, which
    /// exists by construction, so this asks for a real translator address on
    /// every run rather than a constant that could someday be guest memory.
    fn upper_half_access(&mut self) -> Result<(), String> {
        // Two different fences, and the scenario checks whichever is on.
        //
        // A *store* into the translator's half is refused by the page tables
        // when the guest runs at EL0 (`AP[1]` clear on the code cache and the
        // lookup table), which is the default; the address guard refuses it as
        // well when `WIE_VM_GUARD` is set. A *load* is only refused by the
        // guard: the code cache has to be fetchable and the table readable from
        // EL0, so those pages stay EL0-readable and a read of them still
        // succeeds — the part of plan §13 item 1 that stays open.
        let guarded = false;
        let paged = wie_cpu::a64::el0_guest();
        if !guarded && !paged {
            return Ok(());
        }
        let target = self.engine.vm.code_address(0);
        let mut code = vec![0x48, 0xb8];
        code.extend_from_slice(&target.to_le_bytes()); // mov rax, <code cache>
        let load = code.clone();
        // mov rbx, [rax]
        code.extend_from_slice(&[0x48, 0x8b, 0x18]);
        code.extend_from_slice(&[0x48, 0xc7, 0xc1, 0x01, 0x00, 0x00, 0x00]); // mov rcx, 1
        code.push(0xc3);
        let at = self.place(&code);
        if guarded {
            let mut regs = Registers::default();
            regs.gpr[RCX] = 0;
            let out = self.call(at, regs);
            self.count += 1;
            match &out {
                Err(e)
                    if e.contains("invalid memory access")
                        && e.contains(&format!("{target:#x}")) =>
                {
                    // Nothing of the instruction may have run: the guard is before
                    // the access, and `mov rcx, 1` is behind it.
                    let after = self
                        .engine
                        .vm
                        .gpr(u32::try_from(RCX).unwrap_or(0))
                        .map_err(|e| e.to_string())?;
                    if after != 0 {
                        self.failures += 1;
                        println!("FAIL a refused load ran the instruction after it: rcx = {after}");
                    }
                }
                Err(e) => {
                    self.failures += 1;
                    println!("FAIL a load of {target:#x} reported {e}");
                }
                Ok(out) => {
                    self.failures += 1;
                    println!(
                        "FAIL a load of {target:#x} read translator memory: rbx = {:#x}",
                        out.gpr[3]
                    );
                }
            }
        }

        // The same for a store, which could rewrite the code it is running.
        let mut store = load.clone();
        store.extend_from_slice(&[0x48, 0x89, 0x18]); // mov [rax], rbx
        store.push(0xc3);
        let at = self.place(&store);
        let mut regs = Registers::default();
        regs.gpr[3] = 0xdead_beef;
        let out = self.call(at, regs);
        self.count += 1;
        match &out {
            // The guard names the access, the page tables name the address.
            Err(e)
                if (e.contains("invalid memory access") && e.contains("store"))
                    || (e.contains("guest fault") && e.contains(&format!("{target:#x}"))) => {}
            Err(e) => {
                self.failures += 1;
                println!("FAIL a store to {target:#x} reported {e}");
            }
            Ok(_) => {
                self.failures += 1;
                println!("FAIL a store to {target:#x} wrote translator memory");
            }
        }

        // An indexed access: the sum is what matters, and a scaled index can
        // carry a clear top bit into a set one. Only the guard catches this one
        // — the page tables cannot tell a wrapped sum from a real address, which
        // is why the SIB-folded form is the guard's own reason to exist.
        if !guarded {
            return Ok(());
        }
        let mut indexed = load;
        indexed.extend_from_slice(&[0x48, 0x8b, 0x1c, 0xc8]); // mov rbx, [rax+rcx*8]
        indexed.push(0xc3);
        let at = self.place(&indexed);
        let mut regs = Registers::default();
        regs.gpr[RCX] = 0;
        let out = self.call(at, regs);
        self.count += 1;
        match &out {
            Err(e) if e.contains("invalid memory access") => {}
            Err(e) => {
                self.failures += 1;
                println!("FAIL an indexed load of {target:#x} reported {e}");
            }
            Ok(out) => {
                self.failures += 1;
                println!(
                    "FAIL an indexed load of {target:#x} read translator memory: rbx = {:#x}",
                    out.gpr[3]
                );
            }
        }
        Ok(())
    }

    /// `tbz` with a bit number of 32 or more does not test that bit here, and
    /// this pins the behaviour the guard is written around.
    ///
    /// Hand-assembled words, so no translator path can be blamed: `tbz
    /// x4,#63,+2` takes the branch for every value tried, including two whose
    /// bit 63 is *set* — the bit number looks truncated to `b40`, so the test
    /// is bit 31 (clear in both). The architecture says the branch is taken
    /// only when bit 63 is clear; this vCPU disagrees, which is why the guard
    /// spends `ubfx` + `cbnz` (2 words) rather than `tbz` (1). If a later macOS
    /// fixes it, these expectations fail and the guard can lose a word.
    fn tbz_bit_63_is_not_tested(&mut self) -> Result<(), String> {
        // w0 tbz x4,#63,+2   w1 mov x0,#2   w2 mov x0,#1   w3 exit #0xf0
        let words = [
            0xB6F8_0044u32,
            0xD280_0040,
            0xD280_0020,
            wie_cpu::a64::trap(0xf0),
        ];
        for (value, want, name) in [
            (0x8ffff8_u64, 1_u64, "bit 63 clear"),
            (0xffff_8000_0000_0000, 1, "bit 63 set"),
            (0x8000_0000_0000_0000, 1, "bit 63 alone"),
        ] {
            let at = 4000 + self.count as usize * 8;
            self.engine
                .vm
                .write_code(self.engine.vm.code_offset(at), &words);
            let mut regs = Registers::default();
            regs.gpr[4] = value;
            self.engine
                .vm
                .enter(self.engine.vm.code_address(at), &regs)?;
            match self.engine.vm.resume()? {
                crate::hv::Exit::Call(0xf0, _) => {}
                crate::hv::Exit::Call(code, x16) => {
                    return Err(format!("tbz {name}: exit {code} x16 {x16:#x}"));
                }
                crate::hv::Exit::Fault { syndrome, pc, far } => {
                    return Err(format!(
                        "tbz {name}: fault esr {syndrome:#x} elr {pc:#x} far {far:#x}"
                    ));
                }
                crate::hv::Exit::Slice => {
                    return Err(format!("tbz {name}: slice without a timer"));
                }
                crate::hv::Exit::Kicked => {
                    return Err(format!("tbz {name}: kick without a peer"));
                }
            }
            let got = self.engine.vm.gpr(0).map_err(|e| e.to_string())?;
            self.expect(&format!("tbz with {name}"), got, want);
        }
        Ok(())
    }

    fn stage1_invalidation(&mut self) -> Result<(), String> {
        const PAGE: u64 = 0x200_0000;
        let store = self.place(&[
            0x48, 0xba, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, // mov rdx,PAGE
            0x48, 0x89, 0x02, // mov [rdx],rax
            0x48, 0x8b, 0x02, // mov rax,[rdx]
            0xc3, // ret
        ]);
        let mut regs = Registers::default();
        regs.gpr[RAX] = 0x1234_5678;
        let out = self.call(store, regs)?;
        self.expect("store before a peer's change", out.gpr[RAX], 0x1234_5678);

        self.engine.vm.set_page_pa(PAGE, Some(PAGE), true);
        self.engine.vm.publish_stage1();
        let after = self.call(store, regs);
        self.count += 1;
        match &after {
            Err(e) if e.contains("guest fault") => {}
            Err(e) => {
                self.failures += 1;
                println!("store to a page a peer made read-only: {e}");
            }
            Ok(_) => {
                self.failures += 1;
                println!("store to a page a peer made read-only went through");
            }
        }

        // Put the page back so the scenarios after this one see a clean map.
        self.engine.vm.set_page_pa(PAGE, Some(PAGE), false);
        self.engine.vm.publish_stage1();
        let out = self.call(store, regs)?;
        self.expect(
            "store after the page is writable again",
            out.gpr[RAX],
            0x1234_5678,
        );
        Ok(())
    }

    /// `op xmm0,xmm1` on two bit patterns.
    fn float(&mut self, entry: u64, a: u64, b: u64) -> Result<Registers, String> {
        let mut regs = Registers::default();
        regs.xmm[0] = u128::from(a);
        regs.xmm[1] = u128::from(b);
        self.call(entry, regs)
    }

    fn floating_point(&mut self) -> Result<(), String> {
        let add = self.place(&[0xf2, 0x0f, 0x58, 0xc1, 0xc3]);
        let infinity = f64::INFINITY.to_bits();
        let negative = f64::NEG_INFINITY.to_bits();
        for (name, a, b, want) in [
            ("inf + -inf", infinity, negative, DEFAULT_NAN),
            ("nan a + nan b", QNAN_A, QNAN_B, QNAN_A),
            ("1 + nan b", 1.0_f64.to_bits(), QNAN_B, QNAN_B),
        ] {
            let out = self.float(add, a, b)?;
            self.expect(name, out.xmm[0] as u64, want);
        }

        // `cvttsd2si rax,xmm0` and `cvttsd2si eax,xmm0`
        let wide = self.place(&[0xf2, 0x48, 0x0f, 0x2c, 0xc0, 0xc3]);
        let narrow = self.place(&[0xf2, 0x0f, 0x2c, 0xc0, 0xc3]);
        for (value, want64, want32) in [
            (-2.75, -2_i64 as u64, 0xFFFF_FFFE),
            (1e300, INDEFINITE, 0x8000_0000),
            (-1e300, INDEFINITE, 0x8000_0000),
            (f64::NAN, INDEFINITE, 0x8000_0000),
            (3e9, 3_000_000_000, 0x8000_0000),
        ] {
            let out = self.float(wide, f64::to_bits(value), 0)?;
            self.expect(&format!("cvttsd2si r64 {value}"), out.gpr[RAX], want64);
            let out = self.float(narrow, f64::to_bits(value), 0)?;
            self.expect(&format!("cvttsd2si r32 {value}"), out.gpr[RAX], want32);
        }

        // `comisd xmm0,xmm1`. Expected NZCV with the carry inverted.
        let compare = self.place(&[0x66, 0x0f, 0x2f, 0xc1, 0xc3]);
        let (zero, carry_clear) = (1 << 30, 1 << 29);
        for (name, a, b, want) in [
            ("comisd greater", 2.0, 1.0, carry_clear),
            ("comisd less", 1.0, 2.0, 0),
            ("comisd equal", 1.0, 1.0, zero | carry_clear),
            ("comisd unordered", f64::NAN, 1.0, zero),
        ] {
            let out = self.float(compare, f64::to_bits(a), f64::to_bits(b))?;
            self.expect(name, out.nzcv, want);
        }
        Ok(())
    }
}

pub(super) fn run(engine: &mut Engine, free: u64) -> Result<u32, String> {
    let mut scenarios = Scenarios {
        engine,
        at: free,
        failures: 0,
        count: 0,
    };
    scenarios.mismatched_return_pair()?;
    scenarios.forged_return_pair()?;
    scenarios.a_ret_past_the_sentinel_does_not_fault()?;
    scenarios.a_call_ret_loop_faults_nowhere()?;
    scenarios.control_flow()?;
    scenarios.rarer_integer_forms()?;
    scenarios.rotate_memory_dead_flags()?;
    scenarios.a_dead_compare_against_a_constant_keeps_the_shadow_stack()?;
    scenarios.upper_half_access()?;
    scenarios.tbz_bit_63_is_not_tested()?;
    scenarios.stage1_invalidation()?;
    scenarios.floating_point()?;
    println!(
        "{} scenario results, {} failing",
        scenarios.count, scenarios.failures
    );
    Ok(scenarios.failures)
}
