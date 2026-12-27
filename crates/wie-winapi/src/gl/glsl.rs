//! Desktop GLSL, made into something naga's GLSL front end reads.
//!
//! naga reads the Vulkan dialect: no combined samplers, no uniforms outside a
//! block, a location on every input and output. The preprocessor runs first, so
//! what is rewritten here is plain tokens, one declaration after the other:
//!
//! - `uniform sampler2D t` becomes a texture and a sampler, and so does a
//!   function parameter of that type;
//! - the loose uniforms become the members of one read-only storage block: push
//!   constants stop at 256 bytes, and `std140` has no two-row matrices in naga.
//!   A `bool` among them is stored as a `uint`;
//! - inputs and outputs get provisional locations, which the link replaces;
//! - `main` is called from a new one that turns OpenGL's clip space into
//!   Metal's.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use naga::ShaderStage;
use pp_rs::pp::Preprocessor;
use pp_rs::token::{Punct, TokenValue as Tok};

/// Name endings no program uses, for what is added here.
const SAMPLER: &str = "_wieSampler";
const COLUMN: &str = "_wieColumn";
/// The block of the loose uniforms, and the member that says which clip planes
/// are on.
pub(crate) const UNIFORMS: &str = "wieUniforms";
pub(crate) const CLIP_PLANES: &str = "wieClipPlanes";
/// How far apart the provisional locations are: the most an array takes.
pub(crate) const LOCATION_STEP: u32 = 64;
/// The descriptor sets of the generated text.
pub(crate) const SAMPLER_SET: u32 = 0;
pub(crate) const BLOCK_SET: u32 = 1;
pub(crate) const UNIFORM_SET: u32 = 2;

/// `inverse`, which naga does not write for Metal.
const INVERSE: &str = "
mat2 wieInverse(mat2 m) {
  return mat2(m[1][1], -m[0][1], -m[1][0], m[0][0]) / (m[0][0] * m[1][1] - m[1][0] * m[0][1]);
}
mat3 wieInverse(mat3 m) {
  vec3 a = cross(m[1], m[2]); vec3 b = cross(m[2], m[0]); vec3 c = cross(m[0], m[1]);
  return transpose(mat3(a, b, c)) / dot(m[0], a);
}
mat4 wieInverse(mat4 m) {
  vec3 a = m[0].xyz; vec3 b = m[1].xyz; vec3 c = m[2].xyz; vec3 d = m[3].xyz;
  float x = m[0].w; float y = m[1].w; float z = m[2].w; float w = m[3].w;
  vec3 s = cross(a, b); vec3 t = cross(c, d);
  vec3 u = a * y - b * x; vec3 v = c * w - d * z;
  float k = 1.0 / (dot(s, v) + dot(t, u));
  s *= k; t *= k; u *= k; v *= k;
  vec4 e = vec4(cross(b, v) + t * y, -dot(b, t));
  vec4 f = vec4(cross(v, a) - t * x, dot(a, t));
  vec4 g = vec4(cross(d, u) + s * w, -dot(d, s));
  vec4 h = vec4(cross(u, c) - s * z, dot(c, s));
  return transpose(mat4(e, f, g, h));
}
";

/// A vertex input, a varying or a fragment output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Variable {
    /// As the program names it.
    pub(crate) name: String,
    /// The first of the locations naga knows it by.
    pub(crate) provisional: u32,
    /// How many locations it takes.
    pub(crate) locations: u32,
    /// From `layout(location = …)`.
    pub(crate) location: Option<u32>,
    /// The GLSL type.
    pub(crate) kind: String,
}

/// A sampler uniform. Its texture is binding `2 * n` of set 0 and its sampler
/// the one after.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SamplerUniform {
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) unit: u32,
}

/// A uniform block; its binding in set 1 is its place in the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Block {
    pub(crate) name: String,
    /// The instance name, when members are read through one.
    pub(crate) instance: Option<String>,
    pub(crate) binding: u32,
}

/// A shader naga can read, and what it was made of.
#[derive(Debug, Default, Clone)]
pub(crate) struct Rewritten {
    pub(crate) text: String,
    pub(crate) inputs: Vec<Variable>,
    pub(crate) outputs: Vec<Variable>,
    pub(crate) samplers: Vec<SamplerUniform>,
    pub(crate) blocks: Vec<Block>,
    /// The type of the loose uniforms that are booleans.
    pub(crate) booleans: HashMap<String, String>,
    /// Values given in the shader.
    pub(crate) defaults: HashMap<String, Vec<f64>>,
    /// How many elements of `gl_ClipDistance` it writes.
    pub(crate) clip_distances: u32,
}

/// Where a variable lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Storage {
    Plain,
    Uniform,
    In,
    Out,
}

#[derive(Debug, Default)]
struct Qualifiers {
    /// The ones that go in front of the declaration as they are.
    kept: Vec<String>,
    storage: Option<Storage>,
    layout: Vec<(String, Option<u32>)>,
}

impl Qualifiers {
    fn layout(&self, name: &str) -> Option<u32> {
        let mut entries = self.layout.iter();
        entries.find(|(key, _)| key == name)?.1
    }
}

/// One name of a declaration: `name[array] = init`.
struct Declarator {
    name: String,
    /// The text between the brackets.
    array: Option<String>,
    init: Option<Vec<Tok>>,
}

struct Rewriter {
    stage: ShaderStage,
    tokens: Vec<Tok>,
    at: usize,
    out: Rewritten,
    /// Type definitions and constants, which the uniforms may use.
    types: String,
    interface: String,
    members: String,
    body: String,
    /// Statements before and after the program's `main`.
    prologue: String,
    epilogue: String,
    /// The combined samplers a function has as parameters.
    parameters: HashMap<String, String>,
    /// The members of blocks and of the structures in them that are booleans:
    /// those are stored as a `uint` too.
    flags: HashSet<String>,
    /// Whether the text needs [`INVERSE`]; never when the program has its own.
    inverts: bool,
    own_inverse: bool,
    fragment_outputs: u32,
}

/// Rewrite the source of one shader.
pub(crate) fn rewrite(stage: ShaderStage, source: &str) -> Result<Rewritten, String> {
    let tokens = preprocess(source)?;
    let own_inverse = tokens.windows(2).any(|pair| {
        matches!(pair, [Tok::Ident(kind), Tok::Ident(name)] if matrix(kind).is_some() && name == "inverse")
    });
    let mut rewriter = Rewriter {
        stage,
        tokens,
        at: 0,
        out: Rewritten::default(),
        types: String::new(),
        interface: String::new(),
        members: String::new(),
        body: String::new(),
        prologue: String::new(),
        epilogue: String::new(),
        parameters: HashMap::new(),
        flags: HashSet::new(),
        inverts: false,
        own_inverse,
        fragment_outputs: 0,
    };
    while rewriter.at < rewriter.tokens.len() {
        rewriter.external()?;
    }
    Ok(rewriter.finish())
}

/// The value of the `#version` line, 110 without one.
fn version(source: &str) -> u32 {
    let line = source.lines().map(str::trim_start).find_map(|line| {
        let rest = line.strip_prefix('#')?.trim_start();
        rest.strip_prefix("version")
    });
    let number = line.and_then(|line| line.split_whitespace().next()?.parse().ok());
    number.unwrap_or(110)
}

/// Run the preprocessor. The directives it leaves are dropped: the version is
/// replaced and no extension is needed.
fn preprocess(source: &str) -> Result<Vec<Tok>, String> {
    // The preprocessor takes neither: a byte order mark, and anything that is
    // not ASCII outside of a comment.
    let source = source.trim_start_matches('\u{feff}');
    let mut preprocessor = Preprocessor::new(source);
    let failed = |error| format!("preprocessor: {error:?}");
    let version = version(source).to_string();
    for (name, value) in [("__VERSION__", version.as_str()), ("GL_core_profile", "1")] {
        preprocessor
            .add_define(name, value)
            .map_err(|(error, _)| failed(error))?;
    }
    let mut tokens = Vec::new();
    for token in preprocessor {
        let token = token.map_err(|(error, place)| {
            let start = usize::try_from(place.start).unwrap_or(0);
            let line = source.get(..start).unwrap_or(source).lines().count().max(1);
            format!("0({line}) : error: {}", failed(error))
        })?;
        if !matches!(
            token.value,
            Tok::Version(_) | Tok::Extension(_) | Tok::Pragma(_)
        ) {
            tokens.push(token.value);
        }
    }
    Ok(tokens)
}

fn punct(value: Punct) -> &'static str {
    match value {
        Punct::AddAssign => "+=",
        Punct::SubAssign => "-=",
        Punct::MulAssign => "*=",
        Punct::DivAssign => "/=",
        Punct::ModAssign => "%=",
        Punct::LeftShiftAssign => "<<=",
        Punct::RightShiftAssign => ">>=",
        Punct::AndAssign => "&=",
        Punct::XorAssign => "^=",
        Punct::OrAssign => "|=",
        Punct::Increment => "++",
        Punct::Decrement => "--",
        Punct::LogicalAnd => "&&",
        Punct::LogicalOr => "||",
        Punct::LogicalXor => "^^",
        Punct::LessEqual => "<=",
        Punct::GreaterEqual => ">=",
        Punct::EqualEqual => "==",
        Punct::NotEqual => "!=",
        Punct::LeftShift => "<<",
        Punct::RightShift => ">>",
        Punct::LeftBrace => "{\n",
        Punct::RightBrace => "}\n",
        Punct::LeftParen => "(",
        Punct::RightParen => ")",
        Punct::LeftBracket => "[",
        Punct::RightBracket => "]",
        Punct::LeftAngle => "<",
        Punct::RightAngle => ">",
        Punct::Semicolon => ";\n",
        Punct::Comma => ",",
        Punct::Colon => ":",
        Punct::Dot => ".",
        Punct::Equal => "=",
        Punct::Bang => "!",
        Punct::Minus => "-",
        Punct::Tilde => "~",
        Punct::Plus => "+",
        Punct::Star => "*",
        Punct::Slash => "/",
        Punct::Percent => "%",
        Punct::Pipe => "|",
        Punct::Caret => "^",
        Punct::Ampersand => "&",
        Punct::Question => "?",
    }
}

fn push(out: &mut String, token: &Tok) {
    match token {
        Tok::Ident(name) => out.push_str(name),
        Tok::Integer(number) => {
            let _ = write!(out, "{}", number.value);
            if !number.signed {
                out.push('u');
            }
        }
        // The debug form has the point or exponent that makes it a float.
        Tok::Float(number) => {
            let _ = write!(out, "{:?}", number.value);
        }
        Tok::Punct(value) => out.push_str(punct(*value)),
        Tok::Version(_) | Tok::Extension(_) | Tok::Pragma(_) => {}
    }
    out.push(' ');
}

fn is_precision(name: &str) -> bool {
    matches!(name, "highp" | "mediump" | "lowp")
}

/// Whether a type is a combined sampler, as the texture and sampler types naga
/// has for it.
fn sampler_types(kind: &str) -> Option<(String, &'static str)> {
    let at = kind.find("sampler")?;
    let (prefix, rest) = kind.split_at(at);
    let shape = rest.strip_prefix("sampler")?;
    if !matches!(prefix, "" | "i" | "u") || shape.is_empty() {
        return None;
    }
    let (shape, sampler) = match shape.strip_suffix("Shadow") {
        Some(shape) => (shape, "samplerShadow"),
        None => (shape, "sampler"),
    };
    // Metal's 1D textures have no levels, so a 1D one is a row of a 2D one;
    // that would need its coordinates changed too.
    matches!(
        shape,
        "2D" | "3D" | "Cube" | "2DArray" | "2DMS" | "CubeArray" | "2DMSArray"
    )
    .then(|| (format!("{prefix}texture{shape}"), sampler))
}

/// A name of the program that means something in the dialect naga reads.
fn safe(name: &str) -> String {
    match name {
        "sample" | "buffer" | "shared" | "sampler" | "samplerShadow" | "patch" | "coherent"
        | "volatile" | "restrict" | "readonly" | "writeonly" | "precise" | "subroutine"
        | "texture1D" | "texture2D" | "texture3D" => format!("{name}_wie"),
        _ => name.to_owned(),
    }
}

/// What the texture functions of old GLSL are called now.
fn modern_function(name: &str) -> Option<&'static str> {
    Some(match name {
        "texture1D" | "texture2D" | "texture3D" | "textureCube" | "shadow1D" | "shadow2D"
        | "texture2DArray" => "texture",
        "texture2DLod" | "texture3DLod" | "textureCubeLod" | "shadow2DLod" | "texture2DLodEXT"
        | "textureCubeLodEXT" => "textureLod",
        "texture2DProj" | "shadow2DProj" => "textureProj",
        "texture2DProjLod" => "textureProjLod",
        "texture2DGrad" | "texture2DGradARB" | "texture2DGradEXT" | "textureCubeGrad" => {
            "textureGrad"
        }
        _ => return None,
    })
}

fn is_texture_function(name: &str) -> bool {
    name.starts_with("texture") || name.starts_with("texel")
}

/// Columns and rows of a matrix type.
fn matrix(kind: &str) -> Option<(u32, u32)> {
    let size = kind.strip_prefix("mat")?;
    let mut digits = size.split('x').map(|digit| digit.parse::<u32>().ok());
    let columns = digits.next()??;
    let rows = digits.next().unwrap_or(Some(columns))?;
    Some((columns, rows))
}

/// The number a constant list of tokens is made of, for `uniform x = …`.
fn numbers(tokens: &[Tok]) -> Vec<f64> {
    let mut values = Vec::new();
    let mut sign = 1.0;
    for token in tokens {
        match token {
            Tok::Punct(Punct::Minus) => sign = -1.0,
            #[expect(
                clippy::cast_precision_loss,
                clippy::as_conversions,
                reason = "a constant past 2^53 has no exact float in GLSL either"
            )]
            Tok::Integer(number) => {
                values.push(sign * number.value as f64);
                sign = 1.0;
            }
            Tok::Float(number) => {
                values.push(sign * f64::from(number.value));
                sign = 1.0;
            }
            Tok::Ident(name) if name == "true" => values.push(1.0),
            Tok::Ident(name) if name == "false" => values.push(0.0),
            _ => {}
        }
    }
    values
}

impl Rewriter {
    fn peek(&self) -> Option<&Tok> {
        self.tokens.get(self.at)
    }

    fn peek_ident(&self) -> Option<&str> {
        match self.peek() {
            Some(Tok::Ident(name)) => Some(name),
            _ => None,
        }
    }

    fn next(&mut self) -> Result<Tok, String> {
        let token = self.tokens.get(self.at).cloned();
        self.at = self.at.saturating_add(1);
        token.ok_or_else(|| "error: unexpected end of the shader".to_owned())
    }

    fn accept(&mut self, value: Punct) -> bool {
        let found = self.peek() == Some(&Tok::Punct(value));
        if found {
            self.at = self.at.saturating_add(1);
        }
        found
    }

    fn expect(&mut self, value: Punct) -> Result<(), String> {
        if self.accept(value) {
            return Ok(());
        }
        let mut found = String::new();
        if let Some(token) = self.peek() {
            push(&mut found, token);
        }
        let wanted = punct(value).trim();
        Err(format!("error: '{wanted}' expected at '{}'", found.trim()))
    }

    fn ident(&mut self) -> Result<String, String> {
        match self.next()? {
            Tok::Ident(name) => Ok(name),
            token => {
                let mut found = String::new();
                push(&mut found, &token);
                Err(format!("error: a name expected at '{}'", found.trim()))
            }
        }
    }

    /// The tokens up to the bracket that closes the one just taken, without it.
    fn until_closed(&mut self, open: Punct, close: Punct) -> Result<Vec<Tok>, String> {
        let mut depth = 1_u32;
        let mut inside = Vec::new();
        loop {
            let token = self.next()?;
            if token == Tok::Punct(open) {
                depth = depth.saturating_add(1);
            } else if token == Tok::Punct(close) {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Ok(inside);
                }
            }
            inside.push(token);
        }
    }

    // ── Declarations ───────────────────────────────────────────────────────

    /// One declaration, or one function.
    fn external(&mut self) -> Result<(), String> {
        if self.accept(Punct::Semicolon) {
            return Ok(());
        }
        if self.peek_ident() == Some("precision") {
            while !self.accept(Punct::Semicolon) {
                self.next()?;
            }
            return Ok(());
        }
        let qualifiers = self.qualifiers()?;
        if self.accept(Punct::Semicolon) {
            // `layout(…) in;`: of all there are only this one means anything to
            // a vertex or fragment shader.
            if qualifiers
                .layout
                .iter()
                .any(|(name, _)| name == "early_fragment_tests")
            {
                self.types.push_str("layout(early_fragment_tests) in;\n");
            }
            return Ok(());
        }
        let kind = self.ident()?;
        if kind == "struct" {
            return self.structure(&qualifiers);
        }
        let storage = qualifiers.storage.unwrap_or(Storage::Plain);
        if self.accept(Punct::LeftBrace) {
            if storage != Storage::Uniform {
                return Err(format!("error: interface block '{kind}' is not supported"));
            }
            return self.block(&qualifiers, kind);
        }
        // `invariant gl_Position;`
        if self.accept(Punct::Semicolon) {
            return Ok(());
        }
        let mut kind = self.array_type(kind)?;
        let start = self.at;
        let name = self.ident()?;
        if self.accept(Punct::LeftParen) {
            return self.function(&kind, &name);
        }
        self.at = start;
        let suffix = kind.find('[').map(|at| kind.split_off(at));
        for mut declarator in self.declarators()? {
            if let Some(suffix) = &suffix {
                let inside = suffix.trim_matches(['[', ']']);
                declarator.array = Some(inside.to_owned());
            }
            match storage {
                Storage::Uniform => self.uniform(&qualifiers, &kind, declarator)?,
                Storage::In | Storage::Out => {
                    self.variable(storage, &qualifiers, &kind, &declarator)?;
                }
                Storage::Plain => self.global(&qualifiers, &kind, declarator)?,
            }
        }
        Ok(())
    }

    fn qualifiers(&mut self) -> Result<Qualifiers, String> {
        let mut found = Qualifiers::default();
        while let Some(name) = self.peek_ident().map(str::to_owned) {
            match name.as_str() {
                "uniform" => found.storage = Some(Storage::Uniform),
                "in" | "attribute" => found.storage = Some(Storage::In),
                "out" => found.storage = Some(Storage::Out),
                "varying" => {
                    found.storage = Some(if self.stage == ShaderStage::Vertex {
                        Storage::Out
                    } else {
                        Storage::In
                    });
                }
                "const" | "flat" | "noperspective" | "centroid" => found.kept.push(name),
                "smooth" | "invariant" | "precise" | "highp" | "mediump" | "lowp" => {}
                "layout" => {
                    self.next()?;
                    self.expect(Punct::LeftParen)?;
                    let inside = self.until_closed(Punct::LeftParen, Punct::RightParen)?;
                    for entry in inside.split(|token| *token == Tok::Punct(Punct::Comma)) {
                        let Some(Tok::Ident(key)) = entry.first() else {
                            continue;
                        };
                        let value = entry.iter().find_map(|token| match token {
                            Tok::Integer(number) => u32::try_from(number.value).ok(),
                            _ => None,
                        });
                        found.layout.push((key.clone(), value));
                    }
                    continue;
                }
                _ => break,
            }
            self.next()?;
        }
        Ok(found)
    }

    /// `type[size]`, as one word.
    fn array_type(&mut self, mut kind: String) -> Result<String, String> {
        if self.accept(Punct::LeftBracket) {
            let size = self.until_closed(Punct::LeftBracket, Punct::RightBracket)?;
            let _ = write!(kind, "[{}]", self.expression(&size).trim());
        }
        Ok(kind)
    }

    /// `a, b[2], c = 1.0;`
    fn declarators(&mut self) -> Result<Vec<Declarator>, String> {
        let mut found = Vec::new();
        loop {
            let name = self.ident()?;
            let array = if self.accept(Punct::LeftBracket) {
                let size = self.until_closed(Punct::LeftBracket, Punct::RightBracket)?;
                Some(self.expression(&size).trim().to_owned())
            } else {
                None
            };
            let mut init = None;
            if self.accept(Punct::Equal) {
                let mut value = Vec::new();
                let mut depth = 0_u32;
                while let Some(token) = self.peek() {
                    match token {
                        Tok::Punct(Punct::Comma | Punct::Semicolon) if depth == 0 => break,
                        Tok::Punct(Punct::LeftParen | Punct::LeftBrace | Punct::LeftBracket) => {
                            depth = depth.saturating_add(1);
                        }
                        Tok::Punct(Punct::RightParen | Punct::RightBrace | Punct::RightBracket) => {
                            depth = depth.saturating_sub(1);
                        }
                        _ => {}
                    }
                    value.push(self.next()?);
                }
                init = Some(value);
            }
            found.push(Declarator { name, array, init });
            if !self.accept(Punct::Comma) {
                self.expect(Punct::Semicolon)?;
                return Ok(found);
            }
        }
    }

    fn structure(&mut self, qualifiers: &Qualifiers) -> Result<(), String> {
        let name = self.ident()?;
        self.expect(Punct::LeftBrace)?;
        let mut inside = self.until_closed(Punct::LeftBrace, Punct::RightBrace)?;
        if self.is_in_block(&name) {
            let mut after_flag = false;
            for token in &mut inside {
                if let Tok::Ident(word) = token {
                    if after_flag {
                        self.flags.insert(word.clone());
                    }
                    after_flag = word == "bool";
                    if after_flag {
                        "uint".clone_into(word);
                    }
                }
            }
        }
        let text = self.expression(&inside);
        let _ = writeln!(self.types, "struct {name} {{ {text} }};");
        if self.accept(Punct::Semicolon) {
            return Ok(());
        }
        for declarator in self.declarators()? {
            if qualifiers.storage == Some(Storage::Uniform) {
                self.uniform(qualifiers, &name, declarator)?;
            } else {
                self.global(qualifiers, &name, declarator)?;
            }
        }
        Ok(())
    }

    /// Whether a uniform block after this has a member of the type.
    // shortcut: a structure in a structure in a block is not seen, look through
    // the structures too once a program has booleans that deep.
    fn is_in_block(&self, kind: &str) -> bool {
        let is = |token: Option<&Tok>, word: &str| matches!(token, Some(Tok::Ident(name)) if name == word);
        let rest = self.tokens.get(self.at..).unwrap_or_default();
        (0..rest.len()).any(|at| {
            let after = |places: usize| rest.get(at.saturating_add(places));
            if !is(rest.get(at), "uniform") || after(2) != Some(&Tok::Punct(Punct::LeftBrace)) {
                return false;
            }
            let body = rest.iter().skip(at.saturating_add(3));
            let mut body = body.take_while(|token| **token != Tok::Punct(Punct::RightBrace));
            body.any(|token| is(Some(token), kind))
        })
    }

    fn block(&mut self, qualifiers: &Qualifiers, name: String) -> Result<(), String> {
        let inside = self.until_closed(Punct::LeftBrace, Punct::RightBrace)?;
        let row_major = |name: &str| name == "row_major";
        if qualifiers.layout.iter().any(|(name, _)| row_major(name))
            || inside
                .iter()
                .any(|token| matches!(token, Tok::Ident(name) if row_major(name)))
        {
            return Err(format!("error: block '{name}': row_major is not supported"));
        }
        let (mut members, mut flags) = (String::new(), Vec::new());
        let mut inside = inside.into_iter().peekable();
        while let Some(token) = inside.next() {
            match token {
                // Every matrix has its columns together, and offsets are those
                // of std140 already.
                Tok::Ident(word) if word == "layout" => {
                    for token in inside.by_ref() {
                        if token == Tok::Punct(Punct::RightParen) {
                            break;
                        }
                    }
                }
                Tok::Ident(word) if is_precision(&word) => {}
                Tok::Ident(word) if word == "bool" => {
                    members.push_str("uint ");
                    if let Some(Tok::Ident(member)) = inside.peek() {
                        flags.push(member.clone());
                    }
                }
                token => push(&mut members, &token),
            }
        }
        let instance = (!self.accept(Punct::Semicolon))
            .then(|| self.ident())
            .transpose()?;
        if let Some(instance) = &instance {
            if self.accept(Punct::LeftBracket) {
                return Err(format!(
                    "error: arrays of blocks ('{instance}') are not supported"
                ));
            }
            self.expect(Punct::Semicolon)?;
            self.flags.extend(flags);
        } else {
            let flags = flags.into_iter().map(|name| (name, "bool".to_owned()));
            self.out.booleans.extend(flags);
        }
        let binding = u32::try_from(self.out.blocks.len()).unwrap_or(u32::MAX);
        let _ = writeln!(
            self.interface,
            "layout(std140, set = {BLOCK_SET}, binding = {binding}) uniform {name} {{ {members} }} {};",
            instance.as_deref().unwrap_or("")
        );
        self.out.blocks.push(Block {
            name,
            instance,
            binding: qualifiers.layout("binding").unwrap_or(0),
        });
        Ok(())
    }

    fn uniform(
        &mut self,
        qualifiers: &Qualifiers,
        kind: &str,
        declarator: Declarator,
    ) -> Result<(), String> {
        let name = declarator.name;
        if kind.contains("sampler") {
            let Some((texture, sampler)) = sampler_types(kind) else {
                return Err(format!("error: '{kind}' is not supported"));
            };
            if declarator.array.is_some() {
                // shortcut: each element could be a uniform of its own when the
                // indices are constants, do that for a program that needs it.
                return Err(format!(
                    "error: array of samplers '{name}' is not supported"
                ));
            }
            let binding = u32::try_from(self.out.samplers.len())
                .unwrap_or(0)
                .saturating_mul(2);
            let _ = writeln!(
                self.interface,
                "layout(set = {SAMPLER_SET}, binding = {binding}) uniform {texture} {name};\n\
                 layout(set = {SAMPLER_SET}, binding = {}) uniform {sampler} {name}{SAMPLER};",
                binding.saturating_add(1)
            );
            self.out.samplers.push(SamplerUniform {
                name,
                kind: kind.to_owned(),
                unit: qualifiers.layout("binding").unwrap_or(0),
            });
            return Ok(());
        }
        let stored = match kind {
            "bool" => "uint",
            "bvec2" => "uvec2",
            "bvec3" => "uvec3",
            "bvec4" => "uvec4",
            _ => kind,
        };
        if stored != kind {
            self.out.booleans.insert(name.clone(), kind.to_owned());
        }
        if let Some(init) = &declarator.init {
            self.out.defaults.insert(name.clone(), numbers(init));
        }
        let array = declarator.array.map(|size| format!("[{size}]"));
        let _ = writeln!(
            self.members,
            "{stored} {}{};",
            safe(&name),
            array.unwrap_or_default()
        );
        Ok(())
    }

    /// An input or an output.
    fn variable(
        &mut self,
        storage: Storage,
        qualifiers: &Qualifiers,
        kind: &str,
        declarator: &Declarator,
    ) -> Result<(), String> {
        let name = &declarator.name;
        if name == "gl_ClipDistance" {
            let count = declarator
                .array
                .as_deref()
                .and_then(|size| size.parse().ok());
            self.out.clip_distances = count.unwrap_or(0).max(self.out.clip_distances);
            return Ok(());
        }
        // `in vec4 gl_FragCoord;` with a layout: the origin is what it says.
        if name.starts_with("gl_") {
            return Ok(());
        }
        let count = match &declarator.array {
            Some(size) => size
                .parse::<u32>()
                .map_err(|_| format!("error: the size of '{name}' is not a number"))?,
            None => 1,
        };
        let list = if storage == Storage::In {
            &self.out.inputs
        } else {
            &self.out.outputs
        };
        let provisional = u32::try_from(list.len())
            .unwrap_or(0)
            .saturating_mul(LOCATION_STEP);
        let word = if storage == Storage::In { "in" } else { "out" };
        let kept = qualifiers.kept.join(" ");
        let safe = safe(name);
        let mut locations = count;
        if let Some((columns, rows)) = matrix(kind) {
            // naga has no matrix here: a vector for each column, and the matrix
            // itself is a plain global.
            if declarator.array.is_some() {
                return Err(format!(
                    "error: array of matrices '{name}' is not supported"
                ));
            }
            locations = columns;
            let _ = writeln!(
                self.interface,
                "layout(location = {provisional}) {kept} {word} vec{rows} {safe}{COLUMN}[{columns}];\n\
                 {kind} {safe};"
            );
            for column in 0..columns {
                let _ = if storage == Storage::In {
                    writeln!(
                        self.prologue,
                        "{safe}[{column}] = {safe}{COLUMN}[{column}];"
                    )
                } else {
                    writeln!(
                        self.epilogue,
                        "{safe}{COLUMN}[{column}] = {safe}[{column}];"
                    )
                };
            }
        } else {
            let array = declarator.array.as_ref().map(|_| format!("[{count}]"));
            let _ = writeln!(
                self.interface,
                "layout(location = {provisional}) {kept} {word} {kind} {safe}{};",
                array.unwrap_or_default()
            );
        }
        let variable = Variable {
            name: name.clone(),
            provisional,
            locations,
            location: qualifiers.layout("location"),
            kind: kind.to_owned(),
        };
        if storage == Storage::In {
            self.out.inputs.push(variable);
        } else {
            self.out.outputs.push(variable);
        }
        Ok(())
    }

    fn global(
        &mut self,
        qualifiers: &Qualifiers,
        kind: &str,
        declarator: Declarator,
    ) -> Result<(), String> {
        let constant = qualifiers.kept.iter().any(|word| word == "const");
        let init = declarator.init.map(|init| self.expression(&init));
        let mut text = String::new();
        let _ = write!(
            text,
            "{}{kind} {}",
            if constant { "const " } else { "" },
            safe(&declarator.name)
        );
        if let Some(size) = &declarator.array {
            let _ = write!(text, "[{size}]");
        }
        if let Some(init) = init {
            let _ = write!(text, " = {init}");
        }
        text.push_str(";\n");
        if constant {
            self.types.push_str(&text);
        } else {
            self.body.push_str(&text);
        }
        Ok(())
    }

    fn function(&mut self, kind: &str, name: &str) -> Result<(), String> {
        let parameters = self.until_closed(Punct::LeftParen, Punct::RightParen)?;
        self.parameters.clear();
        let mut list = Vec::new();
        for parameter in parameters.split(|token| *token == Tok::Punct(Punct::Comma)) {
            let words: Vec<&str> = parameter
                .iter()
                .filter_map(|token| match token {
                    Tok::Ident(name) if !is_precision(name) => Some(name.as_str()),
                    _ => None,
                })
                .collect();
            let combined = words.iter().rev().take(2).rev().find_map(|word| {
                let (texture, sampler) = sampler_types(word)?;
                Some(((*word).to_owned(), texture, sampler))
            });
            if let Some((full, texture, sampler)) = combined {
                // A prototype may leave the name out.
                let name = words.last().filter(|word| **word != full).copied();
                let name = name.unwrap_or("wieUnnamed");
                list.push(format!("{texture} {name}, {sampler} {name}{SAMPLER}"));
                self.parameters.insert(name.to_owned(), full);
            } else {
                list.push(self.expression(parameter).trim().to_owned());
            }
        }
        let list = list.join(", ");
        let name = if name == "main" {
            "wieMain".to_owned()
        } else {
            safe(name)
        };
        // `f(void)` is `f()`.
        let list = if list == "void" { "" } else { list.as_str() };
        if self.accept(Punct::Semicolon) {
            let _ = writeln!(self.body, "{kind} {name}({list});");
            return Ok(());
        }
        self.expect(Punct::LeftBrace)?;
        let inside = self.until_closed(Punct::LeftBrace, Punct::RightBrace)?;
        let text = self.expression(&inside);
        let _ = writeln!(self.body, "{kind} {name}({list}) {{\n{text}}}");
        self.parameters.clear();
        Ok(())
    }

    // ── Code ───────────────────────────────────────────────────────────────

    fn sampler_kind(&self, name: &str) -> Option<String> {
        if let Some(kind) = self.parameters.get(name) {
            return Some(kind.clone());
        }
        let mut samplers = self.out.samplers.iter();
        let found = samplers.find(|sampler| sampler.name == name)?;
        Some(found.kind.clone())
    }

    /// One of the outputs old GLSL has without declaring it.
    fn fragment_output(&mut self, index: u32) -> String {
        let name = format!("wieFragColor{index}");
        if self.fragment_outputs & (1 << index) == 0 {
            self.fragment_outputs |= 1 << index;
            let count = u32::try_from(self.out.outputs.len()).unwrap_or(0);
            let provisional = count.saturating_mul(LOCATION_STEP);
            let _ = writeln!(
                self.interface,
                "layout(location = {provisional}) out vec4 {name};"
            );
            self.out.outputs.push(Variable {
                name: name.clone(),
                provisional,
                locations: 1,
                location: Some(index),
                kind: "vec4".to_owned(),
            });
        }
        name
    }

    /// Statements or an expression.
    fn expression(&mut self, tokens: &[Tok]) -> String {
        /// An open parenthesis: the function called, and what to add before it
        /// closes.
        struct Open {
            function: String,
            ending: &'static str,
        }
        let mut text = String::new();
        let mut calls: Vec<Open> = Vec::new();
        // Where the value starts that a `.` belongs to, and the same for the
        // brackets around.
        let (mut start, mut around) = (0, Vec::new());
        let mut index = 0;
        while let Some(token) = tokens.get(index) {
            let before = index.checked_sub(1).and_then(|at| tokens.get(at));
            let after = tokens.get(index.saturating_add(1));
            index = index.saturating_add(1);
            let member = before == Some(&Tok::Punct(Punct::Dot));
            match token {
                Tok::Punct(Punct::LeftParen | Punct::LeftBracket) => {
                    if !matches!(
                        before,
                        Some(Tok::Ident(_) | Tok::Punct(Punct::RightParen | Punct::RightBracket))
                    ) {
                        start = text.len();
                    }
                    around.push(start);
                }
                Tok::Punct(Punct::RightParen | Punct::RightBracket) => {
                    start = around.pop().unwrap_or(0);
                }
                Tok::Ident(name) if member => {
                    if self.flags.contains(name) {
                        text.insert(start, '(');
                        let _ = write!(text, "{name} != 0u) ");
                        continue;
                    }
                }
                Tok::Ident(_) => start = text.len(),
                _ => {}
            }
            let name = match token {
                Tok::Punct(Punct::LeftParen) => {
                    let function = match before {
                        Some(Tok::Ident(name)) => modern_function(name).unwrap_or(name),
                        _ => "",
                    };
                    // Only a fragment shader has the derivatives that choose a
                    // level; elsewhere it is the first.
                    let ending = if function == "texture" && self.stage != ShaderStage::Fragment {
                        ", 0.0"
                    } else {
                        ""
                    };
                    calls.push(Open {
                        function: function.to_owned(),
                        ending,
                    });
                    push(&mut text, token);
                    continue;
                }
                Tok::Punct(Punct::RightParen) => {
                    if let Some(call) = calls.pop() {
                        text.push_str(call.ending);
                    }
                    push(&mut text, token);
                    continue;
                }
                Tok::Ident(name) if !member => name.as_str(),
                token => {
                    push(&mut text, token);
                    continue;
                }
            };
            let called = after == Some(&Tok::Punct(Punct::LeftParen));
            if is_precision(name) {
                continue;
            }
            if name == "precision" {
                while !matches!(tokens.get(index), None | Some(Tok::Punct(Punct::Semicolon))) {
                    index = index.saturating_add(1);
                }
                index = index.saturating_add(1);
                continue;
            }
            if called {
                let modern = modern_function(name).unwrap_or(name);
                if modern == "texture" && self.stage != ShaderStage::Fragment {
                    text.push_str("textureLod ");
                } else if name == "inverse" && !self.own_inverse {
                    self.inverts = true;
                    text.push_str("wieInverse ");
                } else {
                    text.push_str(modern);
                    text.push(' ');
                }
                continue;
            }
            if let Some(kind) = self.sampler_kind(name) {
                let in_texture_function = calls
                    .last()
                    .is_some_and(|call| is_texture_function(&call.function));
                let _ = if in_texture_function {
                    write!(text, "{kind}({name}, {name}{SAMPLER}) ")
                } else {
                    write!(text, "{name}, {name}{SAMPLER} ")
                };
                continue;
            }
            if let Some(kind) = self.out.booleans.get(name) {
                let _ = match kind.as_str() {
                    "bool" => write!(text, "({name} != 0u) "),
                    kind => {
                        let size = kind.trim_start_matches("bvec");
                        write!(text, "notEqual({name}, uvec{size}(0u)) ")
                    }
                };
                continue;
            }
            match name {
                "gl_FragColor" => {
                    let output = self.fragment_output(0);
                    text.push_str(&output);
                }
                "gl_FragData" => {
                    let number = match tokens.get(index.saturating_add(1)) {
                        Some(Tok::Integer(number)) => u32::try_from(number.value).unwrap_or(0),
                        _ => 0,
                    };
                    let output = self.fragment_output(number.min(7));
                    text.push_str(&output);
                    index = index.saturating_add(3);
                }
                "gl_ClipDistance" => {
                    if let Some(Tok::Integer(number)) = tokens.get(index.saturating_add(1)) {
                        let count = u32::try_from(number.value).unwrap_or(0).saturating_add(1);
                        self.out.clip_distances = self.out.clip_distances.max(count.min(8));
                    }
                    text.push_str(name);
                }
                "gl_VertexID" => text.push_str("int(gl_VertexIndex)"),
                "gl_InstanceID" => text.push_str("int(gl_InstanceIndex)"),
                "gl_PrimitiveID" => text.push_str("int(gl_PrimitiveID)"),
                // OpenGL counts it from the top of the point, and rows of a
                // target from the bottom.
                "gl_PointCoord" => {
                    text.push_str("vec2(gl_PointCoord.x, 1.0 - gl_PointCoord.y)");
                }
                name => text.push_str(&safe(name)),
            }
            text.push(' ');
        }
        text
    }

    /// Put the parts together, with a `main` of our own at the end.
    fn finish(mut self) -> Rewritten {
        let mut text = String::from("#version 450 core\n");
        if self.inverts {
            text.push_str(INVERSE);
        }
        text.push_str(&self.types);
        if self.stage == ShaderStage::Vertex {
            // The rows of every texture and target here start at the bottom, as
            // OpenGL has them, while Metal's clip space has y upwards from the
            // last row: hence the sign. Depths go from [-w, w] to [0, w].
            self.epilogue.push_str(
                "gl_Position = vec4(gl_Position.x, -gl_Position.y, \
                 (gl_Position.z + gl_Position.w) * 0.5, gl_Position.w);\n",
            );
            if self.out.clip_distances > 0 {
                let _ = writeln!(self.members, "uint {CLIP_PLANES};");
                for index in 0..self.out.clip_distances {
                    let _ = writeln!(
                        self.epilogue,
                        "if (({CLIP_PLANES} & {}u) == 0u) {{ gl_ClipDistance[{index}] = 0.0; }}",
                        1_u32 << index
                    );
                }
            }
        }
        if !self.members.is_empty() {
            let _ = writeln!(
                text,
                "layout(std430, set = {UNIFORM_SET}, binding = 0) readonly buffer {UNIFORMS} {{\n{}}};",
                self.members
            );
        }
        text.push_str(&self.interface);
        text.push_str(&self.body);
        let _ = writeln!(
            text,
            "void main() {{\n{}wieMain();\n{}}}",
            self.prologue, self.epilogue
        );
        self.out.text = text;
        self.out
    }
}
