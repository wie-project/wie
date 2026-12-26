//! The AArch64 encodings the translator emits, one function per instruction form.
//!
//! Registers are plain numbers (0..=31). `wide` selects the X form over the W
//! form; a W destination zero-extends, which is exactly x86's 32-bit rule.

/// The zero register (or SP, depending on the instruction form).
pub(super) const ZR: u32 = 31;

/// Condition codes, in their architectural encoding.
#[derive(Clone, Copy, Debug)]
pub(super) enum Cond {
    Eq = 0,
    Ne = 1,
    Hs = 2,
    Lo = 3,
    Mi = 4,
    Pl = 5,
    Vs = 6,
    Vc = 7,
    Hi = 8,
    Ls = 9,
    Ge = 10,
    Lt = 11,
    Gt = 12,
    Le = 13,
}

/// The extend field of the extended-register `add`/`sub` forms, for the one
/// case that needs it: sign-extending a 32-bit result into the 64-bit compare
/// that tells a quotient from its truncation.
#[derive(Clone, Copy)]
#[repr(u32)]
pub(super) enum Extend {
    Sxtw = 6,
}

#[derive(Clone, Copy)]
pub(super) enum Logic {
    And = 0,
    Orr = 1,
    Eor = 2,
    Ands = 3,
}

/// Memory access size as log2 of the byte count.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Size {
    B = 0,
    H = 1,
    W = 2,
    X = 3,
}

/// The LSE read-modify-writes, all acquire-release.
#[derive(Clone, Copy)]
pub(super) enum Atomic {
    /// `ldaddal`.
    Add,
    /// `ldclral`: clears the bits set in the operand.
    Clear,
    /// `ldeoral`.
    Eor,
    /// `ldsetal`.
    Set,
    /// `swpal`.
    Swap,
}

/// `<op>al{b,h} rs, rt, [rn]`: `rt` takes the old value, memory the result of
/// the operation with `rs`.
pub(super) fn atomic(op: Atomic, size: Size, rs: u32, rt: u32, rn: u32) -> u32 {
    let opcode = match op {
        Atomic::Add => 0,
        Atomic::Clear => 0x1000,
        Atomic::Eor => 0x2000,
        Atomic::Set => 0x3000,
        Atomic::Swap => 0x8000,
    };
    0x38E0_0000 | ((size as u32) << 30) | opcode | (rs << 16) | (rn << 5) | rt
}

/// `casal rs, rt, [rn]`: if memory equals `rs`, store `rt`. `rs` takes the old
/// value either way.
pub(super) fn compare_swap(size: Size, rs: u32, rt: u32, rn: u32) -> u32 {
    0x08E0_FC00 | ((size as u32) << 30) | (rs << 16) | (rn << 5) | rt
}

/// `caspal rs, rs+1, rt, rt+1, [rn]`: 128-bit compare and swap (`FEAT_LSE`).
/// `rs` and `rt` name even registers; the pair at `rs` receives the old value.
/// The operand must be 16-byte aligned, as `cmpxchg16b`'s is.
pub(super) fn compare_swap_pair(rs: u32, rt: u32, rn: u32) -> u32 {
    0x4860_FC00 | (rs << 16) | (rn << 5) | rt
}

/// `ccmp xn, xm, #nzcv, cond`: compare when `cond` holds, else set `nzcv`.
pub(super) fn ccmp(rn: u32, rm: u32, nzcv: u32, cond: Cond) -> u32 {
    0xFA40_0000 | (rm << 16) | ((cond as u32) << 12) | (rn << 5) | nzcv
}

/// `clz rd, rn`: leading zeros of the 64-bit register.
pub(super) fn clz(rd: u32, rn: u32) -> u32 {
    0xDAC0_1000 | (rn << 5) | rd
}

/// `rbit rd, rn`
pub(super) fn rbit(rd: u32, rn: u32) -> u32 {
    0xDAC0_0000 | (rn << 5) | rd
}

/// `csinc rd, rn, rm, cond`: `rn` when `cond` holds, else `rm + 1`.
pub(super) fn csinc(wide: bool, rd: u32, rn: u32, rm: u32, cond: Cond) -> u32 {
    csel(wide, rd, rn, rm, cond) | 0x400
}

fn sf(wide: bool) -> u32 {
    u32::from(wide) << 31
}

/// `add`/`sub`(`s`) `rd, rn, rm, lsl #shift`.
pub(super) fn add_sub(
    wide: bool,
    sub: bool,
    set_flags: bool,
    rd: u32,
    rn: u32,
    rm: u32,
    shift: u32,
) -> u32 {
    0x0B00_0000
        | sf(wide)
        | (u32::from(sub) << 30)
        | (u32::from(set_flags) << 29)
        | (rm << 16)
        | (shift << 10)
        | (rn << 5)
        | rd
}

/// `add`/`sub`(`s`) `rd, rn, rm, <extend> #shift`: the extended-register form,
/// which sign- or zero-extends a 32-bit operand into the 64-bit operation in
/// the same word the shifted form spends on a shift.
pub(super) fn add_sub_extended(
    wide: bool,
    sub: bool,
    set_flags: bool,
    rd: u32,
    rn: u32,
    rm: u32,
    extend: Extend,
) -> u32 {
    0x0B20_0000
        | sf(wide)
        | (u32::from(sub) << 30)
        | (u32::from(set_flags) << 29)
        | (rm << 16)
        | ((extend as u32) << 13)
        | (rn << 5)
        | rd
}

/// `adc`/`sbc`(`s`) `rd, rn, rm`: the register form with the carry, which the
/// shifted-register encoding above does not have.
pub(super) fn adc(wide: bool, sub: bool, set_flags: bool, rd: u32, rn: u32, rm: u32) -> u32 {
    0x1A00_0000
        | sf(wide)
        | (u32::from(sub) << 30)
        | (u32::from(set_flags) << 29)
        | (rm << 16)
        | (rn << 5)
        | rd
}

/// `mul rd, rn, rm` — the low half of the product (`madd` with `xzr`).
pub(super) fn mul(wide: bool, rd: u32, rn: u32, rm: u32) -> u32 {
    0x1B00_7C00 | sf(wide) | (rm << 16) | (ZR << 10) | (rn << 5) | rd
}

/// `smull xd, wn, wm`: the 64-bit product of two 32-bit operands.
pub(super) fn smull(rd: u32, rn: u32, rm: u32) -> u32 {
    0x9B20_7C00 | (rm << 16) | (ZR << 10) | (rn << 5) | rd
}

/// `umull xd, wn, wm`: the same, unsigned — the 32-bit `mul` of x86.
pub(super) fn umull(rd: u32, rn: u32, rm: u32) -> u32 {
    0x9BA0_7C00 | (rm << 16) | (ZR << 10) | (rn << 5) | rd
}

/// `udiv rd, rn, rm`: unsigned division. A zero divisor gives zero and the
/// overflow case wraps, so every caller checks both itself — x86 faults where
/// AArch64 quietly produces a value.
pub(super) fn udiv(wide: bool, rd: u32, rn: u32, rm: u32) -> u32 {
    0x1AC0_0800 | sf(wide) | (rm << 16) | (rn << 5) | rd
}

/// `sdiv rd, rn, rm`: signed division, with the same two quiet cases.
pub(super) fn sdiv(wide: bool, rd: u32, rn: u32, rm: u32) -> u32 {
    0x1AC0_0C00 | sf(wide) | (rm << 16) | (rn << 5) | rd
}

/// `msub rd, rn, rm, ra`: `ra - rn * rm`, the remainder of a division whose
/// quotient is already known.
pub(super) fn msub(wide: bool, rd: u32, rn: u32, rm: u32, ra: u32) -> u32 {
    0x1B00_8000 | sf(wide) | (rm << 16) | (ra << 10) | (rn << 5) | rd
}

/// `smulh xd, xn, xm`: the high half of a signed 64-bit product.
pub(super) fn smulh(rd: u32, rn: u32, rm: u32) -> u32 {
    0x9B40_7C00 | (rm << 16) | (ZR << 10) | (rn << 5) | rd
}

/// `umulh xd, xn, xm`: the same, unsigned.
pub(super) fn umulh(rd: u32, rn: u32, rm: u32) -> u32 {
    0x9BC0_7C00 | (rm << 16) | (ZR << 10) | (rn << 5) | rd
}

/// `add`/`sub`(`s`) `rd, rn, #imm12`. `rn == 31` means SP in this form.
pub(super) fn add_sub_imm(
    wide: bool,
    sub: bool,
    set_flags: bool,
    rd: u32,
    rn: u32,
    imm12: u32,
) -> u32 {
    0x1100_0000
        | sf(wide)
        | (u32::from(sub) << 30)
        | (u32::from(set_flags) << 29)
        | ((imm12 & 0xfff) << 10)
        | (rn << 5)
        | rd
}

pub(super) fn logic(wide: bool, op: Logic, rd: u32, rn: u32, rm: u32) -> u32 {
    0x0A00_0000 | sf(wide) | ((op as u32) << 29) | (rm << 16) | (rn << 5) | rd
}

/// `bic rd, rn, rm`: `rn & !rm`.
pub(super) fn bic(wide: bool, rd: u32, rn: u32, rm: u32) -> u32 {
    0x0A20_0000 | sf(wide) | (rm << 16) | (rn << 5) | rd
}

/// `cnt v<rd>.8b, v<rn>.8b`: per-byte population count.
pub(super) fn vector_cnt8b(rd: u32, rn: u32) -> u32 {
    0x0E20_5800 | (rn << 5) | rd
}

/// `addv b<rd>, v<rn>.8b`: horizontal sum of 8 bytes into byte 0.
pub(super) fn vector_addv8b(rd: u32, rn: u32) -> u32 {
    0x0E31_B800 | (rn << 5) | rd
}

/// `umov w<rd>, v<rn>.b[0]`: extract byte 0 into a GPR.
pub(super) fn umov_b0(rd: u32, rn: u32) -> u32 {
    0x0E01_3C00 | (rn << 5) | rd
}

/// Encode `val` as an AArch64 logical bitmask immediate `(N, immr, imms)`.
/// Returns `None` if `val` is all-zeros, all-ones, or not a repeating
/// contiguous run of 1-bits.
pub(super) fn encode_logical_imm(wide: bool, val: u64) -> Option<(u32, u32, u32)> {
    let mut v = if wide {
        val
    } else {
        let lo = val & 0xffff_ffff;
        lo | (lo << 32)
    };
    if v == 0 || v == u64::MAX {
        return None;
    }
    let mut size = if wide { 64_u32 } else { 32 };
    while size > 2 {
        let half = size / 2;
        let mask = (1_u64 << half) - 1;
        if (v & mask) == ((v >> half) & mask) {
            size = half;
            v &= (1_u64 << size) - 1;
        } else {
            break;
        }
    }
    let mask = if size == 64 {
        u64::MAX
    } else {
        (1_u64 << size) - 1
    };
    let elem = v & mask;
    let ones = elem.count_ones();
    if ones == 0 || ones >= size {
        return None;
    }
    let run = (1_u64 << ones) - 1;
    let start = if elem == run {
        0
    } else if elem & 1 == 0 {
        elem.trailing_zeros()
    } else {
        let zero_start = (!elem & mask).trailing_zeros();
        zero_start + (elem >> zero_start).trailing_zeros()
    };
    let expected = if start == 0 {
        run
    } else {
        ((run << start) | (run >> (size - start))) & mask
    };
    if expected != elem {
        return None;
    }
    let immr = (size - start) % size;
    let n = u32::from(size == 64);
    let imms = (!(size * 2 - 1) & 0x3f) | (ones - 1);
    Some((n, immr, imms))
}

/// `and`/`orr`/`eor`/`ands rd, rn, #imm` using AArch64's bitmask immediate.
/// Returns `None` if `imm` is not encodable, or if `rd == ZR` on a non-flag
/// op (where register 31 encodes `SP` instead of `ZR`).
pub(super) fn logic_imm(wide: bool, op: Logic, rd: u32, rn: u32, imm: u64) -> Option<u32> {
    if rd == ZR && !matches!(op, Logic::Ands) {
        return None;
    }
    let (n, immr, imms) = encode_logical_imm(wide, imm)?;
    Some(
        0x1200_0000
            | sf(wide)
            | ((op as u32) << 29)
            | (n << 22)
            | (immr << 16)
            | (imms << 10)
            | (rn << 5)
            | rd,
    )
}

pub(super) fn mov(wide: bool, rd: u32, rm: u32) -> u32 {
    logic(wide, Logic::Orr, rd, ZR, rm)
}

/// Materialise a 64-bit constant with `movz`/`movn` plus `movk`.
pub(super) fn mov_imm(out: &mut Vec<u32>, rd: u32, value: u64) {
    let halves = [0_u32, 1, 2, 3].map(|hw| u32::from((value >> (16 * hw)) as u16));
    let ones = halves.iter().filter(|&&h| h == 0xffff).count();
    let zeros = halves.iter().filter(|&&h| h == 0).count();
    // Start from all-ones (`movn`) when that leaves fewer halves to patch.
    let (base, filler) = if ones > zeros {
        (0x9280_0000_u32, 0xffff)
    } else {
        (0xD280_0000_u32, 0)
    };
    let mut first = true;
    for (hw, &half) in (0_u32..).zip(halves.iter()) {
        if half == filler {
            continue;
        }
        let (opcode, imm) = if first {
            (base, half ^ filler)
        } else {
            (0xF280_0000, half)
        };
        out.push(opcode | (hw << 21) | (imm << 5) | rd);
        first = false;
    }
    if first {
        out.push(base | rd);
    }
}

/// `uxtb` / `uxth` (W destination).
pub(super) fn zero_extend(size: Size, rd: u32, rn: u32) -> u32 {
    let top_bit = if size == Size::B { 7 } else { 15 };
    0x5300_0000 | (top_bit << 10) | (rn << 5) | rd
}

fn load_store(base: u32, size: Size, load: bool, rt: u32, rn: u32) -> u32 {
    base | ((size as u32) << 30) | (u32::from(load) << 22) | (rn << 5) | rt
}

/// `[rn, #index * size]`, `index` in 0..4096.
pub(super) fn mem_scaled(size: Size, load: bool, rt: u32, rn: u32, index: u32) -> u32 {
    load_store(0x3900_0000, size, load, rt, rn) | (index << 10)
}

/// `ldur`/`stur`: `[rn, #disp]`, `disp` in -256..256.
pub(super) fn mem_unscaled(size: Size, load: bool, rt: u32, rn: u32, disp: i32) -> u32 {
    load_store(0x3800_0000, size, load, rt, rn) | ((disp as u32 & 0x1ff) << 12)
}

/// `[rn, #disp]!` — update `rn`, then access.
pub(super) fn mem_pre(size: Size, load: bool, rt: u32, rn: u32, disp: i32) -> u32 {
    mem_unscaled(size, load, rt, rn, disp) | (3 << 10)
}

/// `[rn], #disp` — access, then update `rn`.
pub(super) fn mem_post(size: Size, load: bool, rt: u32, rn: u32, disp: i32) -> u32 {
    mem_unscaled(size, load, rt, rn, disp) | (1 << 10)
}

/// `[rn, rm]`, or `[rn, rm, lsl #log2(size)]` when `scaled`. The one folded form
/// the address guard cannot use: a scaled index can carry a clear top bit into
/// a set one, so the sum has to be computed before it can be tested.
pub(super) fn mem_indexed(size: Size, load: bool, rt: u32, rn: u32, rm: u32, scaled: bool) -> u32 {
    load_store(0x3820_6800, size, load, rt, rn) | (rm << 16) | (u32::from(scaled) << 12)
}

/// `eor rd, rn, rn, lsr #shift`
pub(super) fn eor_shifted_right(rd: u32, rn: u32, shift: u32) -> u32 {
    0xCA40_0000 | (rn << 16) | (shift << 10) | (rn << 5) | rd
}

/// `orn rd, xzr, rm`
pub(super) fn mvn(wide: bool, rd: u32, rm: u32) -> u32 {
    0x2A20_0000 | sf(wide) | (rm << 16) | (ZR << 5) | rd
}

/// `rev rd, rn`: reverse the bytes of the register, which is the whole of
/// `bswap`. The W form zero-extends into the full register, so a 32-bit guest
/// `bswap` needs nothing else.
pub(super) fn rev(wide: bool, rd: u32, rn: u32) -> u32 {
    // The two forms differ in the sign of the top bit *and* in `opc` bit 10.
    let base = if wide { 0xDAC0_0C00 } else { 0x5AC0_0800 };
    base | (rn << 5) | rd
}

/// `eor rd, rn, rn, lsl #shift`, the mirror of [`eor_shifted_right`].
pub(super) fn eor_shifted_left(rd: u32, rn: u32, shift: u32) -> u32 {
    0xCA00_0000 | (rn << 16) | (shift << 10) | (rn << 5) | rd
}

/// `lslv rd, rn, rm`: shift left by a register, which masks the count the way
/// x86 does (5 bits for the W form, 6 for the X form).
pub(super) fn lslv(wide: bool, rd: u32, rn: u32, rm: u32) -> u32 {
    0x1AC0_2000 | sf(wide) | (rm << 16) | (rn << 5) | rd
}

/// `lsrv rd, rn, rm`: logical shift right by a register.
pub(super) fn lsrv(wide: bool, rd: u32, rn: u32, rm: u32) -> u32 {
    0x1AC0_2400 | sf(wide) | (rm << 16) | (rn << 5) | rd
}

/// `asrv rd, rn, rm`: arithmetic shift right by a register.
pub(super) fn asrv(wide: bool, rd: u32, rn: u32, rm: u32) -> u32 {
    0x1AC0_2800 | sf(wide) | (rm << 16) | (rn << 5) | rd
}

/// `ror rd, rn, #amount`, which is `extr rd, rn, rn, #amount`.
pub(super) fn ror(wide: bool, rd: u32, rn: u32, amount: u32) -> u32 {
    // `sf` is bit 31 and `N` is bit 22, and for `EXTR` the two travel together.
    let wide = u32::from(wide);
    0x1380_0000 | (wide << 31) | (wide << 22) | (rn << 16) | (amount << 10) | (rn << 5) | rd
}

/// `ubfm`/`sbfm`/`bfm`, the base of the shift-by-immediate and bit-field forms.
#[derive(Clone, Copy)]
pub(super) enum Bitfield {
    Signed = 0x1300_0000,
    Insert = 0x3300_0000,
    Unsigned = 0x5300_0000,
}

pub(super) fn bitfield(wide: bool, kind: Bitfield, rd: u32, rn: u32, immr: u32, imms: u32) -> u32 {
    let n = u32::from(wide) << 22;
    kind as u32 | sf(wide) | n | (immr << 16) | (imms << 10) | (rn << 5) | rd
}

/// `mrs xt, nzcv`: the whole NZCV word, for saving flags an instruction
/// clobbers but x86 keeps (`inc`/`dec` leave `CF` alone, `adds` does not).
pub(super) fn mrs_nzcv(rt: u32) -> u32 {
    0xD53B_4200 | rt
}

/// `rmif xn, #rotate, #mask`: rotate `rn` right, then copy the low bits into
/// NZCV (`FEAT_FlagM`). `mask` bits 3..0 select N, Z, C, V, so `#28` puts the
/// saved C at bit 29 on the mask's C bit.
pub(super) fn rmif(rn: u32, rotate: u32, mask: u32) -> u32 {
    0xBA00_0400 | (rotate << 15) | (rn << 5) | mask
}

/// `csel rd, rn, rm, cond`
pub(super) fn csel(wide: bool, rd: u32, rn: u32, rm: u32, cond: Cond) -> u32 {
    0x1A80_0000 | sf(wide) | (rm << 16) | ((cond as u32) << 12) | (rn << 5) | rd
}

/// `cset wd, cond`
pub(super) fn cset(rd: u32, cond: Cond) -> u32 {
    // `csinc wd, wzr, wzr, !cond`; conditions invert by flipping bit 0.
    0x1A9F_07E0 | ((cond as u32 ^ 1) << 12) | rd
}

/// `stp rt, rt2, [sp, #-16]!`
pub(super) fn push_pair(rt: u32, rt2: u32) -> u32 {
    0xA9BF_0000 | (rt2 << 10) | (ZR << 5) | rt
}

/// `ldp rt, rt2, [sp], #16`
#[cfg(test)]
pub(super) fn pop_pair(rt: u32, rt2: u32) -> u32 {
    0xA8C1_0000 | (rt2 << 10) | (ZR << 5) | rt
}

/// How an [`x_pair`] uses its displacement.
#[derive(Clone, Copy)]
#[repr(u32)]
pub(super) enum Pair {
    /// `[rn], #disp`
    Post = 0xA880_0000,
    /// `[rn, #disp]`
    Offset = 0xA900_0000,
    /// `[rn, #disp]!`
    Pre = 0xA980_0000,
}

/// `ldp`/`stp` of the X registers `rt` and `rt2`, `rt` at the lower address.
/// `disp` is a multiple of 8 in `-512..=504`.
pub(super) fn x_pair(mode: Pair, load: bool, rt: u32, rt2: u32, rn: u32, disp: i32) -> u32 {
    debug_assert!(disp % 8 == 0 && (-512..=504).contains(&disp));
    mode as u32
        | (u32::from(load) << 22)
        | ((disp / 8) as u32 & 0x7f) << 15
        | (rt2 << 10)
        | (rn << 5)
        | rt
}

/// `ldp rt, rt2, [rn]`
pub(super) fn load_pair(rt: u32, rt2: u32, rn: u32) -> u32 {
    0xA940_0000 | (rt2 << 10) | (rn << 5) | rt
}

/// `adr rd, #offset` for a small non-negative multiple of 4.
pub(super) fn adr(rd: u32, offset: u32) -> u32 {
    0x1000_0000 | ((offset >> 2) << 5) | rd
}

pub(super) fn br(rn: u32) -> u32 {
    0xD61F_0000 | (rn << 5)
}

pub(super) fn blr(rn: u32) -> u32 {
    0xD63F_0000 | (rn << 5)
}

// ── scalar double and 128-bit vector (`FEAT_AFP`: upper bits are kept) ───

#[derive(Clone, Copy)]
pub(super) enum Float {
    Mul = 0x1E60_0800,
    Div = 0x1E60_1800,
    Add = 0x1E60_2800,
    Sub = 0x1E60_3800,
}

pub(super) fn float(op: Float, rd: u32, rn: u32, rm: u32) -> u32 {
    op as u32 | (rm << 16) | (rn << 5) | rd
}

pub(super) fn fcmp(rn: u32, rm: u32) -> u32 {
    0x1E60_2000 | (rm << 16) | (rn << 5)
}

/// `frint32z`/`frint64z`: round toward zero, out of range gives the x86
/// "integer indefinite" value (`FEAT_FRINTTS`).
pub(super) fn frint_to_int_range(wide: bool, rd: u32, rn: u32) -> u32 {
    (if wide { 0x1E69_4000 } else { 0x1E68_4000 }) | (rn << 5) | rd
}

/// `fcvtzs xd|wd, dn`
pub(super) fn fcvtzs(wide: bool, rd: u32, rn: u32) -> u32 {
    0x1E78_0000 | sf(wide) | (rn << 5) | rd
}

/// `mov vd.d[0], vn.d[0]`
pub(super) fn move_low_double(rd: u32, rn: u32) -> u32 {
    0x6E08_0400 | (rn << 5) | rd
}

/// `add vd.16b/8h/4s/2d, vn, vm` — the lane width comes from the guest op.
pub(super) fn vector_add(quad: bool, size: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    let q = u32::from(quad) << 30;
    0x0E20_8400 | q | (size << 22) | (rm << 16) | (rn << 5) | rd
}

pub(super) fn vector_eor(rd: u32, rn: u32, rm: u32) -> u32 {
    0x6E20_1C00 | (rm << 16) | (rn << 5) | rd
}

/// `and`/`orr`/`bic` on the whole 128-bit vector: `pand`, `por`, and the
/// `~dst & src` shape `pandn` needs (with the operands swapped).
pub(super) fn vector_and(rd: u32, rn: u32, rm: u32) -> u32 {
    0x4E20_1C00 | (rm << 16) | (rn << 5) | rd
}

pub(super) fn vector_orr(rd: u32, rn: u32, rm: u32) -> u32 {
    0x4EA0_1C00 | (rm << 16) | (rn << 5) | rd
}

pub(super) fn vector_bic(rd: u32, rn: u32, rm: u32) -> u32 {
    0x4E60_1C00 | (rm << 16) | (rn << 5) | rd
}

/// `sub vd.T, vn.T, vm.T` — the lane width is the guest suffix (`psubb` etc.).
pub(super) fn vector_sub(quad: bool, size: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    let q = u32::from(quad) << 30;
    0x6E20_8400 | q | (size << 22) | (rm << 16) | (rn << 5) | rd
}

/// `zip1`/`zip2`: the low (or high) half of each operand, interleaved. That is
/// what `punpckl*`/`punpckh*` do — the halves are the 8-byte lanes, so the
/// element size is the guest suffix, not 64 bits.
pub(super) fn vector_zip(high: bool, size: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    0x4E00_3800 | (u32::from(high) << 14) | (size << 22) | (rm << 16) | (rn << 5) | rd
}

/// `cmeq vd.T, vn.T, vm.T`: all-ones in every equal lane, which is `pcmpeq*`.
pub(super) fn vector_cmeq(size: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    0x6E20_8C00 | (size << 22) | (rm << 16) | (rn << 5) | rd
}

/// `sqxtun`/`sqxtun2`: signed lanes saturated into unsigned ones, the low or
/// the high half of the destination — `packuswb`, two words.
pub(super) fn sqxtun(high: bool, rd: u32, rn: u32) -> u32 {
    (if high { 0x6E21_2800 } else { 0x2E21_2800 }) | (rn << 5) | rd
}

/// `shl`/`ushr`/`sshr` by an immediate, for `psll*`/`psrl*`/`psra*`.
///
/// The immediate field is `esize + shift` shifting left and `2 * esize - shift`
/// shifting right, so `shift` must be in `1..=esize` for a right shift and
/// `0..esize` for a left one.
pub(super) fn vector_shift(
    left: bool,
    arith: bool,
    size: u32,
    rd: u32,
    rn: u32,
    shift: u32,
) -> u32 {
    // The immediate counts *bits*, and `size` is log2 bytes.
    let esize = 8 << size;
    let base = match (left, arith) {
        (true, _) => 0x4F00_5400,
        (false, true) => 0x4F00_0400,
        (false, false) => 0x6F00_0400,
    };
    let imm = if left {
        esize + shift
    } else {
        2 * esize - shift
    };
    base | (imm << 16) | (rn << 5) | rd
}

/// `dup vd.T, rn`: the general register's low bits broadcast into every lane
/// of the width `size` (log2 bytes), which is how a scalar shift count becomes
/// a per-lane one.
pub(super) fn dup_general(rd: u32, rn: u32, size: u32) -> u32 {
    0x4E00_0C00 | ((1 << size) << 16) | (rn << 5) | rd
}

/// `ushl`/`sshl vd.T, vn.T, vm.T`: each lane shifted by the signed low byte of
/// the matching `vm` lane, saturating at the lane width exactly like an x86
/// count at or past it.
pub(super) fn vector_shift_var(arith: bool, size: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    let base = if arith { 0x4E20_4400 } else { 0x6E20_4400 };
    base | (size << 22) | (rm << 16) | (rn << 5) | rd
}

/// `movi vd.16b, #imm8`: a byte splashed through the whole vector, which is
/// how a shift-count ceiling is built without touching the flags. Only the
/// plain form exists for bytes, so `abc` (the top three bits) must be below 6.
pub(super) fn vector_movi(rd: u32, imm8: u32) -> u32 {
    0x4F00_E400 | ((imm8 >> 5) << 16) | ((imm8 & 0x1f) << 5) | rd
}

/// `umin vd.T, vn.T, vm.T`: the unsigned per-lane minimum, also flag-free.
pub(super) fn vector_umin(size: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    0x6E20_6C00 | (size << 22) | (rm << 16) | (rn << 5) | rd
}

pub(super) fn vector_mov(rd: u32, rn: u32) -> u32 {
    0x4EA0_1C00 | (rn << 16) | (rn << 5) | rd
}

/// `dup vd.4s, vn.s[lane]`: broadcast one 32-bit lane across the vector.
pub(super) fn vector_dup_s(rd: u32, rn: u32, lane: u32) -> u32 {
    0x4E00_0400 | (((lane << 3) | 4) << 16) | (rn << 5) | rd
}

/// `ext vd.16b, vn.16b, vm.16b, #imm4`: byte-level extract/rotate across two vectors.
pub(super) fn vector_ext(rd: u32, rn: u32, rm: u32, imm4: u32) -> u32 {
    0x6E00_0000 | (rm << 16) | ((imm4 & 0xf) << 11) | (rn << 5) | rd
}

/// `rev64 vd.4s, vn.4s`: swap 32-bit lane pairs within each 64-bit half.
pub(super) fn vector_rev64_s(rd: u32, rn: u32) -> u32 {
    0x4EA0_0800 | (rn << 5) | rd
}

/// `ldr`/`str` of a D (8 bytes) or Q (16 bytes) register at `[rn, #index * size]`.
pub(super) fn vector_mem(quad: bool, load: bool, rt: u32, rn: u32, index: u32) -> u32 {
    let base = if quad { 0x3D80_0000 } else { 0xFD00_0000 };
    base | (u32::from(load) << 22) | (index << 10) | (rn << 5) | rt
}

/// `ldr`/`str qt, [rn], #disp` (post-indexed 16-byte vector access).
pub(super) fn vector_mem_post(load: bool, rt: u32, rn: u32, disp: i32) -> u32 {
    0x3C80_0400 | (u32::from(load) << 22) | ((disp as u32 & 0x1ff) << 12) | (rn << 5) | rt
}

/// `mov vd.s[0], vn.s[0]`: the low 32-bit lane, leaving the rest of `rd` alone.
/// That is what a register-to-register `movss` does to its destination.
pub(super) fn move_low_single(rd: u32, rn: u32) -> u32 {
    ins_element(2, rd, 0, rn, 0)
}

/// `mov vd.Ts[index_d], vn.Ts[index_s]`, with `size` the lane size in log2
/// bytes and the index within the lane size.
pub(super) fn ins_element(size: u32, rd: u32, index_d: u32, rn: u32, index_s: u32) -> u32 {
    let imm5 = (index_d << (size + 1)) | (1 << size);
    let imm4 = index_s << size;
    0x6E00_0400 | (imm5 << 16) | (imm4 << 11) | (rn << 5) | rd
}

/// `mov vd.Ts[index], xn`: a general register into a vector lane, the
/// non-`fmov` way of filling the upper half of a vector.
pub(super) fn ins_from_gpr(size: u32, rd: u32, index: u32, rn: u32) -> u32 {
    let imm5 = (index << (size + 1)) | (1 << size);
    0x4E00_1C00 | (imm5 << 16) | (rn << 5) | rd
}

/// The four `movd`/`movq` halves. `fmov` from a general register clears the
/// rest of the vector, which is exactly the x86 `movd`/`movq` into an `xmm`.
pub(super) fn fmov_from_gpr32(rd: u32, rn: u32) -> u32 {
    0x1E27_0000 | (rn << 5) | rd
}

pub(super) fn fmov_to_gpr32(rd: u32, rn: u32) -> u32 {
    0x1E26_0000 | (rn << 5) | rd
}

pub(super) fn fmov_from_gpr64(rd: u32, rn: u32) -> u32 {
    0x9E67_0000 | (rn << 5) | rd
}

pub(super) fn fmov_to_gpr64(rd: u32, rn: u32) -> u32 {
    0x9E66_0000 | (rn << 5) | rd
}

/// `fmov dd, dn`: the whole 64-bit lane, with the rest of the vector cleared —
/// which is what `movq xmm,xmm` does to its destination.
pub(super) fn fmov_double(rd: u32, rn: u32) -> u32 {
    0x1E60_4000 | (rn << 5) | rd
}

/// `scvtf sd, wn`
pub(super) fn scvtf_from_gpr32(rd: u32, rn: u32) -> u32 {
    0x1E22_0000 | (rn << 5) | rd
}

/// `scvtf dd, wn|xn`: an integer to a double, in the low lane.
pub(super) fn scvtf_to_double(wide: bool, rd: u32, rn: u32) -> u32 {
    let opcode = if wide { 0x9E62_0000 } else { 0x1E62_0000 };
    opcode | (rn << 5) | rd
}

/// `fcvtzs wd|xd, sn`
pub(super) fn fcvtzs_single(wide: bool, rd: u32, rn: u32) -> u32 {
    0x1E38_0000 | sf(wide) | (rn << 5) | rd
}

/// `frint32z`/`frint64z` on a single, for the same reason as the double form:
/// out of range has to give the x86 integer-indefinite value.
pub(super) fn frint_to_int_range_single(wide: bool, rd: u32, rn: u32) -> u32 {
    (if wide { 0x1E29_4000 } else { 0x1E28_4000 }) | (rn << 5) | rd
}

/// The single-precision form of [`float`]: the same opcode with the type bit
/// cleared.
pub(super) fn float32(op: Float, rd: u32, rn: u32, rm: u32) -> u32 {
    (op as u32 & !0x0040_0000) | (rm << 16) | (rn << 5) | rd
}

/// `tbl vd.16b, {vn.16b}, vm.16b`: a 16-byte lane permute, for `pshufd` and the
/// rest of the shuffles.
pub(super) fn tbl(rd: u32, rn: u32, rm: u32) -> u32 {
    0x4E00_0000 | (rm << 16) | (rn << 5) | rd
}

/// `ldr`/`str` of an H (2 bytes), S (4 bytes) or D (8 bytes) register, with the
/// offset in units of the access size. The rest of the vector is cleared by a
/// load, which is what `movss`/`movd`/`movq` from memory do.
pub(super) fn scalar_mem(size: u32, load: bool, rt: u32, rn: u32, index: u32) -> u32 {
    let base = match size {
        1 => 0x7D00_0000,
        3 => 0xFD00_0000,
        _ => 0xBD00_0000,
    };
    base | (u32::from(load) << 22) | (index << 10) | (rn << 5) | rt
}

/// `ldr`/`str` of a 2-, 4-, 8- or 16-byte SIMD register at `[rn, rm]`, or
/// `[rn, rm, lsl #scale]` where `scale` is the access's own log2 size — the
/// register-offset form, which takes no displacement and so pairs one `add` with
/// the access instead of building the whole address.
pub(super) fn vector_indexed(
    bytes: u32,
    load: bool,
    rt: u32,
    rn: u32,
    rm: u32,
    scaled: bool,
) -> u32 {
    let base = match bytes {
        // 128-bit `LDR/STR Qt, [Xn, Xm{, LSL #4}]` uses `size=00, opc=1x`
        // (bit 23 = 1). Without bit 23 (`0x3C20_6800`), ARM64 decodes it as
        // 8-bit `LDR/STR Bt`, silently reading/writing only 1 byte.
        16 => 0x3CA0_6800,
        8 => 0xFC20_6800,
        2 => 0x7C20_6800,
        _ => 0xBC20_6800,
    };
    base | (u32::from(load) << 22) | (rm << 16) | (u32::from(scaled) << 12) | (rn << 5) | rt
}

/// Turn `fcmp` flags into `comisd` flags in this translator's convention
/// (`FEAT_FlagM2`).
pub(super) const AXFLAG: u32 = 0xD500_405F;

/// Branches are emitted with a zero offset and patched by [`patch`].
pub(super) const B: u32 = 0x1400_0000;
pub(super) const BL: u32 = 0x9400_0000;
pub(super) const RET: u32 = 0xD65F_03C0;
/// `nop`, for padding: the literal pool has to start on an even word.
pub(super) const NOP: u32 = 0xD503_201F;
/// Invert the carry flag (`FEAT_FlagM`).
pub(super) const CFINV: u32 = 0xD500_401F;

pub(super) const YIELD: u32 = 0xD503_203F;
/// `dmb ish`
pub(super) const DMB_ISH: u32 = 0xD503_3BBF;

pub(super) fn b_cond(cond: Cond) -> u32 {
    0x5400_0000 | cond as u32
}

pub(super) fn cbnz(rt: u32) -> u32 {
    cbnz_sized(true, rt)
}

pub(super) fn cbnz_sized(wide: bool, rt: u32) -> u32 {
    0x3500_0000 | sf(wide) | rt
}

/// `tbz rt, #bit, +0`: branch when a bit is clear, patched by [`patch`].
pub(super) fn tbz(rt: u32, bit: u32) -> u32 {
    0x3600_0000 | ((bit >> 5) << 31) | ((bit & 31) << 19) | rt
}

/// `tbnz rt, #bit, +0`: branch when a bit is set, patched by [`patch`].
pub(super) fn tbnz(rt: u32, bit: u32) -> u32 {
    0x3700_0000 | ((bit >> 5) << 31) | ((bit & 31) << 19) | rt
}

pub(super) fn cbz(rt: u32) -> u32 {
    cbz_sized(true, rt)
}

pub(super) fn cbz_sized(wide: bool, rt: u32) -> u32 {
    0x3400_0000 | sf(wide) | rt
}

pub(super) fn hvc(code: u32) -> u32 {
    0xD400_0002 | (code << 5)
}

/// `svc #imm16`: the exit a guest at EL0 uses. `hvc` is undefined at EL0 in this
/// VM (Hypervisor.framework leaves `HCR_EL2.HCD` set for EL0), so the trap is an
/// `svc`, which the host's synchronous vector entry relays — see
/// [`crate::a64::el0_guest`].
pub(super) fn svc(code: u32) -> u32 {
    0xD400_0001 | (code << 5)
}

/// `ldr rt, #label`: load 64 bits from the literal pool at the end of the unit,
/// patched by [`patch`]. One instruction where `mov_imm` needs three, and the
/// constant it frees up is one the call path pays for on every `call`.
pub(super) fn ldr_literal(rt: u32) -> u32 {
    0x5800_0000 | rt
}

/// Fill in a branch offset, in instructions. `None` if it is out of range.
pub(super) fn patch(word: u32, offset: i64) -> Option<u32> {
    // `b`/`bl` hold 26 bits at 0, `b.cond`/`cbnz` 19 at 5, `tbz`/`tbnz` 14 at 5.
    let (bits, shift) = if word & 0x7C00_0000 == B {
        (26, 0)
    } else if word & 0x7E00_0000 == 0x3600_0000 {
        (14, 5)
    } else {
        // `b.cond`, `cbnz`/`cbz` and `ldr` (literal) all hold 19 bits at 5.
        (19, 5)
    };
    let limit = 1_i64 << (bits - 1);
    if !(-limit..limit).contains(&offset) {
        return None;
    }
    Some(word | ((offset as u32 & ((1 << bits) - 1)) << shift))
}

#[cfg(test)]
mod tests {
    use super::{Pair, vector_indexed, x_pair};

    /// Against what clang assembles.
    #[test]
    fn pairs_encode_as_the_assembler_has_them() {
        for (word, expected) in [
            (x_pair(Pair::Pre, false, 1, 0, 4, -16), 0xA9BF_0081),
            (x_pair(Pair::Post, true, 0, 1, 4, 16), 0xA8C1_0480),
            (x_pair(Pair::Offset, false, 1, 0, 4, -32), 0xA93E_0081),
            (x_pair(Pair::Offset, true, 5, 6, 4, 24), 0xA941_9885),
        ] {
            assert_eq!(word, expected, "{word:#x} {expected:#x}");
        }
    }

    /// 128-bit `LDR/STR Qt, [Xn, Xm{, LSL #4}]` must set `opc[1]` (bit 23):
    /// without it, ARM64 decodes the word as 8-bit `LDR/STR Bt`.
    #[test]
    fn vector_indexed_16_encodes_q_register_not_b_register() {
        // STR Q0, [X1, X2]  -> 0x3CA2_6820
        assert_eq!(vector_indexed(16, false, 0, 1, 2, false), 0x3CA2_6820);
        // LDR Q0, [X1, X2]  -> 0x3CE2_6820
        assert_eq!(vector_indexed(16, true, 0, 1, 2, false), 0x3CE2_6820);
        // STR Q3, [X4, X5, LSL #4] -> bit 12 set -> 0x3CA5_7883
        assert_eq!(vector_indexed(16, false, 3, 4, 5, true), 0x3CA5_7883);
        // LDR H0, [X1, X2]
        assert_eq!(vector_indexed(2, true, 0, 1, 2, false), 0x7C62_6820);
    }
}
