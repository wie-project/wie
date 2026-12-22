//! `fsin`, `fcos`, `fsincos`, `fptan`, `fpatan`, `f2xm1`, `fyl2x` and `fyl2xp1`,
//! written once for both engines.
//!
//! Translated code cannot call the host's `libm`, and the two engines have to
//! agree to the last bit. So each function is a straight-line [`Program`]: the
//! interpreter evaluates it ([`Program::eval`]) and the a64 translator emits one
//! instruction per [`Op`]. Every operation is exact IEEE 754 round-to-nearest or
//! integer arithmetic on the 64-bit pattern. There are no branches; special
//! inputs are picked by [`Op::Select`] at the end, so no NaN the arithmetic
//! happens to produce reaches a result.
//!
//! The kernels and coefficients are fdlibm's (`__sin`, `__cos`, `atan`, `log2`).

use std::sync::LazyLock;

/// A value of a [`Program`]: the index of the [`Op`] that makes it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct V(pub(crate) u16);

impl V {
    pub(crate) fn index(self) -> usize {
        usize::from(self.0)
    }
}

/// One operation on 64-bit values. Comparisons give all ones or all zeros, and
/// are false on a NaN.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Op {
    /// `st(n)`.
    Input(u8),
    Const(u64),
    Add(V, V),
    Sub(V, V),
    Mul(V, V),
    Div(V, V),
    /// `a * b + c`, rounded once.
    Fma(V, V, V),
    /// To the nearest integral double, ties to even.
    Round(V),
    /// A double to a signed integer, toward zero, saturating; NaN gives zero.
    ToInt(V),
    /// A signed integer to a double.
    FromInt(V),
    Eq(V, V),
    Gt(V, V),
    And(V, V),
    Or(V, V),
    Xor(V, V),
    /// The first value where the mask is set, the second where it is clear.
    Select(V, V, V),
    IntAdd(V, V),
    IntSub(V, V),
    Shl(V, u32),
    /// Logical.
    Shr(V, u32),
    /// Arithmetic.
    Sar(V, u32),
}

impl Op {
    pub(crate) fn operands(self) -> [Option<V>; 3] {
        match self {
            Self::Input(_) | Self::Const(_) => [None; 3],
            Self::Round(a)
            | Self::ToInt(a)
            | Self::FromInt(a)
            | Self::Shl(a, _)
            | Self::Shr(a, _)
            | Self::Sar(a, _) => [Some(a), None, None],
            Self::Add(a, b)
            | Self::Sub(a, b)
            | Self::Mul(a, b)
            | Self::Div(a, b)
            | Self::Eq(a, b)
            | Self::Gt(a, b)
            | Self::And(a, b)
            | Self::Or(a, b)
            | Self::Xor(a, b)
            | Self::IntAdd(a, b)
            | Self::IntSub(a, b) => [Some(a), Some(b), None],
            Self::Fma(a, b, c) | Self::Select(a, b, c) => [Some(a), Some(b), Some(c)],
        }
    }
}

pub(crate) struct Program {
    pub(crate) ops: Vec<Op>,
    pub(crate) outputs: Vec<V>,
}

impl Program {
    /// The outputs for `st(0)` and `st(1)`.
    pub(crate) fn eval<const N: usize>(&self, st: [f64; 2]) -> [u64; N] {
        let mut values = Vec::<u64>::with_capacity(self.ops.len());
        for &op in &self.ops {
            let get = |v: V| values.get(v.index()).copied().unwrap_or(0);
            let float = |v: V| f64::from_bits(get(v));
            let mask = |holds: bool| if holds { u64::MAX } else { 0 };
            let value = match op {
                Op::Input(n) => st.get(usize::from(n)).map_or(0, |x| x.to_bits()),
                Op::Const(bits) => bits,
                Op::Add(a, b) => (float(a) + float(b)).to_bits(),
                Op::Sub(a, b) => (float(a) - float(b)).to_bits(),
                Op::Mul(a, b) => (float(a) * float(b)).to_bits(),
                Op::Div(a, b) => (float(a) / float(b)).to_bits(),
                Op::Fma(a, b, c) => float(a).mul_add(float(b), float(c)).to_bits(),
                Op::Round(a) => float(a).round_ties_even().to_bits(),
                Op::ToInt(a) => (float(a) as i64) as u64,
                Op::FromInt(a) => ((get(a) as i64) as f64).to_bits(),
                Op::Eq(a, b) => mask(float(a) == float(b)),
                Op::Gt(a, b) => mask(float(a) > float(b)),
                Op::And(a, b) => get(a) & get(b),
                Op::Or(a, b) => get(a) | get(b),
                Op::Xor(a, b) => get(a) ^ get(b),
                Op::Select(m, a, b) => (get(m) & get(a)) | (!get(m) & get(b)),
                Op::IntAdd(a, b) => get(a).wrapping_add(get(b)),
                Op::IntSub(a, b) => get(a).wrapping_sub(get(b)),
                Op::Shl(a, n) => get(a) << n,
                Op::Shr(a, n) => get(a) >> n,
                Op::Sar(a, n) => ((get(a) as i64) >> n) as u64,
            };
            values.push(value);
        }
        std::array::from_fn(|i| {
            self.outputs
                .get(i)
                .and_then(|v| values.get(v.index()))
                .copied()
                .unwrap_or(0)
        })
    }
}

const SIGN: u64 = 1 << 63;
const QUIET: u64 = 1 << 51;
/// x86's default NaN.
const DEFAULT_NAN: u64 = 0xFFF8_0000_0000_0000;
/// The status word's `C2`: `fsin`/`fcos` set it for `|x| >= 2^63`.
const C2: u64 = 0x0400;
const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
/// `pi / 2` in three doubles.
const PIO2: [u64; 3] = [
    0x3FF9_21FB_5444_2D18,
    0x3C91_A626_3314_5C07,
    0xB91F_1976_B7ED_8FBC,
];
const SIN: [f64; 6] = [
    -1.666_666_666_666_663_2e-1,
    8.333_333_333_322_49e-3,
    -1.984_126_982_985_795e-4,
    2.755_731_370_707_006_8e-6,
    -2.505_076_025_340_686_3e-8,
    1.589_690_995_211_55e-10,
];
const COS: [f64; 6] = [
    4.166_666_666_666_66e-2,
    -1.388_888_888_887_411e-3,
    2.480_158_728_947_673e-5,
    -2.755_731_435_139_066_3e-7,
    2.087_572_321_298_175e-9,
    -1.135_964_755_778_819_5e-11,
];
const ATAN: [f64; 11] = [
    3.333_333_333_333_293e-1,
    -1.999_999_999_987_648_3e-1,
    1.428_571_427_250_346_6e-1,
    -1.111_111_040_546_235_6e-1,
    9.090_887_133_436_507e-2,
    -7.691_876_205_044_83e-2,
    6.661_073_137_387_531e-2,
    -5.833_570_133_790_573_5e-2,
    4.976_877_994_615_932_4e-2,
    -3.653_157_274_421_691_6e-2,
    1.628_582_011_536_578_2e-2,
];
const LG: [f64; 7] = [
    6.666_666_666_666_735e-1,
    3.999_999_999_940_942e-1,
    2.857_142_874_366_239e-1,
    2.222_219_843_214_978_4e-1,
    1.818_357_216_161_805e-1,
    1.531_383_769_920_937_3e-1,
    1.479_819_860_511_658_6e-1,
];
/// `1 / ln 2`, the first with its low half clear.
const IVLN2_HI: f64 = f64::from_bits(0x3FF7_1547_6520_0000);
const IVLN2_LO: f64 = 1.675_171_316_488_651_2e-10;
const LN2_LO: f64 = 2.319_046_813_846_299_6e-17;

/// Writes a [`Program`], one operation per call.
#[derive(Default)]
struct Build {
    ops: Vec<Op>,
}

impl Build {
    fn push(&mut self, op: Op) -> V {
        let id = V(self.ops.len() as u16);
        self.ops.push(op);
        id
    }
    fn input(&mut self, n: u8) -> V {
        self.push(Op::Input(n))
    }
    fn bits(&mut self, bits: u64) -> V {
        self.push(Op::Const(bits))
    }
    fn f(&mut self, value: f64) -> V {
        self.bits(value.to_bits())
    }
    fn add(&mut self, a: V, b: V) -> V {
        self.push(Op::Add(a, b))
    }
    fn sub(&mut self, a: V, b: V) -> V {
        self.push(Op::Sub(a, b))
    }
    fn mul(&mut self, a: V, b: V) -> V {
        self.push(Op::Mul(a, b))
    }
    fn div(&mut self, a: V, b: V) -> V {
        self.push(Op::Div(a, b))
    }
    fn fma(&mut self, a: V, b: V, c: V) -> V {
        self.push(Op::Fma(a, b, c))
    }
    fn gt(&mut self, a: V, b: V) -> V {
        self.push(Op::Gt(a, b))
    }
    fn eq(&mut self, a: V, b: V) -> V {
        self.push(Op::Eq(a, b))
    }
    fn and(&mut self, a: V, bits: u64) -> V {
        let b = self.bits(bits);
        self.push(Op::And(a, b))
    }
    fn xor(&mut self, a: V, b: V) -> V {
        self.push(Op::Xor(a, b))
    }
    fn select(&mut self, mask: V, a: V, b: V) -> V {
        self.push(Op::Select(mask, a, b))
    }
    fn int_add(&mut self, a: V, bits: u64) -> V {
        let b = self.bits(bits);
        self.push(Op::IntAdd(a, b))
    }
    fn negate(&mut self, a: V) -> V {
        let sign = self.bits(SIGN);
        self.xor(a, sign)
    }
    /// `value + x * acc`, one Horner step.
    fn step(&mut self, acc: V, x: V, value: f64) -> V {
        let product = self.mul(acc, x);
        let c = self.f(value);
        self.add(c, product)
    }
    /// `c0 + x * (c1 + x * (...))`.
    fn horner(&mut self, x: V, coefficients: &[f64]) -> V {
        let mut rest = coefficients.iter().rev();
        let mut acc = self.f(rest.next().copied().unwrap_or(0.0));
        for &c in rest {
            acc = self.step(acc, x, c);
        }
        acc
    }
    /// The exact sum of `a` and `b` as a rounded value and its error.
    fn two_sum(&mut self, a: V, b: V) -> (V, V) {
        let sum = self.add(a, b);
        let bv = self.sub(sum, a);
        let av = self.sub(sum, bv);
        let ea = self.sub(a, av);
        let eb = self.sub(b, bv);
        let error = self.add(ea, eb);
        (sum, error)
    }
    /// `x` if it is a number, otherwise `x` quieted, in place of `otherwise`.
    fn keep_nan(&mut self, x: V, otherwise: V) -> V {
        let number = self.eq(x, x);
        let quiet = self.bits(QUIET);
        let quieted = self.push(Op::Or(x, quiet));
        self.select(number, otherwise, quieted)
    }

    /// `(h, l) -= n * pi/2`, `h - n * P1` being exact (Cody-Waite).
    fn reduce(&mut self, n: V, h: V, l: V) -> (V, V) {
        let [p1, p2, p3] = PIO2;
        let p1 = self.bits(p1);
        let product = self.mul(n, p1);
        let minus = self.negate(product);
        let product_error = self.fma(n, p1, minus);
        let head = self.sub(h, product);
        let negated = self.negate(product_error);
        let (t, e1) = self.two_sum(head, negated);
        let p2 = self.bits(p2);
        let second = self.mul(n, p2);
        let minus = self.negate(second);
        let second_error = self.fma(n, p2, minus);
        let (u, e2) = self.two_sum(t, minus);
        let p3 = self.bits(p3);
        let third = self.mul(n, p3);
        let low = self.add(l, e1);
        let low = self.add(low, e2);
        let low = self.sub(low, second_error);
        let low = self.sub(low, third);
        self.two_sum(u, low)
    }

    /// `sin(x + y)` for `|x| <= pi/4`.
    fn kernel_sin(&mut self, x: V, y: V) -> V {
        let z = self.mul(x, x);
        let r = self.horner(z, &SIN[1..]);
        let v = self.mul(z, x);
        let half = self.f(0.5);
        let a = self.mul(half, y);
        let b = self.mul(v, r);
        let c = self.sub(a, b);
        let d = self.mul(z, c);
        let e = self.sub(d, y);
        let s1 = self.f(SIN[0]);
        let f = self.mul(v, s1);
        let g = self.sub(e, f);
        self.sub(x, g)
    }

    /// `cos(x + y)` for `|x| <= pi/4`.
    fn kernel_cos(&mut self, x: V, y: V) -> V {
        let z = self.mul(x, x);
        let poly = self.horner(z, &COS);
        let r = self.mul(z, poly);
        let half = self.f(0.5);
        let hz = self.mul(half, z);
        let one = self.f(1.0);
        let w = self.sub(one, hz);
        let a = self.sub(one, w);
        let b = self.sub(a, hz);
        let c = self.mul(z, r);
        let d = self.mul(x, y);
        let e = self.sub(c, d);
        let g = self.add(b, e);
        self.add(w, g)
    }

    /// `log2(x) + extra` for a positive finite `x`; anything else is garbage the
    /// caller selects away.
    fn log2(&mut self, x: V, extra: V) -> V {
        // Scale a denormal up so that its exponent field means something.
        let smallest = self.f(f64::MIN_POSITIVE);
        let denormal = self.gt(smallest, x);
        let up = self.f(18_014_398_509_481_984.0); // 2^54
        let scaled = self.mul(x, up);
        let x = self.select(denormal, scaled, x);
        let adjust = self.and(denormal, 54_u64.wrapping_neg());
        // `x = 2^k * m` with `m` in `[sqrt(2)/2, sqrt(2))`.
        let t = self.int_add(x, 0x3FF0_0000_0000_0000 - 0x3FE6_A09E_0000_0000);
        let exponent = self.push(Op::Shr(t, 52));
        let k = self.int_add(exponent, 1023_u64.wrapping_neg());
        let k = self.push(Op::IntAdd(k, adjust));
        let fraction = self.and(t, 0x000F_FFFF_FFFF_FFFF);
        let m = self.int_add(fraction, 0x3FE6_A09E_0000_0000);
        let one = self.f(1.0);
        let f = self.sub(m, one);
        let half = self.f(0.5);
        let half_f = self.mul(half, f);
        let hfsq = self.mul(half_f, f);
        let two = self.f(2.0);
        let denominator = self.add(two, f);
        let s = self.div(f, denominator);
        let z = self.mul(s, s);
        let r = self.horner(z, &LG);
        let r = self.mul(z, r);
        // `hi + lo = f - hfsq + s * (hfsq + r)`, `hi` short enough to multiply
        // exactly.
        let head = self.sub(f, hfsq);
        let hi = self.and(head, 0xFFFF_FFFF_0000_0000);
        let a = self.sub(f, hi);
        let a = self.sub(a, hfsq);
        let b = self.add(hfsq, r);
        let b = self.mul(s, b);
        let lo = self.add(a, b);
        let ivln2hi = self.f(IVLN2_HI);
        let ivln2lo = self.f(IVLN2_LO);
        let value = self.mul(hi, ivln2hi);
        let both = self.add(lo, hi);
        let c = self.mul(both, ivln2lo);
        let d = self.mul(lo, ivln2hi);
        let low = self.add(c, d);
        let k = self.push(Op::FromInt(k));
        let w = self.add(k, value);
        let e = self.sub(k, w);
        let e = self.add(e, value);
        let low = self.add(low, e);
        let low = self.add(low, extra);
        self.add(w, low)
    }

    /// The special cases of `log2(x)`, then `y *` it.
    fn times_log(&mut self, x_for_nan: V, argument: V, log: V, y: V) -> V {
        let zero = self.f(0.0);
        let at_zero = self.eq(argument, zero);
        let minus_infinity = self.f(f64::NEG_INFINITY);
        let log = self.select(at_zero, minus_infinity, log);
        let infinity = self.f(f64::INFINITY);
        let at_infinity = self.eq(argument, infinity);
        let log = self.select(at_infinity, infinity, log);
        let negative = self.gt(zero, argument);
        let nan = self.bits(DEFAULT_NAN);
        let log = self.select(negative, nan, log);
        let product = self.mul(y, log);
        let number = self.eq(product, product);
        let result = self.select(number, product, nan);
        let result = self.keep_nan(y, result);
        self.keep_nan(x_for_nan, result)
    }

    fn finish(self, outputs: &[V]) -> Program {
        Program {
            ops: self.ops,
            outputs: outputs.to_vec(),
        }
    }
}

/// What the circular functions share: the argument reduced, both kernels, and
/// the masks that pick the special cases.
struct Circular {
    b: Build,
    x: V,
    sin: V,
    cos: V,
    /// The number of quarter turns taken off, an integer.
    quarters: V,
    tiny: V,
    finite: V,
    invalid: V,
    too_large: V,
}

impl Circular {
    fn new() -> Self {
        let mut b = Build::default();
        let x = b.input(0);
        let magnitude = b.and(x, !SIGN);
        let two_over_pi = b.f(std::f64::consts::FRAC_2_PI);
        let zero = b.f(0.0);
        // Two passes: the first leaves a few thousand for the largest arguments.
        let scaled = b.mul(x, two_over_pi);
        let n1 = b.push(Op::Round(scaled));
        let (h, l) = b.reduce(n1, x, zero);
        let scaled = b.mul(h, two_over_pi);
        let n2 = b.push(Op::Round(scaled));
        let (h, l) = b.reduce(n2, h, l);
        let sin = b.kernel_sin(h, l);
        let cos = b.kernel_cos(h, l);
        let q1 = b.push(Op::ToInt(n1));
        let q2 = b.push(Op::ToInt(n2));
        let quarters = b.push(Op::IntAdd(q1, q2));
        // Below 2^-27 the reduction would lose the sign of a zero.
        let tiny_bound = b.f(7.450_580_596_923_828e-9);
        let tiny = b.gt(tiny_bound, magnitude);
        let infinity = b.f(f64::INFINITY);
        let finite = b.gt(infinity, magnitude);
        let nan = b.bits(DEFAULT_NAN);
        let invalid = b.keep_nan(x, nan);
        // At and above 2^63 the operand stays and `C2` says so.
        let bound = b.f(TWO_POW_63);
        let within = b.gt(bound, magnitude);
        let ones = b.bits(u64::MAX);
        let outside = b.xor(within, ones);
        let too_large = b.push(Op::And(outside, finite));
        Self {
            b,
            x,
            sin,
            cos,
            quarters,
            tiny,
            finite,
            invalid,
            too_large,
        }
    }

    /// All ones after an odd number of quarter turns `q`.
    fn odd(&mut self, q: V) -> V {
        let low = self.b.and(q, 1);
        let none = self.b.bits(0);
        self.b.push(Op::IntSub(none, low))
    }

    /// `value`, unless the operand is tiny, not finite or too large.
    fn specials(&mut self, value: V, at_tiny: V) -> V {
        let value = self.b.select(self.tiny, at_tiny, value);
        let value = self.b.select(self.finite, value, self.invalid);
        self.b.select(self.too_large, self.x, value)
    }

    /// `sin(st0 + quarter * pi/2)`.
    fn wave(&mut self, quarter: u64) -> V {
        let q = self.b.int_add(self.quarters, quarter);
        let odd = self.odd(q);
        let value = self.b.select(odd, self.cos, self.sin);
        let half_turn = self.b.and(q, 2);
        let sign = self.b.push(Op::Shl(half_turn, 62));
        let value = self.b.xor(value, sign);
        let at_tiny = if quarter == 0 { self.x } else { self.b.f(1.0) };
        self.specials(value, at_tiny)
    }

    fn tangent(&mut self) -> V {
        let odd = self.odd(self.quarters);
        let minus_cos = self.b.negate(self.cos);
        let above = self.b.select(odd, minus_cos, self.sin);
        let below = self.b.select(odd, self.sin, self.cos);
        let value = self.b.div(above, below);
        self.specials(value, self.x)
    }

    /// The outputs, then the `C2` bit.
    fn finish(mut self, outputs: &[V]) -> Program {
        let c2 = self.b.and(self.too_large, C2);
        let mut all = outputs.to_vec();
        all.push(c2);
        self.b.finish(&all)
    }
}

/// `sin(st0 + quarter * pi/2)`; outputs the new `st(0)` and the `C2` bit.
fn circular(quarter: u64) -> Program {
    let mut c = Circular::new();
    let value = c.wave(quarter);
    c.finish(&[value])
}

/// `cos(st0)`, `sin(st0)` and the `C2` bit.
fn sine_cosine() -> Program {
    let mut c = Circular::new();
    let sin = c.wave(0);
    let cos = c.wave(1);
    c.finish(&[cos, sin])
}

/// `tan(st0)` and the `C2` bit.
fn tangent() -> Program {
    let mut c = Circular::new();
    let value = c.tangent();
    c.finish(&[value])
}

/// The angle of the point `(st0, st1)`, in `[-pi, pi]`.
fn arctangent() -> Program {
    let mut b = Build::default();
    let x = b.input(0);
    let y = b.input(1);
    let ax = b.and(x, !SIGN);
    let ay = b.and(y, !SIGN);
    let steep = b.gt(ay, ax);
    let n = b.select(steep, ax, ay);
    let d = b.select(steep, ay, ax);
    // Away from both ends of the range, so that `n + d` is finite and the
    // quotient of two denormals keeps its bits.
    let huge = b.f(f64::from_bits(1923 << 52)); // 2^900
    let down = b.f(f64::from_bits(823 << 52)); // 2^-200
    let small = b.f(f64::from_bits(123 << 52)); // 2^-900
    let up = b.f(f64::from_bits(1223 << 52)); // 2^200
    let one = b.f(1.0);
    let is_huge = b.gt(d, huge);
    let is_small = b.gt(small, d);
    let factor = b.select(is_huge, down, one);
    let factor = b.select(is_small, up, factor);
    let n = b.mul(n, factor);
    let d = b.mul(d, factor);
    // Two infinities are as good as two ones.
    let infinity = b.f(f64::INFINITY);
    let both = b.eq(n, infinity);
    let n = b.select(both, one, n);
    let d = b.select(both, one, d);
    // Above tan(pi/8), `atan(n/d) = pi/4 + atan((n - d) / (n + d))`.
    let bound = b.f(0.414_213_562_373_095_03);
    let bound = b.mul(bound, d);
    let reduced = b.gt(n, bound);
    let difference = b.sub(n, d);
    let sum = b.add(n, d);
    let above = b.select(reduced, difference, n);
    let below = b.select(reduced, sum, d);
    let t = b.div(above, below);
    let zero = b.f(0.0);
    let nothing = b.eq(d, zero);
    let t = b.select(nothing, zero, t);
    // The result is `k * pi/4 + t'`, `t'` being `atan(t)` or its negation:
    // once for the steep half, once for a negative `x`.
    let k = b.select(reduced, one, zero);
    let two = b.f(2.0);
    let mirrored = b.sub(two, k);
    let k = b.select(steep, mirrored, k);
    let left = b.push(Op::Sar(x, 63));
    let four = b.f(4.0);
    let mirrored = b.sub(four, k);
    let k = b.select(left, mirrored, k);
    let flips = b.xor(steep, left);
    let sign = b.and(flips, SIGN);
    let t = b.xor(t, sign);
    let quarter = b.bits(PIO2[0] - (1 << 52));
    let quarter_low = b.bits(PIO2[1] - (1 << 52));
    let base = b.mul(k, quarter);
    let minus = b.negate(base);
    let error = b.fma(k, quarter, minus);
    let base_low = b.fma(k, quarter_low, error);
    let z = b.mul(t, t);
    let w = b.mul(z, z);
    let odd = b.horner(w, &[ATAN[0], ATAN[2], ATAN[4], ATAN[6], ATAN[8], ATAN[10]]);
    let odd = b.mul(z, odd);
    let even = b.horner(w, &[ATAN[1], ATAN[3], ATAN[5], ATAN[7], ATAN[9]]);
    let series = b.fma(w, even, odd);
    let series = b.mul(t, series);
    let a = b.sub(series, base_low);
    let a = b.sub(a, t);
    let angle = b.sub(base, a);
    let sign = b.and(y, SIGN);
    let angle = b.xor(angle, sign);
    let value = b.keep_nan(y, angle);
    let value = b.keep_nan(x, value);
    b.finish(&[value])
}

/// `2^st0 - 1`.
fn power_of_two_minus_one() -> Program {
    let mut b = Build::default();
    let x = b.input(0);
    let high = b.f(1100.0);
    let above = b.gt(x, high);
    let clamped = b.select(above, high, x);
    let low = b.f(-1100.0);
    let below = b.gt(low, clamped);
    let clamped = b.select(below, low, clamped);
    let k = b.push(Op::Round(clamped));
    let f = b.sub(clamped, k);
    // `expm1(th + tl)`, `th + tl = f * ln 2`, `|th| <= 0.347`.
    let ln2 = b.f(std::f64::consts::LN_2);
    let th = b.mul(f, ln2);
    let minus = b.negate(th);
    let error = b.fma(f, ln2, minus);
    let ln2_lo = b.f(LN2_LO);
    let tail = b.mul(f, ln2_lo);
    let tl = b.add(error, tail);
    let mut factorial = 1.0;
    let reciprocals: [f64; 13] = std::array::from_fn(|i| {
        factorial *= (i + 2) as f64;
        1.0 / factorial
    });
    let poly = b.horner(th, &reciprocals);
    let square = b.mul(th, th);
    let curve = b.mul(square, poly);
    let one = b.f(1.0);
    let slope = b.add(one, th);
    let correction = b.mul(tl, slope);
    let rest = b.add(curve, correction);
    let e = b.add(th, rest);
    // `2^k` as two factors, so that neither overflows before the product does.
    let n = b.push(Op::ToInt(k));
    let half = b.push(Op::Sar(n, 1));
    let other = b.push(Op::IntSub(n, half));
    let biased = b.int_add(half, 1023);
    let s1 = b.push(Op::Shl(biased, 52));
    let biased = b.int_add(other, 1023);
    let s2 = b.push(Op::Shl(biased, 52));
    let scale = b.mul(s1, s2);
    let scaled = b.mul(e, scale);
    let shift = b.sub(scale, one);
    let middle = b.add(scaled, shift);
    // Far above one, `1 + e` first: `scale` itself may be infinite.
    let whole = b.add(one, e);
    let whole = b.mul(whole, s1);
    let whole = b.mul(whole, s2);
    let large = b.sub(whole, one);
    let fifty = b.f(50.0);
    let far = b.gt(k, fifty);
    let value = b.select(far, large, middle);
    let zero = b.f(0.0);
    let unscaled = b.eq(k, zero);
    let value = b.select(unscaled, e, value);
    let at_zero = b.eq(x, zero);
    let value = b.select(at_zero, x, value);
    let value = b.keep_nan(x, value);
    b.finish(&[value])
}

/// `st1 * log2(st0)`.
fn y_log2_x() -> Program {
    let mut b = Build::default();
    let x = b.input(0);
    let y = b.input(1);
    let zero = b.f(0.0);
    let log = b.log2(x, zero);
    let value = b.times_log(x, x, log, y);
    b.finish(&[value])
}

/// `st1 * log2(st0 + 1)`, accurate near zero.
fn y_log2_x_plus_one() -> Program {
    let mut b = Build::default();
    let x = b.input(0);
    let y = b.input(1);
    // `u + c = 1 + x` exactly.
    let one = b.f(1.0);
    let (u, c) = b.two_sum(one, x);
    let ratio = b.div(c, u);
    let log2_e = b.f(std::f64::consts::LOG2_E);
    let correction = b.mul(ratio, log2_e);
    let number = b.eq(correction, correction);
    let zero = b.f(0.0);
    let correction = b.select(number, correction, zero);
    let log = b.log2(u, correction);
    // `y * log2(1 + -0)` keeps the zero's sign.
    let at_zero = b.eq(x, zero);
    let log = b.select(at_zero, x, log);
    // The argument of the logarithm, whose special cases count, is `u`.
    let value = b.times_log(x, u, log, y);
    b.finish(&[value])
}

pub(crate) static SINE: LazyLock<Program> = LazyLock::new(|| circular(0));
pub(crate) static COSINE: LazyLock<Program> = LazyLock::new(|| circular(1));
pub(crate) static SINE_COSINE: LazyLock<Program> = LazyLock::new(sine_cosine);
pub(crate) static TANGENT: LazyLock<Program> = LazyLock::new(tangent);
pub(crate) static ARCTANGENT: LazyLock<Program> = LazyLock::new(arctangent);
pub(crate) static F2XM1: LazyLock<Program> = LazyLock::new(power_of_two_minus_one);
pub(crate) static FYL2X: LazyLock<Program> = LazyLock::new(y_log2_x);
pub(crate) static FYL2XP1: LazyLock<Program> = LazyLock::new(y_log2_x_plus_one);

#[cfg(test)]
mod tests {
    use super::*;

    fn one(program: &Program, x: f64) -> f64 {
        f64::from_bits(program.eval::<1>([x, 0.0])[0])
    }

    fn two(program: &Program, x: f64, y: f64) -> f64 {
        f64::from_bits(program.eval::<1>([x, y])[0])
    }

    /// Distance in representable doubles.
    fn ulps(a: f64, b: f64) -> u64 {
        if a == b || (a.is_nan() && b.is_nan()) {
            return 0;
        }
        let key = |v: f64| {
            let bits = v.to_bits() as i64;
            if bits < 0 { i64::MIN - bits } else { bits }
        };
        key(a).abs_diff(key(b))
    }

    /// A fixed xorshift stream.
    fn stream() -> impl FnMut() -> u64 {
        let mut s = 0x9E37_79B9_7F4A_7C15_u64;
        move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        }
    }

    fn uniform(next: u64, low: f64, high: f64) -> f64 {
        low + (high - low) * ((next >> 11) as f64 / (1_u64 << 53) as f64)
    }

    /// The worst distance from `reference` over random arguments.
    fn worst(
        inputs: impl Iterator<Item = f64>,
        got: impl Fn(f64) -> f64,
        reference: impl Fn(f64) -> f64,
    ) -> (u64, f64) {
        inputs
            .map(|x| (ulps(got(x), reference(x)), x))
            .max_by_key(|&(d, _)| d)
            .unwrap_or((0, 0.0))
    }

    #[test]
    fn sine_and_cosine_track_libm() {
        let mut next = stream();
        let mut inputs = Vec::new();
        for bound in [0.8, 10.0, 1e6, 1e12, 9.2e18] {
            inputs.extend((0..20_000).map(|_| uniform(next(), -bound, bound)));
        }
        // Next to multiples of pi/2, where the reduction cancels.
        inputs.extend((1..5_000).map(|n| f64::from(n) * std::f64::consts::FRAC_PI_2));
        inputs.extend([1e-8, 1e-300, 5e-324, -5e-324, 9.223_372_036_854_775e18]);
        let (d, x) = worst(inputs.iter().copied(), |x| one(&SINE, x), f64::sin);
        assert!(d <= 2, "sin({x:e}) is {d} ulps off");
        let (d, x) = worst(inputs.iter().copied(), |x| one(&COSINE, x), f64::cos);
        assert!(d <= 2, "cos({x:e}) is {d} ulps off");
    }

    #[test]
    fn tangent_and_the_pair_track_libm() {
        let mut next = stream();
        let mut inputs = Vec::new();
        for bound in [0.8, 10.0, 1e6, 1e12, 9.2e18] {
            inputs.extend((0..20_000).map(|_| uniform(next(), -bound, bound)));
        }
        inputs.extend((1..5_000).map(|n| f64::from(n) * std::f64::consts::FRAC_PI_4));
        inputs.extend([1e-8, 1e-300, 5e-324, -5e-324]);
        let (d, x) = worst(inputs.iter().copied(), |x| one(&TANGENT, x), f64::tan);
        assert!(d <= 3, "tan({x:e}) is {d} ulps off");
        for x in inputs {
            let [cos, sin, c2] = SINE_COSINE.eval::<3>([x, 0.0]);
            assert_eq!(cos, one(&COSINE, x).to_bits());
            assert_eq!(sin, one(&SINE, x).to_bits());
            assert_eq!(c2, 0);
        }
    }

    #[test]
    fn arctangent_tracks_libm() {
        let mut next = stream();
        let check = |x: f64, y: f64| {
            let (got, expected) = (two(&ARCTANGENT, x, y), y.atan2(x));
            let d = ulps(got, expected);
            assert!(d <= 2, "atan2({y:e}, {x:e}) = {got:e} is {d} ulps off");
            assert_eq!(got.is_sign_negative(), expected.is_sign_negative());
        };
        for _ in 0..100_000 {
            check(uniform(next(), -2.0, 2.0), uniform(next(), -2.0, 2.0));
            let (x, y) = (f64::from_bits(next()), f64::from_bits(next()));
            if !x.is_nan() && !y.is_nan() {
                check(x, y);
            }
        }
        let edges = [0.0, 5e-324, 1e-310, 1.0, f64::MAX, f64::INFINITY];
        for x in edges {
            for y in edges {
                for (x, y) in [(x, y), (-x, y), (x, -y), (-x, -y)] {
                    check(x, y);
                }
            }
        }
    }

    #[test]
    fn logarithms_track_libm() {
        let mut next = stream();
        let mut inputs: Vec<f64> = (0..50_000).map(|_| f64::from_bits(next() >> 1)).collect();
        inputs.retain(|x| x.is_finite());
        inputs.extend((0..20_000).map(|_| uniform(next(), 0.5, 2.0)));
        inputs.extend([5e-324, 1e-310, 1.0, 2.0, 1024.0, f64::MAX]);
        let (d, x) = worst(inputs.into_iter(), |x| two(&FYL2X, x, 1.0), f64::log2);
        assert!(d <= 2, "log2({x:e}) is {d} ulps off");
        let mut inputs: Vec<f64> = (0..50_000).map(|_| uniform(next(), -0.29, 0.29)).collect();
        inputs.extend((0..20_000).map(|_| uniform(next(), -0.999, 100.0)));
        inputs.extend([1e-20, -1e-20, 1e-310, 5e-324, 1e300]);
        let (d, x) = worst(
            inputs.into_iter(),
            |x| two(&FYL2XP1, x, 1.0),
            |x| x.ln_1p() * std::f64::consts::LOG2_E,
        );
        assert!(d <= 3, "log2(1 + {x:e}) is {d} ulps off");
    }

    #[test]
    fn exponential_tracks_libm() {
        let mut next = stream();
        let mut inputs: Vec<f64> = (0..50_000).map(|_| uniform(next(), -1.0, 1.0)).collect();
        inputs.extend([1e-20, -1e-20, 1e-310, 5e-324, 0.5, -0.5, 1.0, -1.0]);
        // `exp_m1(x * ln 2)` carries the rounding of the product itself.
        let (d, x) = worst(
            inputs.into_iter(),
            |x| one(&F2XM1, x),
            |x| (x * std::f64::consts::LN_2).exp_m1(),
        );
        assert!(d <= 3, "2^{x:e} - 1 is {d} ulps off");
        // Outside the domain x87 defines, only the right neighbourhood.
        for x in [2.0_f64, -2.0, 10.5, 60.25, 1000.75, 1023.75, -60.0, -2000.0] {
            let expected = x.exp2() - 1.0;
            let got = one(&F2XM1, x);
            assert!(
                ulps(got, expected) <= 8,
                "2^{x} - 1 = {got:e}, not {expected:e}"
            );
        }
        assert_eq!(one(&F2XM1, 1024.0), f64::INFINITY);
        assert_eq!(one(&F2XM1, f64::INFINITY), f64::INFINITY);
        assert_eq!(one(&F2XM1, f64::NEG_INFINITY), -1.0);
    }

    #[test]
    fn special_operands() {
        let default = DEFAULT_NAN;
        for program in [&*SINE, &*COSINE] {
            let [value, c2] = program.eval::<2>([f64::INFINITY, 0.0]);
            assert_eq!((value, c2), (default, 0));
            let [value, c2] = program.eval::<2>([-1e19, 0.0]);
            assert_eq!((value, c2), ((-1e19_f64).to_bits(), C2));
        }
        assert_eq!(one(&SINE, -0.0).to_bits(), SIGN);
        assert_eq!(one(&COSINE, -0.0), 1.0);
        assert_eq!(one(&F2XM1, -0.0).to_bits(), SIGN);
        let signalling = f64::from_bits(0x7FF0_0000_0000_0001);
        for program in [&*SINE, &*COSINE, &*F2XM1] {
            assert_eq!(
                one(program, signalling).to_bits(),
                signalling.to_bits() | QUIET
            );
        }
        assert_eq!(two(&FYL2X, 0.0, 2.0), f64::NEG_INFINITY);
        assert_eq!(two(&FYL2X, -0.0, -2.0), f64::INFINITY);
        assert_eq!(two(&FYL2X, f64::INFINITY, 2.0), f64::INFINITY);
        assert_eq!(two(&FYL2X, 8.0, 2.0), 6.0);
        assert_eq!(two(&FYL2X, -1.0, 2.0).to_bits(), default);
        assert_eq!(two(&FYL2X, 0.0, 0.0).to_bits(), default);
        assert_eq!(two(&FYL2X, 1.0, f64::INFINITY).to_bits(), default);
        assert_eq!(
            two(&FYL2X, -1.0, signalling).to_bits(),
            signalling.to_bits() | QUIET
        );
        assert_eq!(two(&FYL2XP1, -0.0, 2.0).to_bits(), SIGN);
        assert_eq!(two(&FYL2XP1, 0.0, 2.0).to_bits(), 0);
        assert_eq!(two(&FYL2XP1, -1.0, 2.0), f64::NEG_INFINITY);
        assert_eq!(two(&FYL2XP1, -2.0, 2.0).to_bits(), default);
        assert_eq!(two(&FYL2XP1, f64::INFINITY, 2.0), f64::INFINITY);
    }
}
