//! The shader IR both front ends lower into, and `to_naga` raises to Naga.
//!
//! # Why a register-machine IR and not a typed expression tree
//!
//! SM 4.0–5.1 registers are *untyped*: a shader writes 32 bits and a later
//! instruction decides whether those bits are a float, an int, or a bool. A
//! typed IR would have to guess at the point of the write, and the guess would
//! be wrong exactly where shaders are cleverest (`asfloat` on a bit pattern it
//! just built, `resinfo`'s integer dimensions fed to a float comparison).
//!
//! So an [`IrExpr`] always produces four 32-bit lanes, interpreted as `f32`, and
//! every integer operation converts with a *bitcast* (`Convert::Bitcast` /
//! `Convert::FtoI` …), which is what the hardware does. The two places that
//! would otherwise lose information are handled explicitly: comparisons produce
//! an all-ones/zero lane mask (`select(cond, 0xFFFF_FFFF, 0)`), and conversions
//! name the target interpretation. `to_naga` maps this one-to-one onto Naga's
//! `Expression::As { convert: false }`, so the Metal source keeps the same bit
//! semantics — an `int4`→`float4` `as_type`, never a numeric conversion.
//!
//! # Writes are masked, reads are swizzled
//!
//! A DXBC operand carries its own swizzle and a destination carries its own
//! write mask, so the IR keeps both: [`IrExpr::Swizzle`] for reads and
//! `mask` on [`IrStmt::Write`] for writes. Nothing here is normalised to
//! "vector of N lanes", because doing so would have to invent a width for every
//! instruction and the hardware does not.

/// Lanes in an [`IrExpr`]'s value.
pub(crate) const LANES: usize = 4;

/// A four-component constant, in the interpretation the instruction expects.
pub(crate) type Lanes4<T> = [T; LANES];

/// A write mask: bit 0 is `.x`, bit 3 is `.w`.
pub(crate) type WriteMask = u8;

/// `0b1111`.
pub(crate) const MASK_ALL: WriteMask = 0xF;

/// The component-wise operations the IR carries, matching the DXBC ALU ops both
/// front ends can decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BinOp {
    // Float arithmetic.
    Add,
    Sub,
    Mul,
    Div,
    Min,
    Max,
    // Integer arithmetic.
    IAdd,
    ISub,
    IMul,
    IMin,
    IMax,
    UMin,
    UMax,
    UDiv,
    URem,
    And,
    Or,
    Xor,
    Shl,
    ShrI,
    ShrU,
    // Float comparisons: produce a lane mask, never a `bool`.
    Eq,
    Ne,
    Lt,
    Ge,
    // Integer comparisons: also lane masks.
    IEq,
    INe,
    ILt,
    IGe,
    ULt,
    UGe,
}

impl BinOp {
    /// Whether the operation reads its lanes as integers.
    ///
    /// `to_naga` bitcasts to `u32`/`i32` vectors for exactly these and back to
    /// `f32` afterwards, so a shader that ends up reading the bits as an int
    /// sees the value `and`/`iadd` produced.
    pub(crate) const fn is_integer(self) -> bool {
        matches!(
            self,
            Self::IAdd
                | Self::ISub
                | Self::IMul
                | Self::IMin
                | Self::IMax
                | Self::UMin
                | Self::UMax
                | Self::UDiv
                | Self::URem
                | Self::And
                | Self::Or
                | Self::Xor
                | Self::Shl
                | Self::ShrI
                | Self::ShrU
                | Self::IEq
                | Self::INe
                | Self::ILt
                | Self::IGe
                | Self::ULt
                | Self::UGe
        )
    }

    /// Whether the operation is a comparison, and therefore produces a mask.
    pub(crate) const fn is_comparison(self) -> bool {
        matches!(
            self,
            Self::Eq
                | Self::Ne
                | Self::Lt
                | Self::Ge
                | Self::IEq
                | Self::INe
                | Self::ILt
                | Self::IGe
                | Self::ULt
                | Self::UGe
        )
    }
}

/// The one-operand operations the IR carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnOp {
    /// `frc`.
    Fract,
    /// `floor`, which SM 4 and 5 spell `round_ni`: towards `-inf`.
    Floor,
    /// `round_ne`: the nearest integer, ties to even.
    RoundNearest,
    /// `ceil`, which SM 4 and 5 spell `round_pi`: towards `+inf`.
    Ceil,
    /// `round_z`: towards zero.
    Trunc,
    /// `_sat`: clamped to `[0, 1]`.
    Saturate,
    Sqrt,
    /// `rsq`.
    Rsq,
    /// `exp`: `2^x`, as in SM4.
    Exp2,
    /// `log`: `log2`, as in SM4.
    Log2,
    Sin,
    Cos,
    /// `f32tof16`: the bits of the half in the low 16.
    F32ToF16,
    /// `f16tof32`, from the low 16 bits.
    F16ToF32,
    /// `countbits`.
    CountBits,
    /// `bfrev`.
    ReverseBits,
    /// `firstbit_lo`: the lowest set bit's place, all ones for none.
    FirstBitLow,
    /// The zeros above the highest set bit.
    LeadingZeros,
    Negate,
    /// `abs`: the absolute value an operand modifier asks for.
    Abs,
    /// `deriv_rtx`: the change to the next pixel on the right.
    DerivX,
    /// `deriv_rty`: the change to the next pixel down.
    DerivY,
}

/// The three-operand operations: `mad` and `movc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TerOp {
    /// `a * b + c`.
    Mad,
    /// `a * b + c` on the bit patterns, for `imad`/`umad`.
    IMad,
    /// `a != 0 ? b : c`.
    Select,
}

/// A conversion between interpretations of the same bits, or between numeric
/// values of different kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConvertOp {
    /// Same bits, read as `f32` (`asfloat`, `utof` on DXIL bitcasts).
    Bitcast,
    /// `ftoi`.
    FtoI,
    /// `ftou`.
    FtoU,
    /// `itof`.
    Itof,
    /// `utof`.
    Utof,
}

/// The double-precision operations SM 5 has, and SM 5.1 adds.
///
/// Each is lowered through the soft-float helpers in
/// [`super::to_naga::double`], because Metal has no `f64`. A value is two 32-bit
/// components, low dword first: `.xy` is the first double of a register and
/// `.zw` the second, so one [`IrExpr::Double`] produces both and the write mask
/// picks which of them the instruction writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DoubleOp {
    /// `dadd`.
    Add,
    /// `dmul`.
    Mul,
    /// `ddiv`, SM 5.1's correctly rounded double divide.
    Div,
    /// `drcp`, SM 5.1's `1.0 / x`.
    Rcp,
    /// `dmin`.
    Min,
    /// `dmax`.
    Max,
    /// `deq`: a lane mask, not a bool.
    Eq,
    /// `dne`.
    Ne,
    /// `dlt`.
    Lt,
    /// `dge`.
    Ge,
    /// `dmov`.
    Mov,
    /// `dmovc`: `a != 0 ? b : c`, one condition lane per double.
    Movc,
    /// `dtof`: a double as a `float`, rounded to nearest-even.
    DtoF,
    /// `ftod`: a `float` as a double, which is exact.
    FtoD,
    /// `dtoi`, truncating towards zero and saturating.
    DtoI,
    /// `dtou`, truncating towards zero and saturating.
    DtoU,
    /// `itod`.
    ItoD,
    /// `utod`.
    UtoD,
}

impl DoubleOp {
    /// How many value operands the operation reads.
    pub(crate) const fn operands(self) -> usize {
        match self {
            Self::Mov | Self::Rcp | Self::DtoF | Self::DtoI | Self::DtoU => 1,
            Self::Movc => 3,
            _ => 2,
        }
    }

    /// The shader-assembly name, for a diagnostic.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Add => "dadd",
            Self::Mul => "dmul",
            Self::Div => "ddiv",
            Self::Rcp => "drcp",
            Self::Min => "dmin",
            Self::Max => "dmax",
            Self::Eq => "deq",
            Self::Ne => "dne",
            Self::Lt => "dlt",
            Self::Ge => "dge",
            Self::Mov => "dmov",
            Self::Movc => "dmovc",
            Self::DtoF => "dtof",
            Self::FtoD => "ftod",
            Self::DtoI => "dtoi",
            Self::DtoU => "dtou",
            Self::ItoD => "itod",
            Self::UtoD => "utod",
        }
    }
}

/// How a texture read picks its mip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Level {
    /// Implicit derivative, `sample`.
    Implicit,
    /// Explicit zero, `sample` in a loop-free context / `ld` without a mip.
    Zero,
    /// `sample_l`.
    Exact,
    /// `sample_b`.
    Bias,
}

/// What a `resinfo`/`bufinfo` asks about its resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InfoKind {
    /// `(width, height, 1, mip count)`.
    Dimensions,
    /// `(mip count, 0, 0, 0)`.
    Levels,
}

/// A compute-stage system value the shader reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThreadSpace {
    /// `SV_DispatchThreadID`.
    ThreadId,
    /// `SV_GroupID`.
    GroupId,
    /// `SV_GroupThreadID`.
    ThreadIdInGroup,
    /// `SV_GroupIndex`.
    FlattenedThreadIdInGroup,
}

impl ThreadSpace {
    /// The bit this read sets in [`ComputeBuiltins`].
    const fn flag(self) -> u8 {
        match self {
            Self::ThreadId => ComputeBuiltins::THREAD_ID,
            Self::GroupId => ComputeBuiltins::GROUP_ID,
            Self::ThreadIdInGroup => ComputeBuiltins::THREAD_ID_IN_GROUP,
            Self::FlattenedThreadIdInGroup => ComputeBuiltins::FLATTENED_THREAD_ID,
        }
    }
}

/// Which compute system values a module reads.
///
/// `to_naga` declares one entry-point argument per set bit: Naga only emits a
/// `[[thread_position_in_grid]]` parameter for a builtin an argument names, and
/// declaring one the shader never reads would put an unused argument in every
/// Metal function this module compiles.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ComputeBuiltins(u8);

impl ComputeBuiltins {
    pub(crate) const THREAD_ID: u8 = 1 << 0;
    pub(crate) const GROUP_ID: u8 = 1 << 1;
    pub(crate) const THREAD_ID_IN_GROUP: u8 = 1 << 2;
    pub(crate) const FLATTENED_THREAD_ID: u8 = 1 << 3;
    /// Record a read of `space`.
    pub(crate) fn note(&mut self, space: ThreadSpace) {
        self.0 |= space.flag();
    }

    /// Whether `flag` was noted.
    pub(crate) fn contains(self, flag: u8) -> bool {
        self.0 & flag != 0
    }
}

/// A value-producing node.
///
/// Every variant produces four lanes; a shader that reads one lane reads it
/// through a `Swizzle`, which is how the bytecode expresses it too.
#[derive(Debug, Clone)]
pub(crate) enum IrExpr {
    /// Four `f32` literals.
    Float(Lanes4<f32>),
    /// Four `u32` literals, for `iadd`/`and`/`ult` against a constant.
    Uint(Lanes4<u32>),
    /// A temp register read.
    Temp(u32),
    /// A shader input read, by `v#`/input register.
    ///
    /// `vertex` is the vertex of the input primitive, which is what a geometry
    /// shader's two-dimensional `v[1][0]` operand names; every other stage
    /// declares one vertex and reads 0.
    Input {
        register: u32,
        vertex: u32,
    },
    /// One 16-byte register of constant buffer `buffer` (space `space`).
    ConstRegister {
        buffer: u32,
        space: u32,
        index: u32,
    },
    /// A constant buffer register indexed by a computed value: `cb#[[x]]`.
    ConstRegisterIndexed {
        buffer: u32,
        space: u32,
        index: Box<IrExpr>,
    },
    /// `icb[index]`: one vec4 of the `dcl_immediateConstantBuffer` payload,
    /// at an index that may be computed.
    ImmediateConstantBuffer {
        index: Box<IrExpr>,
    },
    /// One row of the `x#` arrays, which all share one array of
    /// [`ShaderModule::indexable_rows`].
    IndexableTemp {
        row: Box<IrExpr>,
    },
    /// Reorder/splat lanes.
    Swizzle {
        value: Box<IrExpr>,
        lanes: Lanes4<u8>,
    },
    Unary {
        op: UnOp,
        value: Box<IrExpr>,
    },
    Binary {
        op: BinOp,
        lhs: Box<IrExpr>,
        rhs: Box<IrExpr>,
    },
    Ternary {
        op: TerOp,
        a: Box<IrExpr>,
        b: Box<IrExpr>,
        c: Box<IrExpr>,
    },
    /// `dp2`/`dp3`/`dp4`, splatted into all four lanes as SM4 does.
    Dot {
        lhs: Box<IrExpr>,
        rhs: Box<IrExpr>,
        lanes: u8,
    },
    Convert {
        op: ConvertOp,
        value: Box<IrExpr>,
    },
    /// `sample`, `sample_l`, `sample_b`, `sample_c`.
    Sample {
        resource: u32,
        sampler: u32,
        coord: Box<IrExpr>,
        level: Level,
        lod: Option<Box<IrExpr>>,
        offset: Option<Lanes4<i8>>,
        /// The depth `sample_c` compares each texel with.
        compare: Option<Box<IrExpr>>,
    },
    /// `ld`: a texel fetch at an explicit integer coordinate and mip.
    Fetch {
        resource: u32,
        coord: Box<IrExpr>,
        lod: Box<IrExpr>,
    },
    /// `resinfo` / `bufinfo`. `integer` is `resinfo`'s `_uint` return type:
    /// without it the query's dimensions are converted to float values rather
    /// than left as their integer bit patterns.
    Info {
        resource: u32,
        kind: InfoKind,
        integer: bool,
    },
    /// Four 32-bit words read from a UAV buffer at `word`.
    BufferRead {
        register: u32,
        word: Box<IrExpr>,
    },
    /// A compute system value, zero-extended into the float lanes' bits.
    ThreadId {
        space: ThreadSpace,
    },
    /// `vicp[vertex][register]`: an input control point of a hull or domain
    /// shader, which is the vertex stage's output for that control point.
    InputControlPoint {
        vertex: Box<IrExpr>,
        register: u32,
    },
    /// `vocp[vertex][register]`: a hull shader's output control point, as its
    /// patch-constant phases read it back.
    OutputControlPoint {
        vertex: Box<IrExpr>,
        register: u32,
    },
    /// `vpc[register]`: a patch constant, the values a hull shader's
    /// patch-constant phases produced.
    PatchConstant {
        register: u32,
    },
    /// `vDomain`: the tessellator's domain location, `(u, v, w)` with `w` zero
    /// outside a triangle patch.
    DomainPoint,
    /// `vOutputControlPointID`: which output control point the control-point
    /// phase is writing.
    ControlPointId,
    /// `vForkInstanceID` / `vJoinInstanceID`: which instance of a patch-constant
    /// phase this invocation is.
    PhaseInstance {
        fork: bool,
    },
    /// A double-precision operation, producing two doubles: `.xy` is the first
    /// and `.zw` the second, low dword first. `to_naga` lowers it through the
    /// soft-float helpers rather than a Metal instruction, because Metal has no
    /// `f64`.
    Double {
        op: DoubleOp,
        a: Box<IrExpr>,
        b: Option<Box<IrExpr>>,
        c: Option<Box<IrExpr>>,
    },
}

/// A destination a [`IrStmt::Write`] can target.
#[derive(Debug, Clone)]
pub(crate) enum Dest {
    /// `r#`, the temp file.
    Temp(u32),
    /// `o#`, an output register; `to_naga` keeps an accumulator per register and
    /// assembles the entry point's result from them at the end.
    Output(u32),
    /// `o[expr]`: an output register chosen by a computed index.
    ///
    /// Only a hull shader's patch-constant phases produce one — a patch
    /// constant function that computes one factor per phase instance writes
    /// `o[instance]` — so the tessellation lowering is the only reader that has
    /// to honour it.
    OutputIndexed {
        /// The register the operand named, which the index is added to.
        base: u32,
        index: Box<IrExpr>,
    },
    /// One row of the `x#` arrays.
    IndexableTemp { row: Box<IrExpr> },
}

/// A flow-control condition: `if_z`/`if_nz` on a register.
#[derive(Debug, Clone)]
pub(crate) struct Condition {
    pub value: IrExpr,
    pub nonzero: bool,
}

/// One arm of an [`IrStmt::Switch`].
#[derive(Debug, Clone)]
pub(crate) struct SwitchCase {
    /// The `case` label, or `None` for `default`.
    pub value: Option<u32>,
    /// The statements this arm runs.
    pub body: Vec<IrStmt>,
}

/// The read-modify-write a UAV atomic performs.
///
/// The signed and unsigned min/max are separate variants rather than a flag,
/// because the storage's scalar type follows from the operation: `imin`/`imax`
/// order the buffer as `i32` and every other operation is bit-identical on
/// `u32`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AtomicOp {
    /// `atomic_iadd`.
    Add,
    /// `atomic_and`.
    And,
    /// `atomic_or`.
    Or,
    /// `atomic_xor`.
    Xor,
    /// `atomic_imin`.
    IMin,
    /// `atomic_imax`.
    IMax,
    /// `atomic_umin`.
    UMin,
    /// `atomic_umax`.
    UMax,
    /// `imm_atomic_exch`.
    Exchange,
    /// `atomic_cmp_store` / `imm_atomic_cmp_exch`.
    CompareExchange,
}

impl AtomicOp {
    /// Whether the operation orders the storage as `i32`.
    pub(crate) const fn is_signed(self) -> bool {
        matches!(self, Self::IMin | Self::IMax)
    }

    /// Whether the operation takes the second (`compare`) operand.
    pub(crate) const fn takes_compare(self) -> bool {
        matches!(self, Self::CompareExchange)
    }

    /// The shader-assembly name, for a diagnostic.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Add => "atomic_iadd",
            Self::And => "atomic_and",
            Self::Or => "atomic_or",
            Self::Xor => "atomic_xor",
            Self::IMin => "atomic_imin",
            Self::IMax => "atomic_imax",
            Self::UMin => "atomic_umin",
            Self::UMax => "atomic_umax",
            Self::Exchange => "imm_atomic_exch",
            Self::CompareExchange => "atomic_cmp_store",
        }
    }
}

/// A statement.
#[derive(Debug, Clone)]
pub(crate) enum IrStmt {
    /// `mov`/ALU write with a write mask.
    Write {
        dest: Dest,
        mask: WriteMask,
        value: IrExpr,
    },
    /// `if`/`else`/`endif`.
    If {
        test: Condition,
        then_body: Vec<IrStmt>,
        else_body: Vec<IrStmt>,
    },
    /// `loop`/`endloop`. SM4 has no loop header, so the body carries its own
    /// `break`/`breakc`.
    Loop {
        body: Vec<IrStmt>,
    },
    /// `switch`/`case`/`default`/`endswitch`.
    ///
    /// DXBC selects on one 32-bit *integer* component of the selector; arms
    /// fall through into the next when they do not `break`, which is what an
    /// arm's `break` statement is for.
    Switch {
        selector: IrExpr,
        cases: Vec<SwitchCase>,
    },
    /// A UAV read-modify-write: `atomic_*` and `imm_atomic_*`.
    Atomic {
        /// The `u#` register.
        register: u32,
        /// The address, in 32-bit words, of the element operated on.
        word: IrExpr,
        op: AtomicOp,
        /// The operand the operation applies.
        value: IrExpr,
        /// The comparison operand of `atomic_cmp_store`/`imm_atomic_cmp_exch`.
        compare: Option<IrExpr>,
        /// Where the pre-operation value goes, when the guest asked for it.
        result: Option<(Dest, WriteMask)>,
    },
    Break,
    Continue,
    /// `discard`: fragment kill.
    Discard,
    /// `store_uav_typed` on a typed UAV texture.
    StoreTexture {
        register: u32,
        coord: IrExpr,
        mask: WriteMask,
        value: IrExpr,
    },
    /// `store_structured`/`store_raw` into a UAV buffer, addressed in 32-bit
    /// words.
    StoreBuffer {
        register: u32,
        word: IrExpr,
        mask: WriteMask,
        value: IrExpr,
    },
    /// `sync`.
    Barrier,
    /// `emit` / `emit_stream` on stream 0: one output vertex.
    ///
    /// Only a geometry shader issues one, and no Metal stage can: the D3D11
    /// layer lowers the body a second time, into a compute kernel whose `emit`
    /// appends to an output vertex buffer ([`crate::gpu::shader::geometry`]).
    Emit,
    /// `cut` / `cut_stream` on stream 0: end the current output strip.
    Cut,
    /// `ret`.
    Return,
}

/// A constant buffer view (`b#`).
#[derive(Debug, Clone)]
pub(crate) struct ConstantBuffer {
    pub register: u32,
    pub space: u32,
    /// Size in 16-byte registers, from `RDEF`. Zero means "unknown", and the
    /// backend falls back to the highest register the code reads.
    pub registers: u32,
    pub name: String,
}

/// The shape of a texture, as far as this front end distinguishes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextureShape {
    Tex1d,
    Tex2d,
    Tex3d,
    Cube,
}

/// A sampled resource view (`t#`).
#[derive(Debug, Clone)]
pub(crate) struct Texture {
    pub register: u32,
    pub space: u32,
    pub shape: TextureShape,
    pub arrayed: bool,
    /// `sample_c` reads it: Metal wants the type of a depth texture for that.
    pub depth: bool,
}

/// Set in the register of a [`Uav`] that is really a buffer read through `t#`.
///
/// A `StructuredBuffer` and a `ByteAddressBuffer` are addressed exactly like
/// their `RW` forms and only the binding differs, so they share the list. The
/// bit keeps `t0` apart from `u0`, and leaves with [`super::ResourceBindingMap`].
pub(crate) const SRV_BUFFER: u32 = 0x1_0000;

/// A UAV (`u#`): a typed texture, a raw buffer, or a structured buffer.
#[derive(Debug, Clone)]
pub(crate) struct Uav {
    pub register: u32,
    pub space: u32,
    pub kind: UavKind,
}

/// What a UAV binding addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UavKind {
    /// A typed texture view, `dcl_uav_typed`.
    Texture(TextureShape),
    /// A `ByteAddressBuffer`-style UAV, `dcl_uav_raw`.
    Raw { stride: u32 },
    /// A `StructuredBuffer`-style UAV, `dcl_uav_structured`.
    Structured { stride: u32 },
}

/// A sampler (`s#`). Metal samplers are objects the caller binds; the compiler
/// only needs the slot.
#[derive(Debug, Clone)]
pub(crate) struct Sampler {
    pub register: u32,
    pub space: u32,
    /// `sample_c` compares through it.
    pub comparison: bool,
}

/// A UAV the body operates on with an atomic, and the interpretations the
/// buffer's storage has to be declared with.
///
/// The two flags are separate because `imin`/`imax` order the words as `i32`
/// and `umin`/`umax` as `u32`; every other atomic is bit-identical under
/// either. A register whose atomics need both gets one atomic view per
/// interpretation, and the caller binds the same buffer at each slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AtomicUav {
    /// The `u#` register.
    pub register: u32,
    /// The register space.
    pub space: u32,
    /// Whether a signed-minimum/maximum atomic reads the storage as `i32`.
    pub signed: bool,
    /// Whether an operation that ignores the order (or orders it as unsigned)
    /// needs the `u32` view.
    pub unsigned: bool,
}

/// The primitive a geometry shader's invocation consumes.
///
/// The value is what `dcl_inputprimitive` names; adjacency forms exist because
/// the primitive is assembled from a wider vertex window, not because the
/// shader sees a different shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputPrimitive {
    Point,
    Line,
    LineAdjacency,
    Triangle,
    TriangleAdjacency,
}

impl InputPrimitive {
    /// Vertices one invocation reads: `dcl_inputprimitive`'s vertex count.
    pub(crate) const fn vertices(self) -> u32 {
        match self {
            Self::Point => 1,
            Self::Line => 2,
            Self::LineAdjacency => 4,
            Self::Triangle => 3,
            Self::TriangleAdjacency => 6,
        }
    }

    /// The shader-assembly name, for a diagnostic.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Point => "point",
            Self::Line => "line",
            Self::LineAdjacency => "lineadj",
            Self::Triangle => "triangle",
            Self::TriangleAdjacency => "triangleadj",
        }
    }

    /// The topologies that assemble this primitive from a list.
    ///
    /// A strip input could be assembled too, but its vertices overlap between
    /// invocations in a way the pre-pass would have to number, so only the list
    /// forms are claimed.
    pub(crate) const fn list_topologies(self) -> &'static [u32] {
        // `D3D11_PRIMITIVE_TOPOLOGY` values: `POINTLIST` 1, `LINELIST` 2,
        // `TRIANGLELIST` 4, `LINELIST_ADJ` 10, `TRIANGLELIST_ADJ` 12.
        match self {
            Self::Point => &[1],
            Self::Line => &[2],
            Self::LineAdjacency => &[10],
            Self::Triangle => &[4],
            Self::TriangleAdjacency => &[12],
        }
    }
}

/// The primitive a geometry shader emits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputTopology {
    PointList,
    LineStrip,
    TriangleStrip,
}

impl OutputTopology {
    /// Index-buffer entries one emitted vertex can need: a point is one index,
    /// a line two, a triangle three. The pre-pass reserves this many per
    /// emitted vertex so an invocation's strip never overruns its slot.
    pub(crate) const fn indices_per_vertex(self) -> u32 {
        match self {
            Self::PointList => 1,
            Self::LineStrip => 2,
            Self::TriangleStrip => 3,
        }
    }

    /// The `D3D11_PRIMITIVE_TOPOLOGY` the produced list is drawn with.
    pub(crate) const fn draw_topology(self) -> u32 {
        match self {
            Self::PointList => 1,
            Self::LineStrip => 2,
            Self::TriangleStrip => 4,
        }
    }
}

/// The register a signature gives `SV_PrimitiveID` in a geometry shader, which
/// reads it from `vPrim` and not from a `v#`.
pub(crate) const PRIMITIVE_ID_REGISTER: u32 = u32::MAX;

/// What a geometry shader declares about its primitive streams.
///
/// Present on a module only when `dcl_inputprimitive`/`dcl_outputtopology` were
/// decoded, which makes it the answer to "is this a geometry shader the pre-pass
/// can lower".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GeometryLayout {
    /// `dcl_inputprimitive`.
    pub(crate) input: InputPrimitive,
    /// `dcl_outputtopology`.
    pub(crate) output: OutputTopology,
    /// `dcl_maxout`: the most vertices one invocation may emit.
    pub(crate) max_output_vertices: u32,
    /// The vertex count `dcl_input v[n][m]` declared. Zero when the stream
    /// declared no inputs at all, which is a shader that only passes through
    /// `SV_PrimitiveID`.
    pub(crate) input_vertices: u32,
}

/// One entry of a hull shader's patch-constant signature (`PCSG`).
///
/// The register a patch constant lives in, plus the system value that says which
/// tess factor it is — which is the only way to tell `SV_TessFactor` from
/// `SV_InsideTessFactor`, since both carry the same semantic name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PatchConstant {
    /// The `o#` register the value is written to.
    pub(crate) register: u32,
    /// The semantic index: the `1` in `SV_TessFactor[1]`.
    pub(crate) index: u32,
    /// `D3D_NAME`: 11 `quad_edge`, 12 `quad_inside`, 13 `tri_edge`,
    /// 14 `tri_inside`, 15 `line_detail`, 16 `line_density`.
    pub(crate) system_value: u32,
    /// The write mask the declaration carried; the lowest set lane is the one
    /// the tessellator reads.
    pub(crate) mask: u8,
}

impl PatchConstant {
    /// The `SV_TessFactor` / `SV_InsideTessFactor` value this entry names.
    pub(crate) fn tess_factor(&self) -> Option<TessFactor> {
        let edge = |ordinal: u32| {
            Some(TessFactor {
                kind: TessFactorKind::Edge,
                ordinal,
            })
        };
        let inside = |ordinal: u32| {
            Some(TessFactor {
                kind: TessFactorKind::Inside,
                ordinal,
            })
        };
        match self.system_value {
            11 | 13 => edge(self.index),
            12 | 14 => inside(self.index),
            15 => chosen(TessFactorKind::Edge, 1),
            16 => chosen(TessFactorKind::Edge, 0),
            _ => None,
        }
    }
}

/// `Some` for a fixed ordinal, so the closers above stay one line each.
const fn chosen(kind: TessFactorKind, ordinal: u32) -> Option<TessFactor> {
    Some(TessFactor { kind, ordinal })
}

/// Which tess factor a patch-constant entry carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TessFactor {
    pub(crate) kind: TessFactorKind,
    /// The edge (or inside axis) index the value feeds.
    pub(crate) ordinal: u32,
}

/// The two families of tess factor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TessFactorKind {
    /// `SV_TessFactor`: the per-edge factors, plus an isoline patch's line
    /// density and line detail.
    Edge,
    /// `SV_InsideTessFactor`: the interior factors.
    Inside,
}

/// What a hull shader declares and the phases it runs.
///
/// Present only when `hs_decls` was decoded, which makes it the answer to "is
/// this a hull shader the tessellation pre-pass can lower".
#[derive(Debug, Clone)]
pub(crate) struct HullLayout {
    /// `dcl_input_control_point_count`: how many control points one patch
    /// carries in.
    pub(crate) input_control_points: u32,
    /// `dcl_output_control_point_count`.
    pub(crate) output_control_points: u32,
    /// `dcl_tessellator_domain`.
    pub(crate) domain: super::tessellator::Domain,
    /// `dcl_tessellator_partitioning`.
    pub(crate) partitioning: super::tessellator::Partitioning,
    /// `dcl_tessellator_output_primitive`.
    pub(crate) output_primitive: super::tessellator::OutputPrimitive,
    /// `dcl_hs_max_tessfactor`, which clamps every factor the shader produces.
    pub(crate) max_tess_factor: f32,
    /// The `hs_control_point_phase` body, empty when the shader omits the phase
    /// — which is what the compiler does for a hull shader that passes its
    /// control points through unchanged.
    pub(crate) control_point_phase: Vec<IrStmt>,
    /// The `hs_fork_phase` bodies with their `dcl_hs_fork_phase_instance_count`.
    pub(crate) fork_phases: Vec<(Vec<IrStmt>, u32)>,
    /// The `hs_join_phase` body, empty when the shader omits the phase.
    pub(crate) join_phase: Vec<IrStmt>,
    /// Whether an `hs_join_phase` appeared at all, which an empty body cannot
    /// say on its own.
    pub(crate) has_join_phase: bool,
    /// The highest output register `dcl_indexrange` lets a computed write reach,
    /// plus one, or `1` when the shader declares no range.
    pub(crate) output_register_limit: u32,
}

/// What a domain shader declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DomainLayout {
    /// `dcl_input_control_point_count`: the control points the hull shader
    /// produced, which the tessellator tessellates.
    pub(crate) control_points: u32,
    /// `dcl_tessellator_domain`.
    pub(crate) domain: super::tessellator::Domain,
}

/// One shader, decoded.
#[derive(Debug, Clone)]
pub(crate) struct ShaderModule {
    pub stage: crate::gpu::shader::ShaderStage,
    /// Shader model the module was decoded from, for diagnostics.
    pub model: (u8, u8),
    /// Declared inputs, in `v#`/signature order.
    pub inputs: Vec<crate::gpu::shader::SignatureParam>,
    /// Declared outputs, in `o#`/signature order.
    pub outputs: Vec<crate::gpu::shader::SignatureParam>,
    pub constant_buffers: Vec<ConstantBuffer>,
    pub textures: Vec<Texture>,
    pub uavs: Vec<Uav>,
    pub samplers: Vec<Sampler>,
    /// `dcl_temps`.
    pub temps: u32,
    /// The rows of every `dcl_indexableTemp`, together.
    pub indexable_rows: u32,
    /// `dcl_thread_group`, defaulting to `1,1,1`.
    pub thread_group: [u32; 3],
    /// Which compute system values the body reads.
    pub builtins: ComputeBuiltins,
    /// The UAV registers the body atomically updates.
    pub atomic_uavs: Vec<AtomicUav>,
    /// What a geometry shader declares, and `None` for every other stage.
    pub geometry: Option<GeometryLayout>,
    /// What a hull shader declares and the phases it runs, and `None` for every
    /// other stage.
    pub hull: Option<HullLayout>,
    /// What a domain shader declares, and `None` for every other stage.
    pub domain: Option<DomainLayout>,
    /// A hull shader's patch-constant signature, from its `PCSG` chunk.
    pub patch_constants: Vec<PatchConstant>,
    /// The `dcl_immediateConstantBuffer` payload, one vec4 of raw 32-bit words
    /// per entry. The values are untyped bits: a read interprets them the way
    /// the consuming instruction does.
    pub immediate_constants: Vec<[u32; LANES]>,
    /// The element count every UAV buffer is declared with, when the module is
    /// one the D3D11 layer synthesised for a geometry pre-pass.
    ///
    /// Naga declares a `u#` as a runtime-sized array, whose Metal form needs a
    /// `_mslBufferSizes` argument. A synthesised module's buffers are allocated
    /// by the caller, so a fixed count is both possible and cheaper: it turns
    /// every access into a bounds-checked load against a known length.
    pub uav_words: Option<u32>,
    /// A pixel shader whose first two outputs are the two sources of one
    /// render target's blending, not two render targets.
    pub dual_source: bool,
    /// One bit per `v#` a pixel shader declares `nointerpolation`, or never
    /// reads.
    pub flat_inputs: u32,
    pub body: Vec<IrStmt>,
}

impl ShaderModule {
    /// An empty module for `stage`, with every collection ready to push into.
    pub(crate) fn new(stage: crate::gpu::shader::ShaderStage, model: (u8, u8)) -> Self {
        Self {
            stage,
            model,
            inputs: Vec::new(),
            outputs: Vec::new(),
            constant_buffers: Vec::new(),
            textures: Vec::new(),
            uavs: Vec::new(),
            samplers: Vec::new(),
            temps: 0,
            indexable_rows: 0,
            thread_group: [1, 1, 1],
            builtins: ComputeBuiltins::default(),
            atomic_uavs: Vec::new(),
            geometry: None,
            hull: None,
            domain: None,
            patch_constants: Vec::new(),
            immediate_constants: Vec::new(),
            uav_words: None,
            dual_source: false,
            flat_inputs: 0,
            body: Vec::new(),
        }
    }

    /// Record that UAV `register` is atomically updated by an operation whose
    /// storage interpretation is `signed`.
    pub(crate) fn note_atomic_uav(&mut self, register: u32, signed: bool) {
        match self
            .atomic_uavs
            .iter_mut()
            .find(|uav| uav.register == register && uav.space == 0)
        {
            Some(existing) => {
                if signed {
                    existing.signed = true;
                } else {
                    existing.unsigned = true;
                }
            }
            None => self.atomic_uavs.push(AtomicUav {
                register,
                space: 0,
                signed,
                unsigned: !signed,
            }),
        }
    }

    /// The constant buffer declared for `register`/`space`, if any.
    pub(crate) fn constant_buffer(&self, register: u32, space: u32) -> Option<&ConstantBuffer> {
        self.constant_buffers
            .iter()
            .find(|buffer| buffer.register == register && buffer.space == space)
    }

    /// A signature entry for `register` among `inputs`.
    pub(crate) fn input(&self, register: u32) -> Option<&crate::gpu::shader::SignatureParam> {
        self.inputs.iter().find(|param| param.register == register)
    }

    /// Whether a pixel shader takes `v<register>` from one corner of the
    /// primitive. Integers always are, whatever shares their register.
    pub(crate) fn is_flat_input(&self, register: u32) -> bool {
        1_u32
            .checked_shl(register)
            .is_some_and(|bit| self.flat_inputs & bit != 0)
            || self
                .inputs
                .iter()
                .any(|input| input.register == register && input.component.is_integer())
    }

    /// The highest constant-buffer register `buffer` reads, so a buffer `RDEF`
    /// sized 0 can still be declared large enough.
    pub(crate) fn highest_register_read(&self, buffer: u32, space: u32) -> Option<u32> {
        fn walk(body: &[IrStmt], buffer: u32, space: u32, out: &mut Option<u32>) {
            for stmt in body {
                match stmt {
                    IrStmt::Write { value, .. } => expr(value, buffer, space, out),
                    IrStmt::If {
                        test,
                        then_body,
                        else_body,
                    } => {
                        expr(&test.value, buffer, space, out);
                        walk(then_body, buffer, space, out);
                        walk(else_body, buffer, space, out);
                    }
                    IrStmt::Loop { body } => walk(body, buffer, space, out),
                    IrStmt::Switch { selector, cases } => {
                        expr(selector, buffer, space, out);
                        for case in cases {
                            walk(&case.body, buffer, space, out);
                        }
                    }
                    IrStmt::Atomic {
                        word,
                        value,
                        compare,
                        ..
                    } => {
                        expr(word, buffer, space, out);
                        expr(value, buffer, space, out);
                        if let Some(compare) = compare {
                            expr(compare, buffer, space, out);
                        }
                    }
                    IrStmt::StoreTexture { coord, value, .. } => {
                        expr(coord, buffer, space, out);
                        expr(value, buffer, space, out);
                    }
                    IrStmt::StoreBuffer { word, value, .. } => {
                        expr(word, buffer, space, out);
                        expr(value, buffer, space, out);
                    }
                    IrStmt::Break
                    | IrStmt::Continue
                    | IrStmt::Discard
                    | IrStmt::Barrier
                    | IrStmt::Emit
                    | IrStmt::Cut
                    | IrStmt::Return => {}
                }
            }
        }

        fn expr(value: &IrExpr, buffer: u32, space: u32, out: &mut Option<u32>) {
            match value {
                IrExpr::ConstRegister {
                    buffer: b,
                    space: s,
                    index,
                } if *b == buffer && *s == space => {
                    *out = Some(out.map_or(*index, |seen| seen.max(*index)));
                }
                IrExpr::Swizzle { value, .. }
                | IrExpr::Unary { value, .. }
                | IrExpr::Convert { value, .. } => expr(value, buffer, space, out),
                IrExpr::Binary { lhs, rhs, .. } => {
                    expr(lhs, buffer, space, out);
                    expr(rhs, buffer, space, out);
                }
                IrExpr::Ternary { a, b, c, .. } => {
                    expr(a, buffer, space, out);
                    expr(b, buffer, space, out);
                    expr(c, buffer, space, out);
                }
                IrExpr::Dot { lhs, rhs, .. } => {
                    expr(lhs, buffer, space, out);
                    expr(rhs, buffer, space, out);
                }
                IrExpr::Sample {
                    coord,
                    lod,
                    compare,
                    ..
                } => {
                    expr(coord, buffer, space, out);
                    for value in [lod, compare].into_iter().flatten() {
                        expr(value, buffer, space, out);
                    }
                }
                IrExpr::Fetch { coord, lod, .. } => {
                    expr(coord, buffer, space, out);
                    expr(lod, buffer, space, out);
                }
                IrExpr::BufferRead { word, .. } => expr(word, buffer, space, out),
                IrExpr::InputControlPoint { vertex, .. }
                | IrExpr::OutputControlPoint { vertex, .. } => expr(vertex, buffer, space, out),
                IrExpr::PatchConstant { .. }
                | IrExpr::DomainPoint
                | IrExpr::ControlPointId
                | IrExpr::PhaseInstance { .. } => {}
                IrExpr::Double { a, b, c, .. } => {
                    expr(a, buffer, space, out);
                    if let Some(operand) = b {
                        expr(operand, buffer, space, out);
                    }
                    if let Some(operand) = c {
                        expr(operand, buffer, space, out);
                    }
                }
                // A dynamically indexed read names no register statically, so
                // it cannot widen the buffer's known extent; only the index
                // expression's own reads are walked.
                IrExpr::ConstRegisterIndexed { index, .. }
                | IrExpr::ImmediateConstantBuffer { index }
                | IrExpr::IndexableTemp { row: index } => expr(index, buffer, space, out),
                IrExpr::ConstRegister { .. } => {}
                IrExpr::Float(_)
                | IrExpr::Uint(_)
                | IrExpr::Temp(_)
                | IrExpr::Input { .. }
                | IrExpr::Info { .. }
                | IrExpr::ThreadId { .. } => {}
            }
        }

        let mut out = None;
        walk(&self.body, buffer, space, &mut out);
        out
    }
}
