//! Expression evaluation: values, operators, intrinsics and helper inlining.
//!
//! Every expression yields a [`Value`] that already lives in temps, so a later
//! statement can clobber nothing. Operators pick the interpretation from their
//! operands (`float` arithmetic for float lanes, `iadd`/`imul` for integer ones)
//! — the same rule HLSL applies, decided per instruction rather than by a type
//! checker over the whole tree.
//!
//! # Inlining, not calls
//!
//! A shader may define helper functions, and a DXBC program has one entry point
//! and no call instruction this front end decodes. A call is therefore inlined:
//! arguments are evaluated into the parameter's temps, the body is emitted inside
//! a wrapper loop so its `return` stops only the helper, and the result is read
//! back. Recursion is refused by name, because inlining it would not terminate.

use super::ast::{BinOp, Expr, Function, Scalar, Type, UnOp};
use super::codegen::{
    Gen, ReturnTarget, Src, TexShape, Value, Var, mask_of, path_of, swizzle_components,
};
use super::diag::Diagnostic;
use super::parse;
use super::sm4::{BROADCAST, IDENTITY, Operand, Reg, TEST_NONZERO, opcode};

/// The opcode a legacy texture intrinsic samples with, if `name` is one.
fn legacy_sample_opcode(name: &str) -> Option<u32> {
    Some(match name {
        "tex1d" | "tex2d" | "tex3d" | "texcube" | "tex2dproj" | "tex3dproj" | "tex1dproj"
        | "texcubeproj" => opcode::SAMPLE,
        "tex2dlod" | "tex1dlod" | "tex3dlod" | "texcubelod" => opcode::SAMPLE_L,
        "tex2dbias" | "tex1dbias" | "tex3dbias" | "texcubebias" => opcode::SAMPLE_B,
        _ => return None,
    })
}

impl Gen<'_> {
    // ── entry ───────────────────────────────────────────────────────────────

    /// Evaluate one expression.
    pub(super) fn eval(&mut self, expression: &Expr) -> Result<Value, Diagnostic> {
        match expression {
            Expr::Int(value) => {
                let value = self.imm_bits([*value as u32; 4], Scalar::Int);
                Ok(Value::Vector(value.narrowed(1)))
            }
            Expr::Float(value) => {
                let bits = (*value as f32).to_bits();
                Ok(Value::Vector(
                    self.imm_bits([bits; 4], Scalar::Float).narrowed(1),
                ))
            }
            Expr::Bool(value) => {
                let bits = if *value { u32::MAX } else { 0 };
                let value = self.imm_bits([bits; 4], Scalar::Int);
                Ok(Value::Vector(value.narrowed(1)))
            }
            Expr::Ident(name) => {
                if let Some(var) = self.lookup(name) {
                    return self.read_var(&var, name);
                }
                // A bare sampler name is the argument form `tex2D(s, uv)` uses;
                // anywhere else it is a name the shader never declared.
                Err(self.error(format!("`{name}` is not declared")))
            }
            Expr::Field(base, field) => {
                if let Some(path) = path_of(expression)
                    && let Some(var) = self.lookup(&path)
                {
                    return self.read_var(&var, &path);
                }
                let value = self.eval(base)?;
                self.swizzle(value, field)
            }
            Expr::Index(base, index) => {
                if let Some(path) = path_of(base)
                    && let Some(var) = self.lookup(&path)
                {
                    return self.read_index(&var, index);
                }
                let value = self.eval(base)?;
                let index = self.constant_index(index)?;
                self.element(value, index)
            }
            Expr::Call(name, arguments) => self.call(name, arguments),
            Expr::Method(base, method, arguments) => self.method(base, method, arguments),
            Expr::Cast(ty, value) => {
                let value = self.eval(value)?;
                self.cast(ty, value)
            }
            Expr::Unary(op, value) => {
                let value = self.src_expr(value)?;
                Ok(Value::Vector(self.apply_unary(*op, value)?))
            }
            Expr::Binary(op, left, right) => {
                let left = self.src_expr(left)?;
                let right = self.src_expr(right)?;
                Ok(Value::Vector(self.apply_binary(*op, left, right)?))
            }
            Expr::Ternary(cond, then_value, else_value) => {
                let condition = self.condition(cond)?;
                let yes = self.src_expr(then_value)?;
                let no = self.src_expr(else_value)?;
                Ok(Value::Vector(self.movc(condition, yes, no)))
            }
            Expr::Increment(target, delta) => {
                let place = self.place(target)?;
                let current = self.read_place(place)?;
                let step = self
                    .imm_bits([*delta as u32; 4], Scalar::Int)
                    .narrowed(1);
                let value = self.apply_binary(BinOp::Add, current, step)?;
                self.write_place(place, value);
                Ok(Value::Vector(value))
            }
        }
    }

    /// Evaluate an expression that must be a scalar or vector.
    pub(super) fn src_expr(&mut self, expression: &Expr) -> Result<Src, Diagnostic> {
        let value = self.eval(expression)?;
        value
            .vector()
            .ok_or_else(|| self.error("expected a scalar or vector expression"))
    }

    /// The value of a compile-time index.
    fn constant_index(&mut self, expression: &Expr) -> Result<u8, Diagnostic> {
        match expression {
            Expr::Int(value) if (0..4).contains(value) => Ok(*value as u8),
            _ => Err(self.error("an index must be an integer constant between 0 and 3")),
        }
    }

    // ── reads ───────────────────────────────────────────────────────────────

    /// Read a declared name as a value.
    fn read_var(&mut self, var: &Var, name: &str) -> Result<Value, Diagnostic> {
        match var {
            Var::Vector { temp, lanes, ty } => Ok(Value::Vector(self.copy(Src {
                reg: Reg::Temp(*temp),
                swizzle: IDENTITY,
                lanes: *lanes,
                ty: *ty,
            }))),
            Var::Matrix { columns, rows, ty } => {
                let mut sources = Vec::with_capacity(columns.len());
                for column in columns {
                    sources.push(self.copy(Src {
                        reg: Reg::Temp(*column),
                        swizzle: IDENTITY,
                        lanes: *rows,
                        ty: *ty,
                    }));
                }
                Ok(Value::Matrix {
                    columns: sources,
                    rows: *rows,
                    ty: *ty,
                })
            }
            Var::ConstantMatrix {
                buffer,
                register,
                rows,
                columns,
                ty,
            } => {
                let mut sources = Vec::new();
                for column in 0..*columns {
                    let dest = self.temp();
                    self.emit(
                        opcode::MOV,
                        0,
                        &[
                            Operand::write(Reg::Temp(dest), mask_of(*rows)),
                            Operand::read(Reg::Constant {
                                buffer: *buffer,
                                register: register.saturating_add(u32::from(column)),
                            }),
                        ],
                    );
                    sources.push(Src {
                        reg: Reg::Temp(dest),
                        swizzle: IDENTITY,
                        lanes: *rows,
                        ty: *ty,
                    });
                }
                Ok(Value::Matrix {
                    columns: sources,
                    rows: *rows,
                    ty: *ty,
                })
            }
            Var::Structure(fields) => {
                let mut values = Vec::with_capacity(fields.len());
                for (field, var) in fields {
                    values.push((field.clone(), self.read_var(var, field)?));
                }
                Ok(Value::Structure(values))
            }
            Var::Constant {
                buffer,
                register,
                component,
                lanes,
                ty,
            } => {
                let dest = self.temp();
                let mut swizzle = IDENTITY;
                for (lane, slot) in swizzle.iter_mut().enumerate() {
                    *slot = component.saturating_add(u8::try_from(lane).unwrap_or(0)).min(3);
                }
                self.emit(
                    opcode::MOV,
                    0,
                    &[
                        Operand::write(Reg::Temp(dest), mask_of(*lanes)),
                        Operand::read_swizzled(
                            Reg::Constant {
                                buffer: *buffer,
                                register: *register,
                            },
                            swizzle,
                        ),
                    ],
                );
                Ok(Value::Vector(Src {
                    reg: Reg::Temp(dest),
                    swizzle: IDENTITY,
                    lanes: *lanes,
                    ty: *ty,
                }))
            }
            Var::Input { register, lanes, ty } => Ok(Value::Vector(self.copy(Src {
                reg: Reg::Input(*register),
                swizzle: IDENTITY,
                lanes: *lanes,
                ty: *ty,
            }))),
            Var::SystemValue(register) => Ok(Value::Vector(self.copy(Src {
                reg: *register,
                swizzle: IDENTITY,
                lanes: 4,
                ty: Scalar::Uint,
            }))),
            Var::Resource { texture, .. } => {
                if texture.is_some() {
                    Err(self.error(format!("`{name}` is a texture, not a value")))
                } else {
                    Err(self.error(format!(
                        "`{name}` is a buffer; buffer access is not lowered by this compiler"
                    )))
                }
            }
        }
    }

    /// `m[i]` on a matrix, `v[i]` on a vector.
    fn read_index(&mut self, var: &Var, index: &Expr) -> Result<Value, Diagnostic> {
        let position = self.constant_index(index)?;
        match var {
            Var::Matrix { columns, rows, ty } => {
                let Some(column) = columns.get(usize::from(position)) else {
                    return Err(self.error("matrix column out of range"));
                };
                Ok(Value::Vector(self.copy(Src {
                    reg: Reg::Temp(*column),
                    swizzle: IDENTITY,
                    lanes: *rows,
                    ty: *ty,
                })))
            }
            Var::ConstantMatrix {
                buffer,
                register,
                rows,
                ty,
                ..
            } => {
                let dest = self.temp();
                self.emit(
                    opcode::MOV,
                    0,
                    &[
                        Operand::write(Reg::Temp(dest), mask_of(*rows)),
                        Operand::read(Reg::Constant {
                            buffer: *buffer,
                            register: register.saturating_add(u32::from(position)),
                        }),
                    ],
                );
                Ok(Value::Vector(Src {
                    reg: Reg::Temp(dest),
                    swizzle: IDENTITY,
                    lanes: *rows,
                    ty: *ty,
                }))
            }
            Var::Vector { temp, ty, .. } => Ok(Value::Vector(Src {
                reg: Reg::Temp(*temp),
                swizzle: [position; 4],
                lanes: 1,
                ty: *ty,
            })),
            _ => Err(self.error("only a matrix or vector can be indexed")),
        }
    }

    /// `.xyz` / `.x` on a value.
    fn swizzle(&mut self, value: Value, field: &str) -> Result<Value, Diagnostic> {
        let components = swizzle_components(field)?;
        match value {
            Value::Vector(src) => {
                let mut swizzle = BROADCAST;
                for (lane, component) in components.iter().enumerate() {
                    if let Some(slot) = swizzle.get_mut(lane) {
                        *slot = src.swizzle[usize::from(*component).min(3)];
                    }
                }
                Ok(Value::Vector(Src {
                    swizzle,
                    lanes: u8::try_from(components.len()).unwrap_or(1),
                    ..src
                }))
            }
            Value::Matrix { .. } => Err(self.error(
                "matrix swizzles are not lowered; index a column first",
            )),
            Value::Structure(fields) => fields
                .iter()
                .find(|(name, _)| name == field)
                .map(|(_, value)| value.clone())
                .ok_or_else(|| self.error(format!("the struct has no field `{field}`"))),
        }
    }

    /// One lane of a value.
    fn element(&mut self, value: Value, lane: u8) -> Result<Value, Diagnostic> {
        let src = value
            .vector()
            .ok_or_else(|| self.error("only a vector can be indexed"))?;
        Ok(Value::Vector(Src {
            swizzle: [src.swizzle[usize::from(lane.min(3))]; 4],
            lanes: 1,
            ..src
        }))
    }

    // ── operators ───────────────────────────────────────────────────────────

    /// `left <op> right`.
    pub(super) fn apply_binary(
        &mut self,
        op: BinOp,
        left: Src,
        right: Src,
    ) -> Result<Src, Diagnostic> {
        let integral = matches!(left.ty, Scalar::Int | Scalar::Uint)
            && matches!(right.ty, Scalar::Int | Scalar::Uint);
        Ok(match op {
            BinOp::Add => {
                if integral {
                    self.op2(opcode::IADD, left, right, Scalar::Int)
                } else {
                    let left = self.as_float(left);
                    let right = self.as_float(right);
                    self.op2(opcode::ADD, left, right, Scalar::Float)
                }
            }
            BinOp::Sub => {
                // SM 4 has no `sub`; `mad` with a negated multiplicand is one
                // instruction rather than two.
                let minus_one = self.imm([-1.0; 4]);
                let left = self.as_float(left);
                let right = self.as_float(right);
                self.mad(right, minus_one, left, Scalar::Float)
            }
            BinOp::Mul => {
                if integral {
                    self.op2(opcode::IMUL, left, right, Scalar::Int)
                } else {
                    let left = self.as_float(left);
                    let right = self.as_float(right);
                    self.op2(opcode::MUL, left, right, Scalar::Float)
                }
            }
            BinOp::Div => {
                let left = self.as_float(left);
                let right = self.as_float(right);
                self.op2(opcode::DIV, left, right, Scalar::Float)
            }
            BinOp::Modulo => {
                return Err(self.error("`%` is not lowered by this compiler"));
            }
            BinOp::Less => {
                let left = self.as_float(left);
                let right = self.as_float(right);
                self.op2(opcode::LT, left, right, Scalar::Uint)
            }
            BinOp::Greater => {
                let left = self.as_float(left);
                let right = self.as_float(right);
                self.op2(opcode::LT, right, left, Scalar::Uint)
            }
            BinOp::LessEqual => {
                let left = self.as_float(left);
                let right = self.as_float(right);
                self.op2(opcode::GE, right, left, Scalar::Uint)
            }
            BinOp::GreaterEqual => {
                let left = self.as_float(left);
                let right = self.as_float(right);
                self.op2(opcode::GE, left, right, Scalar::Uint)
            }
            BinOp::Equal => {
                let left = self.as_float(left);
                let right = self.as_float(right);
                self.op2(opcode::EQ, left, right, Scalar::Uint)
            }
            BinOp::NotEqual => {
                let left = self.as_float(left);
                let right = self.as_float(right);
                self.op2(opcode::NE, left, right, Scalar::Uint)
            }
            BinOp::And | BinOp::BitAnd => self.op2(opcode::AND, left, right, Scalar::Uint),
            BinOp::Or | BinOp::BitOr => self.op2(opcode::OR, left, right, Scalar::Uint),
            BinOp::BitXor => self.op2(opcode::XOR, left, right, Scalar::Uint),
            BinOp::ShiftLeft => self.op2(opcode::ISHL, left, right, Scalar::Uint),
            BinOp::ShiftRight => self.op2(opcode::USHR, left, right, Scalar::Uint),
        })
    }

    /// `op value`.
    pub(super) fn apply_unary(&mut self, op: UnOp, value: Src) -> Result<Src, Diagnostic> {
        Ok(match op {
            UnOp::Plus => value,
            UnOp::Negate => {
                let minus_one = self.imm([-1.0; 4]);
                if matches!(value.ty, Scalar::Int | Scalar::Uint) {
                    let zero = self.imm_bits([0; 4], Scalar::Int);
                    self.mad(value, minus_one, zero, Scalar::Int)
                } else {
                    let value = self.as_float(value);
                    self.op2(opcode::MUL, value, minus_one, Scalar::Float)
                }
            }
            // `!` on a comparison mask is its complement, which `not` computes.
            UnOp::Not | UnOp::BitNot => self.op1(opcode::NOT, value, Scalar::Uint),
        })
    }

    // ── conversions and constructors ────────────────────────────────────────

    /// `(T)value`.
    pub(super) fn cast(&mut self, ty: &Type, value: Value) -> Result<Value, Diagnostic> {
        match ty {
            Type::Void => Err(self.error("a value cannot be cast to `void`")),
            Type::Object(_) => Err(self.error("a value cannot be cast to a resource type")),
            Type::Struct(name) => match value {
                Value::Structure(fields) => Ok(Value::Structure(fields)),
                // `(Struct)0` builds a zeroed struct, the shape every shader that
                // initialises its output from one literal takes.
                Value::Vector(_) => {
                    let fields = self
                        .unit
                        .structure(name)
                        .map(|declaration| declaration.fields.clone())
                        .ok_or_else(|| self.error(format!("unknown struct `{name}`")))?;
                    let mut values = Vec::with_capacity(fields.len());
                    for field in &fields {
                        values.push((field.name.clone(), self.zero_value(&field.ty)?));
                    }
                    Ok(Value::Structure(values))
                }
                Value::Matrix { .. } => Err(self.error("a matrix cannot become a struct")),
            },
            Type::Scalar(scalar) => {
                let src = value
                    .vector()
                    .ok_or_else(|| self.error("only a scalar or vector can be converted"))?;
                let src = self.as_kind(src, *scalar);
                Ok(Value::Vector(src.narrowed(1)))
            }
            Type::Vector(scalar, lanes) => {
                let src = value
                    .vector()
                    .ok_or_else(|| self.error("only a scalar or vector can be converted"))?;
                let src = self.as_kind(src, *scalar);
                let lanes = *lanes;
                if src.lanes == lanes {
                    return Ok(Value::Vector(src.widened(lanes)));
                }
                let dest = self.temp();
                for lane in 0..lanes {
                    let source_lane = if lane < src.lanes {
                        src.swizzle[usize::from(lane)]
                    } else if lane == 3 && src.lanes == 3 {
                        // Widening a three-lane value into `w` yields 1.0, which
                        // is what HLSL's own cast rules do for a vector.
                        u8::MAX
                    } else {
                        u8::MAX
                    };
                    let read = if source_lane == u8::MAX {
                        let one = self.imm_bits([1.0f32.to_bits(); 4], Scalar::Float);
                        self.emit(
                            opcode::MOV,
                            0,
                            &[
                                Operand::write(Reg::Temp(dest), 1 << lane),
                                one.operand(),
                            ],
                        );
                        continue;
                    } else {
                        [source_lane; 4]
                    };
                    self.emit(
                        opcode::MOV,
                        0,
                        &[
                            Operand::write(Reg::Temp(dest), 1 << lane),
                            Operand::read_swizzled(src.reg, read),
                        ],
                    );
                }
                Ok(Value::Vector(Src {
                    reg: Reg::Temp(dest),
                    swizzle: IDENTITY,
                    lanes,
                    ty: *scalar,
                }))
            }
            Type::Matrix(scalar, rows, columns) => match value {
                Value::Matrix {
                    columns: mut sources, ..
                } => {
                    let zero = self.imm_bits([0; 4], *scalar).narrowed(*rows);
                    sources.resize(usize::from(*columns), zero);
                    for source in &mut sources {
                        source.lanes = *rows;
                        source.ty = *scalar;
                    }
                    Ok(Value::Matrix {
                        columns: sources,
                        rows: *rows,
                        ty: *scalar,
                    })
                }
                Value::Vector(src) => {
                    // A scalar broadcast fills the diagonal; anything else is a
                    // shape this compiler does not guess at.
                    if src.lanes != 1 {
                        return Err(self.error("only a scalar can be cast to a matrix"));
                    }
                    let zero = self.imm_bits([0; 4], *scalar);
                    let mut sources = Vec::new();
                    for _ in 0..*columns {
                        sources.push(zero.narrowed(*rows));
                    }
                    Ok(Value::Matrix {
                        columns: sources,
                        rows: *rows,
                        ty: *scalar,
                    })
                }
                Value::Structure(_) => Err(self.error("a struct cannot become a matrix")),
            },
        }
    }

    /// A zero value of `ty`.
    pub(super) fn zero_value(&mut self, ty: &Type) -> Result<Value, Diagnostic> {
        match ty {
            Type::Struct(name) => {
                let fields = self
                    .unit
                    .structure(name)
                    .map(|declaration| declaration.fields.clone())
                    .ok_or_else(|| self.error(format!("unknown struct `{name}`")))?;
                let mut values = Vec::with_capacity(fields.len());
                for field in &fields {
                    values.push((field.name.clone(), self.zero_value(&field.ty)?));
                }
                Ok(Value::Structure(values))
            }
            Type::Matrix(scalar, rows, columns) => {
                let mut columns_out = Vec::new();
                for _ in 0..*columns {
                    let zero = self.imm_bits([0; 4], *scalar);
                    columns_out.push(zero.narrowed(*rows));
                }
                Ok(Value::Matrix {
                    columns: columns_out,
                    rows: *rows,
                    ty: *scalar,
                })
            }
            ty => {
                let zero = self.imm_bits([0; 4], ty.scalar());
                Ok(Value::Vector(zero.narrowed(ty.lanes())))
            }
        }
    }

    // ── calls ───────────────────────────────────────────────────────────────

    /// A free call: constructor, intrinsic, or inlined helper.
    fn call(&mut self, name: &str, arguments: &[Expr]) -> Result<Value, Diagnostic> {
        if let Some(ty) = parse::builtin_type(name) {
            let mut values = Vec::with_capacity(arguments.len());
            for argument in arguments {
                values.push(self.eval(argument)?);
            }
            return self.construct(&ty, values);
        }
        if let Some(function) = self.unit.function(name) {
            let function = function.clone();
            return self.inline_call(&function, arguments);
        }
        self.intrinsic(name, arguments)
    }

    /// Build a value of `ty` from already-evaluated arguments.
    fn construct(&mut self, ty: &Type, values: Vec<Value>) -> Result<Value, Diagnostic> {
        match ty {
            Type::Scalar(scalar) => {
                let Some(first) = values.first().and_then(Value::vector) else {
                    return Ok(Value::Vector(self.imm_bits([0; 4], *scalar).narrowed(1)));
                };
                let src = self.as_kind(first, *scalar);
                Ok(Value::Vector(src.narrowed(1)))
            }
            Type::Vector(scalar, lanes) => {
                let lanes = *lanes;
                let dest = self.temp();
                // A single scalar argument broadcasts, as `float4(1)` does.
                if values.len() == 1
                    && let Some(only) = values.first().and_then(Value::vector)
                    && only.lanes <= 1
                {
                    let only = self.as_kind(only, *scalar);
                    return Ok(Value::Vector(Src {
                        swizzle: [only.swizzle[0]; 4],
                        lanes,
                        reg: only.reg,
                        ty: *scalar,
                    }));
                }
                // Zero-fill, so a short argument list leaves zeros behind.
                let zero = self.imm_bits([0; 4], *scalar);
                self.emit(
                    opcode::MOV,
                    0,
                    &[
                        Operand::write(Reg::Temp(dest), mask_of(lanes)),
                        zero.operand(),
                    ],
                );
                let mut lane = 0u8;
                for value in &values {
                    let src = value.vector().ok_or_else(|| {
                        self.error("a vector constructor takes scalars and vectors")
                    })?;
                    let src = self.as_kind(src, *scalar);
                    for index in 0..src.lanes {
                        if lane >= lanes {
                            break;
                        }
                        let component = src.swizzle[usize::from(index.min(3))];
                        self.emit(
                            opcode::MOV,
                            0,
                            &[
                                Operand::write(Reg::Temp(dest), 1 << lane),
                                Operand::read_swizzled(src.reg, [component; 4]),
                            ],
                        );
                        lane = lane.saturating_add(1);
                    }
                }
                Ok(Value::Vector(Src {
                    reg: Reg::Temp(dest),
                    swizzle: IDENTITY,
                    lanes,
                    ty: *scalar,
                }))
            }
            Type::Matrix(scalar, rows, columns) => {
                let mut sources: Vec<Src> = Vec::new();
                for value in &values {
                    match value {
                        Value::Vector(src) => sources.push(Src {
                            lanes: *rows,
                            ty: *scalar,
                            ..src.widened(*rows)
                        }),
                        Value::Matrix { columns, .. } => sources.extend(columns.iter().copied()),
                        Value::Structure(_) => {
                            return Err(self.error("a matrix constructor takes vectors"));
                        }
                    }
                }
                if sources.len() != usize::from(*columns) {
                    return Err(self.error("a matrix constructor needs one argument per column"));
                }
                Ok(Value::Matrix {
                    columns: sources,
                    rows: *rows,
                    ty: *scalar,
                })
            }
            Type::Struct(_) | Type::Object(_) | Type::Void => {
                Err(self.error("this type cannot be constructed here"))
            }
        }
    }

    /// Inline a helper function call.
    fn inline_call(&mut self, function: &Function, arguments: &[Expr]) -> Result<Value, Diagnostic> {
        if self.inlining.iter().any(|name| name == &function.name) {
            return Err(self.error(format!("`{}` is recursive", function.name)));
        }
        if function.params.len() != arguments.len() {
            return Err(self.error(format!(
                "`{}` takes {} arguments, given {}",
                function.name,
                function.params.len(),
                arguments.len()
            )));
        }
        if self.inlining.len() >= 16 {
            return Err(self.error("helper functions nested deeper than 16 levels"));
        }
        let mut bindings = Vec::new();
        for (parameter, argument) in function.params.iter().zip(arguments) {
            let value = self.eval(argument)?;
            let var = self.declare(&parameter.ty)?;
            self.store_var(&var, &value)?;
            bindings.push((parameter.name.clone(), var));
        }
        let result = match &function.ret {
            Type::Void => None,
            ty => Some(self.declare(ty)?),
        };
        let loop_depth = self.loops.len();
        let target = match &result {
            Some(result) => ReturnTarget::Inline {
                result: result.clone(),
                loop_depth,
            },
            None => ReturnTarget::Inline {
                result: Var::Vector {
                    temp: self.temp(),
                    lanes: 1,
                    ty: Scalar::Float,
                },
                loop_depth,
            },
        };
        self.inlining.push(function.name.clone());
        self.scopes.push(bindings);
        self.returns.push(target);
        // The helper's body runs inside its own wrapper loop, so its `return`
        // leaves only the helper.
        self.body.declaration(opcode::LOOP, 0, &[]);
        let body = function.body.clone();
        self.statements(&body)?;
        self.body.declaration(opcode::BREAK, 0, &[]);
        self.body.declaration(opcode::ENDLOOP, 0, &[]);
        self.returns.pop();
        self.inlining.pop();
        self.scopes.pop();
        match result {
            Some(result) => self.read_var(&result, &function.name),
            None => Ok(Value::Vector(
                self.imm_bits([0; 4], Scalar::Float).narrowed(1),
            )),
        }
    }

    // ── intrinsics ──────────────────────────────────────────────────────────

    /// One HLSL intrinsic.
    fn intrinsic(&mut self, name: &str, arguments: &[Expr]) -> Result<Value, Diagnostic> {
        let lowered = name.to_ascii_lowercase();
        if lowered == "clip" {
            return self.clip(arguments);
        }
        if let Some(op) = legacy_sample_opcode(&lowered) {
            return self.legacy_sample(op, arguments);
        }
        if lowered == "mul" {
            return self.multiply(arguments);
        }
        let values = {
            let mut values = Vec::with_capacity(arguments.len());
            for argument in arguments {
                values.push(self.eval(argument)?);
            }
            values
        };
        let first = values.first().and_then(Value::vector);
        let first_value = self.required(first)?;
        let minus_one = self.imm([-1.0; 4]);
        Ok(Value::Vector(match lowered.as_str() {
            "abs" => {
                let value = first_value;
                let negated = self.op2(opcode::MUL, value, minus_one, Scalar::Float);
                self.op2(opcode::MAX, value, negated, Scalar::Float)
            }
            "min" => self.two(first, &values, opcode::MIN)?,
            "max" => self.two(first, &values, opcode::MAX)?,
            "clamp" => {
                let value = first_value;
                let low = self.argument(&values, 1)?;
                let high = self.argument(&values, 2)?;
                let low = self.as_float(low);
                let high = self.as_float(high);
                let raised = self.op2(opcode::MAX, value, low, Scalar::Float);
                self.op2(opcode::MIN, raised, high, Scalar::Float)
            }
            "saturate" => self.op1_saturated(opcode::MOV, first_value),
            "lerp" => {
                let low = first_value;
                let high = self.argument(&values, 1)?;
                let amount = self.argument(&values, 2)?;
                let amount = self.as_float(amount);
                let delta = self.mad(high, minus_one, low, Scalar::Float);
                self.mad(delta, amount, low, Scalar::Float)
            }
            "dot" => {
                let left = first_value;
                let right = self.argument(&values, 1)?;
                let lanes = left.lanes.min(right.lanes).max(1);
                self.dot(left.widened(lanes), right.widened(lanes), lanes)
            }
            "length" => {
                let value = first_value;
                let squared = self.dot(value, value, value.lanes);
                self.op1(opcode::SQRT, squared, Scalar::Float)
            }
            "distance" => {
                let left = first_value;
                let right = self.argument(&values, 1)?;
                let delta = self.mad(right, minus_one, left, Scalar::Float);
                let squared = self.dot(delta, delta, delta.lanes);
                self.op1(opcode::SQRT, squared, Scalar::Float)
            }
            "normalize" => {
                let value = first_value;
                let squared = self.dot(value, value, value.lanes);
                let inverse = self.op1(opcode::RSQ, squared, Scalar::Float);
                self.op2(opcode::MUL, value, inverse, Scalar::Float)
            }
            "reflect" => {
                let incident = first_value;
                let normal = self.argument(&values, 1)?;
                let scale = self.dot(normal, incident, normal.lanes);
                let two = self.imm([2.0; 4]);
                let doubled = self.op2(opcode::MUL, scale, two, Scalar::Float);
                let along = self.op2(opcode::MUL, normal, doubled, Scalar::Float);
                self.mad(along, minus_one, incident, Scalar::Float)
            }
            "sqrt" => self.op1(opcode::SQRT, first_value, Scalar::Float),
            "rsqrt" => self.op1(opcode::RSQ, first_value, Scalar::Float),
            "frac" => self.op1(opcode::FRC, first_value, Scalar::Float),
            "floor" => self.op1(opcode::ROUND_NI, first_value, Scalar::Float),
            "ceil" => self.op1(opcode::ROUND_PI, first_value, Scalar::Float),
            "round" => self.op1(opcode::ROUND_NE, first_value, Scalar::Float),
            "trunc" => self.op1(opcode::ROUND_Z, first_value, Scalar::Float),
            "exp2" => self.op1(opcode::EXP, first_value, Scalar::Float),
            "log2" => self.op1(opcode::LOG, first_value, Scalar::Float),
            "exp" => {
                let scale = self.imm([std::f32::consts::LOG2_E; 4]);
                let scaled = self.op2(opcode::MUL, first_value, scale, Scalar::Float);
                self.op1(opcode::EXP, scaled, Scalar::Float)
            }
            "log" => {
                let value = self.op1(opcode::LOG, first_value, Scalar::Float);
                let scale = self.imm([std::f32::consts::LN_2; 4]);
                self.op2(opcode::MUL, value, scale, Scalar::Float)
            }
            "pow" => {
                let base = first_value;
                let exponent = self.argument(&values, 1)?;
                let logged = self.op1(opcode::LOG, base, Scalar::Float);
                let scaled = self.op2(opcode::MUL, logged, exponent, Scalar::Float);
                self.op1(opcode::EXP, scaled, Scalar::Float)
            }
            // `sincos` writes cos to `.x` and sin to `.y`.
            "sin" => {
                let pair = self.op1(opcode::SINCOS, first_value, Scalar::Float);
                Src {
                    swizzle: [1, 1, 1, 1],
                    ..pair
                }
            }
            "cos" => self.op1(opcode::SINCOS, first_value, Scalar::Float),
            "tan" => {
                let pair = self.op1(opcode::SINCOS, first_value, Scalar::Float);
                let sine = Src {
                    swizzle: [1, 1, 1, 1],
                    ..pair
                };
                self.op2(opcode::DIV, sine, pair, Scalar::Float)
            }
            "sign" => {
                let value = first_value;
                let zero = self.imm([0.0; 4]);
                let one = self.imm([1.0; 4]);
                let negative = self.op2(opcode::LT, value, zero, Scalar::Uint);
                let positive = self.op2(opcode::LT, zero, value, Scalar::Uint);
                let signed = self.movc(negative, minus_one, zero);
                self.movc(positive, one, signed)
            }
            "step" => {
                let edge = first_value;
                let value = self.argument(&values, 1)?;
                let test = self.op2(opcode::GE, value, edge, Scalar::Uint);
                let one = self.imm([1.0; 4]);
                let zero = self.imm([0.0; 4]);
                self.movc(test, one, zero)
            }
            "smoothstep" => {
                let low = first_value;
                let high = self.argument(&values, 1)?;
                let value = self.argument(&values, 2)?;
                let offset = self.mad(low, minus_one, value, Scalar::Float);
                let span = self.mad(low, minus_one, high, Scalar::Float);
                let ratio = self.op2(opcode::DIV, offset, span, Scalar::Float);
                let amount = self.op1_saturated(opcode::MOV, ratio);
                let three = self.imm([3.0; 4]);
                let two = self.imm([2.0; 4]);
                let square = self.op2(opcode::MUL, amount, amount, Scalar::Float);
                let slope = self.mad(amount, two, three, Scalar::Float);
                let shaped = self.op2(opcode::MUL, amount, slope, Scalar::Float);
                self.op2(opcode::MUL, square, shaped, Scalar::Float)
            }
            "asfloat" | "asuint" | "asint" => {
                let value = first_value;
                let ty = match lowered.as_str() {
                    "asfloat" => Scalar::Float,
                    "asuint" => Scalar::Uint,
                    _ => Scalar::Int,
                };
                self.copy(value).with_ty(ty)
            }
            "all" | "any" => {
                let value = first_value;
                let op = if lowered == "all" {
                    opcode::AND
                } else {
                    opcode::OR
                };
                let folded = self.fold_lanes(value, op)?;
                let zero = self.imm_bits([0; 4], Scalar::Uint);
                self.op2(opcode::NE, folded, zero, Scalar::Uint)
            }
            "transpose" => {
                let value = self.eval(arguments.first().ok_or_else(|| {
                    self.error("`transpose` needs an argument")
                })?)?;
                return self.transpose(value);
            }
            other => {
                return Err(self.error(format!("`{other}` is not a known intrinsic")));
            }
        }))
    }

    /// `clip(x)`: discard the fragment when any lane is negative.
    fn clip(&mut self, arguments: &[Expr]) -> Result<Value, Diagnostic> {
        let Some(argument) = arguments.first() else {
            return Err(self.error("`clip` needs an argument"));
        };
        let value = self.src_expr(argument)?;
        let zero = self.imm([0.0; 4]);
        let negative = self.op2(opcode::LT, value, zero, Scalar::Uint);
        let folded = self.fold_lanes(negative, opcode::OR)?;
        self.body
            .declaration(opcode::IF, TEST_NONZERO, &[folded.operand()]);
        self.body.declaration(opcode::DISCARD, 0, &[]);
        self.body.declaration(opcode::ENDIF, 0, &[]);
        Ok(Value::Vector(
            self.imm_bits([0; 4], Scalar::Float).narrowed(1),
        ))
    }

    /// `mul(a, b)`: the matrix product when either side is a matrix, and the
    /// component-wise product otherwise.
    ///
    /// HLSL treats `mul` as row-vector times matrix on the left operand and
    /// matrix times column-vector on the right, which is what the two shapes
    /// below spell out.
    fn multiply(&mut self, arguments: &[Expr]) -> Result<Value, Diagnostic> {
        let left = self.eval(self.argument_expr(arguments, 0)?)?;
        let right = self.eval(self.argument_expr(arguments, 1)?)?;
        match (&left, &right) {
            (
                Value::Matrix {
                    columns,
                    rows,
                    ty,
                },
                Value::Vector(vector),
            ) => {
                let columns = columns.clone();
                let (rows, ty, vector) = (*rows, *ty, *vector);
                let mut products = Vec::with_capacity(columns.len());
                for column in &columns {
                    let product = self.dot(*column, vector, rows);
                    products.push(product.narrowed(1));
                }
                Ok(Value::Vector(self.insert_lanes(&products, ty)))
            }
            (
                Value::Vector(vector),
                Value::Matrix {
                    columns,
                    rows,
                    ty,
                },
            ) => {
                let columns = columns.clone();
                let (rows, ty, vector) = (*rows, *ty, *vector);
                Ok(Value::Vector(self.vector_times_matrix(
                    vector, &columns, rows, ty,
                )?))
            }
            (Value::Matrix { .. }, Value::Matrix { .. }) => {
                let (
                    Value::Matrix {
                        columns,
                        rows,
                        ty,
                    },
                    Value::Matrix {
                        columns: right_columns,
                        ..
                    },
                ) = (&left, &right)
                else {
                    return Err(self.error("`mul` needs two values"));
                };
                let rows = *rows;
                let ty = *ty;
                let left_columns = columns.clone();
                let right_columns = right_columns.clone();
                let mut products = Vec::with_capacity(right_columns.len());
                for column in &right_columns {
                    products.push(self.vector_times_matrix(
                        *column,
                        &left_columns,
                        rows,
                        ty,
                    )?);
                }
                Ok(Value::Matrix {
                    columns: products,
                    rows,
                    ty,
                })
            }
            _ => {
                let left = left
                    .vector()
                    .ok_or_else(|| self.error("`mul` needs two values"))?;
                let right = right
                    .vector()
                    .ok_or_else(|| self.error("`mul` needs two values"))?;
                Ok(Value::Vector(self.apply_binary(BinOp::Mul, left, right)?))
            }
        }
    }

    /// `v · M`: each column of `M` scaled by the matching lane of `v` and
    /// summed, which is what a row-vector times matrix means.
    fn vector_times_matrix(
        &mut self,
        vector: Src,
        columns: &[Src],
        rows: u8,
        ty: Scalar,
    ) -> Result<Src, Diagnostic> {
        let width = u8::try_from(columns.len()).unwrap_or(1);
        if vector.lanes != width {
            return Err(self.error(
                "`mul` needs a vector as wide as the matrix has columns",
            ));
        }
        let mut total = self.imm_bits([0; 4], ty).narrowed(rows);
        for (index, column) in columns.iter().enumerate() {
            let lane = u8::try_from(index).unwrap_or(0).min(3);
            let weight = Src {
                reg: vector.reg,
                swizzle: [lane; 4],
                lanes: rows,
                ty: vector.ty,
            };
            total = self.mad(*column, weight, total, ty);
        }
        Ok(total)
    }

    /// A vector built from one lane per element of `values`.
    fn insert_lanes(&mut self, values: &[Src], ty: Scalar) -> Src {
        let dest = self.temp();
        let mut mask = 0u8;
        for (index, value) in values.iter().enumerate().take(4) {
            let bit = 1u8 << index;
            mask |= bit;
            self.emit(
                opcode::MOV,
                0,
                &[Operand::write(Reg::Temp(dest), bit), value.operand()],
            );
        }
        Src {
            reg: Reg::Temp(dest),
            swizzle: IDENTITY,
            lanes: mask.count_ones().min(4) as u8,
            ty,
        }
    }

    /// Matrix transpose, one lane move per element.
    fn transpose(&mut self, value: Value) -> Result<Value, Diagnostic> {
        let Value::Matrix {
            columns,
            rows,
            ty,
        } = value
        else {
            return Err(self.error("`transpose` needs a matrix"));
        };
        let columns_out = u8::try_from(columns.len()).unwrap_or(1);
        let mut transposed = Vec::with_capacity(usize::from(rows));
        for row in 0..rows {
            let dest = self.temp();
            for (column, source) in columns.iter().enumerate() {
                let component = source.swizzle[usize::from(row).min(3)];
                self.emit(
                    opcode::MOV,
                    0,
                    &[
                        Operand::write(
                            Reg::Temp(dest),
                            1 << u8::try_from(column).unwrap_or(0).min(3),
                        ),
                        Operand::read_swizzled(source.reg, [component; 4]),
                    ],
                );
            }
            transposed.push(Src {
                reg: Reg::Temp(dest),
                swizzle: IDENTITY,
                lanes: columns_out,
                ty,
            });
        }
        Ok(Value::Matrix {
            columns: transposed,
            rows: columns_out,
            ty,
        })
    }

    /// Fold every lane of `value` into lane 0 with `op`.
    fn fold_lanes(&mut self, value: Src, op: u32) -> Result<Src, Diagnostic> {
        let mut accumulator = Src {
            swizzle: [value.swizzle[0]; 4],
            lanes: 1,
            ..value
        };
        for lane in 1..value.lanes {
            let next = Src {
                swizzle: [value.swizzle[usize::from(lane).min(3)]; 4],
                lanes: 1,
                ..value
            };
            accumulator = self.op2(op, accumulator, next, Scalar::Uint);
        }
        Ok(accumulator)
    }

    fn required(&mut self, value: Option<Src>) -> Result<Src, Diagnostic> {
        let mut value = value.ok_or_else(|| self.error("this intrinsic needs an argument"))?;
        if value.lanes == 0 {
            value.lanes = 1;
        }
        Ok(value)
    }

    fn argument(&mut self, values: &[Value], index: usize) -> Result<Src, Diagnostic> {
        values
            .get(index)
            .and_then(Value::vector)
            .ok_or_else(|| self.error("this intrinsic needs more arguments"))
    }

    fn two(
        &mut self,
        first: Option<Src>,
        values: &[Value],
        op: u32,
    ) -> Result<Src, Diagnostic> {
        let left = self.required(first)?;
        let right = self.argument(values, 1)?;
        let left = self.as_float(left);
        let right = self.as_float(right);
        Ok(self.op2(op, left, right, Scalar::Float))
    }

    // ── texture access ──────────────────────────────────────────────────────

    /// `texture.Method(…)`.
    fn method(
        &mut self,
        base: &Expr,
        method: &str,
        arguments: &[Expr],
    ) -> Result<Value, Diagnostic> {
        let path =
            path_of(base).ok_or_else(|| self.error("a method call needs a declared resource"))?;
        let Some(Var::Resource {
            texture,
            sampler,
            shape,
        }) = self.lookup(&path)
        else {
            return Err(self.error(format!("`{path}` is not a resource")));
        };
        let sample_with = |op: u32, extra: bool| (op, extra);
        let (op, needs_extra) = match method {
            "Sample" => sample_with(opcode::SAMPLE, false),
            "SampleLevel" => sample_with(opcode::SAMPLE_L, true),
            "SampleBias" => sample_with(opcode::SAMPLE_B, true),
            "SampleCmpLevelZero" => sample_with(opcode::SAMPLE_C_LZ, true),
            "Load" => sample_with(opcode::LD, false),
            other => {
                return Err(self.error(format!(
                    "`{other}` is not a texture method this compiler lowers"
                )));
            }
        };
        let Some(texture) = texture else {
            return Err(self.error(format!("`{path}` has no texture")));
        };
        if opcode::LD == op {
            let coord = self.src_expr(self.argument_expr(arguments, 0)?)?;
            let lod = match arguments.get(1) {
                Some(expression) => self.src_expr(expression)?,
                None => self.imm([0.0; 4]),
            };
            let dest = self.temp();
            self.emit(
                op,
                0,
                &[
                    Operand::write(Reg::Temp(dest), 0xF),
                    coord.operand(),
                    Operand::read(Reg::Resource(texture)),
                    lod.operand(),
                ],
            );
            return Ok(Value::Vector(Src {
                reg: Reg::Temp(dest),
                swizzle: IDENTITY,
                lanes: 4,
                ty: Scalar::Float,
            }));
        }
        let sampler_register = self.sampler_of(arguments.first(), sampler)?;
        let coord = self.src_expr(self.argument_expr(arguments, 1)?)?;
        let extra = if needs_extra {
            Some(self.src_expr(self.argument_expr(arguments, 2)?)?)
        } else {
            None
        };
        self.sample(texture, sampler_register, coord, op, extra, shape)
    }

    fn argument_expr<'a>(
        &self,
        arguments: &'a [Expr],
        index: usize,
    ) -> Result<&'a Expr, Diagnostic> {
        arguments
            .get(index)
            .ok_or_else(|| self.error("this call needs more arguments"))
    }

    /// The sampler register an argument names, else the legacy sampler's own.
    fn sampler_of(
        &mut self,
        argument: Option<&Expr>,
        fallback: Option<u32>,
    ) -> Result<u32, Diagnostic> {
        if let Some(argument) = argument
            && let Some(path) = path_of(argument)
            && let Some(Var::Resource { sampler, .. }) = self.lookup(&path)
            && let Some(sampler) = sampler
        {
            return Ok(sampler);
        }
        fallback.ok_or_else(|| self.error("this sample call has no sampler"))
    }

    /// Emit a sample instruction.
    fn sample(
        &mut self,
        texture: u32,
        sampler: u32,
        coord: Src,
        op: u32,
        extra: Option<Src>,
        _shape: TexShape,
    ) -> Result<Value, Diagnostic> {
        let dest = self.temp();
        let mut operands = vec![
            Operand::write(Reg::Temp(dest), 0xF),
            coord.operand(),
            Operand::read(Reg::Resource(texture)),
            Operand::read(Reg::Sampler(sampler)),
        ];
        if let Some(extra) = extra {
            operands.push(extra.operand());
        }
        self.emit(op, 0, &operands);
        Ok(Value::Vector(Src {
            reg: Reg::Temp(dest),
            swizzle: IDENTITY,
            lanes: 4,
            ty: Scalar::Float,
        }))
    }

    /// The legacy `tex2D(s, uv)` family, whose first argument is the sampler.
    fn legacy_sample(&mut self, op: u32, arguments: &[Expr]) -> Result<Value, Diagnostic> {
        let path = path_of(self.argument_expr(arguments, 0)?)
            .ok_or_else(|| self.error("the first argument must name a sampler"))?;
        let Some(Var::Resource {
            texture,
            sampler,
            shape,
        }) = self.lookup(&path)
        else {
            return Err(self.error(format!("`{path}` is not a sampler")));
        };
        let Some(texture) = texture else {
            return Err(self.error(format!("`{path}` has no texture to sample")));
        };
        let Some(sampler) = sampler else {
            return Err(self.error(format!("`{path}` has no sampler state")));
        };
        let coord = self.src_expr(self.argument_expr(arguments, 1)?)?;
        // The level/bias variants pass it in the last component of a `float4`.
        let extra = if op == opcode::SAMPLE_L || op == opcode::SAMPLE_B {
            let packed = self.src_expr(self.argument_expr(arguments, 1)?)?;
            Some(Src {
                swizzle: [packed.swizzle[3]; 4],
                lanes: 1,
                ..packed
            })
        } else {
            None
        };
        self.sample(texture, sampler, coord, op, extra, shape)
    }
}
