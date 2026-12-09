//! HLSL → shader model 2.0/3.0 code generation (the `d3d9` token stream).
//!
//! # A different format, not a different front end
//!
//! Shader model 2 and 3 use D3D9's tokenised format: a version token, then
//! instructions whose opcode is the low word and whose DWORD length sits in bits
//! 24–27, ending with `0x0000FFFF`. There are no chunks, no `cbuffer` (constants
//! are `c#` registers the application sets, or `def`), no signature chunks (the
//! `dcl` instructions *are* the declaration) and no `ret`.
//!
//! So this backend shares the parser and type model with the SM 4 backend and
//! emits the older encoding:
//!
//! ```text
//!   0xFFFE0300                      vs_3_0
//!   dcl_position v0                 input
//!   dcl_texcoord v1
//!   dcl_2d s0                       sampler kind
//!   def c2, 1.0, 1.0, 1.0, 1.0      a literal
//!   dp4 r0.x, v0, c0                code
//!   mo  oPos.xyzw, r0
//!   0x0000FFFF                      end
//! ```
//!
//! # What it refuses
//!
//! Control flow (`if`, loops) needs D3D9's comparison controls and boolean
//! predicates, LERP/`?:` needs per-component selects SM 2 lacks for vectors,
//! struct locals and struct returns need an output-copy this backend does not do,
//! and matrices are only usable through `mul`. Each of those is a message naming
//! the construct *for this profile*: a shader that needs one compiles with a 4.0+
//! profile, which lowers it.

use super::ast::{BinOp, Declaration, Expr, Object, Scalar, Semantic, Stmt, TranslationUnit, Type, UnOp};
use super::codegen::{Stage, Target, path_of, swizzle_components};
use super::diag::Diagnostic;

/// `D3DSIO_*` opcodes this backend emits.
mod op {
    pub(super) const MOV: u32 = 1;
    pub(super) const ADD: u32 = 2;
    pub(super) const SUB: u32 = 3;
    pub(super) const MAD: u32 = 4;
    pub(super) const MUL: u32 = 5;
    pub(super) const RCP: u32 = 6;
    pub(super) const RSQ: u32 = 7;
    pub(super) const DP3: u32 = 8;
    pub(super) const DP4: u32 = 9;
    pub(super) const MIN: u32 = 10;
    pub(super) const MAX: u32 = 11;
    pub(super) const SLT: u32 = 12;
    pub(super) const SGE: u32 = 13;
    pub(super) const EXP: u32 = 14;
    pub(super) const LOG: u32 = 15;
    pub(super) const FRC: u32 = 19;
    pub(super) const DCL: u32 = 31;
    pub(super) const POW: u32 = 32;
    pub(super) const NRM: u32 = 36;
    pub(super) const SINCOS: u32 = 37;
    pub(super) const TEXKILL: u32 = 50;
    pub(super) const TEXLD: u32 = 51;
    pub(super) const DEF: u32 = 81;
}

/// `D3DSP_REGTYPE_*`: the register file a token names, in bits 28–30.
mod kind {
    pub(super) const TEMP: u32 = 0;
    pub(super) const INPUT: u32 = 1;
    pub(super) const CONST: u32 = 2;
    pub(super) const TEXTURE: u32 = 3;
    pub(super) const RASTOUT: u32 = 4;
    pub(super) const ATTR_OUT: u32 = 5;
    pub(super) const COLOR_OUT: u32 = 8;
    pub(super) const SAMPLER: u32 = 10;
}

/// The end-of-program token.
const END_TOKEN: u32 = 0x0000_FFFF;
/// Where an operand's write mask or read swizzle starts.
const COMPONENT_SHIFT: u32 = 16;
/// The instruction length field.
const LENGTH_SHIFT: u32 = 24;

/// A register an operand names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reg {
    Temp(u32),
    Input(u32),
    Constant(u32),
    Texture(u32),
    Sampler(u32),
    /// `oPos`: the vertex position output / pixel colour 0.
    Position(u32),
    /// `oD#` on a vertex shader, `oC#` on a pixel shader.
    Output(u32),
}

/// A read operand.
#[derive(Clone, Copy, Debug)]
struct Src {
    reg: Reg,
    swizzle: [u8; 4],
    lanes: u8,
}

/// A declared name.
#[derive(Clone, Debug)]
enum Var {
    Vector {
        temp: u32,
        lanes: u8,
    },
    Constant {
        register: u32,
        component: u8,
        lanes: u8,
    },
    ConstantMatrix {
        register: u32,
        rows: u8,
        columns: u8,
    },
    Input {
        register: u32,
        lanes: u8,
    },
    Resource {
        sampler: Option<u32>,
        /// The texture register a sampler/HW-sampled read uses.
        texture: Option<u32>,
    },
}

/// The generator for one SM 2/3 entry point.
struct Gen<'a> {
    unit: &'a TranslationUnit,
    function: &'a super::ast::Function,
    pixel: bool,
    /// `dcl`, `def` and `dcl_2d` words, emitted before the body.
    declarations: Vec<u32>,
    body: Vec<u32>,
    next_temp: u32,
    next_input: u32,
    next_literal: u32,
    literal_base: u32,
    literals: Vec<([u32; 4], u32)>,
    globals: Vec<(String, Var)>,
    scopes: Vec<Vec<(String, Var)>>,
}

/// Compile `entry` of `unit` for an SM 2/3 `target`.
///
/// # Errors
///
/// The entry point is missing, a parameter has no semantic, the shader returns a
/// struct, or it uses a construct in the list of refusals.
pub(super) fn compile(
    unit: &TranslationUnit,
    entry: &str,
    target: Target,
    _flags: u32,
) -> Result<Vec<u8>, Diagnostic> {
    let function = unit.function(entry).ok_or_else(|| {
        Diagnostic::new(
            "<source>",
            0,
            0,
            format!("the entry point `{entry}` is not defined"),
        )
    })?;
    let pixel = target.stage == Stage::Pixel;
    let mut compiler = Gen {
        unit,
        function,
        pixel,
        declarations: Vec::new(),
        body: Vec::new(),
        next_temp: 0,
        next_input: 0,
        next_literal: 0,
        literal_base: 0,
        literals: Vec::new(),
        globals: Vec::new(),
        scopes: vec![Vec::new()],
    };
    compiler.allocate_constants();
    compiler.allocate_samplers();
    compiler.allocate_parameters()?;
    compiler.allocate_output()?;
    let body = function.body.clone();
    compiler.statements(&body)?;
    compiler.body.push(END_TOKEN);
    let stage_mask = if pixel { 0xFFFF_0000 } else { 0xFFFE_0000 };
    let version = stage_mask | (u32::from(target.major) << 8) | u32::from(target.minor);
    let mut words = Vec::with_capacity(1 + compiler.declarations.len() + compiler.body.len());
    words.push(version);
    words.extend_from_slice(&compiler.declarations);
    words.extend_from_slice(&compiler.body);
    let mut out = Vec::with_capacity(words.len() * 4);
    for word in words {
        out.extend_from_slice(&word.to_le_bytes());
    }
    Ok(out)
}

impl Gen<'_> {
    fn temp(&mut self) -> u32 {
        let temp = self.next_temp;
        self.next_temp = self.next_temp.saturating_add(1);
        temp
    }

    fn error(&self, message: impl Into<String>) -> Diagnostic {
        Diagnostic::new("<source>", 0, 0, message)
    }

    // ── declarations ────────────────────────────────────────────────────────

    /// Lay the `cbuffer`s and uniform globals out as `c#` registers, and reserve
    /// the literal pool above them.
    fn allocate_constants(&mut self) {
        let mut next = 0u32;
        for buffer in &self.unit.cbuffers {
            let register = buffer.register.map_or(next, |register| register.index);
            let mut component = 0u32;
            for member in &buffer.members {
                self.layout_constant(member, register, &mut component, &buffer.name);
            }
            next = register.saturating_add(1);
        }
        let mut component = 0u32;
        for declaration in &self.unit.globals {
            if matches!(declaration.ty, Type::Object(_)) {
                continue;
            }
            self.layout_constant(declaration, next, &mut component, "");
        }
        self.literal_base = next.saturating_add(1);
        self.next_literal = self.literal_base;
    }

    /// Lay one declaration out from `component` onward at `register`.
    fn layout_constant(
        &mut self,
        declaration: &Declaration,
        register: u32,
        component: &mut u32,
        path: &str,
    ) {
        if let Type::Struct(name) = &declaration.ty
            && let Some(structure) = self.unit.structure(name)
        {
            let structure = structure.clone();
            let inner = format!("{path}{}.", declaration.name);
            for field in &structure.fields {
                self.layout_constant(field, register, component, &inner);
            }
            return;
        }
        let lanes = u32::from(declaration.ty.lanes());
        let registers = declaration.ty.registers();
        if registers > 1 || component.saturating_add(lanes) > 4 {
            *component = 0;
        }
        let name = format!("{path}{}", declaration.name);
        let var = if registers > 1 {
            Var::ConstantMatrix {
                register,
                rows: declaration.ty.lanes(),
                columns: u8::try_from(registers).unwrap_or(1),
            }
        } else {
            Var::Constant {
                register,
                component: u8::try_from(*component).unwrap_or(0),
                lanes: declaration.ty.lanes(),
            }
        };
        self.globals.push((name, var));
        *component = if registers > 1 {
            registers
        } else {
            component.saturating_add(lanes)
        };
    }

    /// Declare a sampler (and its texture) for every resource global.
    fn allocate_samplers(&mut self) {
        let mut next_sampler = 0u32;
        let mut next_texture = 0u32;
        for declaration in &self.unit.globals {
            if let Type::Object(object) = &declaration.ty {
                let sampler = object_sampler(object);
                let texture = object_texture(object);
                let sampler_register = sampler.then(|| {
                    let index = next_sampler;
                    next_sampler = next_sampler.saturating_add(1);
                    index
                });
                let texture_register = texture.then(|| {
                    let index = next_texture;
                    next_texture = next_texture.saturating_add(1);
                    index
                });
                if let Some(sampler) = sampler_register {
                    // `dcl_2d s#`: D3DSP_TEXTURETYPE 2D is 2, in bits 27–30.
                    let token = op::DCL | (2 << LENGTH_SHIFT) | (2 << 27);
                    self.declarations.push(token);
                    self.declarations
                        .push(destination_token(Reg::Sampler(sampler), 0));
                }
                self.globals.push((
                    declaration.name.clone(),
                    Var::Resource {
                        sampler: sampler_register,
                        texture: texture_register,
                    },
                ));
            }
        }
    }

    /// Declare one input register per entry parameter field.
    fn allocate_parameters(&mut self) -> Result<(), Diagnostic> {
        let mut fields: Vec<(String, Type, Option<Semantic>)> = Vec::new();
        for parameter in &self.function.params {
            match &parameter.ty {
                Type::Struct(name) => {
                    let structure = self
                        .unit
                        .structure(name)
                        .ok_or_else(|| self.error(format!("unknown struct `{name}`")))?
                        .clone();
                    for field in &structure.fields {
                        fields.push((
                            format!("{}.{}", parameter.name, field.name),
                            field.ty.clone(),
                            field.semantic.clone(),
                        ));
                    }
                }
                ty => fields.push((
                    parameter.name.clone(),
                    ty.clone(),
                    parameter.semantic.clone(),
                )),
            }
        }
        for (path, ty, semantic) in fields {
            let Some(semantic) = semantic else {
                return Err(self.error(format!("the parameter `{path}` has no semantic")));
            };
            let register = self.next_input;
            self.next_input = self.next_input.saturating_add(1);
            let lanes = ty.lanes();
            let usage = dcl_usage(&semantic);
            let token = op::DCL | (2 << LENGTH_SHIFT) | u32::from(usage) | (semantic.index << 16);
            self.declarations.push(token);
            self.declarations
                .push(destination_token(Reg::Input(register), mask_bits(lanes)));
            self.globals.push((
                path,
                Var::Input {
                    register,
                    lanes,
                },
            ));
        }
        Ok(())
    }

    /// Declare the single output a returned vector fills.
    fn allocate_output(&mut self) -> Result<(), Diagnostic> {
        match &self.function.ret {
            Type::Void => Ok(()),
            Type::Struct(_) => Err(self.error(
                "a struct return is not lowered for shader model 2/3 profiles; \
                 compile with a 4.0+ profile",
            )),
            ty => {
                let Some(semantic) = self.function.ret_semantic.clone() else {
                    return Err(self.error("the returned value has no semantic"));
                };
                let usage = dcl_usage(&semantic);
                let token =
                    op::DCL | (2 << LENGTH_SHIFT) | u32::from(usage) | (semantic.index << 16);
                self.declarations.push(token);
                let destination =
                    destination_token(self.output_register(0), mask_bits(ty.lanes()));
                self.declarations.push(destination);
                Ok(())
            }
        }
    }

    /// The register output `index` writes to.
    fn output_register(&mut self, index: u32) -> Reg {
        if self.pixel {
            if index == 0 {
                Reg::Position(0)
            } else {
                Reg::Output(index)
            }
        } else if index == 0 {
            Reg::Position(0)
        } else {
            Reg::Output(index - 1)
        }
    }

    /// Append an instruction, computing its DWORD length.
    fn instruction(&mut self, opcode: u32, operands: &[u32]) {
        let length = 1u32.saturating_add(u32::try_from(operands.len()).unwrap_or(0));
        self.body.push(opcode | ((length & 0xF) << LENGTH_SHIFT));
        self.body.extend_from_slice(operands);
    }

    // ── statements ──────────────────────────────────────────────────────────

    fn statements(&mut self, body: &[Stmt]) -> Result<(), Diagnostic> {
        for statement in body {
            self.statement(statement)?;
        }
        Ok(())
    }

    fn statement(&mut self, statement: &Stmt) -> Result<(), Diagnostic> {
        match statement {
            Stmt::Decl { ty, name, init, .. } => {
                if matches!(ty, Type::Struct(_)) {
                    return Err(self.error(
                        "struct locals are not lowered for shader model 2/3 profiles",
                    ));
                }
                let lanes = ty.lanes();
                let temp = self.temp();
                if let Some(init) = init {
                    let value = self.eval(init)?;
                    self.write_temp(temp, lanes, value);
                }
                if let Some(scope) = self.scopes.last_mut() {
                    scope.push((name.clone(), Var::Vector { temp, lanes }));
                }
            }
            Stmt::Assign { target, op, value } => {
                let Some(path) = path_of(target) else {
                    return Err(self.error("this expression cannot be assigned to"));
                };
                let Some(Var::Vector { temp, lanes }) = self.lookup(&path) else {
                    return Err(self.error(format!("`{path}` is not a local variable")));
                };
                let value = match op {
                    None => self.eval(value)?,
                    Some(op) => {
                        let current = Src {
                            reg: Reg::Temp(temp),
                            swizzle: [0, 1, 2, 3],
                            lanes,
                        };
                        let right = self.eval(value)?;
                        self.apply_binary(*op, current, right)?
                    }
                };
                self.write_temp(temp, lanes, value);
            }
            Stmt::Expr(expression) => {
                self.eval(expression)?;
            }
            Stmt::Return(value) => {
                let Some(value) = value else {
                    return Ok(());
                };
                let value = self.eval(value)?;
                let register = self.output_register(0);
                let lanes = value.lanes;
                self.instruction(
                    op::MOV,
                    &[
                        destination_token(register, mask_bits(lanes)),
                        source_token(value),
                    ],
                );
            }
            Stmt::Discard => {
                if !self.pixel {
                    return Err(self.error("`discard` is only valid in a pixel shader"));
                }
                let scratch = self.temp();
                self.instruction(op::TEXKILL, &[destination_token(Reg::Temp(scratch), 0xF)]);
            }
            Stmt::If { .. } | Stmt::For { .. } | Stmt::While { .. } | Stmt::DoWhile { .. } => {
                return Err(self.error(
                    "control flow is not lowered for shader model 2/3 profiles; \
                     compile with a 4.0+ profile",
                ));
            }
            Stmt::Break | Stmt::Continue => {
                return Err(self.error(
                    "`break`/`continue` need a loop, which shader model 2/3 profiles \
                     do not lower here",
                ));
            }
            Stmt::Block(body) => {
                self.scopes.push(Vec::new());
                self.statements(body)?;
                self.scopes.pop();
            }
        }
        Ok(())
    }

    fn write_temp(&mut self, temp: u32, lanes: u8, value: Src) {
        self.instruction(
            op::MOV,
            &[
                destination_token(Reg::Temp(temp), mask_bits(lanes)),
                source_token(widen(value, lanes)),
            ],
        );
    }

    fn lookup(&self, path: &str) -> Option<Var> {
        for scope in self.scopes.iter().rev() {
            if let Some((_, var)) = scope.iter().rev().find(|(name, _)| name == path) {
                return Some(var.clone());
            }
        }
        self.globals
            .iter()
            .find(|(name, _)| name == path)
            .map(|(_, var)| var.clone())
    }

    // ── expressions ─────────────────────────────────────────────────────────

    fn eval(&mut self, expression: &Expr) -> Result<Src, Diagnostic> {
        match expression {
            Expr::Int(value) => Ok(self.literal([*value as u32; 4])),
            Expr::Float(value) => {
                let bits = (*value as f32).to_bits();
                Ok(self.literal([bits; 4]))
            }
            Expr::Bool(value) => {
                let bits = if *value { 1.0f32 } else { 0.0 };
                Ok(self.literal([bits.to_bits(); 4]))
            }
            Expr::Ident(name) => {
                let Some(var) = self.lookup(name) else {
                    return Err(self.error(format!("`{name}` is not declared")));
                };
                self.read(&var, name)
            }
            Expr::Field(base, field) => {
                if let Some(path) = path_of(expression)
                    && let Some(var) = self.lookup(&path)
                {
                    return self.read(&var, &path);
                }
                let value = self.eval(base)?;
                let components = swizzle_components(field)?;
                let mut swizzle = [0u8; 4];
                for (lane, component) in components.iter().enumerate() {
                    *swizzle
                        .get_mut(lane)
                        .unwrap_or(&mut 0) = value.swizzle[usize::from(*component).min(3)];
                }
                Ok(Src {
                    swizzle,
                    lanes: u8::try_from(components.len()).unwrap_or(1),
                    ..value
                })
            }
            Expr::Call(name, arguments) => self.call(name, arguments),
            Expr::Method(..) => Err(self.error(
                "texture methods are not lowered for shader model 2/3 profiles",
            )),
            Expr::Cast(ty, value) => {
                let value = self.eval(value)?;
                let lanes = ty.lanes();
                if lanes == value.lanes {
                    return Ok(Src { lanes, ..value });
                }
                let temp = self.temp();
                self.write_temp(temp, lanes, value);
                Ok(Src {
                    reg: Reg::Temp(temp),
                    swizzle: [0, 1, 2, 3],
                    lanes,
                })
            }
            Expr::Unary(op, value) => {
                let value = self.eval(value)?;
                self.unary(*op, value)
            }
            Expr::Binary(op, left, right) => {
                let left = self.eval(left)?;
                let right = self.eval(right)?;
                self.apply_binary(*op, left, right)
            }
            Expr::Ternary(..) => {
                Err(self.error("`?:` is not lowered for shader model 2/3 profiles"))
            }
            Expr::Increment(target, delta) => {
                let Some(path) = path_of(target) else {
                    return Err(self.error("this expression cannot be assigned to"));
                };
                let Some(Var::Vector { temp, lanes }) = self.lookup(&path) else {
                    return Err(self.error(format!("`{path}` is not a local variable")));
                };
                let current = Src {
                    reg: Reg::Temp(temp),
                    swizzle: [0, 1, 2, 3],
                    lanes,
                };
                let step = self.literal([*delta as u32; 4]);
                let value = self.apply_binary(BinOp::Add, current, step)?;
                self.write_temp(temp, lanes, value);
                Ok(value)
            }
            Expr::Index(..) => {
                Err(self.error("indexing is not lowered for shader model 2/3 profiles"))
            }
        }
    }

    /// A literal: one `def c#` and a register read.
    ///
    /// The pool sits above the uniform registers, and identical bit patterns
    /// share an entry, so a shader that uses `0.0` once pays one `def`.
    fn literal(&mut self, lanes: [u32; 4]) -> Src {
        if let Some((_, register)) = self.literals.iter().find(|(bits, _)| *bits == lanes) {
            return Src {
                reg: Reg::Constant(*register),
                swizzle: [0, 1, 2, 3],
                lanes: 1,
            };
        }
        let register = self.next_literal;
        self.next_literal = self.next_literal.saturating_add(1);
        self.literals.push((lanes, register));
        let token = op::DEF | (5 << LENGTH_SHIFT);
        self.declarations.push(token);
        self.declarations
            .push(destination_token(Reg::Constant(register), 0));
        self.declarations.extend_from_slice(&lanes);
        Src {
            reg: Reg::Constant(register),
            swizzle: [0, 1, 2, 3],
            lanes: 1,
        }
    }

    /// Read a declared name.
    fn read(&mut self, var: &Var, name: &str) -> Result<Src, Diagnostic> {
        match var {
            Var::Vector { temp, lanes } => Ok(Src {
                reg: Reg::Temp(*temp),
                swizzle: [0, 1, 2, 3],
                lanes: *lanes,
            }),
            Var::Constant {
                register,
                component,
                lanes,
            } => {
                let mut swizzle = [0u8; 4];
                for (lane, slot) in swizzle.iter_mut().enumerate() {
                    *slot = component
                        .saturating_add(u8::try_from(lane).unwrap_or(0))
                        .min(3);
                }
                Ok(Src {
                    reg: Reg::Constant(*register),
                    swizzle,
                    lanes: *lanes,
                })
            }
            Var::ConstantMatrix {
                register,
                rows,
                columns,
            } => Err(self.error(format!(
                "the matrix `{name}` (c{register}, {columns} columns of {rows} rows) is only \
                 usable through `mul` on shader model 2/3 profiles"
            ))),
            Var::Input { register, lanes } => Ok(Src {
                reg: Reg::Input(*register),
                swizzle: [0, 1, 2, 3],
                lanes: *lanes,
            }),
            Var::Resource { .. } => {
                Err(self.error(format!("`{name}` is a resource, not a value")))
            }
        }
    }

    fn call(&mut self, name: &str, arguments: &[Expr]) -> Result<Src, Diagnostic> {
        if let Some(ty) = super::parse::builtin_type(name) {
            let lanes = ty.lanes();
            let mut values = Vec::new();
            for argument in arguments {
                values.push(self.eval(argument)?);
            }
            let temp = self.temp();
            if let Some(first) = values.first().copied() {
                self.write_temp(temp, lanes, first);
            }
            return Ok(Src {
                reg: Reg::Temp(temp),
                swizzle: [0, 1, 2, 3],
                lanes,
            });
        }
        let lowered = name.to_ascii_lowercase();
        if matches!(lowered.as_str(), "tex2d" | "tex1d" | "tex3d" | "texcube") {
            let Some(path) = arguments.first().and_then(path_of) else {
                return Err(self.error("the first argument must name a sampler"));
            };
            let Some(Var::Resource {
                sampler: Some(sampler),
                texture,
            }) = self.lookup(&path)
            else {
                return Err(self.error(format!("`{path}` is not a sampler")));
            };
            let coord = self.eval(
                arguments
                    .get(1)
                    .ok_or_else(|| self.error("`tex2D` needs a coordinate"))?,
            )?;
            let temp = self.temp();
            self.instruction(
                op::TEXLD,
                &[
                    destination_token(Reg::Temp(temp), 0xF),
                    source_token(Src {
                        reg: Reg::Texture(texture.unwrap_or(0)),
                        swizzle: [0, 1, 2, 3],
                        lanes: 2,
                    }),
                    source_token(coord),
                    destination_token(Reg::Sampler(sampler), 0),
                ],
            );
            return Ok(Src {
                reg: Reg::Temp(temp),
                swizzle: [0, 1, 2, 3],
                lanes: 4,
            });
        }
        if lowered == "mul" {
            return self.mul_arguments(arguments);
        }
        let mut values = Vec::new();
        for argument in arguments {
            values.push(self.eval(argument)?);
        }
        let value = values
            .first()
            .copied()
            .ok_or_else(|| self.error(format!("`{name}` needs an argument")))?;
        Ok(match lowered.as_str() {
            "rsqrt" => self.simple(op::RSQ, value),
            "sqrt" => {
                let reciprocal = self.simple(op::RSQ, value);
                self.simple(op::RCP, reciprocal)
            }
            "frac" => self.simple(op::FRC, value),
            "normalize" => self.simple(op::NRM, value),
            "min" => self.binary(op::MIN, value, values.get(1).copied())?,
            "max" => self.binary(op::MAX, value, values.get(1).copied())?,
            "saturate" => {
                let zero = self.literal([0.0f32.to_bits(); 4]);
                let one = self.literal([1.0f32.to_bits(); 4]);
                let raised = self.binary(op::MAX, value, Some(zero))?;
                self.binary(op::MIN, raised, Some(one))?
            }
            "dot" => {
                let right = values
                    .get(1)
                    .copied()
                    .ok_or_else(|| self.error("`dot` needs two arguments"))?;
                self.dot(value, right)
            }
            "exp2" => self.simple(op::EXP, value),
            "log2" => self.simple(op::LOG, value),
            "sin" | "cos" => {
                let temp = self.temp();
                self.instruction(
                    op::SINCOS,
                    &[
                        destination_token(Reg::Temp(temp), 0xF),
                        source_token(value),
                    ],
                );
                Src {
                    reg: Reg::Temp(temp),
                    // `sincos` writes cos to `.x` and sin to `.y`.
                    swizzle: if lowered == "sin" {
                        [1, 1, 1, 1]
                    } else {
                        [0, 0, 0, 0]
                    },
                    lanes: 1,
                }
            }
            "pow" => {
                let right = values
                    .get(1)
                    .copied()
                    .ok_or_else(|| self.error("`pow` needs two arguments"))?;
                let temp = self.temp();
                self.instruction(
                    op::POW,
                    &[
                        destination_token(Reg::Temp(temp), mask_bits(value.lanes)),
                        source_token(value),
                        source_token(right),
                    ],
                );
                Src {
                    reg: Reg::Temp(temp),
                    swizzle: [0, 1, 2, 3],
                    lanes: value.lanes,
                }
            }
            other => {
                return Err(self.error(format!(
                    "`{other}` is not lowered for shader model 2/3 profiles"
                )));
            }
        })
    }

    /// `mul(a, b)`: a matrix operand becomes reads of its constant registers,
    /// which is the only way a matrix is usable on this profile.
    fn mul_arguments(&mut self, arguments: &[Expr]) -> Result<Src, Diagnostic> {
        let (Some(left), Some(right)) = (arguments.first(), arguments.get(1)) else {
            return Err(self.error("`mul` needs two arguments"));
        };
        if let Some((register, rows, columns)) = self.matrix_of(left) {
            let vector = self.eval(right)?;
            return self.matrix_times_vector(register, rows, columns, vector);
        }
        if let Some((register, rows, columns)) = self.matrix_of(right) {
            let vector = self.eval(left)?;
            return self.vector_times_matrix(vector, register, rows, columns);
        }
        let left = self.eval(left)?;
        let right = self.eval(right)?;
        self.multiply(left, right)
    }

    /// The constant registers a matrix-typed expression occupies.
    fn matrix_of(&self, expression: &Expr) -> Option<(u32, u8, u8)> {
        let path = super::codegen::path_of(expression)?;
        match self.lookup(&path)? {
            Var::ConstantMatrix {
                register,
                rows,
                columns,
            } => Some((register, rows, columns)),
            _ => None,
        }
    }

    /// `M · v`: one `dp4` per row, written to that row's lane.
    fn matrix_times_vector(
        &mut self,
        register: u32,
        rows: u8,
        columns: u8,
        vector: Src,
    ) -> Result<Src, Diagnostic> {
        if vector.lanes != columns {
            return Err(self.error(
                "`mul` needs a vector as wide as the matrix has columns",
            ));
        }
        let temp = self.temp();
        for row in 0..rows {
            let at = register.saturating_add(u32::from(row));
            let bit = 1u32 << u32::from(row).min(3);
            self.instruction(
                op::DP4,
                &[
                    destination_token(Reg::Temp(temp), bit),
                    source_token(Src {
                        reg: Reg::Constant(at),
                        swizzle: [0, 1, 2, 3],
                        lanes: 4,
                    }),
                    source_token(widen(vector, 4)),
                ],
            );
        }
        Ok(Src {
            reg: Reg::Temp(temp),
            swizzle: [0, 1, 2, 3],
            lanes: rows,
        })
    }

    /// `v · M`: each row scaled by the matching lane of `v` and summed.
    fn vector_times_matrix(
        &mut self,
        vector: Src,
        register: u32,
        rows: u8,
        columns: u8,
    ) -> Result<Src, Diagnostic> {
        if vector.lanes != columns {
            return Err(self.error(
                "`mul` needs a vector as wide as the matrix has columns",
            ));
        }
        let temp = self.temp();
        self.instruction(
            op::MOV,
            &[
                destination_token(Reg::Temp(temp), mask_bits(rows)),
                source_token(Src {
                    reg: Reg::Constant(register),
                    swizzle: [0, 1, 2, 3],
                    lanes: rows,
                }),
            ],
        );
        for lane in 1..columns {
            let weight = Src {
                reg: vector.reg,
                swizzle: [vector.swizzle[usize::from(lane).min(3)]; 4],
                lanes: rows,
            };
            let at = register.saturating_add(u32::from(lane));
            self.instruction(
                op::MAD,
                &[
                    destination_token(Reg::Temp(temp), mask_bits(rows)),
                    source_token(Src {
                        reg: Reg::Constant(at),
                        swizzle: [0, 1, 2, 3],
                        lanes: rows,
                    }),
                    source_token(weight),
                    source_token(Src {
                        reg: Reg::Temp(temp),
                        swizzle: [0, 1, 2, 3],
                        lanes: rows,
                    }),
                ],
            );
        }
        Ok(Src {
            reg: Reg::Temp(temp),
            swizzle: [0, 1, 2, 3],
            lanes: rows,
        })
    }

    /// `mul`, including the matrix forms, which is the only way a matrix is
    /// usable on this profile.
    fn multiply(&mut self, left: Src, right: Src) -> Result<Src, Diagnostic> {
        let lanes = left.lanes.max(right.lanes);
        let temp = self.temp();
        self.instruction(
            op::MUL,
            &[
                destination_token(Reg::Temp(temp), mask_bits(lanes)),
                source_token(widen(left, lanes)),
                source_token(widen(right, lanes)),
            ],
        );
        Ok(Src {
            reg: Reg::Temp(temp),
            swizzle: [0, 1, 2, 3],
            lanes,
        })
    }

    fn simple(&mut self, opcode: u32, value: Src) -> Src {
        let temp = self.temp();
        self.instruction(
            opcode,
            &[
                destination_token(Reg::Temp(temp), mask_bits(value.lanes)),
                source_token(value),
            ],
        );
        Src {
            reg: Reg::Temp(temp),
            swizzle: [0, 1, 2, 3],
            lanes: value.lanes,
        }
    }

    fn binary(&mut self, opcode: u32, left: Src, right: Option<Src>) -> Result<Src, Diagnostic> {
        let right = right.ok_or_else(|| self.error("this operation needs two arguments"))?;
        let lanes = left.lanes.max(right.lanes);
        let temp = self.temp();
        self.instruction(
            opcode,
            &[
                destination_token(Reg::Temp(temp), mask_bits(lanes)),
                source_token(widen(left, lanes)),
                source_token(widen(right, lanes)),
            ],
        );
        Ok(Src {
            reg: Reg::Temp(temp),
            swizzle: [0, 1, 2, 3],
            lanes,
        })
    }

    fn dot(&mut self, left: Src, right: Src) -> Src {
        let lanes = left.lanes.min(right.lanes).max(1);
        let opcode = match lanes {
            1 | 2 => op::MUL,
            3 => op::DP3,
            _ => op::DP4,
        };
        let temp = self.temp();
        self.instruction(
            opcode,
            &[
                destination_token(Reg::Temp(temp), mask_bits(lanes)),
                source_token(left),
                source_token(right),
            ],
        );
        Src {
            reg: Reg::Temp(temp),
            swizzle: [0, 0, 0, 0],
            lanes: 1,
        }
    }

    fn unary(&mut self, op: UnOp, value: Src) -> Result<Src, Diagnostic> {
        Ok(match op {
            UnOp::Plus => value,
            UnOp::Negate => {
                let minus_one = self.literal([(-1.0f32).to_bits(); 4]);
                self.binary(op::MUL, value, Some(minus_one))?
            }
            UnOp::Not | UnOp::BitNot => {
                return Err(self.error(
                    "bitwise negation is not lowered for shader model 2/3 profiles",
                ));
            }
        })
    }

    fn apply_binary(&mut self, op: BinOp, left: Src, right: Src) -> Result<Src, Diagnostic> {
        Ok(match op {
            BinOp::Add => self.binary(op::ADD, left, Some(right))?,
            BinOp::Sub => self.binary(op::SUB, left, Some(right))?,
            BinOp::Mul => self.binary(op::MUL, left, Some(right))?,
            BinOp::Div => {
                // SM 2 has no `div`: reciprocal then multiply.
                let reciprocal = self.simple(op::RCP, right);
                self.binary(op::MUL, left, Some(reciprocal))?
            }
            BinOp::Less => self.binary(op::SLT, left, Some(right))?,
            BinOp::GreaterEqual => self.binary(op::SGE, left, Some(right))?,
            BinOp::Greater => self.binary(op::SLT, right, Some(left))?,
            BinOp::LessEqual => self.binary(op::SGE, right, Some(left))?,
            other => {
                return Err(self.error(format!(
                    "`{other:?}` is not lowered for shader model 2/3 profiles"
                )));
            }
        })
    }
}

/// A destination token: register, write mask.
fn destination_token(register: Reg, mask: u32) -> u32 {
    let (kind, index) = register_parts(register);
    (index & 0x7FF) | ((mask & 0xF) << COMPONENT_SHIFT) | (kind << 28)
}

/// A source token: register, read swizzle.
fn source_token(value: Src) -> u32 {
    let (kind, index) = register_parts(value.reg);
    let mut swizzle = 0u32;
    for (lane, component) in value.swizzle.iter().enumerate() {
        swizzle |= u32::from(*component & 3) << (lane * 2);
    }
    (index & 0x7FF) | (swizzle << COMPONENT_SHIFT) | (kind << 28)
}

/// The `(register kind, index)` pair a token carries.
fn register_parts(register: Reg) -> (u32, u32) {
    match register {
        Reg::Temp(index) => (kind::TEMP, index),
        Reg::Input(index) => (kind::INPUT, index),
        Reg::Constant(index) => (kind::CONST, index),
        Reg::Texture(index) => (kind::TEXTURE, index),
        Reg::Sampler(index) => (kind::SAMPLER, index),
        Reg::Position(index) => (kind::RASTOUT, index),
        Reg::Output(index) => {
            if index < 8 {
                (kind::ATTR_OUT, index)
            } else {
                (kind::COLOR_OUT, index - 8)
            }
        }
    }
}

/// Broadcast a one-lane read up to `lanes`.
fn widen(value: Src, lanes: u8) -> Src {
    if value.lanes >= lanes || value.lanes != 1 {
        return Src { lanes: lanes.min(4), ..value };
    }
    Src {
        swizzle: [value.swizzle[0]; 4],
        lanes,
        ..value
    }
}

/// The write-mask bits for `lanes` components.
fn mask_bits(lanes: u8) -> u32 {
    match lanes {
        0 => 0,
        1 => 1,
        2 => 3,
        3 => 7,
        _ => 0xF,
    }
}

/// Whether a resource object is sampled through a sampler register.
fn object_sampler(object: &Object) -> bool {
    match object {
        Object::Sampler { .. } => true,
        Object::Texture { .. } => true,
        Object::Buffer { .. } => false,
    }
}

/// The texture register a resource object needs, if any.
fn object_texture(object: &Object) -> bool {
    match object {
        Object::Sampler { legacy } => legacy.implies_texture(),
        Object::Texture { .. } => true,
        Object::Buffer { .. } => false,
    }
}

/// The `dcl` usage code a semantic names.
fn dcl_usage(semantic: &Semantic) -> u8 {
    match semantic.name.as_str() {
        "POSITION" | "SV_POSITION" => 0,
        "BLENDWEIGHT" => 1,
        "BLENDINDICES" => 2,
        "NORMAL" => 3,
        "PSIZE" => 4,
        "TEXCOORD" | "SV_TARGET" => 5,
        "TANGENT" => 6,
        "BINORMAL" => 7,
        "TESSFACTOR" => 8,
        "POSITIONT" => 9,
        "COLOR" => 10,
        "FOG" => 11,
        "DEPTH" | "SV_DEPTH" => 12,
        "SAMPLE" => 13,
        _ => 5,
    }
}

/// A scalar's HLSL spelling, for a diagnostic.
#[allow(dead_code)]
fn scalar_name(scalar: Scalar) -> &'static str {
    match scalar {
        Scalar::Float => "float",
        Scalar::Int => "int",
        Scalar::Uint => "uint",
        Scalar::Bool => "bool",
    }
}
