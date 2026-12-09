//! The double operations themselves, one Metal function each.
//!
//! Every function here is the body of one [`super::super::super::double`] entry
//! point: `wie_dadd` is `double::add`, `wie_ddiv` is `double::div`, and so on,
//! line for line. The special-value rules are the same too — each operation
//! computes its finite answer unconditionally and then selects the NaN, infinity
//! or signed zero, so the emitted Metal has no branch that a guest can steer.

use naga::{Arena, Block, Function, Handle, MathFunction, Statement};

use super::super::super::double::{CANONICAL_NAN, ONE};
use super::super::types::Types;
use super::{FunctionBuilder, Pair, define};

/// The operation helpers, one per SM 5 double opcode.
#[derive(Clone, Copy)]
pub(super) struct Ops {
    pub(super) add: Handle<Function>,
    pub(super) mul: Handle<Function>,
    pub(super) div: Handle<Function>,
    pub(super) reciprocal: Handle<Function>,
    pub(super) min: Handle<Function>,
    pub(super) max: Handle<Function>,
    pub(super) compare: Handle<Function>,
    pub(super) to_f32: Handle<Function>,
    pub(super) from_f32: Handle<Function>,
    pub(super) to_i32: Handle<Function>,
    pub(super) to_u32: Handle<Function>,
    pub(super) from_i32: Handle<Function>,
    pub(super) from_u32: Handle<Function>,
}

/// The sign, biased exponent and significand an `unpack` call produces.
fn unpack_call(
    b: &FunctionBuilder<'_>,
    limb: &super::limb::Limb,
    value: naga::Handle<naga::Expression>,
) -> super::Decoded {
    b.call_unpacked(limb.unpack, vec![value])
}

/// Round a `normalise` frame and pack it as a double.
fn round_frame(
    b: &FunctionBuilder<'_>,
    limb: &super::limb::Limb,
    frame: naga::Handle<naga::Expression>,
) -> Pair {
    let sign = b.lane(frame, 0);
    let e = b.as_signed(b.lane(frame, 1));
    let m = (b.lane(frame, 2), b.lane(frame, 3));
    let arguments = vec![sign, e, b.pair_value(m)];
    b.call_pair(limb.round64, arguments)
}

/// Build every operation into `functions`.
pub(super) fn build(
    types: &Types,
    functions: &mut Arena<Function>,
    limb: &super::limb::Limb,
) -> Ops {
    let (u32_ty, vec2u, vec3u) = (types.u32, types.vec2u, types.vec3u);

    let add = define(
        types,
        functions,
        "wie_dadd",
        &[vec2u, vec2u],
        Some(vec2u),
        |b| {
            let (a, c) = (b.argument(0), b.argument(1));
            let left = unpack_call(b, limb, a);
            let right = unpack_call(b, limb, c);
            let (l_sign, l_e, l_sig) = (left.sign, left.e, left.sig);
            let (r_sign, r_e, r_sig) = (right.sign, right.e, right.sig);
            let a_ge = b.complement(b.call_u32(limb.magnitude_lt, vec![left.raw, right.raw]));
            let e_big = b.select_flag(a_ge, l_e, r_e);
            let e_small = b.select_flag(a_ge, r_e, l_e);
            let same_sign = b.as_u32(b.equal(l_sign, r_sign));
            let big_sig = b.select_pair(a_ge, l_sig, r_sig);
            let small_sig = b.select_pair(a_ge, r_sig, l_sig);
            let big = b.call_pair(limb.shl64, vec![b.pair_value(big_sig), b.u32_lit(10)]);
            let small = b.call_pair(limb.shl64, vec![b.pair_value(small_sig), b.u32_lit(10)]);
            let gap = b.sub(e_big, e_small);
            let small = b.call_pair(limb.shrj64, vec![b.pair_value(small), gap]);
            let sum = b.call_pair(limb.add64, vec![b.pair_value(big), b.pair_value(small)]);
            let difference = b.call_pair(limb.sub64, vec![b.pair_value(big), b.pair_value(small)]);
            let aligned = b.select_pair(same_sign, sum, difference);
            let zero = b.call_u32(limb.is_zero64, vec![b.pair_value(aligned)]);
            let sign_big = b.select_flag(a_ge, l_sign, r_sign);
            let both = b.and(l_sign, r_sign);
            let sign = b.select_flag(zero, both, sign_big);
            let e_in = b.sub(b.as_signed(e_big), b.i32_lit(10));
            let frame = b.call(limb.normalise, vec![sign, e_in, b.pair_value(aligned)]);
            let finite = round_frame(b, limb, frame);
            let inf_left = b.call_u32(limb.is_inf, vec![a]);
            let inf_right = b.call_u32(limb.is_inf, vec![c]);
            let nan_left = b.call_u32(limb.is_nan, vec![a]);
            let nan_right = b.call_u32(limb.is_nan, vec![c]);
            let differing = b.as_u32(b.not_equal(l_sign, r_sign));
            let invalid = b.and(inf_left, b.and(inf_right, differing));
            let nan = b.or(b.or(nan_left, nan_right), invalid);
            let operand = b.select_pair(inf_left, b.pair(a), b.pair(c));
            let special = b.select_pair(nan, b.canonical_nan(), operand);
            let any_special = b.or(nan, b.or(inf_left, inf_right));
            Some(b.pair_value(b.select_pair(any_special, special, finite)))
        },
    );
    let mul = define(
        types,
        functions,
        "wie_dmul",
        &[vec2u, vec2u],
        Some(vec2u),
        |b| {
            let (a, c) = (b.argument(0), b.argument(1));
            let left = unpack_call(b, limb, a);
            let right = unpack_call(b, limb, c);
            let (l_sign, l_e, l_sig) = (left.sign, left.e, left.sig);
            let (r_sign, r_e, r_sig) = (right.sign, right.e, right.sig);
            let sign = b.xor(l_sign, r_sign);
            // The exact 106-bit product, from four 32x32 partial products.
            let low = b.call_pair(limb.mul32, vec![l_sig.0, r_sig.0]);
            let cross1 = b.call_pair(limb.mul32, vec![l_sig.1, r_sig.0]);
            let cross2 = b.call_pair(limb.mul32, vec![l_sig.0, r_sig.1]);
            let high = b.call_pair(limb.mul32, vec![l_sig.1, r_sig.1]);
            // `low + (cross1 + cross2) x 2^32 + high x 2^64`, limb by limb.
            let partial1 = b.add(low.1, cross1.0);
            let carry1 = b.as_u32(b.less(partial1, low.1));
            let limb1 = b.add(partial1, cross2.0);
            let carry2 = b.as_u32(b.less(limb1, partial1));
            let partial = b.add(cross1.1, cross2.1);
            let with_high = b.add(partial, high.0);
            let carry3 = b.as_u32(b.less(with_high, partial));
            let limb2 = b.add(b.add(with_high, carry1), carry2);
            let carry4 = b.as_u32(b.less(limb2, with_high));
            let limb3 = b.add(b.add(high.1, carry3), carry4);
            let product = b.compose(types.vec4u, vec![low.0, limb1, limb2, limb3]);
            let leading = b.call_u32(limb.clz128, vec![product]);
            let leading = b.sub(b.i32_lit(127), b.as_signed(leading));
            let shift = b.as_unsigned(b.max_signed(b.sub(leading, b.i32_lit(54)), b.i32_lit(0)));
            let down = b.call_pair(limb.shrj128, vec![product, shift]);
            let up = b.call_pair(
                limb.shl64,
                vec![
                    b.pair_value(down),
                    b.as_unsigned(b.max_signed(b.sub(b.i32_lit(54), leading), b.i32_lit(0))),
                ],
            );
            let m = b.select_pair(b.as_u32(b.greater_equal(leading, b.i32_lit(54))), down, up);
            let exponent = b.sub(b.add(b.as_signed(l_e), b.as_signed(r_e)), b.i32_lit(1075));
            let exponent = b.sub(b.add(exponent, leading), b.i32_lit(52));
            let m = b.pair_value(m);
            let finite = b.call_pair(limb.round64, vec![sign, exponent, m]);
            let inf_left = b.call_u32(limb.is_inf, vec![a]);
            let inf_right = b.call_u32(limb.is_inf, vec![c]);
            let zero_left = b.call_u32(limb.is_zero, vec![a]);
            let zero_right = b.call_u32(limb.is_zero, vec![c]);
            let nan_left = b.call_u32(limb.is_nan, vec![a]);
            let nan_right = b.call_u32(limb.is_nan, vec![c]);
            let invalid = b.or(b.and(inf_left, zero_right), b.and(zero_left, inf_right));
            let nan = b.or(b.or(nan_left, nan_right), invalid);
            let infinity = b.call_pair(limb.infinity, vec![sign]);
            let zero = b.pair_value((b.u32_lit(0), b.u32_lit(0)));
            let zero = b.call_pair(limb.with_sign, vec![zero, sign]);
            let extreme = b.select_pair(b.or(inf_left, inf_right), infinity, zero);
            let special = b.select_pair(nan, b.canonical_nan(), extreme);
            let any_special = b.or(
                nan,
                b.or(b.or(inf_left, inf_right), b.or(zero_left, zero_right)),
            );
            Some(b.pair_value(b.select_pair(any_special, special, finite)))
        },
    );
    let div = define(
        types,
        functions,
        "wie_ddiv",
        &[vec2u, vec2u],
        Some(vec2u),
        |b| {
            let (a, c) = (b.argument(0), b.argument(1));
            let left = unpack_call(b, limb, a);
            let right = unpack_call(b, limb, c);
            let (l_sign, l_e, l_sig) = (left.sign, left.e, left.sig);
            let (r_sign, r_e, r_sig) = (right.sign, right.e, right.sig);
            // Both significands are normalised to 53 bits so the quotient's width
            // is bounded; the exponents follow the shifts.
            let l_clz = b.call_u32(limb.clz64, vec![b.pair_value(l_sig)]);
            let r_clz = b.call_u32(limb.clz64, vec![b.pair_value(r_sig)]);
            let l_shift = b.sub(b.i32_lit(52), b.sub(b.i32_lit(63), b.as_signed(l_clz)));
            let r_shift = b.sub(b.i32_lit(52), b.sub(b.i32_lit(63), b.as_signed(r_clz)));
            let numerator = b.call_pair(
                limb.shl64,
                vec![
                    b.pair_value(l_sig),
                    b.as_unsigned(b.max_signed(l_shift, b.i32_lit(0))),
                ],
            );
            let denominator = b.call_pair(
                limb.shl64,
                vec![
                    b.pair_value(r_sig),
                    b.as_unsigned(b.max_signed(r_shift, b.i32_lit(0))),
                ],
            );
            let e = b.sub(
                b.sub(b.as_signed(l_e), l_shift),
                b.sub(b.as_signed(r_e), r_shift),
            );
            // 55 restoring steps. The remainder and quotient live in locals
            // because they carry across iterations.
            let remainder_ptr = b.local(vec2u, "remainder");
            let quotient_ptr = b.local(vec2u, "quotient");
            let step_ptr = b.local(u32_ty, "step");
            let one = b.u32_lit(1);
            let zero = b.u32_lit(0);
            // The quotient's integer bit, which leaves a remainder below the
            // divisor for the restoring loop.
            let above = b.complement(b.call_u32(
                limb.lt64,
                vec![b.pair_value(numerator), b.pair_value(denominator)],
            ));
            let reduced = b.call_pair(
                limb.sub64,
                vec![b.pair_value(numerator), b.pair_value(denominator)],
            );
            let start = b.select_pair(above, reduced, numerator);
            b.store(remainder_ptr, b.pair_value(start));
            b.store(quotient_ptr, b.pair_value((above, zero)));
            b.store(step_ptr, zero);
            b.open();
            {
                let remainder = b.pair(b.load(remainder_ptr));
                let doubled = b.call_pair(limb.shl64, vec![b.pair_value(remainder), one]);
                b.store(remainder_ptr, b.pair_value(doubled));
                let quotient = b.pair(b.load(quotient_ptr));
                let doubled_quotient = b.call_pair(limb.shl64, vec![b.pair_value(quotient), one]);
                b.store(quotient_ptr, b.pair_value(doubled_quotient));
                // The comparison is against the doubled remainder, the value the
                // restoring step subtracts from.
                let less = b.call_u32(
                    limb.lt64,
                    vec![b.pair_value(doubled), b.pair_value(denominator)],
                );
                let subtract = b.complement(less);
                b.open();
                {
                    let difference = b.call_pair(
                        limb.sub64,
                        vec![
                            b.pair_value(b.pair(b.load(remainder_ptr))),
                            b.pair_value(denominator),
                        ],
                    );
                    b.store(remainder_ptr, b.pair_value(difference));
                    let increment = b.call_pair(
                        limb.add64,
                        vec![b.load(quotient_ptr), b.pair_value((one, zero))],
                    );
                    b.store(quotient_ptr, b.pair_value(increment));
                }
                let accept = b.close();
                let condition = b.nz(subtract);
                b.push(Statement::If {
                    condition,
                    accept,
                    reject: Block::new(),
                });
                let step = b.add(b.load(step_ptr), one);
                b.store(step_ptr, step);
                let condition = b.greater_equal(step, b.u32_lit(55));
                let mut accept = Block::new();
                accept.push(Statement::Break, naga::Span::UNDEFINED);
                b.push(Statement::If {
                    condition,
                    accept,
                    reject: Block::new(),
                });
            }
            let body = b.close();
            b.push(Statement::Loop {
                body,
                continuing: Block::new(),
                break_if: None,
            });
            let quotient = b.pair(b.load(quotient_ptr));
            let remainder = b.pair(b.load(remainder_ptr));
            let stuck = b.complement(b.call_u32(limb.is_zero64, vec![b.pair_value(remainder)]));
            let quotient = (b.or(quotient.0, stuck), quotient.1);
            let sign = b.xor(l_sign, r_sign);
            let leading = b.call_u32(limb.clz64, vec![b.pair_value(quotient)]);
            let leading = b.sub(b.i32_lit(63), b.as_signed(leading));
            let shift = b.as_unsigned(b.max_signed(b.sub(leading, b.i32_lit(54)), b.i32_lit(0)));
            let m = b.call_pair(limb.shrj64, vec![b.pair_value(quotient), shift]);
            let exponent = b.add(b.add(e, b.i32_lit(1020)), leading);
            let exponent = b.sub(exponent, b.i32_lit(52));
            let m = b.pair_value(m);
            let finite = b.call_pair(limb.round64, vec![sign, exponent, m]);
            let inf_left = b.call_u32(limb.is_inf, vec![a]);
            let inf_right = b.call_u32(limb.is_inf, vec![c]);
            let zero_left = b.call_u32(limb.is_zero, vec![a]);
            let zero_right = b.call_u32(limb.is_zero, vec![c]);
            let nan_left = b.call_u32(limb.is_nan, vec![a]);
            let nan_right = b.call_u32(limb.is_nan, vec![c]);
            let invalid = b.or(b.and(zero_left, zero_right), b.and(inf_left, inf_right));
            let nan = b.or(b.or(nan_left, nan_right), invalid);
            let zero_result = b.or(zero_left, inf_right);
            let infinite = b.or(
                b.and(inf_left, b.complement(inf_right)),
                b.and(
                    zero_right,
                    b.and(b.complement(zero_left), b.complement(inf_left)),
                ),
            );
            let infinity = b.call_pair(limb.infinity, vec![sign]);
            let zero = b.pair_value((b.u32_lit(0), b.u32_lit(0)));
            let zero = b.call_pair(limb.with_sign, vec![zero, sign]);
            let special =
                b.select_pair(zero_result, zero, b.select_pair(infinite, infinity, finite));
            let special = b.select_pair(nan, b.canonical_nan(), special);
            let any_special = b.or(nan, b.or(zero_result, infinite));
            Some(b.pair_value(b.select_pair(any_special, special, finite)))
        },
    );
    let reciprocal = define(types, functions, "wie_drcp", &[vec2u], Some(vec2u), |b| {
        let one = b.pair_value((b.u32_lit(ONE.0), b.u32_lit(ONE.1)));
        Some(b.pair_value(b.call_pair(div, vec![one, b.argument(0)])))
    });
    let min = define(
        types,
        functions,
        "wie_dmin",
        &[vec2u, vec2u],
        Some(vec2u),
        |b| {
            let (a, c) = (b.pair(b.argument(0)), b.pair(b.argument(1)));
            let left = unpack_call(b, limb, b.pair_value(a));
            let right = unpack_call(b, limb, b.pair_value(c));
            let (l_sign, r_sign) = (left.sign, right.sign);
            let less = b.call_u32(limb.less, vec![left.raw, right.raw]);
            let greater = b.call_u32(limb.less, vec![right.raw, left.raw]);
            let union = b.or(l_sign, r_sign);
            let equal = b.call_pair(limb.with_sign, vec![b.pair_value(a), union]);
            let ordered = b.select_pair(less, a, b.select_pair(greater, c, equal));
            let nan_left = b.call_u32(limb.is_nan, vec![b.pair_value(a)]);
            let nan_right = b.call_u32(limb.is_nan, vec![b.pair_value(c)]);
            let both = b.and(nan_left, nan_right);
            let nan = b.select_pair(both, b.canonical_nan(), b.select_pair(nan_right, a, c));
            let any = b.or(nan_left, nan_right);
            Some(b.pair_value(b.select_pair(any, nan, ordered)))
        },
    );
    let max = define(
        types,
        functions,
        "wie_dmax",
        &[vec2u, vec2u],
        Some(vec2u),
        |b| {
            let (a, c) = (b.pair(b.argument(0)), b.pair(b.argument(1)));
            let left = unpack_call(b, limb, b.pair_value(a));
            let right = unpack_call(b, limb, b.pair_value(c));
            let (l_sign, r_sign) = (left.sign, right.sign);
            let less = b.call_u32(limb.less, vec![left.raw, right.raw]);
            let greater = b.call_u32(limb.less, vec![right.raw, left.raw]);
            let intersection = b.and(l_sign, r_sign);
            let equal = b.call_pair(limb.with_sign, vec![b.pair_value(a), intersection]);
            let ordered = b.select_pair(greater, a, b.select_pair(less, c, equal));
            let nan_left = b.call_u32(limb.is_nan, vec![b.pair_value(a)]);
            let nan_right = b.call_u32(limb.is_nan, vec![b.pair_value(c)]);
            let both = b.and(nan_left, nan_right);
            let nan = b.select_pair(both, b.canonical_nan(), b.select_pair(nan_right, a, c));
            let any = b.or(nan_left, nan_right);
            Some(b.pair_value(b.select_pair(any, nan, ordered)))
        },
    );
    let compare = define(
        types,
        functions,
        "wie_dcmp",
        &[vec2u, vec2u],
        Some(vec3u),
        |b| {
            let (a, c) = (b.pair(b.argument(0)), b.pair(b.argument(1)));
            let left = unpack_call(b, limb, b.pair_value(a));
            let right = unpack_call(b, limb, b.pair_value(c));
            let (l_sign, r_sign) = (left.sign, right.sign);
            let (l_sig, r_sig) = (left.sig, right.sig);
            let unordered = b.or(
                b.call_u32(limb.is_nan, vec![b.pair_value(a)]),
                b.call_u32(limb.is_nan, vec![b.pair_value(c)]),
            );
            let both_zero = b.and(
                b.call_u32(limb.is_zero64, vec![b.pair_value(l_sig)]),
                b.call_u32(limb.is_zero64, vec![b.pair_value(r_sig)]),
            );
            let same = b.and(
                b.as_u32(b.equal(l_sign, r_sign)),
                b.and(
                    b.complement(b.call_u32(limb.magnitude_lt, vec![left.raw, right.raw])),
                    b.complement(b.call_u32(limb.magnitude_lt, vec![right.raw, left.raw])),
                ),
            );
            let equal = b.and(b.or(same, both_zero), b.complement(unordered));
            let less = b.and(
                b.call_u32(limb.less, vec![left.raw, right.raw]),
                b.complement(unordered),
            );
            let eq = b.mask(equal);
            let lt = b.mask(less);
            let uo = b.mask(unordered);
            Some(b.compose(vec3u, vec![eq, lt, uo]))
        },
    );
    let to_f32 = define(types, functions, "wie_dtof", &[vec2u], Some(u32_ty), |b| {
        let x = b.argument(0);
        let value = unpack_call(b, limb, x);
        let (sign, e, sig) = (value.sign, value.e, value.sig);
        let frame = b.call(
            limb.normalise,
            vec![sign, b.as_signed(e), b.pair_value(sig)],
        );
        let sign = b.lane(frame, 0);
        let e = b.as_signed(b.lane(frame, 1));
        let m = (b.lane(frame, 2), b.lane(frame, 3));
        let arguments = vec![sign, e, b.pair_value(m)];
        let finite = b.call_u32(limb.round32, arguments);
        let infinity = b.or(b.shl(sign, b.u32_lit(31)), b.u32_lit(0xFF << 23));
        let special = b.select_flag(
            b.call_u32(limb.is_inf, vec![x]),
            infinity,
            b.u32_lit(0x7FC0_0000),
        );
        let any = b.or(
            b.call_u32(limb.is_nan, vec![x]),
            b.call_u32(limb.is_inf, vec![x]),
        );
        Some(b.select_flag(any, special, finite))
    });
    let from_f32 = define(types, functions, "wie_ftod", &[u32_ty], Some(vec2u), |b| {
        let x = b.argument(0);
        let sign = b.shr(x, b.u32_lit(31));
        let efield = b.and(b.shr(x, b.u32_lit(23)), b.u32_lit(0xFF));
        let frac = b.and(x, b.u32_lit(0x7F_FFFF));
        let subnormal = b.as_u32(b.equal(efield, b.u32_lit(0)));
        let implicit = b.or(frac, b.u32_lit(1 << 23));
        let sig = b.select_flag(subnormal, frac, implicit);
        let e = b.max_unsigned(efield, b.u32_lit(1));
        let e = b.add(b.as_signed(e), b.i32_lit(925));
        let frame = b.call(
            limb.normalise,
            vec![sign, e, b.pair_value((sig, b.u32_lit(0)))],
        );
        let finite = round_frame(b, limb, frame);
        let infinity = b.call_pair(limb.infinity, vec![sign]);
        let special = b.select_pair(b.as_u32(b.nz(frac)), b.canonical_nan(), infinity);
        let any = b.as_u32(b.equal(efield, b.u32_lit(0xFF)));
        Some(b.pair_value(b.select_pair(any, special, finite)))
    });
    let from_i32 = define(types, functions, "wie_itod", &[u32_ty], Some(vec2u), |b| {
        let x = b.argument(0);
        let negative = b.as_u32(b.nz(b.shr(x, b.u32_lit(31))));
        let magnitude = b.select_flag(negative, b.sub(b.u32_lit(0), x), x);
        let frame = b.call(
            limb.normalise,
            vec![
                negative,
                b.i32_lit(1075),
                b.pair_value((magnitude, b.u32_lit(0))),
            ],
        );
        Some(b.pair_value(round_frame(b, limb, frame)))
    });
    let from_u32 = define(types, functions, "wie_utod", &[u32_ty], Some(vec2u), |b| {
        let x = b.argument(0);
        let frame = b.call(
            limb.normalise,
            vec![
                b.u32_lit(0),
                b.i32_lit(1075),
                b.pair_value((x, b.u32_lit(0))),
            ],
        );
        Some(b.pair_value(round_frame(b, limb, frame)))
    });
    let to_i32 = define(types, functions, "wie_dtoi", &[vec2u], Some(u32_ty), |b| {
        let x = b.argument(0);
        let value = unpack_call(b, limb, x);
        let (sign, e, sig) = (value.sign, value.e, value.sig);
        let magnitude = magnitude_of(b, limb, e, sig);
        let limit = b.pair_value((b.u32_lit(0x8000_0000), b.u32_lit(0)));
        let over = b.call_u32(limb.lt64, vec![limit, b.pair_value(magnitude)]);
        let negative = b.select_flag(
            over,
            b.u32_lit(0x8000_0000),
            b.sub(b.u32_lit(0), magnitude.0),
        );
        let limit = b.pair_value((b.u32_lit(0x7FFF_FFFF), b.u32_lit(0)));
        let over = b.call_u32(limb.lt64, vec![limit, b.pair_value(magnitude)]);
        let positive = b.select_flag(over, b.u32_lit(0x7FFF_FFFF), magnitude.0);
        let finite = b.select_flag(sign, negative, positive);
        let saturated = b.select_flag(sign, b.u32_lit(0x8000_0000), b.u32_lit(0x7FFF_FFFF));
        let nan = b.call_u32(limb.is_nan, vec![x]);
        let inf = b.call_u32(limb.is_inf, vec![x]);
        let special = b.select_flag(nan, b.u32_lit(0), saturated);
        Some(b.select_flag(b.or(nan, inf), special, finite))
    });
    let to_u32 = define(types, functions, "wie_dtou", &[vec2u], Some(u32_ty), |b| {
        let x = b.argument(0);
        let value = unpack_call(b, limb, x);
        let (sign, e, sig) = (value.sign, value.e, value.sig);
        let magnitude = magnitude_of(b, limb, e, sig);
        let limit = b.pair_value((b.u32_lit(u32::MAX), b.u32_lit(0)));
        let over = b.call_u32(limb.lt64, vec![limit, b.pair_value(magnitude)]);
        let clamped = b.select_flag(over, b.u32_lit(u32::MAX), magnitude.0);
        let finite = b.select_flag(sign, b.u32_lit(0), clamped);
        let saturated = b.select_flag(sign, b.u32_lit(0), b.u32_lit(u32::MAX));
        let nan = b.call_u32(limb.is_nan, vec![x]);
        let inf = b.call_u32(limb.is_inf, vec![x]);
        let special = b.select_flag(nan, b.u32_lit(0), saturated);
        Some(b.select_flag(b.or(nan, inf), special, finite))
    });

    let _ = CANONICAL_NAN;
    Ops {
        add,
        mul,
        div,
        reciprocal,
        min,
        max,
        compare,
        to_f32,
        from_f32,
        to_i32,
        to_u32,
        from_i32,
        from_u32,
    }
}

/// The integer part of a double's magnitude, truncated towards zero.
fn magnitude_of(
    b: &FunctionBuilder<'_>,
    limb: &super::limb::Limb,
    e: naga::Handle<naga::Expression>,
    sig: Pair,
) -> Pair {
    // `value = sig x 2^(e - 1075)`, so the shift is how far the binary point
    // sits above the significand's least significant bit.
    let shift = b.sub(b.i32_lit(1075), b.as_signed(e));
    let down = b.call_pair(
        limb.shr64,
        vec![
            b.pair_value(sig),
            b.as_unsigned(b.max_signed(shift, b.i32_lit(0))),
        ],
    );
    // A significand is at least 2^52, so twelve bits of shift already fill the
    // 64-bit magnitude; anything larger clamps instead of shifting into nothing.
    let room = b.sub(b.i32_lit(0), shift);
    let room = b.max_signed(
        b.math(MathFunction::Min, room, Some(b.i32_lit(63))),
        b.i32_lit(0),
    );
    let wide = b.call(limb.shl64, vec![b.pair_value(sig), b.as_unsigned(room)]);
    let saturated = b.pair_value((b.u32_lit(u32::MAX), b.u32_lit(u32::MAX)));
    let huge = b.as_u32(b.greater_equal(b.sub(b.i32_lit(0), shift), b.i32_lit(12)));
    let up = b.select_flag(huge, saturated, wide);
    let positive = b.as_u32(b.greater_equal(shift, b.i32_lit(1)));
    let magnitude = b.select_flag(positive, b.pair_value(down), up);
    b.pair(magnitude)
}
