//! The 64-bit and rounding primitives the double operations are built from.
//!
//! Every function here is one of [`super::super::super::double`]'s plain Rust
//! helpers, emitted as Metal: same name, same steps, same order. They are Metal
//! functions rather than inlined expressions because each is called from several
//! operations, and because reading them beside the reference model is how the two
//! are kept in step.

use naga::{Arena, Function, Handle, MathFunction};

use super::super::types::Types;
use super::define;

/// The primitives, in build order: every callee is built before its caller.
#[derive(Clone, Copy)]
pub(super) struct Limb {
    pub(super) add64: Handle<Function>,
    pub(super) sub64: Handle<Function>,
    pub(super) lt64: Handle<Function>,
    pub(super) is_zero64: Handle<Function>,
    pub(super) shl64: Handle<Function>,
    pub(super) shr64: Handle<Function>,
    pub(super) shrj64: Handle<Function>,
    pub(super) clz64: Handle<Function>,
    pub(super) mul32: Handle<Function>,
    pub(super) clz128: Handle<Function>,
    pub(super) shrj128: Handle<Function>,
    pub(super) unpack: Handle<Function>,
    pub(super) is_nan: Handle<Function>,
    pub(super) is_inf: Handle<Function>,
    pub(super) is_zero: Handle<Function>,
    pub(super) with_sign: Handle<Function>,
    pub(super) infinity: Handle<Function>,
    pub(super) magnitude_lt: Handle<Function>,
    pub(super) less: Handle<Function>,
    pub(super) normalise: Handle<Function>,
    pub(super) round64: Handle<Function>,
    pub(super) round32: Handle<Function>,
}

/// Build every primitive into `functions`.
pub(super) fn build(types: &Types, functions: &mut Arena<Function>) -> Limb {
    let (u32_ty, i32_ty, vec2u, vec4u) = (types.u32, types.i32, types.vec2u, types.vec4u);

    let add64 = define(
        types,
        functions,
        "wie_add64",
        &[vec2u, vec2u],
        Some(vec2u),
        |b| {
            let (a0, a1) = b.pair_argument(0);
            let (c0, c1) = b.pair_argument(1);
            let lo = b.add(a0, c0);
            let carry = b.as_u32(b.less(lo, a0));
            let hi = b.add(b.add(a1, c1), carry);
            Some(b.pair_value((lo, hi)))
        },
    );
    let sub64 = define(
        types,
        functions,
        "wie_sub64",
        &[vec2u, vec2u],
        Some(vec2u),
        |b| {
            let (a0, a1) = b.pair_argument(0);
            let (c0, c1) = b.pair_argument(1);
            let lo = b.sub(a0, c0);
            let borrow = b.as_u32(b.less(a0, c0));
            let hi = b.sub(b.sub(a1, c1), borrow);
            Some(b.pair_value((lo, hi)))
        },
    );
    let lt64 = define(
        types,
        functions,
        "wie_lt64",
        &[vec2u, vec2u],
        Some(u32_ty),
        |b| {
            let (a0, a1) = b.pair_argument(0);
            let (c0, c1) = b.pair_argument(1);
            let hi_equal = b.as_u32(b.equal(a1, c1));
            let lo_less = b.as_u32(b.less(a0, c0));
            let hi_less = b.as_u32(b.less(a1, c1));
            Some(b.select_flag(hi_equal, lo_less, hi_less))
        },
    );
    let is_zero64 = define(
        types,
        functions,
        "wie_is_zero64",
        &[vec2u],
        Some(u32_ty),
        |b| {
            let (a0, a1) = b.pair_argument(0);
            let both = b.or(a0, a1);
            let zero = b.u32_lit(0);
            Some(b.as_u32(b.equal(both, zero)))
        },
    );
    let shr64 = define(
        types,
        functions,
        "wie_shr64",
        &[vec2u, u32_ty],
        Some(vec2u),
        |b| {
            let (a0, a1) = b.pair_argument(0);
            let amount = b.argument(1);
            let amount = b.math(MathFunction::Min, amount, Some(b.u32_lit(64)));
            let thirty_one = b.u32_lit(31);
            let thirty_two = b.u32_lit(32);
            let shift = b.and(amount, thirty_one);
            let wide = b.as_u32(b.greater_equal(amount, thirty_two));
            let counter = b.and(b.sub(thirty_two, shift), thirty_one);
            // A shift of zero must not carry the other limb in: `32 - 0` wraps to
            // 0, and `a * 2^0` would OR the high limb into the low one.
            let carry = b.select_flag(
                b.as_u32(b.equal(shift, b.u32_lit(0))),
                b.u32_lit(0),
                b.shl(a1, counter),
            );
            let shifted_lo = b.shr(a0, shift);
            let shifted_hi = b.shr(a1, shift);
            let hi = b.select_flag(wide, b.u32_lit(0), shifted_hi);
            let lo = b.select_flag(wide, shifted_hi, b.or(shifted_lo, carry));
            let beyond = b.as_u32(b.greater_equal(amount, b.u32_lit(64)));
            Some(b.pair_value((
                b.select_flag(beyond, b.u32_lit(0), lo),
                b.select_flag(beyond, b.u32_lit(0), hi),
            )))
        },
    );
    let shl64 = define(
        types,
        functions,
        "wie_shl64",
        &[vec2u, u32_ty],
        Some(vec2u),
        |b| {
            let (a0, a1) = b.pair_argument(0);
            let amount = b.argument(1);
            let amount = b.math(MathFunction::Min, amount, Some(b.u32_lit(64)));
            let thirty_one = b.u32_lit(31);
            let thirty_two = b.u32_lit(32);
            let shift = b.and(amount, thirty_one);
            let wide = b.as_u32(b.greater_equal(amount, thirty_two));
            let counter = b.and(b.sub(thirty_two, shift), thirty_one);
            // As in `shr64`: the zero shift's wrapped counter would carry the low
            // limb into the high one.
            let carry = b.select_flag(
                b.as_u32(b.equal(shift, b.u32_lit(0))),
                b.u32_lit(0),
                b.shr(a0, counter),
            );
            let shifted_lo = b.shl(a0, shift);
            let shifted_hi = b.shl(a1, shift);
            let lo = b.select_flag(wide, b.u32_lit(0), shifted_lo);
            let hi = b.select_flag(wide, shifted_lo, b.or(shifted_hi, carry));
            let beyond = b.as_u32(b.greater_equal(amount, b.u32_lit(64)));
            Some(b.pair_value((
                b.select_flag(beyond, b.u32_lit(0), lo),
                b.select_flag(beyond, b.u32_lit(0), hi),
            )))
        },
    );
    let shrj64 = define(
        types,
        functions,
        "wie_shrj64",
        &[vec2u, u32_ty],
        Some(vec2u),
        |b| {
            let (a0, a1) = b.pair_argument(0);
            let amount = b.argument(1);
            let quotient = b.call_pair(shr64, vec![b.pair_value((a0, a1)), amount]);
            let thirty_one = b.u32_lit(31);
            let mask = b.shl(b.u32_lit(1), b.and(amount, thirty_one));
            let mask = b.sub(mask, b.u32_lit(1));
            let mask = b.select_flag(
                b.as_u32(b.greater_equal(amount, b.u32_lit(32))),
                b.u32_lit(u32::MAX),
                mask,
            );
            let low = b.and(a0, mask);
            let above = b.select_flag(
                b.as_u32(b.greater_equal(amount, b.u32_lit(64))),
                a1,
                b.u32_lit(0),
            );
            let jam = b.as_u32(b.nz(b.or(low, above)));
            Some(b.pair_value((b.or(quotient.0, jam), quotient.1)))
        },
    );
    let clz64 = define(types, functions, "wie_clz64", &[vec2u], Some(u32_ty), |b| {
        let (a0, a1) = b.pair_argument(0);
        let hi_zero = b.as_u32(b.equal(a1, b.u32_lit(0)));
        let low = b.add(b.u32_lit(32), b.clz32(a0));
        let high = b.clz32(a1);
        Some(b.select_flag(hi_zero, low, high))
    });
    let mul32 = define(
        types,
        functions,
        "wie_mul32",
        &[u32_ty, u32_ty],
        Some(vec2u),
        |b| {
            let a = b.argument(0);
            let c = b.argument(1);
            let mask = b.u32_lit(0xFFFF);
            let sixteen = b.u32_lit(16);
            let t0 = b.mul(b.and(a, mask), b.and(c, mask));
            let t1 = b.mul(b.shr(a, sixteen), b.and(c, mask));
            let t2 = b.mul(b.and(a, mask), b.shr(c, sixteen));
            let t3 = b.mul(b.shr(a, sixteen), b.shr(c, sixteen));
            let mid = b.add(b.add(b.shr(t0, sixteen), b.and(t1, mask)), b.and(t2, mask));
            let lo = b.or(b.and(t0, mask), b.shl(mid, sixteen));
            let hi = b.add(
                b.add(b.add(t3, b.shr(t1, sixteen)), b.shr(t2, sixteen)),
                b.shr(mid, sixteen),
            );
            Some(b.pair_value((lo, hi)))
        },
    );
    let bit64 = define(
        types,
        functions,
        "wie_bit64",
        &[vec2u, u32_ty],
        Some(u32_ty),
        |b| {
            let value = b.pair_value(b.pair_argument(0));
            let amount = b.argument(1);
            let shifted = b.call_pair(shr64, vec![value, amount]);
            Some(b.and(shifted.0, b.u32_lit(1)))
        },
    );
    let clz128 = define(
        types,
        functions,
        "wie_clz128",
        &[vec4u],
        Some(u32_ty),
        |b| {
            let a = b.argument(0);
            let l0 = b.lane(a, 0);
            let l1 = b.lane(a, 1);
            let l2 = b.lane(a, 2);
            let l3 = b.lane(a, 3);
            let low = b.add(b.u32_lit(96), b.clz32(l0));
            let b1 = b.add(b.u32_lit(64), b.clz32(l1));
            let b2 = b.add(b.u32_lit(32), b.clz32(l2));
            let high = b.clz32(l3);
            let inner = b.select_flag(b.as_u32(b.nz(l1)), b1, low);
            let inner = b.select_flag(b.as_u32(b.nz(l2)), b2, inner);
            Some(b.select_flag(b.as_u32(b.nz(l3)), high, inner))
        },
    );
    let shrj128 = define(
        types,
        functions,
        "wie_shrj128",
        &[vec4u, u32_ty],
        Some(vec2u),
        |b| {
            let a = b.argument(0);
            let amount = b.argument(1);
            let amount = b.math(MathFunction::Min, amount, Some(b.u32_lit(95)));
            let word = b.shr(amount, b.u32_lit(5));
            let thirty_one = b.u32_lit(31);
            let shift = b.and(amount, thirty_one);
            let counter = b.and(b.sub(b.u32_lit(32), shift), thirty_one);
            let zero = b.u32_lit(0);
            let l0 = b.lane(a, 0);
            let l1 = b.lane(a, 1);
            let l2 = b.lane(a, 2);
            let l3 = b.lane(a, 3);
            let word0 = b.as_u32(b.equal(word, zero));
            let word1 = b.as_u32(b.equal(word, b.u32_lit(1)));
            let word2 = b.as_u32(b.equal(word, b.u32_lit(2)));
            let word3 = b.as_u32(b.equal(word, b.u32_lit(3)));
            // `a[word]`, `a[word + 1]` and `a[word + 2]`, zero past the last limb —
            // the reference model's `pick`.
            let pick0 = b.select_flag(
                word0,
                l0,
                b.select_flag(word1, l1, b.select_flag(word2, l2, l3)),
            );
            let pick1 = b.select_flag(
                word0,
                l1,
                b.select_flag(word1, l2, b.select_flag(word2, l3, zero)),
            );
            let pick2 = b.select_flag(word0, l2, b.select_flag(word1, l3, zero));
            let shift_zero = b.as_u32(b.equal(shift, zero));
            let down = b.select_flag(
                shift_zero,
                pick0,
                b.or(b.shr(pick0, shift), b.shl(pick1, counter)),
            );
            let up = b.select_flag(
                shift_zero,
                pick1,
                b.or(b.shr(pick1, shift), b.shl(pick2, counter)),
            );
            let low_mask = b.sub(b.shl(b.u32_lit(1), shift), b.u32_lit(1));
            let below = b.or(
                b.or(
                    b.select_flag(b.as_u32(b.nz(word)), l0, zero),
                    b.select_flag(b.or(word1, b.or(word2, word3)), l1, zero),
                ),
                b.or(
                    b.select_flag(b.or(word2, word3), l2, zero),
                    b.and(pick0, low_mask),
                ),
            );
            let jam = b.as_u32(b.nz(below));
            Some(b.pair_value((b.or(down, jam), up)))
        },
    );
    let unpack = define(types, functions, "wie_unpack", &[vec2u], Some(vec4u), |b| {
        let (lo, hi) = b.pair_argument(0);
        let efield = b.and(b.shr(hi, b.u32_lit(20)), b.u32_lit(0x7FF));
        let sign = b.shr(hi, b.u32_lit(31));
        let e = b.max_unsigned(efield, b.u32_lit(1));
        let frac = b.and(hi, b.u32_lit(0xF_FFFF));
        let implicit = b.select_flag(
            b.as_u32(b.equal(efield, b.u32_lit(0))),
            b.u32_lit(0),
            b.u32_lit(1 << 20),
        );
        Some(b.compose(types.vec4u, vec![sign, e, lo, b.or(frac, implicit)]))
    });
    let is_nan = define(
        types,
        functions,
        "wie_is_nan",
        &[vec2u],
        Some(u32_ty),
        |b| {
            let (lo, hi) = b.pair_argument(0);
            let efield = b.and(b.shr(hi, b.u32_lit(20)), b.u32_lit(0x7FF));
            let all = b.or(lo, b.and(hi, b.u32_lit(0xF_FFFF)));
            let special = b.as_u32(b.equal(efield, b.u32_lit(0x7FF)));
            let payload = b.as_u32(b.not_equal(all, b.u32_lit(0)));
            Some(b.and(special, payload))
        },
    );
    let is_inf = define(
        types,
        functions,
        "wie_is_inf",
        &[vec2u],
        Some(u32_ty),
        |b| {
            let (lo, hi) = b.pair_argument(0);
            let efield = b.and(b.shr(hi, b.u32_lit(20)), b.u32_lit(0x7FF));
            let all = b.or(lo, b.and(hi, b.u32_lit(0xF_FFFF)));
            let special = b.as_u32(b.equal(efield, b.u32_lit(0x7FF)));
            let empty = b.as_u32(b.equal(all, b.u32_lit(0)));
            Some(b.and(special, empty))
        },
    );
    let is_zero = define(
        types,
        functions,
        "wie_is_zero",
        &[vec2u],
        Some(u32_ty),
        |b| {
            let (lo, hi) = b.pair_argument(0);
            let magnitude = b.or(lo, b.and(hi, b.u32_lit(0x7FFF_FFFF)));
            Some(b.as_u32(b.equal(magnitude, b.u32_lit(0))))
        },
    );
    let with_sign = define(
        types,
        functions,
        "wie_with_sign",
        &[vec2u, u32_ty],
        Some(vec2u),
        |b| {
            let (lo, hi) = b.pair_argument(0);
            let sign = b.argument(1);
            let magnitude = b.and(hi, b.u32_lit(0x7FFF_FFFF));
            let hi = b.or(magnitude, b.shl(sign, b.u32_lit(31)));
            Some(b.pair_value((lo, hi)))
        },
    );
    let infinity = define(
        types,
        functions,
        "wie_infinity",
        &[u32_ty],
        Some(vec2u),
        |b| {
            let sign = b.argument(0);
            let hi = b.or(b.shl(sign, b.u32_lit(31)), b.u32_lit(0x7FF << 20));
            Some(b.pair_value((b.u32_lit(0), hi)))
        },
    );
    let magnitude_lt = define(
        types,
        functions,
        "wie_magnitude_lt",
        &[vec4u, vec4u],
        Some(u32_ty),
        |b| {
            let left = b.argument(0);
            let right = b.argument(1);
            let l_e = b.lane(left, 1);
            let r_e = b.lane(right, 1);
            let l_sig = b.pair_value((b.lane(left, 2), b.lane(left, 3)));
            let r_sig = b.pair_value((b.lane(right, 2), b.lane(right, 3)));
            let equal = b.as_u32(b.equal(l_e, r_e));
            let low = b.call_u32(lt64, vec![l_sig, r_sig]);
            let high = b.as_u32(b.less(l_e, r_e));
            Some(b.select_flag(equal, low, high))
        },
    );
    let less = define(
        types,
        functions,
        "wie_less",
        &[vec4u, vec4u],
        Some(u32_ty),
        |b| {
            let left = b.argument(0);
            let right = b.argument(1);
            let l_sign = b.lane(left, 0);
            let r_sign = b.lane(right, 0);
            let l_sig = b.pair_value((b.lane(left, 2), b.lane(left, 3)));
            let r_sig = b.pair_value((b.lane(right, 2), b.lane(right, 3)));
            let both_zero = b.and(
                b.call_u32(is_zero64, vec![l_sig]),
                b.call_u32(is_zero64, vec![r_sig]),
            );
            let positives = b.call_u32(magnitude_lt, vec![left, right]);
            let negatives = b.call_u32(magnitude_lt, vec![right, left]);
            let zero_sign = b.as_u32(b.equal(l_sign, b.u32_lit(0)));
            let ordered = b.select_flag(zero_sign, positives, negatives);
            let mixed = b.and(
                b.as_u32(b.equal(l_sign, b.u32_lit(1))),
                b.complement(both_zero),
            );
            let same = b.as_u32(b.equal(l_sign, r_sign));
            Some(b.select_flag(same, ordered, mixed))
        },
    );
    let normalise = define(
        types,
        functions,
        "wie_normalise",
        &[u32_ty, i32_ty, vec2u],
        Some(vec4u),
        |b| {
            let sign = b.argument(0);
            let e = b.argument(1);
            let value = b.pair_value(b.pair_argument(2));
            let leading = b.sub(b.i32_lit(63), b.as_signed(b.call_u32(clz64, vec![value])));
            let shift = b.sub(leading, b.i32_lit(54));
            let zero = b.i32_lit(0);
            let down_amount = b.as_unsigned(b.max_signed(shift, zero));
            let up_amount = b.as_unsigned(b.max_signed(b.sub(zero, shift), zero));
            let down = b.call_pair(shrj64, vec![value, down_amount]);
            let up = b.call_pair(shl64, vec![value, up_amount]);
            let positive = b.as_u32(b.greater_equal(shift, b.i32_lit(1)));
            let m = b.select_pair(positive, down, up);
            let e = b.sub(b.add(e, leading), b.i32_lit(52));
            Some(b.compose(types.vec4u, vec![sign, b.as_unsigned(e), m.0, m.1]))
        },
    );
    let round64 = define(
        types,
        functions,
        "wie_round64",
        &[u32_ty, i32_ty, vec2u],
        Some(vec2u),
        |b| {
            let sign = b.argument(0);
            let e = b.argument(1);
            let value = b.pair_value(b.pair_argument(2));
            let exact_zero = b.call_u32(is_zero64, vec![value]);
            let one = b.i32_lit(1);
            let extra = b.as_unsigned(b.max_signed(b.sub(one, e), b.i32_lit(0)));
            let m = b.call_pair(shrj64, vec![value, extra]);
            let e = b.max_signed(e, one);
            let m_value = b.pair_value(m);
            let mantissa = b.call_pair(shr64, vec![m_value, b.u32_lit(2)]);
            let one_u = b.u32_lit(1);
            let zero_u = b.u32_lit(0);
            let round = b.call_u32(bit64, vec![m_value, one_u]);
            let sticky = b.call_u32(bit64, vec![m_value, zero_u]);
            let increment = b.and(round, b.or(sticky, b.and(mantissa.0, one_u)));
            let rounded = b.call_pair(
                add64,
                vec![b.pair_value(mantissa), b.pair_value((increment, zero_u))],
            );
            let carry = b.call_u32(bit64, vec![b.pair_value(rounded), b.u32_lit(53)]);
            let shifted = (
                b.or(b.shl(rounded.1, b.u32_lit(31)), b.shr(rounded.0, one_u)),
                b.shr(rounded.1, one_u),
            );
            let mantissa = b.select_pair(carry, shifted, rounded);
            let e = b.add(e, b.as_signed(carry));
            let normal = b.call_u32(bit64, vec![b.pair_value(mantissa), b.u32_lit(52)]);
            let efield = b.select_flag(normal, b.as_unsigned(e), zero_u);
            let implicit = b.pair_value((zero_u, b.u32_lit(1 << 20)));
            let fraction = b.call_pair(sub64, vec![b.pair_value(mantissa), implicit]);
            let frac = b.select_pair(normal, fraction, mantissa);
            let sign_bits = b.shl(sign, b.u32_lit(31));
            let finite = (
                frac.0,
                b.or(b.or(sign_bits, b.shl(efield, b.u32_lit(20))), frac.1),
            );
            let infinite = b.as_u32(b.greater_equal(efield, b.u32_lit(0x7FF)));
            let value = b.select_pair(infinite, b.call_pair(infinity, vec![sign]), finite);
            let zero = (zero_u, sign_bits);
            Some(b.pair_value(b.select_pair(exact_zero, zero, value)))
        },
    );
    let round32 = define(
        types,
        functions,
        "wie_round32",
        &[u32_ty, i32_ty, vec2u],
        Some(u32_ty),
        |b| {
            let sign = b.argument(0);
            let e = b.argument(1);
            let value = b.pair_value(b.pair_argument(2));
            let exact_zero = b.call_u32(is_zero64, vec![value]);
            let e = b.sub(e, b.i32_lit(896));
            let one = b.i32_lit(1);
            let extra = b.as_unsigned(b.max_signed(b.sub(one, e), b.i32_lit(0)));
            let m = b.call_pair(shrj64, vec![value, extra]);
            let e = b.max_signed(e, one);
            let m_value = b.pair_value(m);
            let mantissa = b.call_pair(shr64, vec![m_value, b.u32_lit(31)]);
            let one_u = b.u32_lit(1);
            let zero_u = b.u32_lit(0);
            let round = b.call_u32(bit64, vec![m_value, b.u32_lit(30)]);
            // Every bit below the round bit, so a tie is decided by the parity.
            let below = b.and(m.0, b.u32_lit(0x3FFF_FFFF));
            let sticky = b.as_u32(b.nz(below));
            let increment = b.and(round, b.or(sticky, b.and(mantissa.0, one_u)));
            let rounded = b.add(mantissa.0, increment);
            let carry = b.as_u32(b.greater_equal(rounded, b.u32_lit(1 << 24)));
            let mantissa = b.select_flag(carry, b.shr(rounded, one_u), rounded);
            let e = b.add(e, b.as_signed(carry));
            let normal = b.as_u32(b.greater_equal(mantissa, b.u32_lit(1 << 23)));
            let efield = b.select_flag(normal, b.as_unsigned(e), zero_u);
            let frac = b.select_flag(normal, b.sub(mantissa, b.u32_lit(1 << 23)), mantissa);
            let frac = b.and(frac, b.u32_lit(0x7F_FFFF));
            // The deliberate copy of the infinity test keeps `efield` unmasked, so a
            // `float` whose exponent overflowed becomes an infinity rather than a
            // wrapped value.
            let infinite = b.as_u32(b.greater_equal(efield, b.u32_lit(0xFF)));
            let efield = b.and(efield, b.u32_lit(0xFF));
            let sign_bits = b.shl(sign, b.u32_lit(31));
            let bits = b.or(b.or(sign_bits, b.shl(efield, b.u32_lit(23))), frac);
            let inf_bits = b.or(sign_bits, b.u32_lit(0xFF << 23));
            let value = b.select_flag(infinite, inf_bits, bits);
            Some(b.select_flag(exact_zero, sign_bits, value))
        },
    );

    Limb {
        add64,
        sub64,
        lt64,
        is_zero64,
        shl64,
        shr64,
        shrj64,
        clz64,
        mul32,
        clz128,
        shrj128,
        unpack,
        is_nan,
        is_inf,
        is_zero,
        with_sign,
        infinity,
        magnitude_lt,
        less,
        normalise,
        round64,
        round32,
    }
}
