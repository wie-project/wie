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
    /// `sincos`: `(cos(x), sin(x), 0, 0)`, the register layout SM4 writes.
    SinCos,
    Negate,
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
    Input {
        register: u32,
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
    /// `sample`, `sample_l`, `sample_b`, `sample_c` (depth compare included as
    /// a plain sample, since Metal's compare sampler is bound by the pipeline).
    Sample {
        resource: u32,
        sampler: u32,
        coord: Box<IrExpr>,
        level: Level,
        lod: Option<Box<IrExpr>>,
        offset: Option<Lanes4<i8>>,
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
}

/// A destination a [`IrStmt::Write`] can target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dest {
    /// `r#`, the temp file.
    Temp(u32),
    /// `o#`, an output register; `to_naga` keeps an accumulator per register and
    /// assembles the entry point's result from them at the end.
    Output(u32),
}

/// A flow-control condition: `if_z`/`if_nz` on a register.
#[derive(Debug, Clone)]
pub(crate) struct Condition {
    pub value: IrExpr,
    pub nonzero: bool,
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
}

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
    /// `dcl_thread_group`, defaulting to `1,1,1`.
    pub thread_group: [u32; 3],
    /// Which compute system values the body reads.
    pub builtins: ComputeBuiltins,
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
            thread_group: [1, 1, 1],
            builtins: ComputeBuiltins::default(),
            body: Vec::new(),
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
                IrExpr::Sample { coord, lod, .. } => {
                    expr(coord, buffer, space, out);
                    if let Some(lod) = lod {
                        expr(lod, buffer, space, out);
                    }
                }
                IrExpr::Fetch { coord, lod, .. } => {
                    expr(coord, buffer, space, out);
                    expr(lod, buffer, space, out);
                }
                IrExpr::BufferRead { word, .. } => expr(word, buffer, space, out),
                // A dynamically indexed read names no register statically, so
                // it cannot widen the buffer's known extent; only the index
                // expression's own reads are walked.
                IrExpr::ConstRegisterIndexed { index, .. } => expr(index, buffer, space, out),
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
