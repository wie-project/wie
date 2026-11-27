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

#[derive(Clone, Copy)]
pub(super) enum Logic {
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

/// `[rn, rm]`, or `[rn, rm, lsl #log2(size)]` when `scaled`.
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

/// `rmif xn, #rotate, #mask`: copy bits of `rn >> rotate` into NZCV
/// (`FEAT_FlagM`). `mask` bit 3..0 selects N, Z, C, V.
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
pub(super) fn pop_pair(rt: u32, rt2: u32) -> u32 {
    0xA8C1_0000 | (rt2 << 10) | (ZR << 5) | rt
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

pub(super) fn vector_eor(rd: u32, rn: u32, rm: u32) -> u32 {
    0x6E20_1C00 | (rm << 16) | (rn << 5) | rd
}

pub(super) fn vector_mov(rd: u32, rn: u32) -> u32 {
    0x4EA0_1C00 | (rn << 16) | (rn << 5) | rd
}

/// `ldr`/`str` of a D (8 bytes) or Q (16 bytes) register at `[rn, #index * size]`.
pub(super) fn vector_mem(quad: bool, load: bool, rt: u32, rn: u32, index: u32) -> u32 {
    let base = if quad { 0x3D80_0000 } else { 0xFD00_0000 };
    base | (u32::from(load) << 22) | (index << 10) | (rn << 5) | rt
}

/// Turn `fcmp` flags into `comisd` flags in this translator's convention
/// (`FEAT_FlagM2`).
pub(super) const AXFLAG: u32 = 0xD500_405F;

/// Branches are emitted with a zero offset and patched by [`patch`].
pub(super) const B: u32 = 0x1400_0000;
pub(super) const BL: u32 = 0x9400_0000;
pub(super) const RET: u32 = 0xD65F_03C0;
/// Invert the carry flag (`FEAT_FlagM`).
pub(super) const CFINV: u32 = 0xD500_401F;

pub(super) fn b_cond(cond: Cond) -> u32 {
    0x5400_0000 | cond as u32
}

pub(super) fn cbnz(rt: u32) -> u32 {
    0xB500_0000 | rt
}

pub(super) fn hvc(code: u32) -> u32 {
    0xD400_0002 | (code << 5)
}

/// Fill in a branch offset, in instructions. `None` if it is out of range.
pub(super) fn patch(word: u32, offset: i64) -> Option<u32> {
    // `b`/`bl` hold 26 bits at 0; `b.cond`/`cbnz` hold 19 bits at 5.
    let (bits, shift) = if word & 0x7C00_0000 == B {
        (26, 0)
    } else {
        (19, 5)
    };
    let limit = 1_i64 << (bits - 1);
    if !(-limit..limit).contains(&offset) {
        return None;
    }
    Some(word | ((offset as u32 & ((1 << bits) - 1)) << shift))
}
