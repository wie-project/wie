// ── GLSL ES 1.00 software interpreter: language layer ───────────────────
//
// The lexer, recursive-descent parser, AST, static typechecker, and the
// shader/program object store (`glCreateShader` … `glLinkProgram`). The
// interpreter lives in [`super::glsl_exec`].
//
// Documented subset (the honest boundary): types float/int/bool/vec2..4/
// mat2..4/sampler2D; qualifiers attribute/varying/uniform (precision
// qualifiers parsed and ignored); constructors, arithmetic + comparison +
// logical operators, swizzle reads, assignment; if/else, `for` with a
// compile-time-constant bound ONLY (dynamic bounds → link error), return,
// blocks; user functions (recursion → link error); built-ins
// gl_Position/gl_Vertex/gl_Normal/gl_Color/gl_MultiTexCoord0/
// gl_ModelViewProjectionMatrix (vertex), gl_FragColor/gl_FragCoord/
// texture2D (fragment). Structs are supported flattened: a top-level
// `struct S { … };` declares a member table, `uniform S name;` (and
// `struct S { … } name;`) registers every leaf member under its dotted name
// (`name.field`, nested structs included) so glGetUniformLocation/glUniform*
// address them, member reads/writes `s.f` flatten to those dotted names at
// parse time, and locals of struct type expand into dotted member scope
// entries (no initializers). Struct-typed function parameters/returns,
// whole-struct assignment/copies, arrays, swizzle assignment, and member
// names spelled as swizzle masks (`s.xyz`) are documented-missing
// (link/compile error with a clear log).

use foldhash::{HashMap, HashMapExt};

use super::*;

/// `GL_VERTEX_SHADER` (gl.h).
pub(crate) const GL_VERTEX_SHADER: u32 = 0x8B31;
/// `GL_FRAGMENT_SHADER`.
pub(crate) const GL_FRAGMENT_SHADER: u32 = 0x8B30;
/// `GL_COMPILE_STATUS`.
pub(crate) const GL_COMPILE_STATUS: u32 = 0x8B81;
/// `GL_LINK_STATUS`.
pub(crate) const GL_LINK_STATUS: u32 = 0x8B82;
/// `GL_VALIDATE_STATUS`.
pub(crate) const GL_VALIDATE_STATUS: u32 = 0x8B83;
/// `GL_INFO_LOG_LENGTH`.
pub(crate) const GL_INFO_LOG_LENGTH: u32 = 0x8B84;
/// `GL_ATTACHED_SHADERS`.
pub(crate) const GL_ATTACHED_SHADERS: u32 = 0x8B85;
/// `GL_ACTIVE_UNIFORMS`.
pub(crate) const GL_ACTIVE_UNIFORMS: u32 = 0x8B86;
/// `GL_ACTIVE_ATTRIBUTES`.
pub(crate) const GL_ACTIVE_ATTRIBUTES: u32 = 0x8B89;
/// `GL_SHADER_SOURCE_LENGTH`.
pub(crate) const GL_SHADER_SOURCE_LENGTH: u32 = 0x8B88;
/// `GL_TEXTURE0` — the first texture-unit enum.
pub(crate) const GL_TEXTURE0: u32 = 0x84C0;

/// Maximum varying vec4 slots (link assigns each varying one slot; the
/// per-vertex/per-fragment data is fixed-size so the rasterizer can carry it).
pub(crate) const MAX_VARYINGS: usize = 8;
/// Floats per vertex carried through the rasterizer for varying
/// interpolation (MAX_VARYINGS × 4).
pub(crate) const MAX_VARYING_FLOATS: usize = MAX_VARYINGS * 4;

/// One runtime value. Scalars, vectors, matrices, bools, and sampler
/// handles (a texture unit index).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum GlslVal {
    /// Scalar float.
    F32(f32),
    /// 2-vector.
    V2([f32; 2]),
    /// 3-vector.
    V3([f32; 3]),
    /// 4-vector.
    V4([f32; 4]),
    /// 2×2 matrix (column-major).
    Mat2([f32; 4]),
    /// 3×3 matrix (column-major).
    Mat3([f32; 9]),
    /// 4×4 matrix (column-major).
    Mat4([f32; 16]),
    /// Boolean.
    Bool(bool),
    /// A sampler's texture-unit index.
    Sampler(u32),
}

impl GlslVal {
    /// The number of float components (0 for bool/sampler, N for matN).
    #[must_use]
    pub(crate) fn float_comps(self) -> u32 {
        match self {
            GlslVal::F32(_) => 1,
            GlslVal::V2(_) => 2,
            GlslVal::V3(_) => 3,
            GlslVal::V4(_) => 4,
            GlslVal::Mat2(_) => 4,
            GlslVal::Mat3(_) => 9,
            GlslVal::Mat4(_) => 16,
            GlslVal::Bool(_) | GlslVal::Sampler(_) => 0,
        }
    }
}

/// Base scalar type of a GLSL value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BaseType {
    Float,
    Int,
    Bool,
    Sampler,
}

/// Static GLSL type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GlslType {
    Scalar(BaseType),
    /// `Base::Float/Int/Bool` vector of `comps` components.
    Vec(BaseType, u32),
    /// N×N float matrix.
    Mat(u32),
}

impl GlslType {
    /// True for scalar (non-sampler) types — the operand a vec/mat broadcasts
    /// against in GLSL componentwise arithmetic.
    #[must_use]
    fn is_scalar(self) -> bool {
        matches!(
            self,
            GlslType::Scalar(BaseType::Float | BaseType::Int | BaseType::Bool)
        )
    }

    /// The number of float-equivalent components a constructor argument of
    /// this type contributes (scalar = 1, vecN = N, matN = N²).
    #[must_use]
    fn components(self) -> usize {
        match self {
            GlslType::Scalar(_) => 1,
            GlslType::Vec(_, n) => usize::try_from(n).unwrap_or(0),
            GlslType::Mat(n) => {
                let n = usize::try_from(n).unwrap_or(0);
                n * n
            }
        }
    }
}

/// Look up a declared type name (`float`, `vec2`, `mat3`, `sampler2D`, ...).
#[must_use]
fn parse_type_name(name: &str) -> Option<GlslType> {
    match name {
        "float" => Some(GlslType::Scalar(BaseType::Float)),
        "int" => Some(GlslType::Scalar(BaseType::Int)),
        "bool" => Some(GlslType::Scalar(BaseType::Bool)),
        "sampler2D" => Some(GlslType::Scalar(BaseType::Sampler)),
        "vec2" => Some(GlslType::Vec(BaseType::Float, 2)),
        "vec3" => Some(GlslType::Vec(BaseType::Float, 3)),
        "vec4" => Some(GlslType::Vec(BaseType::Float, 4)),
        "ivec2" => Some(GlslType::Vec(BaseType::Int, 2)),
        "ivec3" => Some(GlslType::Vec(BaseType::Int, 3)),
        "ivec4" => Some(GlslType::Vec(BaseType::Int, 4)),
        "bvec2" => Some(GlslType::Vec(BaseType::Bool, 2)),
        "bvec3" => Some(GlslType::Vec(BaseType::Bool, 3)),
        "bvec4" => Some(GlslType::Vec(BaseType::Bool, 4)),
        "mat2" => Some(GlslType::Mat(2)),
        "mat3" => Some(GlslType::Mat(3)),
        "mat4" => Some(GlslType::Mat(4)),
        _ => None,
    }
}

// ── Tokens ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Float(f32),
    Int(i32),
    Sym(String),
    Eof,
}

/// Hand-written GLSL ES tokenizer (identifiers, numbers, operators).
fn lex(source: &str) -> Result<Vec<Tok>, String> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0_usize;
    while i < chars.len() {
        let ch = chars.get(i).copied().unwrap_or('\0');
        if ch.is_whitespace() {
            i = i.saturating_add(1);
            continue;
        }
        if ch == '/' && chars.get(i.saturating_add(1)).copied() == Some('/') {
            while i < chars.len() && chars.get(i).copied().unwrap_or('\0') != '\n' {
                i = i.saturating_add(1);
            }
            continue;
        }
        if ch == '/' && chars.get(i.saturating_add(1)).copied() == Some('*') {
            let start_index = i;
            i = i.saturating_add(2);
            let mut closed = false;
            while i.saturating_add(1) < chars.len() {
                if chars.get(i).copied() == Some('*')
                    && chars.get(i.saturating_add(1)).copied() == Some('/')
                {
                    i = i.saturating_add(2);
                    closed = true;
                    break;
                }
                i = i.saturating_add(1);
            }
            if !closed {
                return Err(format!(
                    "line {}: unterminated block comment",
                    line_of(chars.as_slice(), start_index)
                ));
            }
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start_index = i;
            while i < chars.len()
                && (chars
                    .get(i)
                    .copied()
                    .unwrap_or('\0')
                    .is_ascii_alphanumeric()
                    || chars.get(i).copied().unwrap_or('\0') == '_')
            {
                i = i.saturating_add(1);
            }
            let lexeme: String = chars.get(start_index..i).unwrap_or(&[]).iter().collect();
            tokens.push(Tok::Ident(lexeme));
            continue;
        }
        if ch.is_ascii_digit()
            || (ch == '.'
                && chars
                    .get(i.saturating_add(1))
                    .is_some_and(|d| d.is_ascii_digit()))
        {
            let start_index = i;
            while i < chars.len() && chars.get(i).copied().unwrap_or('\0').is_ascii_digit() {
                i = i.saturating_add(1);
            }
            let mut is_float = false;
            if chars.get(i).copied() == Some('.') {
                is_float = true;
                i = i.saturating_add(1);
                while i < chars.len() && chars.get(i).copied().unwrap_or('\0').is_ascii_digit() {
                    i = i.saturating_add(1);
                }
            }
            if chars.get(i).copied() == Some('e') || chars.get(i).copied() == Some('E') {
                is_float = true;
                i = i.saturating_add(1);
                if chars.get(i).copied() == Some('+') || chars.get(i).copied() == Some('-') {
                    i = i.saturating_add(1);
                }
                while i < chars.len() && chars.get(i).copied().unwrap_or('\0').is_ascii_digit() {
                    i = i.saturating_add(1);
                }
            }
            let lexeme: String = chars.get(start_index..i).unwrap_or(&[]).iter().collect();
            if is_float {
                let value = lexeme.parse::<f32>().map_err(|_| {
                    format!(
                        "line {}: bad number {lexeme}",
                        line_of(chars.as_slice(), start_index)
                    )
                })?;
                tokens.push(Tok::Float(value));
            } else {
                let value = lexeme.parse::<i32>().map_err(|_| {
                    format!(
                        "line {}: bad number {lexeme}",
                        line_of(chars.as_slice(), start_index)
                    )
                })?;
                tokens.push(Tok::Int(value));
            }
            continue;
        }
        // Multi-char operators.
        let two_char: String = chars
            .get(i..i.saturating_add(2).min(chars.len()))
            .unwrap_or(&[])
            .iter()
            .collect();
        let sym = match two_char.as_str() {
            "==" | "!=" | "<=" | ">=" | "&&" | "||" | "+=" | "-=" | "*=" | "/=" => {
                i = i.saturating_add(2);
                two_char
            }
            _ => {
                let one_char = ch.to_string();
                i = i.saturating_add(1);
                one_char
            }
        };
        tokens.push(Tok::Sym(sym));
    }
    tokens.push(Tok::Eof);
    Ok(tokens)
}

fn line_of(chars: &[char], char_index: usize) -> usize {
    chars
        .get(..char_index)
        .unwrap_or(&[])
        .iter()
        .filter(|c| **c == '\n')
        .count()
        .saturating_add(1)
}

// ── AST ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Lt,
    Gt,
    Le,
    Ge,
    Eq,
    Ne,
    And,
    Or,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum UnOp {
    Neg,
    Not,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Expr {
    FloatLit(f32),
    IntLit(i32),
    BoolLit(bool),
    /// Variable read (local / built-in / uniform / varying).
    Var(String),
    /// Assignment to a variable name.
    Assign {
        name: String,
        value: Box<Expr>,
    },
    Bin {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Un {
        op: UnOp,
        e: Box<Expr>,
    },
    Ternary {
        cond: Box<Expr>,
        yes: Box<Expr>,
        no: Box<Expr>,
    },
    Call {
        name: String,
        args: Vec<Expr>,
    },
    /// A `vecN/matN` constructor call (`vec4(...)`), or a user function call.
    Constructor {
        type_name: String,
        args: Vec<Expr>,
    },
    /// Swizzle read (`v.yxw`).
    Swizzle {
        base: Box<Expr>,
        mask: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Qualifier {
    None,
    Attribute,
    Varying,
    Uniform,
    Const,
    /// GLSL 1.30+ `in` — a vertex attribute in a vertex shader, a varying
    /// input in a fragment shader.
    In,
    /// GLSL 1.30+ `out` — a varying output in a vertex shader, a colour
    /// output in a fragment shader.
    Out,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct VarDecl {
    pub qualifier: Qualifier,
    pub type_name: String,
    pub name: String,
    pub init: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Stmt {
    Decl(VarDecl),
    Expr(Expr),
    If {
        cond: Expr,
        then: Box<Stmt>,
        else_: Option<Box<Stmt>>,
    },
    For {
        init: VarDecl,
        cond: Expr,
        step: Expr,
        body: Box<Stmt>,
    },
    Return(Option<Expr>),
    Block(Vec<Stmt>),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FunctionDef {
    pub name: String,
    pub params: Vec<VarDecl>,
    pub return_type: String,
    pub body: Vec<Stmt>,
}

/// A `uniform Block { … } [instance];` or `struct Name { … } [instance];`
/// declaration.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct UniformBlockDecl {
    /// Block / struct name (empty for an anonymous block).
    pub name: String,
    /// Instance (table) name — `uniform buf { … } ubuf;` members are
    /// addressed as `ubuf.member` in the shader and `"buf.member"` /
    /// `"ubuf.member"` in `glGetUniformLocation` (all registered).
    pub instance: Option<String>,
    /// Members in declaration order (each is also a program uniform).
    pub members: Vec<VarDecl>,
}

/// A parsed + typechecked shader (the compile output).
#[derive(Debug, Clone)]
pub(crate) struct ParsedShader {
    /// The `#version` the source declared (110 = the legacy default).
    pub version: u32,
    pub functions: Vec<FunctionDef>,
    /// Index into `functions` of `main()`.
    pub main: usize,
    /// Uniform declaration names (in order).
    pub uniforms: Vec<String>,
    /// Uniform name → declared type (typed defaults for reads before a set).
    pub uniform_types: HashMap<String, GlslType>,
    /// `uniform Block { … };` declarations in order.
    pub blocks: Vec<UniformBlockDecl>,
    /// Fragment colour outputs (`out vec4 color;`); empty in a vertex shader.
    pub fragment_outputs: Vec<String>,
    /// Varying declaration names (in order).
    pub varyings: Vec<String>,
    /// Varying name → component count (from the declared type).
    pub varying_comps: HashMap<String, u32>,
    /// Attribute declaration names (in order).
    pub attributes: Vec<String>,
    /// Declared struct types (name → flattened member list); a struct-typed
    /// local declaration expands into dotted member scope entries.
    pub structs: HashMap<String, Vec<VarDecl>>,
}

// ── Parser ──────────────────────────────────────────────────────────────

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    /// Declared struct types (`struct Name { … };`) — a later
    /// `uniform Name instance;` expands into the member uniform table.
    structs: HashMap<String, Vec<VarDecl>>,
}

impl Parser {
    fn new(toks: Vec<Tok>) -> Self {
        Self {
            toks,
            pos: 0,
            structs: HashMap::new(),
        }
    }
    fn peek(&self) -> &Tok {
        self.toks.get(self.pos).unwrap_or(&Tok::Eof)
    }

    /// The token `offset` positions ahead of the cursor.
    fn peek_at(&self, offset: usize) -> &Tok {
        self.toks
            .get(self.pos.saturating_add(offset))
            .unwrap_or(&Tok::Eof)
    }

    fn next(&mut self) -> Tok {
        let tok = self.toks.get(self.pos).cloned().unwrap_or(Tok::Eof);
        self.pos = self.pos.saturating_add(1);
        tok
    }

    fn expect_sym(&mut self, sym: &str) -> Result<(), String> {
        if self.peek() == &Tok::Sym(sym.to_owned()) {
            self.next();
            Ok(())
        } else {
            Err(format!(
                "line {}: expected '{sym}', found {:?}",
                self.approx_line_of_peek(),
                self.peek()
            ))
        }
    }

    fn approx_line_of_peek(&self) -> usize {
        // The parser tracks an absolute offset; approximate with the token
        // index (the lexer already reported precise line numbers for lex
        // errors; parse errors report the token position).
        self.pos.saturating_add(1)
    }

    fn eat_sym(&mut self, sym: &str) -> bool {
        if self.peek() == &Tok::Sym(sym.to_owned()) {
            self.next();
            true
        } else {
            false
        }
    }

    /// Parse one top-level declaration: a function or a global variable
    /// (uniform/varying/attribute/const or plain global).
    fn parse_top_level_decl(
        &mut self,
        functions: &mut Vec<FunctionDef>,
        globals: &mut Vec<VarDecl>,
        blocks: &mut Vec<UniformBlockDecl>,
    ) -> Result<(), String> {
        let _location = self.parse_layout();
        let qual = self.parse_qualifier();
        if qual == Qualifier::Uniform && self.uniform_block_follows() {
            return self.parse_uniform_block(blocks);
        }
        let type_name = self.expect_ident("type")?;
        // `struct Name { … } [instance];` — a struct-like table declaration.
        if type_name == "struct" {
            return self.parse_struct_decl(blocks);
        }
        // `uniform StructName instance;` — a struct instance declared as a
        // uniform table (members become the same dotted uniforms).
        if qual == Qualifier::Uniform
            && let Some(members) = self.structs.get(&type_name).cloned()
            && matches!(self.peek(), Tok::Ident(_))
            && self.peek_at(1) == &Tok::Sym(";".to_owned())
        {
            let instance = self.expect_ident("struct instance name")?;
            self.expect_sym(";")?;
            blocks.push(UniformBlockDecl {
                name: type_name,
                instance: Some(instance),
                members,
            });
            return Ok(());
        }
        let name = self.expect_ident("identifier")?;
        // Function?
        if self.peek() == &Tok::Sym("(".to_owned()) {
            self.next();
            let mut params = Vec::new();
            if self.peek() != &Tok::Sym(")".to_owned()) {
                loop {
                    let param_qual = self.parse_qualifier();
                    let param_type = self.expect_ident("parameter type")?;
                    let param_name = self.expect_ident("parameter name")?;
                    params.push(VarDecl {
                        qualifier: param_qual,
                        type_name: param_type,
                        name: param_name,
                        init: None,
                    });
                    if !self.eat_sym(",") {
                        break;
                    }
                }
            }
            self.expect_sym(")")?;
            if self.eat_sym(";") {
                // A function prototype without a body — accepted and ignored
                // (calls to it fail at typecheck as unknown).
                return Ok(());
            }
            self.expect_sym("{")?;
            let body = self.parse_block_until_rbrace()?;
            self.expect_sym("}")?;
            functions.push(FunctionDef {
                name,
                params,
                return_type: type_name,
                body,
            });
            return Ok(());
        }
        // Global variable declaration (with optional init).
        let init = if self.eat_sym("=") {
            Some(self.parse_assign()?)
        } else {
            None
        };
        self.expect_sym(";")?;
        globals.push(VarDecl {
            qualifier: qual,
            type_name,
            name,
            init,
        });
        Ok(())
    }

    /// `layout(location = N, …)` — parsed and discarded (the attribute and
    /// varying slots this renderer exposes are fixed by `gl_Vertex`/`pos`).
    fn parse_layout(&mut self) -> Option<u32> {
        let Tok::Ident(keyword) = self.peek() else {
            return None;
        };
        if keyword != "layout" {
            return None;
        }
        self.next();
        if !self.eat_sym("(") {
            return None;
        }
        let mut location = None;
        let mut depth = 1_u32;
        while depth > 0 {
            match self.next() {
                Tok::Sym(sym) if sym == "(" => depth = depth.saturating_add(1),
                Tok::Sym(sym) if sym == ")" => depth = depth.saturating_sub(1),
                Tok::Sym(sym) if sym == "=" => {
                    if let Tok::Int(value) = self.peek().clone() {
                        self.next();
                        location = u32::try_from(value).ok();
                    }
                }
                Tok::Eof => break,
                _ => {}
            }
        }
        location
    }

    /// Whether a `uniform` declaration is a block (`uniform B {`, `uniform {`).
    fn uniform_block_follows(&self) -> bool {
        if self.peek() == &Tok::Sym("{".to_owned()) {
            return true;
        }
        matches!(self.peek(), Tok::Ident(_)) && self.peek_at(1) == &Tok::Sym("{".to_owned())
    }

    /// `uniform [BlockName] { type member; … } [instance];`.
    fn parse_uniform_block(&mut self, blocks: &mut Vec<UniformBlockDecl>) -> Result<(), String> {
        let name = if self.peek_at(1) == &Tok::Sym("{".to_owned()) {
            self.expect_ident("block name")?
        } else {
            String::new()
        };
        self.expect_sym("{")?;
        let members = self.parse_block_members()?;
        self.expect_sym("}")?;
        let instance = self.eat_instance_name()?;
        self.expect_sym(";")?;
        blocks.push(UniformBlockDecl {
            name,
            instance,
            members,
        });
        Ok(())
    }

    /// `struct Name { type member; … } [instance];` — a struct-like table.
    /// The type is recorded so a later `uniform Name instance;` expands;
    /// an instance here registers the members as a uniform table directly.
    fn parse_struct_decl(&mut self, blocks: &mut Vec<UniformBlockDecl>) -> Result<(), String> {
        let name = self.expect_ident("struct name")?;
        self.expect_sym("{")?;
        let members = self.parse_block_members()?;
        self.expect_sym("}")?;
        let instance = self.eat_instance_name()?;
        self.expect_sym(";")?;
        self.structs.insert(name.clone(), members.clone());
        if let Some(instance) = instance {
            blocks.push(UniformBlockDecl {
                name,
                instance: Some(instance),
                members,
            });
        }
        Ok(())
    }

    /// `{ type member; … }` member list of a uniform block or struct.
    /// A member of a previously declared struct type is flattened in place:
    /// `Inner inner;` contributes `inner.x` etc., so nested member access
    /// shares the dotted-name path of flat members.
    fn parse_block_members(&mut self) -> Result<Vec<VarDecl>, String> {
        let mut members = Vec::new();
        while self.peek() != &Tok::Sym("}".to_owned()) {
            if self.peek() == &Tok::Eof {
                return Err("unexpected end of shader in a uniform block".to_owned());
            }
            let _member_layout = self.parse_layout();
            let type_name = self.expect_ident("block member type")?;
            let member_name = self.expect_ident("block member name")?;
            self.expect_sym(";")?;
            if let Some(flattened) = self.flatten_struct_members(&type_name, &member_name, 0) {
                members.extend(flattened);
                continue;
            }
            if parse_type_name(&type_name).is_none() {
                return Err(format!(
                    "line {}: unknown uniform-block member type '{type_name}'",
                    self.pos
                ));
            }
            members.push(VarDecl {
                qualifier: Qualifier::Uniform,
                type_name,
                name: member_name,
                init: None,
            });
        }
        Ok(members)
    }

    /// The members of a declared struct type flattened under `prefix`
    /// (`prefix.field`), recursing into nested struct-typed members; `None`
    /// when `type_name` is not a declared struct. The depth bound keeps a
    /// cyclic member type (`struct A { A a; }`, a compile error later) from
    /// recursing forever here.
    fn flatten_struct_members(
        &self,
        type_name: &str,
        prefix: &str,
        depth: u32,
    ) -> Option<Vec<VarDecl>> {
        if depth > 16 {
            return None;
        }
        let nested = self.structs.get(type_name)?;
        let mut out = Vec::new();
        for member in nested {
            let dotted = if prefix.is_empty() {
                member.name.clone()
            } else {
                format!("{prefix}.{}", member.name)
            };
            if let Some(deep) = self.flatten_struct_members(&member.type_name, &dotted, depth + 1) {
                out.extend(deep);
            } else {
                out.push(VarDecl {
                    qualifier: Qualifier::Uniform,
                    type_name: member.type_name.clone(),
                    name: dotted,
                    init: None,
                });
            }
        }
        Some(out)
    }

    /// The optional instance (table) name after a block/struct body.
    fn eat_instance_name(&mut self) -> Result<Option<String>, String> {
        if matches!(self.peek(), Tok::Ident(_)) {
            Ok(Some(self.expect_ident("instance name")?))
        } else {
            Ok(None)
        }
    }

    fn parse_qualifier(&mut self) -> Qualifier {
        let name = match self.peek() {
            Tok::Ident(n) => n.clone(),
            _ => return Qualifier::None,
        };
        let qualifier = match name.as_str() {
            "attribute" => Qualifier::Attribute,
            "varying" => Qualifier::Varying,
            "uniform" => Qualifier::Uniform,
            "const" => Qualifier::Const,
            "in" => Qualifier::In,
            "out" => Qualifier::Out,
            "highp" | "mediump" | "lowp" => {
                // Precision qualifier — parsed and ignored.
                self.next();
                return Qualifier::None;
            }
            _ => return Qualifier::None,
        };
        self.next();
        qualifier
    }

    fn expect_ident(&mut self, expected: &str) -> Result<String, String> {
        match self.next() {
            Tok::Ident(ident) => Ok(ident),
            other => Err(format!(
                "line {}: expected {expected}, found {other:?}",
                self.pos
            )),
        }
    }

    fn parse_block_until_rbrace(&mut self) -> Result<Vec<Stmt>, String> {
        let mut stmts = Vec::new();
        while self.peek() != &Tok::Sym("}".to_owned()) {
            if self.peek() == &Tok::Eof {
                return Err("line {self.pos}: unexpected end of shader (missing '}')".to_owned());
            }
            stmts.push(self.parse_stmt()?);
        }
        Ok(stmts)
    }

    fn parse_stmt(&mut self) -> Result<Stmt, String> {
        match self.peek() {
            Tok::Sym(s) if s == "{" => {
                self.next();
                let body = self.parse_block_until_rbrace()?;
                self.expect_sym("}")?;
                Ok(Stmt::Block(body))
            }
            Tok::Sym(s) if s == ";" => {
                self.next();
                Ok(Stmt::Block(Vec::new()))
            }
            Tok::Ident(kw) => match kw.as_str() {
                "if" => {
                    self.next();
                    self.expect_sym("(")?;
                    let cond = self.parse_assign()?;
                    self.expect_sym(")")?;
                    let then = Box::new(self.parse_stmt()?);
                    let else_ = if self.eat_sym("else") {
                        Some(Box::new(self.parse_stmt()?))
                    } else {
                        None
                    };
                    Ok(Stmt::If { cond, then, else_ })
                }
                "for" => {
                    self.next();
                    self.expect_sym("(")?;
                    let init = self.parse_var_decl()?;
                    self.expect_sym(";")?;
                    let cond = self.parse_assign()?;
                    self.expect_sym(";")?;
                    let step = self.parse_assign()?;
                    self.expect_sym(")")?;
                    let body = Box::new(self.parse_stmt()?);
                    Ok(Stmt::For {
                        init,
                        cond,
                        step,
                        body,
                    })
                }
                "return" => {
                    self.next();
                    if self.eat_sym(";") {
                        Ok(Stmt::Return(None))
                    } else {
                        let e = self.parse_assign()?;
                        self.expect_sym(";")?;
                        Ok(Stmt::Return(Some(e)))
                    }
                }
                _ => {
                    if is_type_keyword(kw) || self.structs.contains_key(kw) {
                        let decl = self.parse_var_decl()?;
                        self.expect_sym(";")?;
                        Ok(Stmt::Decl(decl))
                    } else {
                        // A bare qualifier before a type (e.g. `uniform float
                        // x;` inside a block) or an expression statement.
                        let saved_pos = self.pos;
                        let qual = self.parse_qualifier();
                        if qual != Qualifier::None && self.peek_ident_is_type() {
                            let decl = self.parse_var_decl_with_qual(qual)?;
                            self.expect_sym(";")?;
                            Ok(Stmt::Decl(decl))
                        } else {
                            self.pos = saved_pos;
                            let e = self.parse_assign()?;
                            self.expect_sym(";")?;
                            Ok(Stmt::Expr(e))
                        }
                    }
                }
            },
            _ => {
                let e = self.parse_assign()?;
                self.expect_sym(";")?;
                Ok(Stmt::Expr(e))
            }
        }
    }

    fn peek_ident_is_type(&self) -> bool {
        matches!(self.peek(), Tok::Ident(n) if is_type_keyword(n))
    }

    fn parse_var_decl(&mut self) -> Result<VarDecl, String> {
        let qual = self.parse_qualifier();
        self.parse_var_decl_with_qual(qual)
    }

    fn parse_var_decl_with_qual(&mut self, qual: Qualifier) -> Result<VarDecl, String> {
        let type_name = self.expect_ident("declaration type")?;
        if parse_type_name(&type_name).is_none() && !self.structs.contains_key(&type_name) {
            return Err(format!("line {}: unknown type '{type_name}'", self.pos));
        }
        let name = self.expect_ident("declaration name")?;
        let init = if self.eat_sym("=") {
            Some(self.parse_assign()?)
        } else {
            None
        };
        Ok(VarDecl {
            qualifier: qual,
            type_name,
            name,
            init,
        })
    }

    // Expression grammar: assign → ternary → or → and → equality →
    // relational → additive → multiplicative → unary → postfix → primary.

    fn parse_assign(&mut self) -> Result<Expr, String> {
        let left = self.parse_ternary()?;
        if let Expr::Var(name) = &left {
            let name = name.clone();
            let op = match self.peek() {
                Tok::Sym(s) if s == "=" || s == "+=" || s == "-=" || s == "*=" || s == "/=" => {
                    let s = s.clone();
                    self.next();
                    Some(s)
                }
                _ => None,
            };
            if let Some(op) = op {
                let value = self.parse_assign()?;
                let value = if op == "=" {
                    value
                } else {
                    let bin_op = match op.as_str() {
                        "+=" => BinOp::Add,
                        "-=" => BinOp::Sub,
                        "*=" => BinOp::Mul,
                        _ => BinOp::Div,
                    };
                    Expr::Bin {
                        op: bin_op,
                        left: Box::new(Expr::Var(name.clone())),
                        right: Box::new(value),
                    }
                };
                return Ok(Expr::Assign {
                    name,
                    value: Box::new(value),
                });
            }
        }
        Ok(left)
    }

    fn parse_ternary(&mut self) -> Result<Expr, String> {
        let cond = self.parse_or()?;
        if self.eat_sym("?") {
            let yes = self.parse_assign()?;
            self.expect_sym(":")?;
            let no = self.parse_assign()?;
            Ok(Expr::Ternary {
                cond: Box::new(cond),
                yes: Box::new(yes),
                no: Box::new(no),
            })
        } else {
            Ok(cond)
        }
    }

    fn parse_or(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_and()?;
        while self.eat_sym("||") {
            let right = self.parse_and()?;
            left = Expr::Bin {
                op: BinOp::Or,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_equality()?;
        while self.eat_sym("&&") {
            let right = self.parse_equality()?;
            left = Expr::Bin {
                op: BinOp::And,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_equality(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_relational()?;
        loop {
            let op = match self.peek() {
                Tok::Sym(s) if s == "==" => BinOp::Eq,
                Tok::Sym(s) if s == "!=" => BinOp::Ne,
                _ => break,
            };
            self.next();
            let right = self.parse_relational()?;
            left = Expr::Bin {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_relational(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_additive()?;
        loop {
            let op = match self.peek() {
                Tok::Sym(s) if s == "<" => BinOp::Lt,
                Tok::Sym(s) if s == ">" => BinOp::Gt,
                Tok::Sym(s) if s == "<=" => BinOp::Le,
                Tok::Sym(s) if s == ">=" => BinOp::Ge,
                _ => break,
            };
            self.next();
            let right = self.parse_additive()?;
            left = Expr::Bin {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_additive(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_multiplicative()?;
        loop {
            let op = match self.peek() {
                Tok::Sym(s) if s == "+" => BinOp::Add,
                Tok::Sym(s) if s == "-" => BinOp::Sub,
                _ => break,
            };
            self.next();
            let right = self.parse_multiplicative()?;
            left = Expr::Bin {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_unary()?;
        loop {
            let op = match self.peek() {
                Tok::Sym(s) if s == "*" => BinOp::Mul,
                Tok::Sym(s) if s == "/" => BinOp::Div,
                _ => break,
            };
            self.next();
            let right = self.parse_unary()?;
            left = Expr::Bin {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        if self.eat_sym("-") {
            let e = self.parse_unary()?;
            Ok(Expr::Un {
                op: UnOp::Neg,
                e: Box::new(e),
            })
        } else if self.eat_sym("!") {
            let e = self.parse_unary()?;
            Ok(Expr::Un {
                op: UnOp::Not,
                e: Box::new(e),
            })
        } else {
            self.parse_postfix()
        }
    }

    fn parse_postfix(&mut self) -> Result<Expr, String> {
        let mut e = self.parse_primary()?;
        while self.peek() == &Tok::Sym(".".to_owned()) {
            self.next();
            let mask = self.expect_ident("swizzle component")?;
            if !is_swizzle_mask(&mask) {
                // Not a swizzle — a struct / uniform-block member access
                // (`ubuf.opacity`). Flatten to a dotted variable name so the
                // uniform machinery resolves it like any other uniform.
                if let Expr::Var(name) = e {
                    e = Expr::Var(format!("{name}.{mask}"));
                } else {
                    e = Expr::Swizzle {
                        base: Box::new(e),
                        mask,
                    };
                }
            } else {
                e = Expr::Swizzle {
                    base: Box::new(e),
                    mask,
                };
            }
        }
        Ok(e)
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        match self.next() {
            Tok::Float(value) => Ok(Expr::FloatLit(value)),
            Tok::Int(value) => Ok(Expr::IntLit(value)),
            Tok::Ident(name) => {
                if name == "true" {
                    Ok(Expr::BoolLit(true))
                } else if name == "false" {
                    Ok(Expr::BoolLit(false))
                } else if self.peek() == &Tok::Sym("(".to_owned()) {
                    self.next();
                    if parse_type_name(&name).is_some() {
                        // Constructor.
                        let mut args = Vec::new();
                        if self.peek() != &Tok::Sym(")".to_owned()) {
                            loop {
                                args.push(self.parse_assign()?);
                                if !self.eat_sym(",") {
                                    break;
                                }
                            }
                        }
                        self.expect_sym(")")?;
                        Ok(Expr::Constructor {
                            type_name: name,
                            args,
                        })
                    } else {
                        // User function call.
                        let mut args = Vec::new();
                        if self.peek() != &Tok::Sym(")".to_owned()) {
                            loop {
                                args.push(self.parse_assign()?);
                                if !self.eat_sym(",") {
                                    break;
                                }
                            }
                        }
                        self.expect_sym(")")?;
                        Ok(Expr::Call { name, args })
                    }
                } else {
                    Ok(Expr::Var(name))
                }
            }
            Tok::Sym(s) if s == "(" => {
                let e = self.parse_assign()?;
                self.expect_sym(")")?;
                Ok(e)
            }
            other => Err(format!("line {}: unexpected token {other:?}", self.pos)),
        }
    }
}

/// A valid swizzle mask: 1..4 components from `xyzw`/`rgba`/`stpq`. Anything
/// else after a `.` is a struct / uniform-block member access.
fn is_swizzle_mask(mask: &str) -> bool {
    (1..=4).contains(&mask.len()) && mask.chars().all(|c| "xyzwrgbastpq".contains(c))
}

/// A function prototype (`void foo();`) — accepted and ignored; a call to a
/// body-less function fails the typecheck as unknown.
fn is_type_keyword(name: &str) -> bool {
    parse_type_name(name).is_some()
}

// ── Static typecheck ────────────────────────────────────────────────────

struct TypeChecker<'a> {
    parsed: &'a ParsedShader,
    func_types: HashMap<String, (Vec<GlslType>, GlslType)>,
    /// Uniform / varying / attribute global names and their types.
    globals: HashMap<String, GlslType>,
    /// The shader kind (vertex writes gl_Position; fragment gl_FragColor).
    kind: u32,
}

impl<'a> TypeChecker<'a> {
    fn typecheck(&mut self) -> Result<(), String> {
        for (i, func) in self.parsed.functions.iter().enumerate() {
            if i == self.parsed.main {
                continue;
            }
            let return_ty = parse_type_name(&func.return_type).ok_or_else(|| {
                format!(
                    "function '{}' has unknown return type '{}'",
                    func.name, func.return_type
                )
            })?;
            let params = func
                .params
                .iter()
                .map(|param| {
                    parse_type_name(&param.type_name).ok_or_else(|| {
                        format!(
                            "parameter '{}' has unknown type '{}'",
                            param.name, param.type_name
                        )
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            self.func_types
                .insert(func.name.clone(), (params, return_ty));
        }
        let main = self
            .parsed
            .functions
            .get(self.parsed.main)
            .ok_or("shader has no main()")?;
        if main.name != "main" || main.return_type != "void" {
            return Err("main() must return void".to_owned());
        }
        let mut scopes = Vec::new();
        scopes.push(HashMap::<String, GlslType>::new());
        self.check_stmts(&main.body, &mut scopes, "void")?;
        Ok(())
    }

    fn check_stmts(
        &mut self,
        stmts: &[Stmt],
        scopes: &mut Vec<HashMap<String, GlslType>>,
        ret_type: &str,
    ) -> Result<(), String> {
        for stmt in stmts {
            self.check_stmt(stmt, scopes, ret_type)?;
        }
        Ok(())
    }

    fn check_stmt(
        &mut self,
        stmt: &Stmt,
        scopes: &mut Vec<HashMap<String, GlslType>>,
        ret_type: &str,
    ) -> Result<(), String> {
        match stmt {
            Stmt::Block(body) => {
                scopes.push(HashMap::new());
                let result = self.check_stmts(body, scopes, ret_type);
                scopes.pop();
                result
            }
            Stmt::Decl(decl) => {
                // A struct-typed local (`buf b;`) is flattened: every (possibly
                // nested) member becomes a dotted scope entry (`b.matrix`),
                // the same spelling the parser produces for member access.
                // The interpreter materialises each entry on first write and
                // reads an unwritten one as zero, so no runtime table is
                // needed here.
                if let Some(members) = self.parsed.structs.get(&decl.type_name) {
                    if decl.init.is_some() {
                        return Err(format!(
                            "initializers on struct-typed local '{}' are not supported",
                            decl.name
                        ));
                    }
                    let slot = scopes.last_mut().ok_or("no scope")?;
                    for member in members {
                        let member_ty = parse_type_name(&member.type_name).ok_or_else(|| {
                            format!("unknown struct member type '{}'", member.type_name)
                        })?;
                        slot.insert(format!("{}.{}", decl.name, member.name), member_ty);
                    }
                    return Ok(());
                }
                let declared_ty = parse_type_name(&decl.type_name)
                    .ok_or_else(|| format!("unknown type '{}'", decl.type_name))?;
                if let Some(init) = &decl.init {
                    let init_ty = self.check_expr(init, scopes)?;
                    if !is_assignable(declared_ty, init_ty) {
                        return Err(format!(
                            "cannot initialize '{}' ({} ) with {}",
                            decl.name,
                            type_display_name(declared_ty),
                            type_display_name(init_ty)
                        ));
                    }
                }
                let slot = scopes.last_mut().ok_or("no scope")?;
                slot.insert(decl.name.clone(), declared_ty);
                Ok(())
            }
            Stmt::Expr(e) => {
                self.check_expr(e, scopes)?;
                Ok(())
            }
            Stmt::If { cond, then, else_ } => {
                let cond_ty = self.check_expr(cond, scopes)?;
                if cond_ty != GlslType::Scalar(BaseType::Bool) {
                    return Err("if condition must be bool".to_owned());
                }
                self.check_stmt(then, scopes, ret_type)?;
                if let Some(e) = else_ {
                    self.check_stmt(e, scopes, ret_type)?;
                }
                Ok(())
            }
            Stmt::For {
                init,
                cond,
                step,
                body,
            } => {
                scopes.push(HashMap::new());
                let init_ty = parse_type_name(&init.type_name)
                    .ok_or_else(|| format!("unknown type '{}'", init.type_name))?;
                if let Some(init_expr) = &init.init {
                    let init_val_ty = self.check_expr(init_expr, scopes)?;
                    if !is_assignable(init_ty, init_val_ty) {
                        return Err("for-init type mismatch".to_owned());
                    }
                }
                let slot = scopes.last_mut().ok_or("no scope")?;
                slot.insert(init.name.clone(), init_ty);
                let cond_ty = self.check_expr(cond, scopes)?;
                if cond_ty != GlslType::Scalar(BaseType::Bool) {
                    return Err("for condition must be bool".to_owned());
                }
                self.check_expr(step, scopes)?;
                let result = self.check_stmt(body, scopes, ret_type);
                scopes.pop();
                result
            }
            Stmt::Return(e) => {
                let return_ty = parse_type_name(ret_type).ok_or("unknown return type")?;
                if let Some(e) = e {
                    let return_expr_ty = self.check_expr(e, scopes)?;
                    if !is_assignable(return_ty, return_expr_ty) {
                        return Err(format!(
                            "return type mismatch: {} vs {}",
                            type_display_name(return_ty),
                            type_display_name(return_expr_ty)
                        ));
                    }
                } else if return_ty != GlslType::Scalar(BaseType::Float) || ret_type != "void" {
                    // `return;` only valid in void.
                    if ret_type != "void" {
                        return Err("return; in non-void function".to_owned());
                    }
                }
                Ok(())
            }
        }
    }

    fn check_expr(
        &mut self,
        e: &Expr,
        scopes: &mut Vec<HashMap<String, GlslType>>,
    ) -> Result<GlslType, String> {
        match e {
            Expr::FloatLit(_) => Ok(GlslType::Scalar(BaseType::Float)),
            Expr::IntLit(_) => Ok(GlslType::Scalar(BaseType::Int)),
            Expr::BoolLit(_) => Ok(GlslType::Scalar(BaseType::Bool)),
            Expr::Var(name) => {
                if let Some(expr_ty) = self.resolve_var(name, scopes) {
                    return Ok(expr_ty);
                }
                Err(format!("unknown identifier '{name}'"))
            }
            Expr::Assign { name, value } => {
                let expr_ty = self
                    .resolve_var(name, scopes)
                    .ok_or_else(|| format!("unknown identifier '{name}'"))?;
                let value_ty = self.check_expr(value, scopes)?;
                if !is_assignable(expr_ty, value_ty) {
                    return Err(format!(
                        "cannot assign {} to {}",
                        type_display_name(value_ty),
                        type_display_name(expr_ty)
                    ));
                }
                self.check_builtin_write(name, &expr_ty)?;
                Ok(expr_ty)
            }
            Expr::Bin { op, left, right } => {
                let left_ty = self.check_expr(left, scopes)?;
                let right_ty = self.check_expr(right, scopes)?;
                self.check_binary_op(*op, left_ty, right_ty)
            }
            Expr::Un { op, e } => {
                let expr_ty = self.check_expr(e, scopes)?;
                match op {
                    UnOp::Neg => {
                        if matches!(
                            expr_ty,
                            GlslType::Scalar(BaseType::Float) | GlslType::Scalar(BaseType::Int)
                        ) || matches!(expr_ty, GlslType::Vec(_, _))
                        {
                            Ok(expr_ty)
                        } else {
                            Err("unary - on non-numeric".to_owned())
                        }
                    }
                    UnOp::Not => {
                        if expr_ty == GlslType::Scalar(BaseType::Bool)
                            || matches!(expr_ty, GlslType::Vec(BaseType::Bool, _))
                        {
                            Ok(expr_ty)
                        } else {
                            Err("unary ! on non-bool".to_owned())
                        }
                    }
                }
            }
            Expr::Ternary { cond, yes, no } => {
                let cond_ty = self.check_expr(cond, scopes)?;
                if cond_ty != GlslType::Scalar(BaseType::Bool) {
                    return Err("ternary condition must be bool".to_owned());
                }
                let yes_ty = self.check_expr(yes, scopes)?;
                let no_ty = self.check_expr(no, scopes)?;
                if yes_ty != no_ty {
                    return Err("ternary arms must have the same type".to_owned());
                }
                Ok(yes_ty)
            }
            Expr::Call { name, args } => {
                // Builtin texture sampler: texture2D/texture(sampler2D, vec2)
                // → vec4 (`texture()` is the GLSL 1.30+ spelling).
                if name == "texture2D" || name == "texture" {
                    if args.len() != 2 {
                        return Err(format!("{name} expects (sampler2D, vec2)"));
                    }
                    let sampler_ty = self.check_expr(&args[0], scopes)?;
                    let coord_ty = self.check_expr(&args[1], scopes)?;
                    if sampler_ty != GlslType::Scalar(BaseType::Sampler) {
                        return Err(format!("{name} first arg must be a sampler2D"));
                    }
                    if coord_ty != GlslType::Vec(BaseType::Float, 2) {
                        return Err(format!("{name} second arg must be a vec2"));
                    }
                    return Ok(GlslType::Vec(BaseType::Float, 4));
                }
                let (params, ret) = self
                    .func_types
                    .get(name)
                    .cloned()
                    .ok_or_else(|| format!("unknown function '{name}'"))?;
                if params.len() != args.len() {
                    return Err(format!(
                        "function '{name}' expects {} args, got {}",
                        params.len(),
                        args.len()
                    ));
                }
                for (param_ty, arg) in params.iter().zip(args) {
                    let arg_ty = self.check_expr(arg, scopes)?;
                    if !is_assignable(*param_ty, arg_ty) {
                        return Err(format!("argument type mismatch in '{name}'"));
                    }
                }
                Ok(ret)
            }
            Expr::Constructor { type_name, args } => {
                let expr_ty = parse_type_name(type_name)
                    .ok_or_else(|| format!("unknown constructor type '{type_name}'"))?;
                let mut arg_types = Vec::with_capacity(args.len());
                for arg in args {
                    arg_types.push(self.check_expr(arg, scopes)?);
                }
                self.check_constructor(expr_ty, &arg_types)?;
                Ok(expr_ty)
            }
            Expr::Swizzle { base, mask } => {
                let base_ty = self.check_expr(base, scopes)?;
                self.check_swizzle(base_ty, mask)?;
                let comp_count = u32::try_from(mask.len()).unwrap_or(0);
                Ok(GlslType::Vec(BaseType::Float, comp_count))
            }
        }
    }

    fn resolve_var(&self, name: &str, scopes: &[HashMap<String, GlslType>]) -> Option<GlslType> {
        // Local scopes (innermost first).
        for scope in scopes.iter().rev() {
            if let Some(var_ty) = scope.get(name) {
                return Some(*var_ty);
            }
        }
        if let Some(var_ty) = self.globals.get(name) {
            return Some(*var_ty);
        }
        // Built-in attribute/input/output names.
        match name {
            "gl_Vertex" => Some(GlslType::Vec(BaseType::Float, 4)),
            "gl_Color" => Some(GlslType::Vec(BaseType::Float, 4)),
            "gl_Normal" => Some(GlslType::Vec(BaseType::Float, 3)),
            "gl_MultiTexCoord0" => Some(GlslType::Vec(BaseType::Float, 4)),
            "gl_ModelViewProjectionMatrix" => Some(GlslType::Mat(4)),
            "gl_Position" if self.kind == GL_VERTEX_SHADER => {
                Some(GlslType::Vec(BaseType::Float, 4))
            }
            "gl_FrontColor" if self.kind == GL_VERTEX_SHADER => {
                Some(GlslType::Vec(BaseType::Float, 4))
            }
            "gl_FragColor" if self.kind == GL_FRAGMENT_SHADER => {
                Some(GlslType::Vec(BaseType::Float, 4))
            }
            "gl_FragCoord" if self.kind == GL_FRAGMENT_SHADER => {
                Some(GlslType::Vec(BaseType::Float, 4))
            }
            // GLSL 1.30+ vertex-shader inputs.
            "gl_VertexID" | "gl_InstanceID" if self.kind == GL_VERTEX_SHADER => {
                Some(GlslType::Scalar(BaseType::Int))
            }
            _ => None,
        }
    }

    fn check_builtin_write(&self, name: &str, value_ty: &GlslType) -> Result<(), String> {
        let expect = |builtin_name: &str, ok: bool| {
            if ok {
                Ok(())
            } else {
                Err(format!("{builtin_name} must be a vec4"))
            }
        };
        match name {
            "gl_Position" => expect(
                "gl_Position",
                *value_ty == GlslType::Vec(BaseType::Float, 4),
            ),
            "gl_FragColor" => expect(
                "gl_FragColor",
                *value_ty == GlslType::Vec(BaseType::Float, 4),
            ),
            _ => Ok(()),
        }
    }

    fn check_binary_op(
        &self,
        op: BinOp,
        left_ty: GlslType,
        right_ty: GlslType,
    ) -> Result<GlslType, String> {
        use BinOp::*;
        match op {
            And | Or => {
                if left_ty == GlslType::Scalar(BaseType::Bool)
                    && right_ty == GlslType::Scalar(BaseType::Bool)
                {
                    Ok(GlslType::Scalar(BaseType::Bool))
                } else {
                    Err("&& / || require bool operands".to_owned())
                }
            }
            Lt | Gt | Le | Ge => {
                if self.is_numeric(left_ty) && left_ty == right_ty {
                    Ok(GlslType::Scalar(BaseType::Bool))
                } else {
                    Err("relational comparison requires matching numeric operands".to_owned())
                }
            }
            Eq | Ne => {
                if left_ty == right_ty {
                    Ok(GlslType::Scalar(BaseType::Bool))
                } else {
                    Err("== / != require matching operands".to_owned())
                }
            }
            Add | Sub | Div => {
                if self.is_numeric(left_ty)
                    && self.is_numeric(right_ty)
                    && (left_ty == right_ty || left_ty.is_scalar() || right_ty.is_scalar())
                {
                    // GLSL broadcast: scalar op vec/mat applies componentwise;
                    // the result takes the non-scalar side's type.
                    Ok(if left_ty.is_scalar() {
                        right_ty
                    } else {
                        left_ty
                    })
                } else {
                    Err("arithmetic requires matching numeric operands".to_owned())
                }
            }
            Mul => {
                // scalar×any, vec×vec componentwise, mat×vec → vec, vec×mat → vec,
                // mat×mat → mat.
                if left_ty == right_ty {
                    Ok(left_ty)
                } else if left_ty.is_scalar() {
                    Ok(right_ty)
                } else if right_ty.is_scalar() {
                    Ok(left_ty)
                } else {
                    let size = |ty: GlslType| match ty {
                        GlslType::Mat(left_comps) | GlslType::Vec(BaseType::Float, left_comps) => {
                            Some(left_comps)
                        }
                        _ => None,
                    };
                    if let (Some(left_comps), Some(right_comps)) = (size(left_ty), size(right_ty))
                        && left_comps == right_comps
                    {
                        // mat×vec and vec×mat both yield the vec (GLSL).
                        match (left_ty, right_ty) {
                            (GlslType::Mat(_), GlslType::Mat(_)) => Ok(left_ty),
                            (GlslType::Mat(_), GlslType::Vec(_, _)) => Ok(right_ty),
                            (GlslType::Vec(_, _), GlslType::Mat(_)) => Ok(left_ty),
                            _ => Err("incompatible * operands".to_owned()),
                        }
                    } else {
                        Err("incompatible * operands".to_owned())
                    }
                }
            }
        }
    }

    fn is_numeric(&self, ty: GlslType) -> bool {
        matches!(
            ty,
            GlslType::Scalar(BaseType::Float) | GlslType::Scalar(BaseType::Int)
        ) || matches!(
            ty,
            GlslType::Vec(BaseType::Float, _) | GlslType::Vec(BaseType::Int, _)
        ) || matches!(ty, GlslType::Mat(_))
    }

    fn check_constructor(&self, target_ty: GlslType, arg_types: &[GlslType]) -> Result<(), String> {
        // GLSL constructors accept any mix of scalars/vectors whose total
        // component count equals the target: vec4(vec2, f, f) = 2+1+1 = 4,
        // vec4(f, f, f, f) = 4, mat4(vec4×4) = 16, vec4(1.0) broadcast = 1.
        let arg_count = arg_types.len();
        let total_comps: usize = arg_types.iter().map(|ty| ty.components()).sum();
        let ok = match target_ty {
            GlslType::Scalar(BaseType::Float) => arg_count == 1,
            GlslType::Scalar(BaseType::Int) | GlslType::Scalar(BaseType::Bool) => arg_count == 1,
            GlslType::Vec(_, dim) => {
                let dim = usize::try_from(dim).unwrap_or(0);
                // One scalar (broadcast) or one vector of equal size (subset
                // copy); otherwise the component sum must equal N.
                (arg_count == 1 && total_comps == 1) || total_comps == dim
            }
            GlslType::Mat(dim) => {
                let dim = usize::try_from(dim).unwrap_or(0);
                (arg_count == 1 && total_comps == 1) || total_comps == dim * dim
            }
            GlslType::Scalar(BaseType::Sampler) => false,
        };
        if ok {
            Ok(())
        } else {
            Err(format!(
                "invalid constructor arity for {}",
                type_display_name(target_ty)
            ))
        }
    }

    fn check_swizzle(&self, base: GlslType, mask: &str) -> Result<(), String> {
        let comp_count = match base {
            GlslType::Vec(_, comp_count) => comp_count,
            GlslType::Scalar(BaseType::Float) => 1,
            _ => {
                return Err("swizzle on non-vector".to_owned());
            }
        };
        if mask.is_empty() || mask.len() > 4 {
            return Err("swizzle mask length must be 1..4".to_owned());
        }
        let valid = match comp_count {
            1 => "xrastpq",
            2 => "xyrastpq",
            _ => "xyzwrgbastpq",
        };
        for comp_char in mask.chars() {
            if !valid.contains(comp_char) {
                return Err(format!(
                    "invalid swizzle component '{comp_char}' for a {comp_count}-component vector"
                ));
            }
        }
        Ok(())
    }
}

fn is_assignable(target: GlslType, value: GlslType) -> bool {
    // int → float widening is the only implicit conversion.
    if target == value {
        return true;
    }
    target == GlslType::Scalar(BaseType::Float) && value == GlslType::Scalar(BaseType::Int)
}

fn type_display_name(ty: GlslType) -> String {
    match ty {
        GlslType::Scalar(BaseType::Float) => "float".to_owned(),
        GlslType::Scalar(BaseType::Int) => "int".to_owned(),
        GlslType::Scalar(BaseType::Bool) => "bool".to_owned(),
        GlslType::Scalar(BaseType::Sampler) => "sampler2D".to_owned(),
        GlslType::Vec(BaseType::Float, dim) => format!("vec{dim}"),
        GlslType::Vec(BaseType::Int, dim) => format!("ivec{dim}"),
        GlslType::Vec(BaseType::Sampler, _) => "sampler2D".to_owned(),
        GlslType::Vec(BaseType::Bool, dim) => format!("bvec{dim}"),
        GlslType::Mat(dim) => format!("mat{dim}"),
    }
}

// ── Shader / program object store ───────────────────────────────────────

/// A `glCreateShader` object.
#[derive(Debug)]
pub(crate) struct ShaderObject {
    pub id: u32,
    pub kind: u32,
    pub source: String,
    pub compiled: bool,
    pub info_log: String,
    pub parsed: Option<ParsedShader>,
}

/// A `glCreateProgram` object.
#[derive(Debug)]
pub(crate) struct ProgramObject {
    pub id: u32,
    pub attached: Vec<u32>,
    pub linked: bool,
    pub info_log: String,
    /// Linked vertex stage (None = fixed function).
    pub vs: Option<LinkedVertexShader>,
    /// Linked fragment stage (None = fixed function).
    pub fs: Option<LinkedFragmentShader>,
    /// Uniform values indexed by location (set by glUniform*).
    pub uniforms: Vec<GlslVal>,
    /// Uniform name → location.
    pub uniform_index: HashMap<String, usize>,
    pub active_attributes: usize,
    /// `uniform Block { … }` bindings (members are uniforms above).
    pub uniform_blocks: Vec<UniformBlock>,
}

/// A program's linked uniform block: its members and the binding point the
/// buffer comes from (`glUniformBlockBinding`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct UniformBlock {
    /// Block name as declared (`""` for an anonymous block).
    pub name: String,
    /// Members in declaration order, with their declared types (the std140
    /// layout is derived from these).
    pub members: Vec<(String, GlslType)>,
    /// Uniform-buffer binding point (`glBindBufferBase` index).
    pub binding: u32,
}

/// The linked + validated vertex stage.
#[derive(Debug)]
pub(crate) struct LinkedVertexShader {
    pub functions: Vec<FunctionDef>,
    pub main: usize,
    /// Varying name → slot (0..MAX_VARYINGS).
    pub varying_slots: HashMap<String, usize>,
    /// Varying name → component count (from the declared type).
    pub varying_comps: HashMap<String, u32>,
}

/// The linked + validated fragment stage.
#[derive(Debug)]
pub(crate) struct LinkedFragmentShader {
    pub functions: Vec<FunctionDef>,
    pub main: usize,
    pub varying_slots: HashMap<String, usize>,
    /// Varying name → component count (from the declared type).
    pub varying_comps: HashMap<String, u32>,
    /// The GLSL 1.30+ `out` variable that carries the fragment colour
    /// (`None` = the shader writes `gl_FragColor`).
    pub output_name: Option<String>,
}

/// `glCreateShader(kind)` — a new shader object id (0 on failure).
pub(crate) fn gl_create_shader(ctx: &mut GlCtx, kind: u32) -> u32 {
    if !matches!(kind, GL_VERTEX_SHADER | GL_FRAGMENT_SHADER) {
        ctx.set_error(GL_INVALID_ENUM);
        return 0;
    }
    let mut id = ctx.next_shader_id;
    while id == 0 || ctx.shaders.iter().any(|s| s.id == id) {
        id = id.wrapping_add(1);
    }
    ctx.next_shader_id = id.wrapping_add(1);
    ctx.shaders.push(ShaderObject {
        id,
        kind,
        source: String::new(),
        compiled: false,
        info_log: String::new(),
        parsed: None,
    });
    id
}

/// `glShaderSource(id, source)` — replace the source (marks it un-compiled).
pub(crate) fn gl_shader_source(ctx: &mut GlCtx, id: u32, source: &str) {
    let Some(shader) = ctx.shaders.iter_mut().find(|s| s.id == id) else {
        return; // no such shader: GL ignores the call
    };
    shader.source = source.to_owned();
    shader.compiled = false;
    shader.parsed = None;
}

/// `glCompileShader(id)` — lex + parse + typecheck; sets the status + log.
pub(crate) fn gl_compile_shader(ctx: &mut GlCtx, id: u32) {
    let Some(shader) = ctx.shaders.iter_mut().find(|s| s.id == id) else {
        return;
    };
    match parse_shader(&shader.source, shader.kind) {
        Ok(parsed) => {
            shader.parsed = Some(parsed);
            shader.compiled = true;
            shader.info_log.clear();
        }
        Err(err) => {
            shader.parsed = None;
            shader.compiled = false;
            shader.info_log = err;
        }
    }
}

/// `glDeleteShader(id)`.
pub(crate) fn gl_delete_shader(ctx: &mut GlCtx, id: u32) {
    ctx.shaders.retain(|s| s.id != id);
}

/// `glIsShader(id)`.
#[must_use]
pub(crate) fn gl_is_shader(ctx: &GlCtx, id: u32) -> bool {
    ctx.shaders.iter().any(|s| s.id == id)
}

/// `glCreateProgram()` — a new program object id (0 on failure).
pub(crate) fn gl_create_program(ctx: &mut GlCtx) -> u32 {
    let mut id = ctx.next_program_id;
    while id == 0 || ctx.programs.iter().any(|p| p.id == id) {
        id = id.wrapping_add(1);
    }
    ctx.next_program_id = id.wrapping_add(1);
    ctx.programs.push(ProgramObject {
        id,
        attached: Vec::new(),
        linked: false,
        info_log: String::new(),
        vs: None,
        fs: None,
        uniforms: Vec::new(),
        uniform_index: HashMap::new(),
        active_attributes: 0,
        uniform_blocks: Vec::new(),
    });
    id
}

/// `glAttachShader(program, shader)`.
pub(crate) fn gl_attach_shader(ctx: &mut GlCtx, program: u32, shader: u32) {
    let attached_ok = ctx.shaders.iter().any(|s| s.id == shader);
    let Some(prog) = ctx.programs.iter_mut().find(|p| p.id == program) else {
        return;
    };
    if !attached_ok {
        return;
    }
    if !prog.attached.contains(&shader) {
        prog.attached.push(shader);
        prog.linked = false;
    }
}

/// `glDetachShader(program, shader)`.
pub(crate) fn gl_detach_shader(ctx: &mut GlCtx, program: u32, shader: u32) {
    let Some(prog) = ctx.programs.iter_mut().find(|p| p.id == program) else {
        return;
    };
    prog.attached.retain(|s| *s != shader);
    prog.linked = false;
}

/// `glLinkProgram(program)` — resolve attributes/uniforms across both
/// stages, validate (main per stage, constant loop bounds, built-in
/// attributes only, matching varyings), assign varying slots.
pub(crate) fn gl_link_program(ctx: &mut GlCtx, program: u32) {
    let program_id = program;
    let Some(prog) = ctx.programs.iter_mut().find(|p| p.id == program_id) else {
        return;
    };
    let attached: Vec<u32> = prog.attached.clone();
    let vs_index = attached_shader_index(&ctx.shaders, &attached, GL_VERTEX_SHADER);
    let fs_index = attached_shader_index(&ctx.shaders, &attached, GL_FRAGMENT_SHADER);
    match link_stages(&ctx.shaders, &attached, vs_index, fs_index) {
        Ok(stages) => {
            prog.vs = stages.vs;
            prog.fs = stages.fs;
            prog.uniforms = stages.uniforms;
            prog.uniform_index = stages.uniform_index;
            prog.active_attributes = stages.attribute_count;
            prog.uniform_blocks = stages.uniform_blocks;
            prog.linked = true;
            prog.info_log.clear();
        }
        Err(err) => {
            prog.linked = false;
            prog.info_log = err;
        }
    }
}

fn attached_shader_index(shaders: &[ShaderObject], attached: &[u32], kind: u32) -> Option<usize> {
    attached.iter().find_map(|id| {
        shaders
            .iter()
            .position(|s| s.id == *id && s.kind == kind && s.compiled && s.parsed.is_some())
    })
}

/// The linked program stages + the uniform table a `ProgramObject` needs.
struct LinkedStages {
    vs: Option<LinkedVertexShader>,
    fs: Option<LinkedFragmentShader>,
    uniforms: Vec<GlslVal>,
    uniform_index: HashMap<String, usize>,
    attribute_count: usize,
    uniform_blocks: Vec<UniformBlock>,
}

fn link_stages(
    shaders: &[ShaderObject],
    _attached: &[u32],
    vs_index: Option<usize>,
    fs_index: Option<usize>,
) -> Result<LinkedStages, String> {
    let mut uniforms: Vec<GlslVal> = Vec::new();
    let mut uniform_index = HashMap::new();
    let mut uniform_blocks: Vec<UniformBlock> = Vec::new();
    let mut attribute_count = 0_usize;

    let vs = if let Some(shader_index) = vs_index {
        let parsed = shaders
            .get(shader_index)
            .and_then(|s| s.parsed.clone())
            .ok_or("vertex shader not compiled")?;
        validate_loop_bounds(&parsed)?;
        for name in &parsed.attributes {
            if !matches!(
                name.as_str(),
                "gl_Vertex" | "gl_Color" | "gl_Normal" | "gl_MultiTexCoord0"
            ) {
                return Err(format!(
                    "link: custom attribute '{name}' is not supported (only gl_Vertex/gl_Color/gl_Normal/gl_MultiTexCoord0)"
                ));
            }
        }
        attribute_count = parsed.attributes.len();
        let mut varying_slots = HashMap::new();
        for (i, varying_name) in parsed.varyings.iter().enumerate() {
            if i >= MAX_VARYINGS {
                return Err(format!("link: more than {MAX_VARYINGS} varyings"));
            }
            varying_slots.insert(varying_name.clone(), i);
        }
        register_uniforms(&parsed, &mut uniforms, &mut uniform_index);
        link_blocks(
            &parsed,
            &mut uniforms,
            &mut uniform_index,
            &mut uniform_blocks,
        )?;
        Some(LinkedVertexShader {
            functions: parsed.functions.clone(),
            main: parsed.main,
            varying_slots,
            varying_comps: parsed.varying_comps.clone(),
        })
    } else {
        None
    };

    let fs = if let Some(shader_index) = fs_index {
        let parsed = shaders
            .get(shader_index)
            .and_then(|s| s.parsed.clone())
            .ok_or("fragment shader not compiled")?;
        validate_loop_bounds(&parsed)?;
        let mut varying_slots = HashMap::new();
        for (i, varying_name) in parsed.varyings.iter().enumerate() {
            if i >= MAX_VARYINGS {
                return Err(format!("link: more than {MAX_VARYINGS} varyings"));
            }
            varying_slots.insert(varying_name.clone(), i);
        }
        // FS varyings must exist in the VS (when a VS is present).
        if let Some(vs) = &vs {
            for varying_name in &parsed.varyings {
                if !vs.varying_slots.contains_key(varying_name) {
                    return Err(format!(
                        "link: fragment varying '{varying_name}' not declared in the vertex shader"
                    ));
                }
            }
        }
        register_uniforms(&parsed, &mut uniforms, &mut uniform_index);
        link_blocks(
            &parsed,
            &mut uniforms,
            &mut uniform_index,
            &mut uniform_blocks,
        )?;
        let fragment_output = parsed.fragment_outputs.first().cloned();
        Some(LinkedFragmentShader {
            functions: parsed.functions.clone(),
            main: parsed.main,
            varying_slots,
            varying_comps: parsed.varying_comps.clone(),
            output_name: fragment_output,
        })
    } else {
        None
    };

    // GLSL requires every stage of a program to declare the same `#version`.
    if let (Some(vs_index), Some(fs_index)) = (vs_index, fs_index) {
        let vs_version = shaders
            .get(vs_index)
            .and_then(|s| s.parsed.as_ref())
            .map(|p| p.version);
        let fs_version = shaders
            .get(fs_index)
            .and_then(|s| s.parsed.as_ref())
            .map(|p| p.version);
        if let (Some(vs_version), Some(fs_version)) = (vs_version, fs_version)
            && vs_version != fs_version
        {
            return Err(format!(
                "link: stages declare different GLSL versions ({vs_version} vs {fs_version})"
            ));
        }
    }
    // The program must have at least one stage (a program with neither is
    // a link error).
    if vs.is_none() && fs.is_none() {
        return Err("link: program has no shaders attached".to_owned());
    }
    Ok(LinkedStages {
        vs,
        fs,
        uniforms,
        uniform_index,
        attribute_count,
        uniform_blocks,
    })
}

/// Register a stage's uniform declarations, typed so an unset uniform reads
/// as its declared zero (a `vec4` uniform is `vec4(0)`, not a float).
fn register_uniforms(
    parsed: &ParsedShader,
    uniforms: &mut Vec<GlslVal>,
    uniform_index: &mut HashMap<String, usize>,
) {
    for name in &parsed.uniforms {
        let zero = parsed
            .uniform_types
            .get(name)
            .copied()
            .map_or(GlslVal::F32(0.0), zero_value);
        register_uniform(uniforms, uniform_index, name.clone(), zero);
    }
}

/// Register a stage's `uniform Block { … };` members + the block records.
///
/// Two stages declaring the same block share one set of member uniforms (and
/// one block record): the link is by name, exactly like plain uniforms.
fn link_blocks(
    parsed: &ParsedShader,
    uniforms: &mut Vec<GlslVal>,
    uniform_index: &mut HashMap<String, usize>,
    uniform_blocks: &mut Vec<UniformBlock>,
) -> Result<(), String> {
    for block in &parsed.blocks {
        let mut members = Vec::with_capacity(block.members.len());
        for member in &block.members {
            let member_ty = parse_type_name(&member.type_name)
                .ok_or_else(|| format!("link: unknown block member type '{}'", member.type_name))?;
            let zero = zero_value(member_ty);
            // One storage slot per member; the dotted spellings
            // (`"Block.member"`, `"instance.member"`) alias it.
            let location = register_uniform(uniforms, uniform_index, member.name.clone(), zero);
            for name in block_member_names(block, &member.name) {
                uniform_index.insert(name, location);
            }
            members.push((member.name.clone(), member_ty));
        }
        if let Some(existing) = uniform_blocks.iter_mut().find(|b| b.name == block.name) {
            existing.members = members;
        } else {
            uniform_blocks.push(UniformBlock {
                name: block.name.clone(),
                members,
                // Binding point 0 until `glUniformBlockBinding` says otherwise.
                binding: 0,
            });
        }
    }
    Ok(())
}

fn register_uniform(
    uniforms: &mut Vec<GlslVal>,
    uniform_index: &mut HashMap<String, usize>,
    name: String,
    default: GlslVal,
) -> usize {
    if let Some(existing) = uniform_index.get(&name) {
        return *existing;
    }
    let location = uniforms.len();
    uniforms.push(default);
    uniform_index.insert(name, location);
    location
}

/// Scan the AST for `for` loops whose bound is not a compile-time constant —
/// the documented subset only supports constant-bounded loops.
fn validate_loop_bounds(parsed: &ParsedShader) -> Result<(), String> {
    for func in &parsed.functions {
        check_loop_bounds_stmts(&func.body)?;
    }
    Ok(())
}

fn check_loop_bounds_stmts(stmts: &[Stmt]) -> Result<(), String> {
    for stmt in stmts {
        match stmt {
            Stmt::For { cond, body, .. } => {
                if !is_constant_expr(cond) {
                    return Err("link: for-loop bound must be a compile-time constant (dynamic loops are not supported)".to_owned());
                }
                match &**body {
                    Stmt::Block(block_stmts) => check_loop_bounds_stmts(block_stmts)?,
                    other => check_loop_bounds_stmts(std::slice::from_ref(other))?,
                }
            }
            Stmt::If { then, else_, .. } => {
                match &**then {
                    Stmt::Block(block_stmts) => check_loop_bounds_stmts(block_stmts)?,
                    other => check_loop_bounds_stmts(std::slice::from_ref(other))?,
                }
                if let Some(e) = else_ {
                    match &**e {
                        Stmt::Block(block_stmts) => check_loop_bounds_stmts(block_stmts)?,
                        other => check_loop_bounds_stmts(std::slice::from_ref(other))?,
                    }
                }
            }
            Stmt::Block(body) => check_loop_bounds_stmts(body)?,
            _ => {}
        }
    }
    Ok(())
}

/// A compile-time-constant expression (literals, simple arithmetic).
fn is_constant_expr(e: &Expr) -> bool {
    match e {
        Expr::FloatLit(_) | Expr::IntLit(_) | Expr::BoolLit(_) => true,
        Expr::Un { e, .. } => is_constant_expr(e),
        Expr::Bin { left, right, .. } => is_constant_expr(left) && is_constant_expr(right),
        _ => false,
    }
}

/// `glUseProgram(program)` — 0 restores fixed function.
pub(crate) fn gl_use_program(ctx: &mut GlCtx, program: u32) {
    if program != 0 && !ctx.programs.iter().any(|p| p.id == program) {
        ctx.set_error(GL_INVALID_VALUE);
        return;
    }
    ctx.program_active = program;
    // Cache the index so the per-pixel fragment stage avoids a linear scan.
    ctx.active_program_idx = if program == 0 {
        None
    } else {
        ctx.programs.iter().position(|p| p.id == program)
    };
}

/// `glDeleteProgram(program)` — unbinds when active.
pub(crate) fn gl_delete_program(ctx: &mut GlCtx, program: u32) {
    if ctx.program_active == program {
        ctx.program_active = 0;
        ctx.active_program_idx = None;
    }
    ctx.programs.retain(|p| p.id != program);
}

/// `glIsProgram(id)`.
#[must_use]
pub(crate) fn gl_is_program(ctx: &GlCtx, id: u32) -> bool {
    ctx.programs.iter().any(|p| p.id == id)
}

/// `glValidateProgram` — re-run the link validation, set VALIDATE_STATUS.
pub(crate) fn gl_validate_program(ctx: &mut GlCtx, program: u32) {
    gl_link_program(ctx, program);
    // The link result IS the validate result (the link step performs the
    // same checks); a failed link leaves a log + linked=false.
}

/// `glGetUniformLocation(program, name)` — the location or -1.
pub(crate) fn gl_get_uniform_location(ctx: &GlCtx, program: u32, name: &str) -> i32 {
    let Some(prog) = ctx.programs.iter().find(|p| p.id == program) else {
        return -1;
    };
    i32::try_from(prog.uniform_index.get(name).copied().unwrap_or(usize::MAX)).unwrap_or(-1)
}

/// `glUniform*(location, value)` — set a uniform on the ACTIVE program.
pub(crate) fn gl_uniform_set(ctx: &mut GlCtx, location: i32, value: GlslVal) {
    let program = ctx.program_active;
    let Some(prog) = ctx.programs.iter_mut().find(|p| p.id == program) else {
        return;
    };
    if location < 0 {
        return;
    }
    let idx = usize::try_from(location).unwrap_or(usize::MAX);
    if idx < prog.uniforms.len() {
        prog.uniforms[idx] = value;
    }
}

/// Query helpers for the glGet* handlers.
#[must_use]
pub(crate) fn gl_shader_info_log(ctx: &GlCtx, id: u32) -> String {
    ctx.shaders
        .iter()
        .find(|s| s.id == id)
        .map_or_else(String::new, |s| s.info_log.clone())
}

#[must_use]
pub(crate) fn gl_shader_source_text(ctx: &GlCtx, id: u32) -> String {
    ctx.shaders
        .iter()
        .find(|s| s.id == id)
        .map_or_else(String::new, |s| s.source.clone())
}

#[must_use]
pub(crate) fn gl_shader_compile_status(ctx: &GlCtx, id: u32) -> i32 {
    i32::from(
        ctx.shaders
            .iter()
            .find(|s| s.id == id)
            .is_some_and(|s| s.compiled),
    )
}

#[must_use]
pub(crate) fn gl_program_info_log(ctx: &GlCtx, id: u32) -> String {
    ctx.programs
        .iter()
        .find(|p| p.id == id)
        .map_or_else(String::new, |p| p.info_log.clone())
}

#[must_use]
pub(crate) fn gl_program_link_status(ctx: &GlCtx, id: u32) -> i32 {
    i32::from(
        ctx.programs
            .iter()
            .find(|p| p.id == id)
            .is_some_and(|p| p.linked),
    )
}

#[must_use]
pub(crate) fn gl_program_attached_count(ctx: &GlCtx, id: u32) -> i32 {
    ctx.programs
        .iter()
        .find(|p| p.id == id)
        .map_or(0, |p| i32::try_from(p.attached.len()).unwrap_or(0))
}

#[must_use]
pub(crate) fn gl_program_active_uniforms(ctx: &GlCtx, id: u32) -> i32 {
    ctx.programs
        .iter()
        .find(|p| p.id == id)
        .map_or(0, |p| i32::try_from(p.uniforms.len()).unwrap_or(0))
}

#[must_use]
pub(crate) fn gl_program_active_attributes(ctx: &GlCtx, id: u32) -> i32 {
    ctx.programs
        .iter()
        .find(|p| p.id == id)
        .map_or(0, |p| i32::try_from(p.active_attributes).unwrap_or(0))
}

// ── Shader parse entry point ────────────────────────────────────────────

fn parse_shader(source: &str, kind: u32) -> Result<ParsedShader, String> {
    let (version, body) = split_version(source);
    if !matches!(version, 100 | 110 | 120 | 130 | 140 | 150 | 330) {
        return Err(format!(
            "unsupported GLSL version {version} (supported: 100, 110, 120, 130, 140, 150, 330)"
        ));
    }
    let toks = lex(&body)?;
    let mut parser = Parser::new(toks);
    let mut functions = Vec::new();
    let mut globals = Vec::new();
    let mut blocks = Vec::new();
    while parser.peek() != &Tok::Eof {
        parser.parse_top_level_decl(&mut functions, &mut globals, &mut blocks)?;
    }
    let mut uniforms = Vec::new();
    let mut uniform_types = HashMap::new();
    let mut varyings = Vec::new();
    let mut varying_comps = HashMap::new();
    let mut attributes = Vec::new();
    let mut fragment_outputs = Vec::new();
    for global_decl in &globals {
        match global_decl.qualifier {
            Qualifier::Uniform => {
                uniforms.push(global_decl.name.clone());
                if let Some(var_ty) = parse_type_name(&global_decl.type_name) {
                    uniform_types.insert(global_decl.name.clone(), var_ty);
                }
            }
            Qualifier::Varying => record_varying(
                &mut varyings,
                &mut varying_comps,
                &global_decl.name,
                &global_decl.type_name,
            ),
            Qualifier::Attribute => attributes.push(global_decl.name.clone()),
            // GLSL 1.30+: `in`/`out` mean different things per stage.
            Qualifier::In => {
                if kind == GL_VERTEX_SHADER {
                    attributes.push(global_decl.name.clone());
                } else {
                    record_varying(
                        &mut varyings,
                        &mut varying_comps,
                        &global_decl.name,
                        &global_decl.type_name,
                    );
                }
            }
            Qualifier::Out => {
                if kind == GL_VERTEX_SHADER {
                    record_varying(
                        &mut varyings,
                        &mut varying_comps,
                        &global_decl.name,
                        &global_decl.type_name,
                    );
                } else {
                    fragment_outputs.push(global_decl.name.clone());
                }
            }
            Qualifier::Const | Qualifier::None => {}
        }
    }
    let main = functions
        .iter()
        .position(|f| f.name == "main")
        .ok_or("shader has no main() function".to_owned())?;
    let parsed = ParsedShader {
        version,
        functions,
        main,
        uniforms,
        uniform_types,
        blocks,
        fragment_outputs,
        varyings,
        varying_comps,
        attributes,
        structs: parser.structs,
    };
    // Typecheck with the global symbol table (block members are global
    // uniforms in GLSL 1.50+ — they are read by their plain member name).
    let mut globals_table = HashMap::new();
    for global_decl in &globals {
        let var_ty = parse_type_name(&global_decl.type_name)
            .ok_or_else(|| format!("unknown global type '{}'", global_decl.type_name))?;
        globals_table.insert(global_decl.name.clone(), var_ty);
    }
    for block in &parsed.blocks {
        for member in &block.members {
            let member_ty = parse_type_name(&member.type_name).ok_or_else(|| {
                format!("unknown uniform-block member type '{}'", member.type_name)
            })?;
            for name in block_member_names(block, &member.name) {
                globals_table.insert(name, member_ty);
            }
        }
    }
    let mut checker = TypeChecker {
        parsed: &parsed,
        func_types: HashMap::new(),
        globals: globals_table,
        kind,
    };
    checker.typecheck()?;
    Ok(parsed)
}

/// Record one varying declaration (name order + declared component count).
fn record_varying(
    varyings: &mut Vec<String>,
    varying_comps: &mut HashMap<String, u32>,
    name: &str,
    type_name: &str,
) {
    varyings.push(name.to_owned());
    if let Some(var_ty) = parse_type_name(type_name) {
        varying_comps.insert(
            name.to_owned(),
            u32::try_from(var_ty.components()).unwrap_or(0),
        );
    }
}

/// Every name a uniform-block / struct member is addressable under: its
/// plain member name (the shader-body spelling for an instance-less block),
/// `"Block.member"` (the `glGetUniformLocation` form), and
/// `"instance.member"` when the block or struct has an instance name.
fn block_member_names(block: &UniformBlockDecl, member: &str) -> Vec<String> {
    let mut names = vec![member.to_owned()];
    if !block.name.is_empty() {
        names.push(format!("{}.{}", block.name, member));
    }
    if let Some(instance) = &block.instance {
        names.push(format!("{instance}.{member}"));
    }
    names
}

/// Strip a leading `#version` directive, returning `(version, body)`.
///
/// `#version 130` / `140` / `150` / `330 core` (and the legacy `110` /
/// ES `100`) are all accepted: the front end parses one GLSL dialect and the
/// version only records what the source declared. A source without the
/// directive is GLSL 1.10, the legacy default.
#[must_use]
fn split_version(source: &str) -> (u32, String) {
    let mut version = 110_u32;
    let mut body = String::with_capacity(source.len());
    let mut directive_window_open = true;
    for line in source.lines() {
        let trimmed = line.trim_start();
        if directive_window_open && trimmed.starts_with("#version") {
            version = trimmed
                .trim_start_matches("#version")
                .split_whitespace()
                .next()
                .and_then(|token| token.parse::<u32>().ok())
                .unwrap_or(110);
            directive_window_open = false;
            body.push('\n');
            continue;
        }
        if !trimmed.is_empty() && !trimmed.starts_with("//") && !trimmed.starts_with("/*") {
            // Per spec `#version` must be the first non-comment line.
            directive_window_open = false;
        }
        body.push_str(line);
        body.push('\n');
    }
    (version, body)
}

/// The std140 `(alignment, size)` of a member type, in bytes.
///
/// Only the rules that matter for the scalar/vector/matrix members this
/// front end accepts: a `vec3`/`vec4`/`matN` member starts on a 16-byte
/// boundary, a `vec2` on an 8-byte one, and a matrix column occupies a full
/// `vec4` slot.
#[must_use]
pub(crate) fn std140_layout(ty: GlslType) -> (usize, usize) {
    match ty {
        GlslType::Scalar(_) => (4, 4),
        GlslType::Vec(_, 2) => (8, 8),
        GlslType::Vec(_, 3) => (16, 16),
        GlslType::Vec(_, 4) => (16, 16),
        GlslType::Vec(_, _) => (4, 4),
        GlslType::Mat(2) => (8, 16),
        GlslType::Mat(3) => (16, 48),
        GlslType::Mat(_) => (16, 64),
    }
}

/// The zero/default value of a declared type (an unset uniform reads as 0).
#[must_use]
pub(crate) fn zero_value(ty: GlslType) -> GlslVal {
    match ty {
        GlslType::Scalar(BaseType::Sampler) => GlslVal::Sampler(0),
        GlslType::Scalar(BaseType::Bool) => GlslVal::Bool(false),
        GlslType::Scalar(_) => GlslVal::F32(0.0),
        GlslType::Vec(_, 2) => GlslVal::V2([0.0; 2]),
        GlslType::Vec(_, 3) => GlslVal::V3([0.0; 3]),
        GlslType::Vec(_, _) => GlslVal::V4([0.0; 4]),
        GlslType::Mat(2) => GlslVal::Mat2([0.0; 4]),
        GlslType::Mat(3) => GlslVal::Mat3([0.0; 9]),
        GlslType::Mat(_) => GlslVal::Mat4([0.0; 16]),
    }
}
