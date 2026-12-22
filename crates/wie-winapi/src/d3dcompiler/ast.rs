//! The HLSL syntax tree this compiler parses into and lowers from.
//!
//! It is deliberately *typed* where the guest's source is typed (a `float3` is a
//! three-lane float vector, a `cbuffer` member knows its register) and untyped
//! where HLSL itself is (`Expr` carries no type: a `float` parameter may receive
//! an `int`, and `asfloat`/`asuint` reinterpret). Codegen re-derives the
//! interpretation per instruction, which is also how the target bytecode works.
//!
//! Only the subset in the module docs of [`super`] exists here. Everything else
//! is a parse error naming the construct rather than a silent mis-lowering.

/// A scalar element type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Scalar {
    Float,
    Int,
    Uint,
    Bool,
}

impl Scalar {
    /// The `d3dcompiler` register component type (`D3D_REGISTER_COMPONENT_TYPE`).
    pub(super) const fn component_type(self) -> u32 {
        match self {
            Self::Float => 3,
            Self::Int => 2,
            Self::Uint => 1,
            Self::Bool => 1,
        }
    }
}

/// A type as written.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Type {
    Void,
    Scalar(Scalar),
    /// A vector of 2–4 lanes.
    Vector(Scalar, u8),
    /// A matrix: rows, columns.
    Matrix(Scalar, u8, u8),
    /// A `struct` declared in this translation unit.
    Struct(String),
    /// A resource object.
    Object(Object),
}

impl Type {
    /// Lanes in one register for this type: a matrix fills one register per
    /// column, so its register width is its row count.
    pub(super) const fn lanes(&self) -> u8 {
        match self {
            Self::Scalar(_) | Self::Object(_) | Self::Void => 1,
            Self::Vector(_, lanes) => *lanes,
            Self::Matrix(_, rows, _) => *rows,
            Self::Struct(_) => 4,
        }
    }

    /// 16-byte registers this type occupies in a constant buffer.
    pub(super) const fn registers(&self) -> u32 {
        match self {
            Self::Matrix(_, _, cols) => {
                let columns = *cols as u32;
                if columns == 0 { 1 } else { columns }
            }
            _ => 1,
        }
    }

    /// The scalar element type, defaulting to `float` for a struct or object.
    pub(super) const fn scalar(&self) -> Scalar {
        match self {
            Self::Scalar(scalar) | Self::Vector(scalar, _) | Self::Matrix(scalar, _, _) => *scalar,
            _ => Scalar::Float,
        }
    }
}

/// A resource object type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Object {
    /// A texture: dimensions (1–3), whether it is a cube, arrayed, and whether it
    /// is a UAV (`RWTexture2D`).
    Texture {
        dimensions: u8,
        cube: bool,
        arrayed: bool,
        read_write: bool,
    },
    /// A `SamplerState`/`SamplerComparisonState`, or the legacy `sampler2D` family
    /// (`legacy`), which binds a texture *and* a sampler at one register.
    Sampler { legacy: LegacyShape },
    /// A `Buffer`/`StructuredBuffer`/`ByteAddressBuffer` and their `RW` forms.
    Buffer {
        structured: bool,
        raw: bool,
        read_write: bool,
    },
}

/// The shape a legacy `sampler*` declaration names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LegacyShape {
    /// A `SamplerState`: no texture is implied.
    SamplerState,
    /// `sampler1D`.
    Tex1d,
    /// `sampler2D`.
    Tex2d,
    /// `sampler3D`.
    Tex3d,
    /// `samplerCUBE`.
    Cube,
}

impl LegacyShape {
    /// The texture dimensions this shape implies, for [`Object::Texture`].
    pub(super) const fn dimensions(self) -> u8 {
        match self {
            Self::Tex1d => 1,
            Self::Tex2d | Self::Cube => 2,
            Self::Tex3d => 3,
            Self::SamplerState => 2,
        }
    }

    /// Whether this shape implies a cube texture.
    pub(super) const fn cube(self) -> bool {
        matches!(self, Self::Cube)
    }

    /// Whether a texture is implied at all.
    pub(super) const fn implies_texture(self) -> bool {
        !matches!(self, Self::SamplerState)
    }
}

/// A semantic, split into its name and index: `TEXCOORD1` is `("TEXCOORD", 1)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Semantic {
    pub(super) name: String,
    pub(super) index: u32,
}

impl Semantic {
    /// Parse the spelling in an HLSL signature, upper-casing the name.
    pub(super) fn parse(text: &str) -> Self {
        let digits: String = text
            .chars()
            .rev()
            .take_while(char::is_ascii_digit)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let name = text
            .strip_suffix(digits.as_str())
            .unwrap_or(text)
            .to_ascii_uppercase();
        Self {
            name,
            index: digits.parse::<u32>().unwrap_or(0),
        }
    }

    /// `D3D_NAME` for the semantic — the fourth field of a signature element.
    ///
    /// Only the system values this compiler understands have a code; everything
    /// else is `D3D_NAME_UNDEFINED` (0), which is what a semantic like `POSITION`
    /// or `TEXCOORD` gets.
    pub(super) fn system_value(&self) -> u32 {
        match self.name.as_str() {
            "SV_POSITION" => 1,
            "SV_CLIPDISTANCE" => 2,
            "SV_CULLDISTANCE" => 3,
            "SV_RENDERTARGETARRAYINDEX" => 4,
            "SV_VIEWPORTARRAYINDEX" => 5,
            "SV_VERTEXID" => 6,
            "SV_PRIMITIVEID" => 7,
            "SV_INSTANCEID" => 8,
            "SV_ISFRONTFACE" => 9,
            "SV_SAMPLEINDEX" => 10,
            "SV_TARGET" => 64,
            "SV_DEPTH" => 65,
            "SV_COVERAGE" => 66,
            "SV_DEPTHGREATEREQUAL" => 67,
            "SV_DEPTHLESSEQUAL" => 68,
            "SV_DISPATCHTHREADID" => 69,
            "SV_GROUPID" => 70,
            "SV_GROUPTHREADID" => 71,
            "SV_GROUPINDEX" => 72,
            _ => 0,
        }
    }
}

/// The register class a binding names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RegisterClass {
    /// `c` for shader model 1–3 constants; treated as a constant buffer in SM 4+.
    Constant,
    /// `b`.
    Buffer,
    /// `t`.
    Texture,
    /// `s`.
    Sampler,
    /// `u`.
    Uav,
}

/// `register(b0, space0)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Register {
    pub(super) class: RegisterClass,
    pub(super) index: u32,
    pub(super) space: u32,
}

/// One declaration: an entry in a `cbuffer`, or a global resource.
#[derive(Clone, Debug)]
pub(super) struct Declaration {
    pub(super) ty: Type,
    pub(super) name: String,
    pub(super) semantic: Option<Semantic>,
    pub(super) register: Option<Register>,
    /// Array length, when the declaration is `type name[N]`.
    pub(super) array: Option<u32>,
    /// A `static` global: mutable shader state, not a `cbuffer` member.
    pub(super) is_static: bool,
    /// `= expr`, on a `static` global.
    pub(super) init: Option<Expr>,
}

/// A `cbuffer` block.
#[derive(Clone, Debug)]
pub(super) struct CBuffer {
    pub(super) name: String,
    pub(super) register: Option<Register>,
    pub(super) members: Vec<Declaration>,
}

/// A `struct` declaration.
#[derive(Clone, Debug)]
pub(super) struct StructDecl {
    pub(super) name: String,
    pub(super) fields: Vec<Declaration>,
}

/// One function parameter.
#[derive(Clone, Debug)]
pub(super) struct Parameter {
    pub(super) ty: Type,
    pub(super) name: String,
    pub(super) semantic: Option<Semantic>,
}

/// A function definition.
#[derive(Clone, Debug)]
pub(super) struct Function {
    pub(super) name: String,
    pub(super) ret: Type,
    pub(super) ret_semantic: Option<Semantic>,
    pub(super) params: Vec<Parameter>,
    pub(super) body: Vec<Stmt>,
}

/// A whole translation unit.
#[derive(Clone, Debug, Default)]
pub(super) struct TranslationUnit {
    /// `[numthreads(x, y, z)]` on the entry point, for a compute shader.
    pub(super) numthreads: Option<[u32; 3]>,
    pub(super) structs: Vec<StructDecl>,
    pub(super) cbuffers: Vec<CBuffer>,
    /// Globals outside a `cbuffer`: uniforms land in `$Globals`, resources get
    /// their own registers.
    pub(super) globals: Vec<Declaration>,
    pub(super) functions: Vec<Function>,
}

impl TranslationUnit {
    /// The struct declared under `name`.
    pub(super) fn structure(&self, name: &str) -> Option<&StructDecl> {
        self.structs.iter().find(|entry| entry.name == name)
    }

    /// The function defined under `name`.
    pub(super) fn function(&self, name: &str) -> Option<&Function> {
        self.functions.iter().find(|entry| entry.name == name)
    }
}

/// A binary operator as written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Modulo,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    Equal,
    NotEqual,
    And,
    Or,
    BitAnd,
    BitOr,
    BitXor,
    ShiftLeft,
    ShiftRight,
}

/// A unary operator as written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UnOp {
    Negate,
    Plus,
    Not,
    BitNot,
}

/// An expression.
#[derive(Clone, Debug)]
pub(super) enum Expr {
    /// An integer literal: `1`, `0x3F800000`.
    Int(i64),
    /// A floating literal.
    Float(f64),
    /// `true` / `false`.
    Bool(bool),
    /// A name: a local, a parameter, a `cbuffer` member, or a global.
    Ident(String),
    /// `.field` / `.xyzw` / `.rgba`.
    Field(Box<Expr>, String),
    /// `[index]`.
    Index(Box<Expr>, Box<Expr>),
    /// A free call: a constructor (`float3(...)`), an intrinsic (`dot`), or a
    /// user function.
    Call(String, Vec<Expr>),
    /// A method call: `texture.Sample(sampler, uv)`.
    Method(Box<Expr>, String, Vec<Expr>),
    /// A cast: `(float3)x`.
    Cast(Type, Box<Expr>),
    Unary(UnOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    /// `cond ? yes : no`.
    Ternary(Box<Expr>, Box<Expr>, Box<Expr>),
    /// `target++` / `--target`: the value after the update.
    Increment(Box<Expr>, i64),
}

/// A statement.
#[derive(Clone, Debug)]
pub(super) enum Stmt {
    /// `type name = init;` — one declarator.
    Decl {
        ty: Type,
        name: String,
        init: Option<Expr>,
    },
    /// `target = value;` or a compound assignment, with `op` naming it.
    Assign {
        target: Expr,
        op: Option<BinOp>,
        value: Expr,
    },
    /// `expr;`
    Expr(Expr),
    If {
        cond: Expr,
        then_body: Vec<Stmt>,
        else_body: Vec<Stmt>,
    },
    For {
        init: Option<Box<Stmt>>,
        cond: Option<Expr>,
        step: Option<Box<Stmt>>,
        body: Vec<Stmt>,
    },
    While {
        cond: Expr,
        body: Vec<Stmt>,
    },
    DoWhile {
        body: Vec<Stmt>,
        cond: Expr,
    },
    Return(Option<Expr>),
    /// `discard;` (and `clip(x)`, which the parser turns into a discard).
    Discard,
    Break,
    Continue,
    Block(Vec<Stmt>),
}
