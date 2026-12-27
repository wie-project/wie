//! The VEX instructions with no legacy twin: FMA3, 128-bit lane insert and
//! extract, broadcasts, and `vpmovmskb` on a `ymm`.
//!
//! A fused multiply-add is one rounding, which NEON has directly. `FPCR.AH`
//! (set by the VM) keeps negation from touching a NaN, which x86 requires.

use iced_x86::{Instruction, Mnemonic, OpKind};

use super::asm;
use super::flags::LiveFlags;
use super::int::address;
use super::translate::{ADDR, Emitter, IMM, TranslateError, unsupported};
use super::vex::{HI_DST, HI_SRC, WORK};

/// Scratch vector register a memory operand is loaded into.
const MEMORY: u32 = 16;
/// The addend of an alternating multiply-add, negated.
const NEGATED: u32 = 17;

#[derive(Clone, Copy)]
enum Lanes {
    ScalarSingle,
    ScalarDouble,
    Singles,
    Doubles,
}

/// What is added to the product.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Addend {
    Added,
    Subtracted,
    /// `fmaddsub`: subtracted in the even lanes, added in the odd ones.
    EvenSubtracted,
    /// `fmsubadd`: the other way round.
    OddSubtracted,
}

/// Which two of the three operands are multiplied, as `(n, m, addend)` indices.
#[derive(Clone, Copy)]
struct Fma {
    order: [u32; 3],
    negate_product: bool,
    addend: Addend,
    lanes: Lanes,
}

fn fma_of(mnemonic: Mnemonic) -> Option<Fma> {
    let name = format!("{mnemonic:?}");
    let rest = name.strip_prefix("Vf")?;
    let (negate_product, rest) = match rest.strip_prefix('n') {
        Some(rest) => (true, rest),
        None => (false, rest),
    };
    let rest = rest.strip_prefix('m')?;
    let (addend, rest) = [
        ("addsub", Addend::EvenSubtracted),
        ("subadd", Addend::OddSubtracted),
        ("add", Addend::Added),
        ("sub", Addend::Subtracted),
    ]
    .into_iter()
    .find_map(|(name, addend)| Some((addend, rest.strip_prefix(name)?)))?;
    let order = match rest.get(..3)? {
        "132" => [0, 2, 1],
        "213" => [1, 0, 2],
        "231" => [1, 2, 0],
        _ => return None,
    };
    let lanes = match rest.get(3..)? {
        "ss" => Lanes::ScalarSingle,
        "sd" => Lanes::ScalarDouble,
        "ps" => Lanes::Singles,
        "pd" => Lanes::Doubles,
        _ => return None,
    };
    Some(Fma {
        order,
        negate_product,
        addend,
        lanes,
    })
}

fn four(base: u32, rd: u32, rn: u32, rm: u32, ra: u32) -> u32 {
    base | (rm << 16) | (ra << 10) | (rn << 5) | rd
}

fn register(instr: &Instruction, operand: u32) -> Result<u32, TranslateError> {
    let reg = instr.op_register(operand);
    match reg.number() {
        n @ 0..16 if reg.is_xmm() || reg.is_ymm() => Ok(n as u32),
        _ => Err(unsupported(instr)),
    }
}

/// A 32-byte source with an `xmm` destination: nothing about the registers says
/// so for a memory operand.
fn narrows_ymm(instr: &Instruction) -> bool {
    if instr.op1_kind() == OpKind::Memory {
        instr.memory_size().size() == 32
    } else {
        instr.op1_register().is_ymm()
    }
}

impl Emitter {
    /// Four doubles to four singles or integers: the legacy conversion of each
    /// half, side by side in the destination.
    fn narrow_doubles(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        use iced_x86::{Code, Register};
        let dest = register(instr, 0)?;
        let mut twin = *instr;
        twin.set_code(match instr.mnemonic() {
            Mnemonic::Vcvtpd2ps => Code::Cvtpd2ps_xmm_xmmm128,
            Mnemonic::Vcvtpd2dq => Code::Cvtpd2dq_xmm_xmmm128,
            _ => Code::Cvttpd2dq_xmm_xmmm128,
        });
        // `xmm0` and `xmm1` are the placeholders `on_registers` renames.
        twin.set_op0_register(Register::XMM0);
        twin.set_op1_kind(OpKind::Register);
        twin.set_op1_register(Register::XMM1);
        // Both halves are read before anything is written. The legacy lowering
        // owns `v16`..`v18`, so neither waits there.
        let (low, high) = if instr.op1_kind() == OpKind::Memory {
            self.vector_access(instr, 16, true, WORK)?;
            let mut upper = *instr;
            super::vex::next_sixteen(&mut upper);
            self.vector_access(&upper, 16, true, HI_SRC)?;
            (WORK, HI_SRC)
        } else {
            let source = register(instr, 1)?;
            self.ymm_page();
            self.ymm_slot(true, HI_SRC, source);
            (source, HI_SRC)
        };
        self.on_registers(&twin, [HI_DST, high], flags_live)?;
        self.on_registers(&twin, [WORK, low], flags_live)?;
        self.op(asm::ins_element(3, WORK, 1, HI_DST, 0));
        self.op(asm::vector_mov(dest, WORK));
        self.zero_ymm_hi(dest);
        Ok(())
    }

    /// `Err` when the instruction is not one of these.
    pub(super) fn avx_only(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        use Mnemonic as M;
        if let Some(fma) = fma_of(instr.mnemonic()) {
            return self.fma(instr, fma, flags_live);
        }
        let mark = self.mark();
        if self.avx2(instr).is_ok() {
            return Ok(());
        }
        self.rewind(mark);
        if self.avx_ext(instr, flags_live).is_ok() {
            return Ok(());
        }
        self.rewind(mark);
        match instr.mnemonic() {
            M::Vcvtpd2ps | M::Vcvtpd2dq | M::Vcvttpd2dq if narrows_ymm(instr) => {
                self.narrow_doubles(instr, flags_live)
            }
            M::Vinsertf128 | M::Vinserti128 => self.insert_lane(instr),
            M::Vextractf128 | M::Vextracti128 => self.extract_lane(instr),
            M::Vbroadcastss | M::Vpbroadcastd => self.broadcast(instr, 2),
            M::Vbroadcastsd | M::Vpbroadcastq => self.broadcast(instr, 3),
            M::Vpbroadcastb => self.broadcast(instr, 0),
            M::Vpbroadcastw => self.broadcast(instr, 1),
            M::Vbroadcastf128 | M::Vbroadcasti128 => self.broadcast(instr, 4),
            M::Vpmovmskb if instr.op1_register().is_ymm() => self.byte_mask(instr, flags_live),
            _ => Err(unsupported(instr)),
        }
    }

    fn fma(
        &mut self,
        instr: &Instruction,
        fma: Fma,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        let dest = register(instr, 0)?;
        let first = register(instr, 1)?;
        let wide = instr.op0_register().is_ymm();
        let memory = instr.op2_kind() == OpKind::Memory;
        let third = if memory { MEMORY } else { register(instr, 2)? };
        if wide && memory {
            self.probe_high_half(instr, flags_live)?;
        }
        for high in [false, true] {
            if high && !wide {
                break;
            }
            // The memory operand first: it is the only thing that can fault.
            if memory {
                let bytes = match fma.lanes {
                    Lanes::ScalarSingle => 4,
                    Lanes::ScalarDouble => 8,
                    Lanes::Singles | Lanes::Doubles => 16,
                };
                let mut access = *instr;
                if high {
                    super::vex::next_sixteen(&mut access);
                }
                self.vector_access(&access, bytes, true, MEMORY)?;
            }
            let mut sources = [dest, first, third];
            if high {
                self.ymm_page();
                self.ymm_slot(true, HI_DST, dest);
                self.ymm_slot(true, HI_SRC, first);
                sources[0] = HI_DST;
                sources[1] = HI_SRC;
                if !memory {
                    // The memory scratch is free to hold the third register.
                    self.ymm_slot(true, MEMORY, third);
                    sources[2] = MEMORY;
                }
            }
            let [n, m, a] = fma.order.map(|i| sources[i as usize]);
            self.fused(fma, n, m, a);
            let old = sources[0];
            match fma.lanes {
                // A scalar form keeps the rest of the destination.
                Lanes::ScalarSingle => {
                    self.op(asm::ins_element(2, old, 0, WORK, 0));
                }
                Lanes::ScalarDouble => {
                    self.op(asm::ins_element(3, old, 0, WORK, 0));
                }
                Lanes::Singles | Lanes::Doubles => self.op(asm::vector_mov(old, WORK)),
            }
            if high {
                self.ymm_page();
                self.ymm_slot(false, HI_DST, dest);
            }
        }
        if !wide {
            self.zero_ymm_hi(dest);
        }
        Ok(())
    }

    /// `WORK` = `±(n * m) ± a`.
    fn fused(&mut self, fma: Fma, n: u32, m: u32, a: u32) {
        match fma.lanes {
            Lanes::ScalarSingle | Lanes::ScalarDouble => {
                // `fmadd` a+nm, `fmsub` a-nm, `fnmadd` -a-nm, `fnmsub` -a+nm.
                let base = match (fma.negate_product, fma.addend == Addend::Subtracted) {
                    (false, false) => 0x1F00_0000,
                    (true, false) => 0x1F00_8000,
                    (true, true) => 0x1F20_0000,
                    (false, true) => 0x1F20_8000,
                };
                let double = u32::from(matches!(fma.lanes, Lanes::ScalarDouble)) << 22;
                self.op(four(base | double, WORK, n, m, a));
            }
            Lanes::Singles | Lanes::Doubles => {
                let double = u32::from(matches!(fma.lanes, Lanes::Doubles)) << 22;
                let negate = 0x6EA0_F800 | double | (a << 5);
                match fma.addend {
                    Addend::Subtracted => self.op(negate | WORK),
                    Addend::Added => self.op(asm::vector_mov(WORK, a)),
                    Addend::EvenSubtracted | Addend::OddSubtracted => {
                        self.op(asm::vector_mov(WORK, a));
                        self.op(negate | NEGATED);
                        let size = 2 + (double >> 22);
                        let first = u32::from(fma.addend == Addend::OddSubtracted);
                        for lane in (first..16 >> size).step_by(2) {
                            self.op(asm::ins_element(size, WORK, lane, NEGATED, lane));
                        }
                    }
                }
                // `fmla` adds the product, `fmls` subtracts it.
                let base = if fma.negate_product {
                    0x4EA0_CC00
                } else {
                    0x4E20_CC00
                };
                self.op(base | double | (m << 16) | (n << 5) | WORK);
            }
        }
    }

    fn insert_lane(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let dest = register(instr, 0)?;
        let first = register(instr, 1)?;
        let new = if instr.op2_kind() == OpKind::Memory {
            self.vector_access(instr, 16, true, MEMORY)?;
            MEMORY
        } else {
            register(instr, 2)?
        };
        self.ymm_page();
        if instr.immediate8() & 1 != 0 {
            self.ymm_slot(false, new, dest);
            self.op(asm::vector_mov(dest, first));
        } else {
            self.ymm_slot(true, HI_DST, first);
            self.ymm_slot(false, HI_DST, dest);
            self.op(asm::vector_mov(dest, new));
        }
        Ok(())
    }

    fn extract_lane(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let from = register(instr, 1)?;
        let source = if instr.immediate8() & 1 != 0 {
            self.ymm_page();
            self.ymm_slot(true, HI_DST, from);
            HI_DST
        } else {
            from
        };
        if instr.op0_kind() == OpKind::Memory {
            return self.vector_access(instr, 16, false, source);
        }
        let dest = register(instr, 0)?;
        self.op(asm::vector_mov(dest, source));
        self.zero_ymm_hi(dest);
        Ok(())
    }

    /// Copy the lowest element of `1 << size` bytes into every lane.
    fn broadcast(&mut self, instr: &Instruction, size: u32) -> Result<(), TranslateError> {
        let dest = register(instr, 0)?;
        let source = if instr.op1_kind() == OpKind::Memory {
            if size < 2 {
                // `ldr b`/`ldr h`, which `vector_access` does not emit.
                let at = address(instr)?;
                self.lea(&at, ADDR);
                self.guard(None, 1 << size, true);
                let load = if size == 0 { 0x3D40_0000 } else { 0x7D40_0000 };
                self.op(load | (ADDR << 5) | MEMORY);
            } else {
                self.vector_access(instr, 1 << size, true, MEMORY)?;
            }
            MEMORY
        } else {
            register(instr, 1)?
        };
        if size == 4 {
            self.op(asm::vector_mov(dest, source));
        } else {
            // `dup vd.T, vn.T[0]`.
            self.op(0x4E00_0400 | ((1 << size) << 16) | (source << 5) | dest);
        }
        if instr.op0_register().is_ymm() {
            self.ymm_page();
            self.ymm_slot(false, dest, dest);
        } else {
            self.zero_ymm_hi(dest);
        }
        Ok(())
    }

    /// `vpmovmskb r32, ymm`: the legacy mask of each half.
    fn byte_mask(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        let source = register(instr, 1)?;
        let rd = instr.op0_register().full_register().number() as u32;
        let mut twin = *instr;
        twin.set_code(iced_x86::Code::Pmovmskb_r32_xmm);
        twin.set_op1_register(iced_x86::Register::XMM1);
        self.ymm_page();
        self.ymm_slot(true, HI_SRC, source);
        self.on_registers(&twin, [0, HI_SRC], flags_live)?;
        // Keep the high mask in a vector register across the low half.
        self.op(0x1E27_0000 | (rd << 5) | HI_DST);
        self.on_registers(&twin, [0, source], flags_live)?;
        self.op(0x1E26_0000 | (HI_DST << 5) | IMM);
        // `orr wd, wd, w19, lsl #16`.
        self.op(0x2A00_0000 | (IMM << 16) | (16 << 10) | (rd << 5) | rd);
        Ok(())
    }
}
