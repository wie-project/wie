//! VEX-encoded SSE/AVX forms.
//!
//! A VEX instruction is the legacy SSE instruction with a third register
//! operand (`vpaddd x1, x2, x3` is `x1 = x2 + x3`, where `paddd x1, x3` is
//! `x1 += x3`), a rule that every write to an `xmm` clears bits 128..255 of its
//! `ymm`, and a 256-bit width. The lowerings in `sse.rs`, `vector.rs` and
//! `sse_ext.rs` already do the arithmetic, so this module turns the VEX form
//! into its legacy twin and runs those:
//!
//! 1. [`legacy_form`] finds the twin by name (`VEX_Vpaddd_xmm_xmm_xmmm128` is
//!    `Paddd_xmm_xmmm128`) and says whether a source operand was dropped.
//! 2. The twin's registers are placeholders (`xmm0` the destination, `xmm1` the
//!    source) that [`XmmAlias`] points at the NEON registers that really hold
//!    the operands, which is what makes `vpsubd x1, x2, x1` work without a
//!    destination that is also the source.
//! 3. A 128-bit write then clears the destination's upper half.
//! 4. A 256-bit form runs twice. The low pass is the 128-bit one on `v0..v15`.
//!    The high pass loads the upper halves from the vCPU's page into `v18` and
//!    `v19`, runs the same twin on them and stores `v18` back. That is only
//!    right for ops that act on each 128-bit lane alone, so [`per_lane`] is an
//!    allow-list: an op outside it is left to the interpreter.
//!
//! The upper halves live in memory (`hv.rs`, `YMM_BASE`) because NEON has no
//! register to spare for sixteen of them.

use std::collections::HashMap;
use std::sync::OnceLock;

use iced_x86::{Code, EncodingKind, Instruction, Mnemonic, OpKind, Register};

use super::asm;
use super::flags::LiveFlags;
use super::translate::{ADDR, Emitter, TranslateError, XmmAlias, unsupported};

/// Scratch NEON registers for the upper-half pass: the destination (preloaded
/// with the first source) and the second source. The legacy lowerings own
/// `v16`..`v18`, and `v20`, `v21` and `v24`..`v31` hold FPU state.
pub(super) const HI_DST: u32 = 19;
pub(super) const HI_SRC: u32 = 22;
/// The scratch register a result is built in when writing the destination
/// early would be wrong: it is also the second source, or the instruction can
/// still fault.
pub(super) const WORK: u32 = 23;

/// The legacy (non-VEX) codes by name.
fn legacy_codes() -> &'static HashMap<String, Code> {
    static CODES: OnceLock<HashMap<String, Code>> = OnceLock::new();
    CODES.get_or_init(|| {
        Code::values()
            .filter(|code| code.encoding() == EncodingKind::Legacy)
            .map(|code| (format!("{code:?}"), code))
            .collect()
    })
}

/// The legacy code called `name`, such as `Paddb_xmm_xmmm128`.
pub(crate) fn legacy_code(name: &str) -> Option<Code> {
    legacy_codes().get(name).copied()
}

/// The legacy twin of a VEX instruction, and whether the VEX form has a source
/// operand the twin lacks.
pub(crate) fn legacy_form(instr: &Instruction) -> Option<(Code, bool)> {
    let name = format!("{:?}", instr.code());
    let rest = name.strip_prefix("VEX_V")?;
    // `ymm` forms take their twin from the same op on `xmm`: the high pass
    // runs it on 128 bits too.
    let rest = rest
        .replace("ymmm256", "xmmm128")
        .replace("ymm", "xmm")
        .replace("m256", "m128");
    let mut chars = rest.chars();
    let head = chars.next()?.to_ascii_uppercase();
    let rest = format!("{head}{}", chars.as_str());
    let tokens: Vec<&str> = rest.split('_').collect();
    let table = legacy_codes();
    // VEX splits some register-or-memory operands into two encodings where the
    // legacy table has one: `movss xmm, m32` is `Movss_xmm_xmmm32` there.
    let twin = |name: &str| {
        table.get(name).copied().or_else(|| {
            // And `movddup xmm` reads half of what each `ymm` lane does.
            let merged = name
                .replace("_m32", "_xmmm32")
                .replace("_m64", "_xmmm64")
                .replace("Movddup_xmm_xmmm128", "Movddup_xmm_xmmm64");
            table.get(&merged).copied()
        })
    };
    if let [mnemonic @ ("Movss" | "Movsd"), "xmm", "xmm", "xmm"] = tokens.as_slice() {
        let bits = if *mnemonic == "Movss" { 32 } else { 64 };
        return twin(&format!("{mnemonic}_xmm_xmmm{bits}")).map(|code| (code, true));
    }
    // Three-operand form: the second token after the mnemonic is the source
    // that the legacy form folds into the destination.
    if tokens.len() >= 4 && tokens.get(2) == Some(&"xmm") {
        let mut dropped = tokens.clone();
        dropped.remove(2);
        if let Some(code) = twin(&dropped.join("_")) {
            return Some((code, true));
        }
    }
    twin(&rest).map(|code| (code, false))
}

/// Ops that act on each 128-bit lane alone, so the two halves of a 256-bit
/// form are two independent 128-bit ops. Anything that crosses lanes, reads a
/// narrower source (`vpmovzx`, `vcvtps2pd`) or reduces to a scalar
/// (`vpmovmskb`) is not here, and an immediate that differs per lane
/// (`vblendps`) is not either.
fn per_lane(mnemonic: Mnemonic) -> bool {
    use Mnemonic as M;
    matches!(
        mnemonic,
        M::Vmovaps
            | M::Vmovups
            | M::Vmovapd
            | M::Vmovupd
            | M::Vmovdqa
            | M::Vmovdqu
            | M::Vlddqu
            // `movsldup`/`movshdup` duplicate within a lane, so the two halves
            // are two independent 128-bit duplicates.
            | M::Vmovsldup
            | M::Vmovshdup
            | M::Vmovntps
            | M::Vmovntpd
            | M::Vmovntdq
            | M::Vandps
            | M::Vandpd
            | M::Vandnps
            | M::Vandnpd
            | M::Vorps
            | M::Vorpd
            | M::Vxorps
            | M::Vxorpd
            | M::Vpand
            | M::Vpandn
            | M::Vpor
            | M::Vpxor
            | M::Vaddps
            | M::Vaddpd
            | M::Vsubps
            | M::Vsubpd
            | M::Vmulps
            | M::Vmulpd
            | M::Vdivps
            | M::Vdivpd
            | M::Vminps
            | M::Vminpd
            | M::Vmaxps
            | M::Vmaxpd
            | M::Vsqrtps
            | M::Vsqrtpd
            | M::Vunpcklps
            | M::Vunpcklpd
            | M::Vunpckhps
            | M::Vunpckhpd
            | M::Vshufps
            | M::Vshufpd
            | M::Vcvtdq2ps
            | M::Vcvtps2dq
            | M::Vcvttps2dq
            | M::Vcmpps
            | M::Vcmppd
            | M::Vroundps
            | M::Vroundpd
            | M::Vpaddb
            | M::Vpaddw
            | M::Vpaddd
            | M::Vpaddq
            | M::Vpsubb
            | M::Vpsubw
            | M::Vpsubd
            | M::Vpsubq
            | M::Vpaddsb
            | M::Vpaddsw
            | M::Vpaddusb
            | M::Vpaddusw
            | M::Vpsubsb
            | M::Vpsubsw
            | M::Vpsubusb
            | M::Vpsubusw
            | M::Vpcmpeqb
            | M::Vpcmpeqw
            | M::Vpcmpeqd
            | M::Vpcmpeqq
            | M::Vpcmpgtb
            | M::Vpcmpgtw
            | M::Vpcmpgtd
            | M::Vpcmpgtq
            | M::Vpminub
            | M::Vpminuw
            | M::Vpminud
            | M::Vpminsb
            | M::Vpminsw
            | M::Vpminsd
            | M::Vpmaxub
            | M::Vpmaxuw
            | M::Vpmaxud
            | M::Vpmaxsb
            | M::Vpmaxsw
            | M::Vpmaxsd
            | M::Vpmullw
            | M::Vpmulld
            | M::Vpclmulqdq
            | M::Vpmulhw
            | M::Vpmulhuw
            | M::Vpmuludq
            | M::Vpmuldq
            | M::Vpmaddwd
            | M::Vpavgb
            | M::Vpavgw
            | M::Vpabsb
            | M::Vpabsw
            | M::Vpabsd
            | M::Vpsadbw
            | M::Vpsllw
            | M::Vpslld
            | M::Vpsllq
            | M::Vpsrlw
            | M::Vpsrld
            | M::Vpsrlq
            | M::Vpsraw
            | M::Vpsrad
            | M::Vpslldq
            | M::Vpsrldq
            | M::Vpshufd
            | M::Vpshufhw
            | M::Vpshuflw
            | M::Vpshufb
            | M::Vpalignr
            // `pblendw`'s eight immediate bits are the eight words of *each*
            // lane, so the same immediate runs in both passes.
            | M::Vpblendw
            | M::Vpunpcklbw
            | M::Vpunpcklwd
            | M::Vpunpckldq
            | M::Vpunpcklqdq
            | M::Vpunpckhbw
            | M::Vpunpckhwd
            | M::Vpunpckhdq
            | M::Vpunpckhqdq
            | M::Vpackssdw
            | M::Vpacksswb
            | M::Vpackusdw
            | M::Vpackuswb
            | M::Vaddsubps
            | M::Vaddsubpd
            | M::Vhaddps
            | M::Vhaddpd
            | M::Vhsubps
            | M::Vhsubpd
            | M::Vphaddw
            | M::Vphaddd
            | M::Vphaddsw
            | M::Vphsubw
            | M::Vphsubd
            | M::Vphsubsw
            | M::Vpsignb
            | M::Vpsignw
            | M::Vpsignd
            | M::Vpmaddubsw
            | M::Vpmulhrsw
            | M::Vaesenc
            | M::Vaesenclast
            | M::Vaesdec
            | M::Vaesdeclast
            | M::Vmovddup
            | M::Vmovntdqa
            | M::Vrcpps
            | M::Vrsqrtps
            | M::Vdpps
            | M::Vmpsadbw
    )
}

/// Point a memory operand at the 16 bytes after the ones it names.
pub(super) fn next_sixteen(instr: &mut Instruction) {
    let at = instr.memory_displacement64().wrapping_add(16);
    instr.set_memory_displacement64(at);
    if instr.memory_base() != Register::RIP && instr.memory_displ_size() == 0 {
        instr.set_memory_displ_size(4);
    }
}

/// The VEX mnemonics whose lowering through the legacy twin the differential
/// oracle runs (`examples/vm/cases_vex.rs`). A twin found by name is not proof
/// that the two behave alike, so anything else goes to the interpreter: add the
/// case there before the arm here.
fn verified(mnemonic: Mnemonic) -> bool {
    use Mnemonic as M;
    matches!(
        mnemonic,
        M::Vaddpd
            | M::Vaddps
            | M::Vaddsd
            | M::Vaddss
            | M::Vaddsubpd
            | M::Vaddsubps
            | M::Vaesdec
            | M::Vaesdeclast
            | M::Vaesenc
            | M::Vaesenclast
            | M::Vaesimc
            | M::Vaeskeygenassist
            | M::Vdppd
            | M::Vdpps
            | M::Vmovhpd
            | M::Vmovlpd
            | M::Vmovntdqa
            | M::Vmpsadbw
            | M::Vpcmpestrm
            | M::Vpcmpistrm
            | M::Vphminposuw
            | M::Vrcpps
            | M::Vrcpss
            | M::Vrsqrtps
            | M::Vrsqrtss
            | M::Vextractps
            | M::Vhaddpd
            | M::Vhaddps
            | M::Vhsubpd
            | M::Vhsubps
            | M::Vinsertps
            | M::Vphaddd
            | M::Vphaddsw
            | M::Vphaddw
            | M::Vphsubd
            | M::Vphsubsw
            | M::Vphsubw
            | M::Vpmaddubsw
            | M::Vpmulhrsw
            | M::Vpsignb
            | M::Vpsignd
            | M::Vpsignw
            | M::Vandnpd
            | M::Vandnps
            | M::Vandpd
            | M::Vandps
            | M::Vblendpd
            | M::Vblendps
            | M::Vcmppd
            | M::Vcmpps
            | M::Vcmpsd
            | M::Vcmpss
            | M::Vcomisd
            | M::Vcomiss
            | M::Vcvtdq2pd
            | M::Vcvtdq2ps
            | M::Vcvtpd2dq
            | M::Vcvtpd2ps
            | M::Vcvtps2dq
            | M::Vcvtps2pd
            | M::Vcvtsd2si
            | M::Vcvtsd2ss
            | M::Vcvtsi2sd
            | M::Vcvtsi2ss
            | M::Vcvtss2sd
            | M::Vcvtss2si
            | M::Vcvttpd2dq
            | M::Vcvttps2dq
            | M::Vcvttsd2si
            | M::Vcvttss2si
            | M::Vdivpd
            | M::Vdivps
            | M::Vdivsd
            | M::Vdivss
            | M::Vlddqu
            | M::Vmaxpd
            | M::Vmaxps
            | M::Vmaxsd
            | M::Vmaxss
            | M::Vminpd
            | M::Vminps
            | M::Vminsd
            | M::Vminss
            | M::Vmovapd
            | M::Vmovaps
            | M::Vmovd
            | M::Vmovddup
            | M::Vmovdqa
            | M::Vmovdqu
            | M::Vmovhlps
            | M::Vmovhps
            | M::Vmovlhps
            | M::Vmovlps
            | M::Vmovmskpd
            | M::Vmovmskps
            | M::Vmovntdq
            | M::Vmovntpd
            | M::Vmovntps
            | M::Vmovq
            | M::Vmovsd
            | M::Vmovshdup
            | M::Vmovsldup
            | M::Vmovss
            | M::Vmovupd
            | M::Vmovups
            | M::Vmulpd
            | M::Vmulps
            | M::Vmulsd
            | M::Vmulss
            | M::Vorpd
            | M::Vorps
            | M::Vpabsb
            | M::Vpabsd
            | M::Vpabsw
            | M::Vpackssdw
            | M::Vpacksswb
            | M::Vpackusdw
            | M::Vpackuswb
            | M::Vpaddb
            | M::Vpaddd
            | M::Vpaddq
            | M::Vpaddsb
            | M::Vpaddsw
            | M::Vpaddusb
            | M::Vpaddusw
            | M::Vpaddw
            | M::Vpalignr
            | M::Vpand
            | M::Vpandn
            | M::Vpavgb
            | M::Vpavgw
            | M::Vpblendw
            | M::Vpclmulqdq
            | M::Vpcmpeqb
            | M::Vpcmpeqd
            | M::Vpcmpeqq
            | M::Vpcmpeqw
            | M::Vpcmpgtb
            | M::Vpcmpgtd
            | M::Vpcmpgtq
            | M::Vpcmpgtw
            | M::Vpcmpestri
            | M::Vpcmpistri
            | M::Vpextrb
            | M::Vpextrd
            | M::Vpextrq
            | M::Vpextrw
            | M::Vpinsrb
            | M::Vpinsrd
            | M::Vpinsrq
            | M::Vpinsrw
            | M::Vpmaddwd
            | M::Vpmaxsb
            | M::Vpmaxsd
            | M::Vpmaxsw
            | M::Vpmaxub
            | M::Vpmaxud
            | M::Vpmaxuw
            | M::Vpminsb
            | M::Vpminsd
            | M::Vpminsw
            | M::Vpminub
            | M::Vpminud
            | M::Vpminuw
            | M::Vpmovmskb
            | M::Vpmovsxbd
            | M::Vpmovsxbq
            | M::Vpmovsxbw
            | M::Vpmovsxdq
            | M::Vpmovsxwd
            | M::Vpmovsxwq
            | M::Vpmovzxbd
            | M::Vpmovzxbq
            | M::Vpmovzxbw
            | M::Vpmovzxdq
            | M::Vpmovzxwd
            | M::Vpmovzxwq
            | M::Vpmuldq
            | M::Vpmulhuw
            | M::Vpmulhw
            | M::Vpmulld
            | M::Vpmullw
            | M::Vpmuludq
            | M::Vpor
            | M::Vpsadbw
            | M::Vpshufb
            | M::Vpshufd
            | M::Vpshufhw
            | M::Vpshuflw
            | M::Vpslld
            | M::Vpslldq
            | M::Vpsllq
            | M::Vpsllw
            | M::Vpsrad
            | M::Vpsraw
            | M::Vpsrld
            | M::Vpsrldq
            | M::Vpsrlq
            | M::Vpsrlw
            | M::Vpsubb
            | M::Vpsubd
            | M::Vpsubq
            | M::Vpsubsb
            | M::Vpsubsw
            | M::Vpsubusb
            | M::Vpsubusw
            | M::Vpsubw
            | M::Vptest
            | M::Vpunpckhbw
            | M::Vpunpckhdq
            | M::Vpunpckhqdq
            | M::Vpunpckhwd
            | M::Vpunpcklbw
            | M::Vpunpckldq
            | M::Vpunpcklqdq
            | M::Vpunpcklwd
            | M::Vpxor
            | M::Vroundpd
            | M::Vroundps
            | M::Vroundsd
            | M::Vroundss
            | M::Vshufpd
            | M::Vshufps
            | M::Vsqrtpd
            | M::Vsqrtps
            | M::Vsqrtsd
            | M::Vsqrtss
            | M::Vsubpd
            | M::Vsubps
            | M::Vsubsd
            | M::Vsubss
            | M::Vucomisd
            | M::Vucomiss
            | M::Vunpckhpd
            | M::Vunpckhps
            | M::Vunpcklpd
            | M::Vunpcklps
            | M::Vxorpd
            | M::Vxorps
    )
}

/// Compares that set `EFLAGS` and leave their first operand alone.
fn flags_only(mnemonic: Mnemonic) -> bool {
    use Mnemonic as M;
    matches!(
        mnemonic,
        M::Vucomiss
            | M::Vucomisd
            | M::Vcomiss
            | M::Vcomisd
            | M::Vptest
            | M::Vpcmpestri
            | M::Vpcmpistri
            | M::Vpcmpestrm
            | M::Vpcmpistrm
    )
}

fn is_vector(reg: Register) -> bool {
    reg.is_xmm() || reg.is_ymm()
}

const MRS_TPIDR_EL0: u32 = 0xD53B_D040;

/// Which half a pass works on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Half {
    Low,
    High,
}

impl Emitter {
    /// Address of the vCPU's page of `ymm` upper halves into [`ADDR`]:
    /// `TPIDR_EL0`, which the engine sets, so that the unit names no vCPU.
    pub(super) fn ymm_page(&mut self) {
        self.op(MRS_TPIDR_EL0 | ADDR);
    }

    /// `ldr`/`str q<reg>, [ADDR, #16 * index]`, the page's slot for `ymm<index>`.
    pub(super) fn ymm_slot(&mut self, load: bool, reg: u32, index: u32) {
        self.op(asm::vector_mem(true, load, reg, ADDR, index));
    }

    /// Clear bits 128..255 of `ymm<index>`: what any VEX.128 write does.
    pub(super) fn zero_ymm_hi(&mut self, index: u32) {
        self.ymm_page();
        // `stp xzr, xzr, [x16, #16 * index]`: the offset is scaled by 8.
        self.op(0xA900_0000 | ((index * 2) << 15) | (31 << 10) | (ADDR << 5) | 31);
    }

    /// `vzeroupper`: clear the upper half of every `ymm`.
    pub(super) fn zero_all_ymm_hi(&mut self) {
        self.ymm_page();
        self.op(asm::vector_movi(HI_DST, 0));
        for pair in 0..8_u32 {
            // `stp q18, q18, [x16, #32 * pair]`: the offset is scaled by 16.
            self.op(0xAD00_0000 | ((pair * 2) << 15) | (HI_DST << 10) | (ADDR << 5) | HI_DST);
        }
    }

    /// Lower the legacy twin `twin`, trying each lowering in turn.
    fn lower_twin(
        &mut self,
        twin: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        let mark = self.mark();
        if self.instruction(twin, flags_live).is_ok() {
            return Ok(());
        }
        self.rewind(mark);
        if self.vector_forms(twin, flags_live).is_ok() {
            return Ok(());
        }
        self.rewind(mark);
        Err(unsupported(twin))
    }

    /// Load the second 16 bytes of a 256-bit memory source into a scratch
    /// register, so that a fault there happens before any register is written.
    pub(super) fn probe_high_half(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        let mut probe = *instr;
        probe.set_code(Code::Movups_xmm_xmmm128);
        probe.set_op0_kind(OpKind::Register);
        probe.set_op0_register(Register::XMM0);
        probe.set_op1_kind(OpKind::Memory);
        next_sixteen(&mut probe);
        let mut alias: [u8; 16] = std::array::from_fn(|i| i as u8);
        alias[0] = WORK as u8;
        let _alias = XmmAlias::set(alias);
        self.lower_twin(&probe, flags_live)
    }

    /// Lower a VEX instruction as its legacy twin. See the module docs.
    pub(super) fn vex_forms(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        if instr.code().encoding() != EncodingKind::VEX {
            return Err(unsupported(instr));
        }
        let mnemonic = instr.mnemonic();
        if mnemonic == Mnemonic::Vzeroupper {
            self.zero_all_ymm_hi();
            return Ok(());
        }
        let mark = self.mark();
        if self.avx_only(instr, flags_live).is_ok() {
            return Ok(());
        }
        self.rewind(mark);
        let wide = (0..instr.op_count())
            .any(|i| instr.op_kind(i) == OpKind::Register && instr.op_register(i).is_ymm());
        // `vptest` sets one pair of flags from all 256 bits, so its twin cannot
        // run once per half: the second pass would replace the first result.
        // `vtestps` and `vtestpd` have no twin at either width.
        if (wide && mnemonic == Mnemonic::Vptest)
            || matches!(mnemonic, Mnemonic::Vtestps | Mnemonic::Vtestpd)
        {
            return self.vector_test(instr, wide, flags_live);
        }
        if !verified(mnemonic) || (wide && !per_lane(mnemonic)) {
            return Err(unsupported(instr));
        }
        let (legacy, has_src1) = legacy_form(instr).ok_or_else(|| unsupported(instr))?;

        // The twin: same bytes, the legacy code, the source operand folded.
        let mut twin = *instr;
        twin.set_code(legacy);
        if has_src1 {
            for i in 1..twin.op_count() {
                let from = i + 1;
                twin.set_op_kind(i, instr.op_kind(from));
                if instr.op_kind(from) == OpKind::Register {
                    twin.set_op_register(i, instr.op_register(from));
                }
            }
        }
        // `twin.op_count()` is the legacy count from here on.
        let dest = (instr.op0_kind() == OpKind::Register && is_vector(instr.op0_register()))
            .then(|| instr.op0_register().number() as u32);
        let src1 = has_src1.then(|| instr.op1_register().number() as u32);
        // The legacy source: operand 1 of the twin, when it is a vector.
        let src2 = (twin.op_count() > 1
            && twin.op1_kind() == OpKind::Register
            && is_vector(twin.op1_register()))
        .then(|| twin.op1_register());

        let stores = instr.op0_kind() == OpKind::Memory;
        if wide {
            // A fault must leave the instruction undone, and the two halves are
            // two accesses. A store writes the high half first; a load reads
            // it once before anything is written. (Either way the access that
            // can cross into the next page comes first.)
            let loads =
                !stores && (0..instr.op_count()).any(|i| instr.op_kind(i) == OpKind::Memory);
            if loads {
                self.probe_high_half(instr, flags_live)?;
            }
            let order = if stores {
                [Half::High, Half::Low]
            } else {
                [Half::Low, Half::High]
            };
            for half in order {
                self.vex_pass(&twin, dest, src1, src2, half, flags_live)?;
            }
            return Ok(());
        }
        self.vex_pass(&twin, dest, src1, src2, Half::Low, flags_live)?;
        if matches!(mnemonic, Mnemonic::Vpcmpestrm | Mnemonic::Vpcmpistrm) {
            // The mask goes to `xmm0`, which no operand names.
            self.zero_ymm_hi(0);
        } else if let Some(d) = dest
            && !flags_only(mnemonic)
        {
            self.zero_ymm_hi(d);
        }
        Ok(())
    }

    /// Lower a legacy instruction with `xmm0` and `xmm1` standing for the
    /// given NEON registers.
    pub(super) fn on_registers(
        &mut self,
        twin: &Instruction,
        registers: [u32; 2],
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        let mut alias: [u8; 16] = std::array::from_fn(|i| i as u8);
        alias[0] = registers[0] as u8;
        alias[1] = registers[1] as u8;
        let _alias = XmmAlias::set(alias);
        self.lower_twin(twin, flags_live)
    }

    /// One half of a VEX instruction: the twin on placeholder registers that
    /// stand for the destination, first source and second source.
    fn vex_pass(
        &mut self,
        twin: &Instruction,
        dest: Option<u32>,
        src1: Option<u32>,
        src2: Option<Register>,
        half: Half,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        let mut twin = *twin;
        // Placeholders: `xmm0` is the destination, `xmm1` the source.
        if dest.is_some() {
            twin.set_op_register(0, Register::XMM0);
        } else if twin.op0_kind() == OpKind::Register && is_vector(twin.op0_register()) {
            // A store's source is operand 1, and a compare's operand 0 is read.
            twin.set_op_register(0, Register::XMM0);
        }
        if src2.is_some() {
            twin.set_op_register(1, Register::XMM1);
        }
        let mut alias: [u8; 16] = std::array::from_fn(|i| i as u8);

        if half == Half::High {
            if (0..twin.op_count()).any(|i| twin.op_kind(i) == OpKind::Memory) {
                next_sixteen(&mut twin);
            }
            // `vshufpd ymm` takes the next two immediate bits for its high lane.
            if twin.mnemonic() == Mnemonic::Shufpd {
                twin.set_immediate8(twin.immediate8() >> 2);
            }
            // And `vmpsadbw ymm` the next three.
            if twin.mnemonic() == Mnemonic::Mpsadbw {
                twin.set_immediate8(twin.immediate8() >> 3);
            }
        }

        let src2_reg = src2.map(|reg| reg.number() as u32);
        // A ymm source has its own upper half; an xmm one (a shift count) is
        // the same register in both passes.
        let src2_wide = src2.is_some_and(|reg| reg.is_ymm());
        match half {
            Half::Low => {
                let d = dest.unwrap_or(0);
                if let Some(s1) = src1 {
                    // `d = s1 op s2`: build the result in a register that is
                    // not the second source, then move it into place.
                    let can_fault = (0..twin.op_count()).any(|i| twin.op_kind(i) == OpKind::Memory);
                    let work = if s1 != d && (src2_reg == Some(d) || can_fault) {
                        WORK
                    } else {
                        d
                    };
                    if work != s1 {
                        self.op(asm::vector_mov(work, s1));
                    }
                    alias[0] = work as u8;
                    if let Some(s2) = src2_reg {
                        alias[1] = s2 as u8;
                    }
                    let _alias = XmmAlias::set(alias);
                    self.lower_twin(&twin, flags_live)?;
                    drop(_alias);
                    if work != d {
                        self.op(asm::vector_mov(d, work));
                    }
                } else {
                    alias[0] = d as u8;
                    if let Some(s2) = src2_reg {
                        alias[1] = s2 as u8;
                    }
                    let _alias = XmmAlias::set(alias);
                    self.lower_twin(&twin, flags_live)?;
                }
            }
            Half::High => {
                if src1.is_some() || src2_wide {
                    self.ymm_page();
                }
                if let Some(s1) = src1 {
                    self.ymm_slot(true, HI_DST, s1);
                }
                alias[0] = HI_DST as u8;
                if let Some(s2) = src2_reg {
                    if src2_wide {
                        self.ymm_slot(true, HI_SRC, s2);
                        alias[1] = HI_SRC as u8;
                    } else {
                        alias[1] = s2 as u8;
                    }
                }
                let _alias = XmmAlias::set(alias);
                self.lower_twin(&twin, flags_live)?;
                drop(_alias);
                if let Some(d) = dest {
                    // The twin may have used `ADDR` for a memory operand.
                    self.ymm_page();
                    self.ymm_slot(false, HI_DST, d);
                }
            }
        }
        Ok(())
    }
}
