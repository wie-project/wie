//! Written-out expectations: control flow between units, the shadow return
//! stack's limits, and floating-point corners where x86 differs from AArch64.

use crate::engine::{EXIT_ADDRESS, Engine};
use crate::hv::{GUEST_STACK_TOP, Registers};

const RAX: usize = 0;
const RCX: usize = 1;
const RDX: usize = 2;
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

    /// The shadow stack is in memory the guest can write, so a self-consistent
    /// pair is not a trustworthy jump target. This fills the whole shadow stack
    /// with forged pairs whose guest address matches the real return address and
    /// whose host address points nowhere: with the guard in `ret`, the address
    /// is resolved properly; without it, the guest jumps to `0xdead_beef...`.
    fn forged_return_pair(&mut self) -> Result<(), String> {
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

    /// What a peer thread's `VirtualProtect` looks like from here: the
    /// descriptor is rewritten and the machine's stage-1 generation moves, but
    /// only the peer's own TLB is flushed. The guest cached a writable
    /// translation for the page, so unless this vCPU flushes at its next resume
    /// the store goes through where the guest expects a fault.
    ///
    /// It also covers the recursion guard: the flush resumes the vCPU, so a
    /// resume that had not recorded the generation first would flush forever.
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
        self.expect("store after the page is writable again", out.gpr[RAX], 0x1234_5678);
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
    scenarios.forged_return_pair()?;
    scenarios.control_flow()?;
    scenarios.stage1_invalidation()?;
    scenarios.floating_point()?;
    println!(
        "{} scenario results, {} failing",
        scenarios.count, scenarios.failures
    );
    Ok(scenarios.failures)
}
