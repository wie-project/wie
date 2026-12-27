//! SSE opcode enums shared by every backend.
//!
//! Each variant names one guest operation; the explicit discriminants document
//! the historical opcode numbering and are not an ABI any more.

#[derive(Clone, Copy)]
pub(super) enum SseBitOp {
    Xor,
    And,
    Or,
    Andn,
}

#[derive(Clone, Copy)]
pub(super) enum FpOp {
    Add,
    Sub,
    Mul,
    Div,
}

/// Packed-integer opcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SseIntOp {
    Paddb = 0,
    Paddw = 1,
    Paddd = 2,
    Paddq = 3,
    Psubb = 4,
    Psubw = 5,
    Psubd = 6,
    Psubq = 7,
    Paddsb = 8,
    Paddsw = 9,
    Paddusb = 10,
    Paddusw = 11,
    Psubsb = 12,
    Psubsw = 13,
    Psubusb = 14,
    Psubusw = 15,
    Pmullw = 16,
    Pmulhw = 17,
    Pmulhuw = 18,
    Pmuludq = 19,
    Pmaddwd = 20,
    Pcmpeqb = 21,
    Pcmpeqw = 22,
    Pcmpeqd = 23,
    Pcmpgtb = 24,
    Pcmpgtw = 25,
    Pcmpgtd = 26,
    Packsswb = 27,
    Packssdw = 28,
    Packuswb = 29,
    Punpcklbw = 30,
    Punpcklwd = 31,
    Punpckldq = 32,
    /// High-sub-lane interleave used for the result's high half of `punpckh*`
    /// (the low half reuses the matching `Punpckl*` op over the high halves).
    PunpckHiBw = 33,
    PunpckHiWd = 34,
    PunpckHiDq = 35,
    Psadbw = 36,
}

impl SseIntOp {
    /// Order the four operand halves for the two half-wide evaluations.
    ///
    /// Callers compute `lo = op(a_lo, b_lo)` and `hi = op(a_hi, b_hi)`. That
    /// is right for lane-wise ops and wrong for the packs, whose low result
    /// half narrows **both halves of the destination** and whose high half
    /// narrows both halves of the source. Takes and returns
    /// `(a_lo, a_hi, b_lo, b_hi)`.
    pub(crate) fn half_operands<T>(self, a_lo: T, a_hi: T, b_lo: T, b_hi: T) -> (T, T, T, T) {
        if matches!(self, Self::Packsswb | Self::Packssdw | Self::Packuswb) {
            (a_lo, b_lo, a_hi, b_hi)
        } else {
            (a_lo, a_hi, b_lo, b_hi)
        }
    }
}

/// Packed-shift opcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SseShiftOp {
    Psllw = 0,
    Pslld = 1,
    Psllq = 2,
    Psrlw = 3,
    Psrld = 4,
    Psrlq = 5,
    Psraw = 6,
    Psrad = 7,
}

/// Packed/scalar FP unary opcode (sqrt family).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SseFpUnOp {
    /// 2 f32 lanes per half.
    Sqrtps = 0,
    /// 1 f64 lane per half.
    Sqrtpd = 1,
    /// Scalar low f32 lane.
    Sqrtss = 2,
    /// Scalar low f64 lane.
    Sqrtsd = 3,
}

/// FP min/max opcode (scalar + packed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SseFpBinOp {
    /// 2 f32 lanes per half.
    Minps = 0,
    Maxps = 1,
    /// 1 f64 lane per half.
    Minpd = 2,
    Maxpd = 3,
    /// Scalar low f32 lane.
    Minss = 4,
    Maxss = 5,
    /// Scalar low f64 lane.
    Minsd = 6,
    Maxsd = 7,
}

/// ABI-stable convert opcode (GPR↔FP and packed FP↔int).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SseCvtOp {
    Cvtsi2ss32 = 0,
    Cvtsi2ss64 = 1,
    Cvtsi2sd32 = 2,
    Cvtsi2sd64 = 3,
    Cvttss2si32 = 4,
    Cvtss2si32 = 5,
    Cvttss2si64 = 6,
    Cvtss2si64 = 7,
    Cvttsd2si32 = 8,
    Cvtsd2si32 = 9,
    Cvttsd2si64 = 10,
    Cvtsd2si64 = 11,
    /// 2 f32 lanes → 2 i32 lanes (round-nearest).
    Cvtps2dq = 12,
    /// 2 i32 lanes → 2 f32 lanes.
    Cvtdq2ps = 13,
    /// 2 f32 lanes → 2 i32 lanes (truncate).
    Cvttps2dq = 14,
    /// 1 f64 lane (64-bit half) → i32 (MXCSR round-nearest; default).
    Cvtpd2dq = 15,
    /// 1 f64 lane (64-bit half) → f32 (64-bit half → f32 bits).
    Cvtpd2ps = 16,
    /// 1 f64 lane (64-bit half) → i32 (truncate toward zero).
    Cvttpd2dq = 19,
}
