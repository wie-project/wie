//! IEEE-754 binary64 arithmetic on 32-bit lanes.
//!
//! # Why this exists
//!
//! SM 5 has double-precision opcodes (`dadd`, `dmul`, `ddiv`, …) and Metal has
//! no `f64`: naga's Metal backend advertises no `f64` capability and Apple GPUs
//! do not implement one. The alternative to refusing every shader that mentions
//! a double is to emulate binary64 in the integer arithmetic both sides do have.
//! This module is that emulation as plain Rust over `(lo, hi)` pairs;
//! [`super::to_naga::double`] is the same algorithm emitted as Metal, helper for
//! helper and step for step, so a mistake in one shows up as a disagreement with
//! the other.
//!
//! Rounded "double-single" tricks (`float-float`, splitting a double into two
//! `f32`s) are not used and must not be: they are not binary64. A guest that
//! issues `dadd` gets the bit pattern D3D11 hardware returns, every rounding
//! decision included, because everything here is exact integer arithmetic on the
//! significand.
//!
//! # The representation
//!
//! A double is two `u32`s, low dword first — the layout DXBC gives a register,
//! where a double occupies `.xy` (low dword in `x`) or `.zw`. [`Pair`] is that
//! value; [`unpack`] splits it into sign, 11-bit biased exponent and 53-bit
//! significand, and the convention `value = (-1)^sign × sig × 2^(e - 1075)` then
//! holds for zero and for every denormal as well, because a denormal is unpacked
//! with no implicit bit and at exponent 1.
//!
//! There is no `u64` here any more than there is in Metal's shading language.
//! Every 64-bit value is a [`Pair`] and every 64-bit operation is built from
//! 32-bit ones ([`add64`], [`shl64`], [`shrj64`], [`mul32`], [`clz64`], …).
//! Shift amounts are masked to 0–31 before any shift: a 32-bit shift by 32 or
//! more is undefined in both languages, so no helper is allowed to reach one.
//!
//! # One rounding stage
//!
//! Every operation ends at [`round_f64`], and reaches it through [`normalise`].
//! A [`Frame`] is a sign, a biased exponent and a 55-bit significand whose
//! leading bit is at position 54, so bits 54–2 are the 53-bit mantissa, bit 1 is
//! the round bit, and bit 0 is the sticky bit: "something below was dropped".
//! Rounding is round-to-nearest-even on `(round, sticky, mantissa parity)`, and
//! the carry out of the mantissa renormalises.
//!
//! An exponent below the smallest normal makes [`round_f64`] shift the
//! significand down *again*, with the dropped bits jammed into the sticky bit,
//! which is what keeps **denormal results exact** rather than flushed. D3D11
//! preserves double denormals, so this does too.
//!
//! The three arithmetic operations reach the frame differently:
//!
//! - [`add`] aligns the smaller operand right by the exponent difference, with
//!   everything shifted out jammed into the sticky bit, into a 64-bit frame
//!   where each significand's implicit bit sits at 62. The jam can only ever sit
//!   below the round bit: a difference large enough to drop non-zero bits cannot
//!   cancel far enough to pull the round bit down onto them, and a difference
//!   small enough to cancel that far (`≤ 10`) drops only the ten zero bits the
//!   frame shift added, so the subtraction stays exact.
//! - [`mul`] forms the exact 106-bit product of the two significands from 32×32
//!   partial products and shifts it down into the frame with [`shrj128`].
//! - [`div`] is a schoolbook restoring division of the normalised significands
//!   over 55 steps, which leaves three exact guard bits and a remainder that
//!   becomes the sticky bit. [`rcp`] is that division with a numerator of `1.0`.
//!
//! # Specials
//!
//! `Inf` and `NaN` never reach the arithmetic: each operation computes its finite
//! result unconditionally — all of it total, no division by zero, no
//! out-of-range shift — and then selects the special answer, so one code path
//! runs for every input. Any NaN input, and every invalid operation
//! (`inf - inf`, `0 × inf`, `0 / 0`, `inf / inf`), gives the canonical quiet NaN
//! `0x7FF8_0000_0000_0000`. Signed zero is preserved: `-0.0 + -0.0` is `-0.0` and
//! a negative value that rounds to zero stays negative, while an exact
//! cancellation of two non-zero values is `+0.0`.
//!
//! # Cost
//!
//! Slow by construction: tens of integer instructions per double operation, and
//! [`div`] loops 55 times. It is the only exact answer available on this
//! hardware; [`super`] says what that costs a guest.

/// A 64-bit value as two 32-bit lanes, low dword first.
pub(crate) type Pair = (u32, u32);

/// A 128-bit value as four 32-bit lanes, least significant first.
pub(crate) type Quad = [u32; 4];

/// The canonical quiet NaN every NaN input and every invalid operation produces.
pub(crate) const CANONICAL_NAN: Pair = (0, 0x7FF8_0000);

/// `1.0`.
pub(crate) const ONE: Pair = (0, 0x3FF0_0000);

/// A double split into sign, biased exponent and significand.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Unpacked {
    /// `0` or `1`.
    pub(crate) sign: u32,
    /// The biased exponent, `1` for zero and for every denormal.
    pub(crate) e: u32,
    /// The 53-bit significand, implicit bit included for a normal.
    pub(crate) sig: Pair,
}

/// An operation's result before rounding: `value = (-1)^sign × m × 2^(e - 1077)`.
///
/// `m`'s leading bit is at 54, so bits 54–2 are the mantissa, bit 1 the round
/// bit and bit 0 the sticky bit.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Frame {
    pub(crate) sign: u32,
    pub(crate) e: i32,
    pub(crate) m: Pair,
}

// ── selects, the branch-free form both implementations use ──────────────────

/// `cond != 0 ? a : b`.
pub(crate) fn sel_u32(cond: u32, a: u32, b: u32) -> u32 {
    if cond != 0 { a } else { b }
}

/// `cond != 0 ? a : b` over a [`Pair`].
pub(crate) fn sel_pair(cond: u32, a: Pair, b: Pair) -> Pair {
    if cond != 0 { a } else { b }
}

/// A `bool` as the `0`/`1` a select tests.
pub(crate) const fn bit(cond: bool) -> u32 {
    if cond { 1 } else { 0 }
}

// ── 64-bit primitives over a pair of 32-bit lanes ───────────────────────────

/// `a + b`, wrapping.
pub(crate) fn add64(a: Pair, b: Pair) -> Pair {
    let lo = a.0.wrapping_add(b.0);
    let carry = bit(lo < a.0);
    (lo, a.1.wrapping_add(b.1).wrapping_add(carry))
}

/// `a - b`, requiring `a >= b`.
pub(crate) fn sub64(a: Pair, b: Pair) -> Pair {
    let lo = a.0.wrapping_sub(b.0);
    let borrow = bit(a.0 < b.0);
    (lo, a.1.wrapping_sub(b.1).wrapping_sub(borrow))
}

/// `a < b`, unsigned.
pub(crate) fn lt64(a: Pair, b: Pair) -> u32 {
    sel_u32(bit(a.1 == b.1), bit(a.0 < b.0), bit(a.1 < b.1))
}

/// Whether both lanes are zero.
pub(crate) fn is_zero64(a: Pair) -> u32 {
    bit((a.0 | a.1) == 0)
}

/// Bit `n`, for `n < 64`.
pub(crate) fn bit64(a: Pair, n: u32) -> u32 {
    shr64(a, n).0 & 1
}

/// `a << n`; `n >= 64` gives zero.
pub(crate) fn shl64(a: Pair, n: u32) -> Pair {
    let n = n.min(64);
    let shift = n & 31;
    let wide = bit(n >= 32);
    let beyond = bit(n >= 64);
    let carry = sel_u32(bit(shift == 0), 0, a.0 >> ((32 - shift) & 31));
    let lo = sel_u32(wide, 0, a.0 << shift);
    let hi = sel_u32(wide, a.0 << shift, (a.1 << shift) | carry);
    (sel_u32(beyond, 0, lo), sel_u32(beyond, 0, hi))
}

/// `a >> n`; `n >= 64` gives zero.
pub(crate) fn shr64(a: Pair, n: u32) -> Pair {
    let n = n.min(64);
    let shift = n & 31;
    let wide = bit(n >= 32);
    let beyond = bit(n >= 64);
    let carry = sel_u32(bit(shift == 0), 0, a.1 << ((32 - shift) & 31));
    let hi = sel_u32(wide, 0, a.1 >> shift);
    let lo = sel_u32(wide, a.1 >> shift, (a.0 >> shift) | carry);
    (sel_u32(beyond, 0, lo), sel_u32(beyond, 0, hi))
}

/// `a >> n` with every dropped bit jammed into bit 0.
///
/// The jammed bit answers "was anything dropped", which is all rounding needs to
/// know about the bits below the round bit.
pub(crate) fn shrj64(a: Pair, n: u32) -> Pair {
    let q = shr64(a, n);
    let mask = sel_u32(bit(n >= 32), u32::MAX, (1u32 << (n & 31)).wrapping_sub(1));
    let low = a.0 & mask;
    let above = sel_u32(bit(n >= 64), a.1, 0);
    (q.0 | bit((low | above) != 0), q.1)
}

/// The number of leading zero bits, `64` for zero.
pub(crate) fn clz64(a: Pair) -> u32 {
    sel_u32(bit(a.1 == 0), 32 + a.0.leading_zeros(), a.1.leading_zeros())
}

/// The full 32×32 → 64-bit product, from four 16×16 partial products.
pub(crate) fn mul32(a: u32, b: u32) -> Pair {
    let a_lo = a & 0xFFFF;
    let a_hi = a >> 16;
    let b_lo = b & 0xFFFF;
    let b_hi = b >> 16;
    let t0 = a_lo * b_lo;
    let t1 = a_hi * b_lo;
    let t2 = a_lo * b_hi;
    let t3 = a_hi * b_hi;
    let mid = (t0 >> 16) + (t1 & 0xFFFF) + (t2 & 0xFFFF);
    (
        (t0 & 0xFFFF) | (mid << 16),
        t3 + (t1 >> 16) + (t2 >> 16) + (mid >> 16),
    )
}

/// The number of leading zero bits of a 128-bit value, `128` for zero.
pub(crate) fn clz128(a: Quad) -> u32 {
    let low = 96 + a[0].leading_zeros();
    let b1 = 64 + a[1].leading_zeros();
    let b2 = 32 + a[2].leading_zeros();
    let high = a[3].leading_zeros();
    sel_u32(
        bit(a[3] != 0),
        high,
        sel_u32(bit(a[2] != 0), b2, sel_u32(bit(a[1] != 0), b1, low)),
    )
}

/// The low 64 bits of `a >> n`, with every dropped bit jammed into bit 0.
pub(crate) fn shrj128(a: Quad, n: u32) -> Pair {
    let n = n.min(95);
    let word = n >> 5;
    let shift = n & 31;
    let pick = |index: u32| -> u32 {
        if index > 3 {
            return 0;
        }
        a[index as usize]
    };
    let l0 = pick(word);
    let l1 = pick(word + 1);
    let l2 = pick(word + 2);
    let down = sel_u32(
        bit(shift == 0),
        l0,
        (l0 >> shift) | (l1 << ((32 - shift) & 31)),
    );
    let up = sel_u32(
        bit(shift == 0),
        l1,
        (l1 >> shift) | (l2 << ((32 - shift) & 31)),
    );
    let below = sel_u32(bit(word >= 1), a[0], 0)
        | sel_u32(bit(word >= 2), a[1], 0)
        | sel_u32(bit(word >= 3), a[2], 0)
        | (l0 & (1u32 << shift).wrapping_sub(1));
    (down | bit(below != 0), up)
}

// ── unpacking and classification ────────────────────────────────────────────

/// Split `x` into sign, biased exponent and significand.
pub(crate) fn unpack(x: Pair) -> Unpacked {
    let efield = (x.1 >> 20) & 0x7FF;
    Unpacked {
        sign: x.1 >> 31,
        // A denormal has no implicit bit and is valued at exponent 1, which is
        // what makes `value = sig × 2^(e - 1075)` cover every finite input.
        e: efield.max(1),
        sig: (
            x.0,
            (x.1 & 0xF_FFFF) | sel_u32(bit(efield == 0), 0, 1u32 << 20),
        ),
    }
}

/// Whether `x` is a NaN.
pub(crate) fn is_nan(x: Pair) -> u32 {
    bit((x.1 >> 20) & 0x7FF == 0x7FF && (x.0 | (x.1 & 0xF_FFFF)) != 0)
}

/// Whether `x` is an infinity.
pub(crate) fn is_inf(x: Pair) -> u32 {
    bit((x.1 >> 20) & 0x7FF == 0x7FF && (x.0 | (x.1 & 0xF_FFFF)) == 0)
}

/// Whether `x` is a zero of either sign.
pub(crate) fn is_zero(x: Pair) -> u32 {
    bit((x.0 | (x.1 & 0x7FFF_FFFF)) == 0)
}

/// `x` with its sign replaced by `sign`.
pub(crate) fn with_sign(x: Pair, sign: u32) -> Pair {
    (x.0, (x.1 & 0x7FFF_FFFF) | (sign << 31))
}

/// An infinity of the given sign.
pub(crate) fn infinity(sign: u32) -> Pair {
    (0, (sign << 31) | (0x7FF << 20))
}

/// The leading bit position of a [`Pair`], `-1` for zero.
fn leading64(a: Pair) -> i32 {
    63 - clz64(a) as i32
}

/// Whether `a`'s magnitude is less than `b`'s, both unpacked.
pub(crate) fn magnitude_lt(a: Unpacked, b: Unpacked) -> u32 {
    sel_u32(bit(a.e == b.e), lt64(a.sig, b.sig), bit(a.e < b.e))
}

/// `a < b` on two unpacked operands, IEEE's total order without NaNs.
pub(crate) fn less_than(a: Unpacked, b: Unpacked) -> u32 {
    let both_zero = is_zero64(a.sig) & is_zero64(b.sig);
    let positives = magnitude_lt(a, b);
    let negatives = magnitude_lt(b, a);
    let ordered = sel_u32(bit(a.sign == 0), positives, negatives);
    let mixed = bit(a.sign == 1) & (1 - both_zero);
    sel_u32(bit(a.sign == b.sign), ordered, mixed)
}

// ── the frame and its rounding stage ────────────────────────────────────────

/// Move a significand into a [`Frame`], given `value = sig × 2^(e - 1075)`.
///
/// The leading bit lands at 54, everything below it is kept, and everything
/// shifted out is jammed into the sticky bit.
fn normalise(sign: u32, e: i32, sig: Pair) -> Frame {
    let leading = leading64(sig);
    let shift = leading - 54;
    let down = shrj64(sig, (shift).max(0) as u32);
    let up = shl64(sig, (-shift).max(0) as u32);
    Frame {
        sign,
        e: e + leading - 52,
        m: sel_pair(bit(shift > 0), down, up),
    }
}

/// Round a [`Frame`] to nearest-even and pack it as a double.
pub(crate) fn round_f64(frame: Frame) -> Pair {
    let sign = frame.sign;
    let exact_zero = is_zero64(frame.m);
    // Below the smallest normal, the result's least significant bit is fixed, so
    // the significand loses more bits — jammed, which keeps the rounding exact.
    let extra = (1 - frame.e).max(0) as u32;
    let m = shrj64(frame.m, extra);
    let e = frame.e.max(1);
    let mantissa = shr64(m, 2);
    let round = bit64(m, 1);
    let sticky = bit64(m, 0);
    let increment = round & (sticky | (mantissa.0 & 1));
    let mantissa = add64(mantissa, (increment, 0));
    // Two 53-bit significands can round up to 2^53; renormalise by one.
    let carry = bit64(mantissa, 53);
    let mantissa = sel_pair(
        carry,
        (mantissa.1 << 31 | mantissa.0 >> 1, mantissa.1 >> 1),
        mantissa,
    );
    let e = e + carry as i32;
    // An exponent past the largest finite one is an infinity; a significand whose
    // top bit fell off is a denormal, which is encoded with a zero exponent.
    let normal = bit64(mantissa, 52);
    let efield = sel_u32(normal, e as u32, 0);
    let frac = sel_pair(normal, sub64(mantissa, (0, 1 << 20)), mantissa);
    let finite = (frac.0, (sign << 31) | (efield << 20) | frac.1);
    let value = sel_pair(bit(efield >= 0x7FF), infinity(sign), finite);
    sel_pair(exact_zero, (0, sign << 31), value)
}

/// Round a [`Frame`] to nearest-even and pack it as a `float`.
pub(crate) fn round_f32(frame: Frame) -> u32 {
    let sign = frame.sign;
    let exact_zero = is_zero64(frame.m);
    // The frame's bit 31 is where a `float`'s 24-bit mantissa ends, so the
    // `float`'s biased exponent is the frame's minus the difference in scales.
    let e = frame.e - 896;
    let extra = (1 - e).max(0) as u32;
    let m = shrj64(frame.m, extra);
    let e = e.max(1);
    let mantissa = shr64(m, 31).0;
    let round = bit64(m, 30);
    let sticky = (m.0 & 0x3FFF_FFFF) != 0;
    let increment = round & ((sticky as u32) | (mantissa & 1));
    let mantissa = mantissa + increment;
    let carry = bit(mantissa >= (1 << 24));
    let mantissa = sel_u32(carry, mantissa >> 1, mantissa);
    let e = e + carry as i32;
    let normal = bit(mantissa >= (1 << 23));
    let efield = sel_u32(normal, e as u32, 0);
    let frac = sel_u32(normal, mantissa.wrapping_sub(1 << 23), mantissa);
    let bits = (sign << 31) | ((efield & 0xFF) << 23) | (frac & 0x7F_FFFF);
    let value = sel_u32(bit(efield >= 0xFF), (sign << 31) | (0xFF << 23), bits);
    sel_u32(exact_zero, sign << 31, value)
}

// ── arithmetic ──────────────────────────────────────────────────────────────

/// `a + b`.
pub(crate) fn add(a: Pair, b: Pair) -> Pair {
    let left = unpack(a);
    let right = unpack(b);
    let a_ge = 1 - magnitude_lt(left, right);
    let e_big = sel_u32(a_ge, left.e, right.e);
    let e_small = sel_u32(a_ge, right.e, left.e);
    let same_sign = bit(left.sign == right.sign);
    // Both significands move up ten bits so the sum carries ten guard bits below
    // the implicit bit; the smaller one is then aligned by the exponent
    // difference with everything shifted out jammed.
    let big = shl64(sel_pair(a_ge, left.sig, right.sig), 10);
    let small = shrj64(
        shl64(sel_pair(a_ge, right.sig, left.sig), 10),
        e_big - e_small,
    );
    let aligned = sel_pair(same_sign, add64(big, small), sub64(big, small));
    let mut frame = normalise(
        sel_u32(a_ge, left.sign, right.sign),
        e_big as i32 - 10,
        aligned,
    );
    // An exact cancellation is `+0.0`; `-0.0 + -0.0` keeps the sign.
    frame.sign = sel_u32(
        bit(is_zero64(aligned) != 0),
        left.sign & right.sign,
        frame.sign,
    );
    let finite = round_f64(frame);
    let invalid = is_inf(a) & is_inf(b) & bit(left.sign != right.sign);
    let nan = is_nan(a) | is_nan(b) | invalid;
    let special = sel_pair(nan, CANONICAL_NAN, sel_pair(is_inf(a), a, b));
    sel_pair(nan | is_inf(a) | is_inf(b), special, finite)
}

/// `a × b`.
pub(crate) fn mul(a: Pair, b: Pair) -> Pair {
    let left = unpack(a);
    let right = unpack(b);
    let sign = left.sign ^ right.sign;
    // The exact 106-bit product, from four 32×32 partial products.
    let low = mul32(left.sig.0, right.sig.0);
    let cross1 = mul32(left.sig.1, right.sig.0);
    let cross2 = mul32(left.sig.0, right.sig.1);
    let high = mul32(left.sig.1, right.sig.1);
    // `low + (cross1 + cross2) x 2^32 + high x 2^64`, limb by limb. The
    // significands are at most 53 bits, so every partial product's high word is
    // below 2^22 and the top limb absorbs two carries at most.
    let limb1 = low.1.wrapping_add(cross1.0);
    let carry1 = bit(limb1 < low.1);
    let limb1 = limb1.wrapping_add(cross2.0);
    let carry2 = bit(limb1 < low.1.wrapping_add(cross1.0));
    let partial = cross1.1.wrapping_add(cross2.1);
    let with_high = partial.wrapping_add(high.0);
    let carry3 = bit(with_high < partial);
    let limb2 = with_high.wrapping_add(carry1).wrapping_add(carry2);
    let carry4 = bit(limb2 < with_high);
    let limb3 = high.1.wrapping_add(carry3).wrapping_add(carry4);
    let product: Quad = [low.0, limb1, limb2, limb3];
    let leading = 127 - clz128(product) as i32;
    // Normalise to the frame: down when the product has more than 55 bits, up
    // when it has fewer (two denormal significands), exactly as `normalise`.
    let down = shrj128(product, (leading - 54).max(0) as u32);
    let up = shl64(down, (54 - leading).max(0) as u32);
    let frame = Frame {
        sign,
        // `value = product × 2^(e_a + e_b - 2150)`, normalised to the frame.
        e: left.e as i32 + right.e as i32 - 1075 + leading - 52,
        m: sel_pair(bit(leading >= 54), down, up),
    };
    let finite = round_f64(frame);
    // `0 x inf` is the only invalid case; an infinity wins over a zero, and a
    // NaN wins over both.
    let invalid = (is_inf(a) & is_zero(b)) | (is_zero(a) & is_inf(b));
    let nan = is_nan(a) | is_nan(b) | invalid;
    let extreme = sel_pair(
        is_inf(a) | is_inf(b),
        infinity(sign),
        with_sign((0, 0), sign),
    );
    let special = sel_pair(nan, CANONICAL_NAN, extreme);
    sel_pair(
        nan | is_inf(a) | is_inf(b) | is_zero(a) | is_zero(b),
        special,
        finite,
    )
}

/// `a / b`, correctly rounded.
pub(crate) fn div(a: Pair, b: Pair) -> Pair {
    let left = unpack(a);
    let right = unpack(b);
    // Both significands are normalised to 53 bits first. A denormal's few
    // significant bits would otherwise make the quotient's width unbounded; the
    // exponents follow the shifts.
    let left_shift = 52 - leading64(left.sig);
    let right_shift = 52 - leading64(right.sig);
    let numerator = shl64(left.sig, left_shift.max(0) as u32);
    let denominator = shl64(right.sig, right_shift.max(0) as u32);
    let e = (left.e as i32 - left_shift) - (right.e as i32 - right_shift);
    // 55 restoring steps give `quotient = floor(numerator × 2^55 / denominator)`
    // with three exact guard bits, and a remainder that is the sticky bit.
    // `num / den` is below two because both significands are normalised, so one
    // comparison produces the quotient's integer bit and leaves a remainder below
    // the divisor: the invariant the restoring loop needs.
    let above = 1 - lt64(numerator, denominator);
    let mut remainder = sel_pair(above, sub64(numerator, denominator), numerator);
    let mut quotient: Pair = (above, 0);
    for _ in 0..55 {
        remainder = shl64(remainder, 1);
        quotient = shl64(quotient, 1);
        let subtract = 1 - lt64(remainder, denominator);
        remainder = sel_pair(subtract, sub64(remainder, denominator), remainder);
        quotient = (quotient.0 | subtract, quotient.1);
    }
    let quotient = (quotient.0 | bit(is_zero64(remainder) == 0), quotient.1);
    let sign = left.sign ^ right.sign;
    let leading = leading64(quotient);
    let frame = Frame {
        sign,
        e: e + 1020 + leading - 52,
        m: shrj64(quotient, (leading - 54).max(0) as u32),
    };
    let finite = round_f64(frame);
    // `0 / 0` and `inf / inf` are the invalid cases; a zero dividend or an
    // infinite divisor gives a zero, a finite non-zero dividend over a zero, or
    // an infinite dividend, gives an infinity. NaN wins over all of them.
    let invalid = (is_zero(a) & is_zero(b)) | (is_inf(a) & is_inf(b));
    let nan = is_nan(a) | is_nan(b) | invalid;
    let zero_result = is_zero(a) | is_inf(b);
    let infinite =
        (is_inf(a) & (1 - is_inf(b))) | (is_zero(b) & (1 - is_zero(a)) & (1 - is_inf(a)));
    let special = sel_pair(
        zero_result,
        with_sign((0, 0), sign),
        sel_pair(infinite, infinity(sign), finite),
    );
    let special = sel_pair(nan, CANONICAL_NAN, special);
    sel_pair(nan | zero_result | infinite, special, finite)
}

/// `1.0 / x`.
pub(crate) fn rcp(x: Pair) -> Pair {
    div(ONE, x)
}

/// `min(a, b)`; D3D's rule is that a NaN operand is ignored.
pub(crate) fn min(a: Pair, b: Pair) -> Pair {
    let left = unpack(a);
    let right = unpack(b);
    let less = less_than(left, right);
    let greater = less_than(right, left);
    // Equal magnitudes compare equal, and the smaller of `+0.0`/`-0.0` is the
    // negative one, so the sign is the union of the two.
    let equal = with_sign(a, left.sign | right.sign);
    let ordered = sel_pair(less, a, sel_pair(greater, b, equal));
    let both = is_nan(a) & is_nan(b);
    let nan = sel_pair(both, CANONICAL_NAN, sel_pair(is_nan(b), a, b));
    sel_pair(is_nan(a) | is_nan(b), nan, ordered)
}

/// `max(a, b)`; D3D's rule is that a NaN operand is ignored.
pub(crate) fn max(a: Pair, b: Pair) -> Pair {
    let left = unpack(a);
    let right = unpack(b);
    let less = less_than(left, right);
    let greater = less_than(right, left);
    let equal = with_sign(a, left.sign & right.sign);
    let ordered = sel_pair(greater, a, sel_pair(less, b, equal));
    let both = is_nan(a) & is_nan(b);
    let nan = sel_pair(both, CANONICAL_NAN, sel_pair(is_nan(b), a, b));
    sel_pair(is_nan(a) | is_nan(b), nan, ordered)
}

/// The comparison masks `(equal, less, unordered)` a double comparison produces.
pub(crate) fn compare(a: Pair, b: Pair) -> (u32, u32, u32) {
    let left = unpack(a);
    let right = unpack(b);
    let unordered = is_nan(a) | is_nan(b);
    let both_zero = is_zero64(left.sig) & is_zero64(right.sig);
    let same = bit(left.sign == right.sign)
        & (1 - magnitude_lt(left, right))
        & (1 - magnitude_lt(right, left));
    let equal = (same | both_zero) & (1 - unordered);
    let less = less_than(left, right) & (1 - unordered);
    (equal * u32::MAX, less * u32::MAX, unordered * u32::MAX)
}

// ── conversions ─────────────────────────────────────────────────────────────

/// A double as a `float`, rounded to nearest-even.
pub(crate) fn to_f32(x: Pair) -> u32 {
    let value = unpack(x);
    let finite = round_f32(normalise(value.sign, value.e as i32, value.sig));
    let special = sel_u32(is_inf(x), (value.sign << 31) | (0xFF << 23), 0x7FC0_0000);
    sel_u32(is_nan(x) | is_inf(x), special, finite)
}

/// A `float` as a double; every `float` is exactly a double.
pub(crate) fn from_f32(x: u32) -> Pair {
    let sign = x >> 31;
    let efield = (x >> 23) & 0xFF;
    let frac = x & 0x7F_FFFF;
    let sig = sel_u32(bit(efield == 0), frac, frac | (1 << 23));
    let e = efield.max(1) as i32;
    let finite = round_f64(normalise(sign, e + 925, (sig, 0)));
    let special = sel_pair(bit(frac != 0), CANONICAL_NAN, infinity(sign));
    sel_pair(bit(efield == 0xFF), special, finite)
}

/// A signed integer as a double; every `i32` is exact.
pub(crate) fn from_i32(x: u32) -> Pair {
    let negative = bit((x >> 31) != 0);
    let magnitude = sel_u32(negative, 0u32.wrapping_sub(x), x);
    round_f64(normalise(negative, 1075, (magnitude, 0)))
}

/// An unsigned integer as a double; every `u32` is exact.
pub(crate) fn from_u32(x: u32) -> Pair {
    round_f64(normalise(0, 1075, (x, 0)))
}

/// The integer part of `x`'s magnitude, truncated towards zero.
fn magnitude_of(x: Pair) -> Pair {
    let value = unpack(x);
    let shift = 1075 - value.e as i32;
    let down = shr64(value.sig, shift.max(0) as u32);
    // A significand is at least 2^52, so a shift of twelve bits already fills the
    // 64-bit magnitude; anything larger is clamped rather than shifted into
    // nothing, which the saturation tests would then read as "fits".
    let room = (-shift).clamp(0, 63) as u32;
    let wide = shl64(value.sig, room);
    let up = sel_pair(bit(-shift >= 12), (u32::MAX, u32::MAX), wide);
    sel_pair(bit(shift > 0), down, up)
}

/// A double as a signed integer, truncated towards zero and saturating.
pub(crate) fn to_i32(x: Pair) -> u32 {
    let value = unpack(x);
    let magnitude = magnitude_of(x);
    let negative = sel_u32(
        bit(lt64((0x8000_0000, 0), magnitude) != 0),
        0x8000_0000,
        0u32.wrapping_sub(magnitude.0),
    );
    let positive = sel_u32(
        bit(lt64((0x7FFF_FFFF, 0), magnitude) != 0),
        0x7FFF_FFFF,
        magnitude.0,
    );
    let finite = sel_u32(value.sign, negative, positive);
    let saturated = sel_u32(value.sign, 0x8000_0000, 0x7FFF_FFFF);
    sel_u32(
        is_nan(x) | is_inf(x),
        sel_u32(is_nan(x), 0, saturated),
        finite,
    )
}

/// A double as an unsigned integer, truncated towards zero and saturating.
pub(crate) fn to_u32(x: Pair) -> u32 {
    let value = unpack(x);
    let magnitude = magnitude_of(x);
    let finite = sel_u32(
        value.sign,
        0,
        sel_u32(
            bit(lt64((u32::MAX, 0), magnitude) != 0),
            u32::MAX,
            magnitude.0,
        ),
    );
    let saturated = sel_u32(value.sign, 0, u32::MAX);
    sel_u32(
        is_nan(x) | is_inf(x),
        sel_u32(is_nan(x), 0, saturated),
        finite,
    )
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// A `Pair` as the `f64` with those bits.
    fn to_f64(value: Pair) -> f64 {
        f64::from_bits((u64::from(value.1) << 32) | u64::from(value.0))
    }

    /// An `f64` as its two lanes.
    fn from_f64(value: f64) -> Pair {
        let bits = value.to_bits();
        (bits as u32, (bits >> 32) as u32)
    }

    /// The canonical NaN stands in for every NaN payload, so tests can compare
    /// bit patterns.
    fn canonical(value: f64) -> f64 {
        if value.is_nan() { f64::NAN } else { value }
    }

    /// The double `value` as the two lanes canonical NaN normalisation implies.
    fn expected(value: f64) -> Pair {
        from_f64(canonical(value))
    }

    /// A fixed-seed xorshift, so the "random" patterns are reproducible and need
    /// no dependency.
    struct XorShift(u64);

    impl XorShift {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn pair(&mut self) -> Pair {
            let bits = self.next();
            (bits as u32, (bits >> 32) as u32)
        }
    }

    /// The doubles every operation is checked against first: zeros, denormals,
    /// the normal boundaries, infinities, NaNs, and the halfway cases rounding
    /// has to get right.
    fn edge_cases() -> Vec<f64> {
        let mut cases = vec![
            0.0,
            -0.0,
            1.0,
            -1.0,
            2.0,
            0.5,
            -0.5,
            0.1,
            3.0,
            1.5,
            -1.5,
            10.0,
            f64::MIN_POSITIVE,
            -f64::MIN_POSITIVE,
            f64::MAX,
            -f64::MAX,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            // Denormals: the smallest, the largest, and one in the middle.
            f64::from_bits(1),
            f64::from_bits(0x000F_FFFF_FFFF_FFFF),
            f64::from_bits(0x0008_0000_0000_0000),
            -f64::from_bits(1),
            // The largest finite and the smallest normal, i.e. where the
            // exponent field changes.
            f64::from_bits(0x7FEF_FFFF_FFFF_FFFF),
            f64::from_bits(0x0010_0000_0000_0000),
            // Halfway: 1 + 2^-53 (ties to even, stays 1) and 1 + 3×2^-53.
            f64::from_bits(0x3FF0_0000_0000_0001),
            f64::from_bits(0x3FF0_0000_0000_0003),
            // 1 - 2^-53, the halfway point below 1.
            f64::from_bits(0x3FEF_FFFF_FFFF_FFFF),
            // A denormal halfway point, and 2^53 + 1 (not representable).
            f64::from_bits(0x0000_0000_0000_0001),
            9_007_199_254_740_992.0,
            9_007_199_254_740_993.0,
            1.0e308,
            -1.0e308,
            1.0e-308,
            -1.0e-308,
            1.0e-320,
        ];
        // Every power of two across the exponent range, spanning denormal,
        // normal and overflow-adjacent scales.
        for exponent in -1070i32..=1020 {
            cases.push(f64::from_bits(
                (u64::try_from(exponent + 1075).unwrap_or(0) & 0x7FF) << 52 | 0x0010_0000_0000_0000,
            ));
        }
        cases
    }

    /// Every binary operation, checked against native `f64` over the edge cases
    /// and a few thousand random bit patterns.
    #[test]
    fn arithmetic_matches_native_doubles() {
        let mut random = XorShift(0x1234_5678_9ABC_DEF1);
        let mut patterns = edge_cases()
            .into_iter()
            .map(from_f64)
            .collect::<Vec<Pair>>();
        for _ in 0..1500 {
            patterns.push(random.pair());
        }
        // Patterns that differ only in the low significand bit are where rounding
        // and cancellation are decided, so the random set is paired with them.
        for pattern in patterns.clone() {
            patterns.push((pattern.0 ^ 1, pattern.1));
            patterns.push((pattern.0, pattern.1 ^ 0x0010_0000));
        }

        let mut checked = 0usize;
        for &left in &patterns {
            let a = to_f64(left);
            for &right in &patterns.iter().take(64).copied().collect::<Vec<_>>() {
                let b = to_f64(right);
                checked += 1;
                assert_eq!(
                    add(left, right),
                    expected(a + b),
                    "dadd {a:?} ({left:08X?}) + {b:?} ({right:08X?})"
                );
                assert_eq!(
                    mul(left, right),
                    expected(a * b),
                    "dmul {a:?} ({left:08X?}) * {b:?} ({right:08X?})"
                );
                assert_eq!(
                    div(left, right),
                    expected(a / b),
                    "ddiv {a:?} ({left:08X?}) / {b:?} ({right:08X?})"
                );
            }
        }
        assert!(checked >= 25_000, "only {checked} pairs were compared");
    }

    /// `rcp`, `min` and `max` against their definitions.
    #[test]
    fn reciprocal_extremes_and_order_match_native_doubles() {
        let mut random = XorShift(0x0BAD_C0DE_DEAD_BEEF);
        let mut patterns = edge_cases()
            .into_iter()
            .map(from_f64)
            .collect::<Vec<Pair>>();
        for _ in 0..2000 {
            patterns.push(random.pair());
        }
        let mut checked = 0usize;
        for &value in &patterns {
            let a = to_f64(value);
            checked += 1;
            assert_eq!(rcp(value), expected(1.0 / a), "drcp {a:?} ({value:08X?})");
        }
        for &left in &patterns {
            let a = to_f64(left);
            for &right in patterns.iter().take(48) {
                let b = to_f64(right);
                checked += 1;
                assert_eq!(
                    min(left, right),
                    expected(native_min(a, b)),
                    "dmin {a:?} {b:?}"
                );
                assert_eq!(
                    max(left, right),
                    expected(native_max(a, b)),
                    "dmax {a:?} {b:?}"
                );
            }
        }
        assert!(checked >= 2_000, "only {checked} operands were compared");
    }

    /// IEEE `minNum` with the sign rule for equal zeros, written out rather than
    /// taken from `f64::min`, whose sign for `±0` is not specified.
    fn native_min(a: f64, b: f64) -> f64 {
        if a.is_nan() {
            return b;
        }
        if b.is_nan() {
            return a;
        }
        if a == 0.0 && b == 0.0 {
            // The smaller of `+0.0` and `-0.0` is the negative one.
            return f64::from_bits(a.to_bits() | b.to_bits());
        }
        if a < b { a } else { b }
    }

    /// As [`native_min`], for the maximum.
    fn native_max(a: f64, b: f64) -> f64 {
        if a.is_nan() {
            return b;
        }
        if b.is_nan() {
            return a;
        }
        if a == 0.0 && b == 0.0 {
            // The larger of `+0.0` and `-0.0` is the positive one.
            return f64::from_bits(a.to_bits() & b.to_bits());
        }
        if a > b { a } else { b }
    }

    /// Comparisons, including the NaN answers, as lane masks.
    #[test]
    fn comparisons_match_ieee() {
        let mut random = XorShift(0xFEED_FACE_CAFE_1234);
        let mut patterns = edge_cases()
            .into_iter()
            .map(from_f64)
            .collect::<Vec<Pair>>();
        for _ in 0..1200 {
            patterns.push(random.pair());
        }
        let mut checked = 0usize;
        for &left in &patterns {
            let a = to_f64(left);
            for &right in patterns.iter().take(40) {
                let b = to_f64(right);
                checked += 1;
                let (equal, less, unordered) = compare(left, right);
                assert_eq!(equal != 0, a == b, "deq {a:?} {b:?}");
                assert_eq!(less != 0, a < b, "dlt {a:?} {b:?}");
                assert_eq!(uniform(unordered), a.is_nan() || b.is_nan());
                // `dne` and `dge` are the complements the lowering composes.
                assert_eq!(equal == 0, a != b, "dne {a:?} {b:?}");
                assert_eq!(!uniform(less | unordered), a >= b, "dge {a:?} {b:?}");
                // A mask is all-ones or zero, never anything between.
                assert!(equal == 0 || equal == u32::MAX, "deq mask {equal:08X}");
            }
        }
        assert!(checked >= 1_000, "only {checked} pairs were compared");
    }

    /// Whether a lane mask is set.
    fn uniform(mask: u32) -> bool {
        mask == u32::MAX
    }

    /// `dtof`, `ftod`, `dtoi`, `dtou`, `itod` and `utod` against Rust's own
    /// conversions, which are IEEE round-to-nearest for the float cases and
    /// saturating for the integer ones.
    #[test]
    fn conversions_match_native() {
        let mut random = XorShift(0x1357_9BDF_2468_ACE0);
        let mut patterns = edge_cases()
            .into_iter()
            .map(from_f64)
            .collect::<Vec<Pair>>();
        for _ in 0..1500 {
            patterns.push(random.pair());
            // A random `float` too, so `ftod` sees denormals of its own.
            let bits = random.next() as u32;
            patterns.push(from_f32(bits));
        }
        let mut checked = 0usize;
        for &value in &patterns {
            let a = to_f64(value);
            checked += 1;
            let narrow = to_f32(value);
            let native = a as f32;
            let native_bits = if native.is_nan() {
                f32::NAN.to_bits()
            } else {
                native.to_bits()
            };
            assert_eq!(narrow, native_bits, "dtof {a:?} ({value:08X?})");
            assert_eq!(to_i32(value), a as i32 as u32, "dtoi {a:?}");
            assert_eq!(to_u32(value), a as u32, "dtou {a:?}");
        }
        for _ in 0..2000 {
            let bits = random.next() as u32;
            let source = f32::from_bits(bits);
            let doubled = from_f32(bits);
            let native = if source.is_nan() {
                f64::NAN
            } else {
                f64::from(source)
            };
            assert_eq!(from_f64(native), doubled, "ftod {source:?} ({bits:08X})");
            let integer = bits as i32;
            assert_eq!(
                from_i32(bits),
                from_f64(f64::from(integer)),
                "itod {integer}"
            );
            assert_eq!(from_u32(bits), from_f64(f64::from(bits)), "utod {bits}");
            checked += 1;
        }
        assert!(checked >= 1_500, "only {checked} values were converted");
    }

    /// The 64-bit primitives, against Rust's own `u64`.
    #[test]
    fn the_limb_primitives_match_u64() {
        let mut random = XorShift(0x2468_ACE0_1357_9BDF);
        for _ in 0..4000 {
            let a = random.pair();
            let b = random.pair();
            let wide_a = (u64::from(a.1) << 32) | u64::from(a.0);
            let wide_b = (u64::from(b.1) << 32) | u64::from(b.0);
            let shift = (random.next() % 80) as u32;
            assert_eq!(add64(a, b), from_u64(wide_a.wrapping_add(wide_b)));
            assert_eq!(sub64(a, b), from_u64(wide_a.wrapping_sub(wide_b)));
            assert_eq!(lt64(a, b) != 0, wide_a < wide_b);
            assert_eq!(
                shl64(a, shift),
                from_u64(if shift < 64 { wide_a << shift } else { 0 })
            );
            assert_eq!(
                shr64(a, shift),
                from_u64(if shift < 64 { wide_a >> shift } else { 0 })
            );
            assert_eq!(clz64(a), wide_a.leading_zeros(), "clz64 of {a:08X?}");
            // The jam bit is exact when nothing was dropped, and otherwise only
            // ever says "something was".
            let jammed = shrj64(a, shift);
            let plain = from_u64(if shift < 64 { wide_a >> shift } else { 0 });
            let dropped = if shift == 0 {
                0
            } else if shift >= 64 {
                wide_a
            } else {
                wide_a & ((1u64 << shift) - 1)
            };
            let expect_jam = u64::from(jammed.0 & 1);
            if plain.0 & 1 == 0 {
                assert_eq!(
                    expect_jam,
                    u64::from(dropped != 0),
                    "shrj64 of {a:08X?} by {shift}"
                );
                assert_eq!((jammed.0 & !1, jammed.1), (plain.0 & !1, plain.1));
            } else {
                assert_eq!((jammed.0, jammed.1), (plain.0, plain.1));
            }
        }
    }

    /// A `u64` as two lanes.
    fn from_u64(value: u64) -> Pair {
        (value as u32, (value >> 32) as u32)
    }
}
