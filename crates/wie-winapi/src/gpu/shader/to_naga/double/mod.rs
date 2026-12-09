//! The double-precision helpers, emitted into the Naga module as Metal
//! functions.
//!
//! # What this is
//!
//! Apple GPUs and Naga's Metal backend have no `f64`, so a SM 5 double operation
//! cannot be a Metal operation. Instead one module-level helper per operation is
//! built once, over `vec2<u32>` pairs, and each guest instruction becomes a call
//! to it. The arithmetic is [`super::super::double`]'s, transcribed step for
//! step: that module is the same algorithm as plain Rust over `(u32, u32)`, so
//! the two are meant to be read side by side, and a mistake in either shows up as
//! the two disagreeing — that module's tests against native `f64`, this one's
//! against a real Metal dispatch.
//!
//! # Why functions and not inlined expressions
//!
//! The helpers are shared: `dadd`, `dmul`, `ddiv`, every comparison and every
//! conversion round through the same `round` function, and most of them call
//! `unpack` and `normalise`. Emitting that graph once keeps the Metal source a
//! description of the algorithm rather than a wall of shifts, and keeps a module
//! from growing per double instruction. Nothing is emitted for a module whose
//! guest code never mentions a double.
//!
//! # How a value travels
//!
//! A double is a `vec2<u32>`, low dword first. A four-lane IR value holds two of
//! them — `.xy` and `.zw` — so the lowering cuts the lanes apart, calls the
//! helper per pair, and composes the answer back into four lanes. Nothing here
//! reads an `f32`: every lane is a bit pattern until the caller reinterprets it.

mod limb;
mod ops;

use std::cell::{Cell, RefCell};

use naga::{
    Arena, BinaryOperator, Block, Expression, Function, FunctionArgument, FunctionResult, Handle,
    Literal, LocalVariable, MathFunction, ScalarKind, Statement, Type,
};

use super::super::ShaderError;
use super::super::double::CANONICAL_NAN;
use super::super::ir::{DoubleOp, IrExpr};
use super::builder::{Builder, LaneKind, Val};
use super::types::Types;

/// A naga expression handle.
pub(super) type Expr = Handle<Expression>;

/// A 64-bit value as two expression handles, low dword first.
pub(super) type Pair = (Expr, Expr);

/// An unpacked double: the `vec4<u32>` a helper produced, and its parts.
#[derive(Clone, Copy)]
pub(super) struct Decoded {
    /// The `vec4<u32>` itself, for helpers that take an unpacked double.
    raw: Expr,
    /// `0` or `1`.
    pub(super) sign: Expr,
    /// The biased exponent, read as `u32`.
    pub(super) e: Expr,
    /// The significand, whose top bit is the implicit one for a normal.
    pub(super) sig: Pair,
}

// ── helper construction ─────────────────────────────────────────────────────

/// A helper function's body: its expression arena and the blocks being filled.
///
/// Every method appends to the function's expression arena and every statement
/// goes through [`FunctionBuilder::push`], which first closes the run of
/// expressions the statement depends on. That `Emit` is what makes an expression
/// evaluate where the guest's instruction sat, and Naga rejects a module that
/// omits it.
struct FunctionBuilder<'a> {
    types: &'a Types,
    function: RefCell<Function>,
    /// The expression arena under construction, and the count already covered by
    /// an `Emit` or a statement.
    exprs: RefCell<Arena<Expression>>,
    emitted: Cell<usize>,
    arguments: Vec<Expr>,
    /// The open blocks, outermost first.
    blocks: RefCell<Vec<Block>>,
}

impl<'a> FunctionBuilder<'a> {
    /// Declare a function with `params` and an optional result type.
    fn new(
        types: &'a Types,
        name: &str,
        params: &[Handle<Type>],
        result: Option<Handle<Type>>,
    ) -> Self {
        let mut function = Function {
            name: Some(name.to_string()),
            ..Default::default()
        };
        for (index, ty) in params.iter().enumerate() {
            function.arguments.push(FunctionArgument {
                name: Some(format!("a{index}")),
                ty: *ty,
                binding: None,
            });
        }
        function.result = result.map(|ty| FunctionResult { ty, binding: None });
        let mut builder = Self {
            types,
            function: RefCell::new(function),
            exprs: RefCell::new(Arena::new()),
            emitted: Cell::new(0),
            arguments: Vec::new(),
            blocks: RefCell::new(vec![Block::new()]),
        };
        for index in 0..params.len() {
            let argument = builder.expr(Expression::FunctionArgument(
                u32::try_from(index).unwrap_or(0),
            ));
            builder.arguments.push(argument);
        }
        // Arguments are in scope from function entry, so the first `Emit` starts
        // after them.
        builder.emitted.set(builder.exprs.borrow().len());
        builder
    }

    /// Append an expression.
    fn expr(&self, expression: Expression) -> Expr {
        self.exprs
            .borrow_mut()
            .append(expression, naga::Span::UNDEFINED)
    }

    /// Emit the expressions created since the last flush, skirting the ones Naga
    /// already has in scope: a literal or a variable inside an `Emit` range is
    /// rejected as "already visible".
    fn flush(&self) {
        let total = self.exprs.borrow().len();
        if total <= self.emitted.get() {
            return;
        }
        let exprs = self.exprs.borrow();
        let mut runs: Vec<(Expr, Expr)> = Vec::new();
        let mut open: Option<(Expr, Expr)> = None;
        for handle in exprs.range_from(self.emitted.get()) {
            let pre_emitted = exprs
                .try_get(handle)
                .is_ok_and(|expression| expression.needs_pre_emit());
            match (pre_emitted, open) {
                (true, Some(run)) => {
                    runs.push(run);
                    open = None;
                }
                (true, None) => {}
                (false, Some((first, _))) => open = Some((first, handle)),
                (false, None) => open = Some((handle, handle)),
            }
        }
        if let Some(run) = open {
            runs.push(run);
        }
        drop(exprs);
        self.emitted.set(total);
        for (first, last) in runs {
            self.introduce(Statement::Emit(naga::Range::new_from_bounds(first, last)));
        }
    }

    /// Append to the innermost open block, for the `Emit`s `flush` produces.
    fn introduce(&self, statement: Statement) {
        let mut blocks = self.blocks.borrow_mut();
        let index = blocks.len().saturating_sub(1);
        if let Some(block) = blocks.get_mut(index) {
            block.push(statement, naga::Span::UNDEFINED);
        }
    }

    /// Flush, then append a statement to the innermost open block.
    fn push(&self, statement: Statement) {
        self.flush();
        self.introduce(statement);
    }

    /// Open a nested block.
    fn open(&self) {
        self.blocks.borrow_mut().push(Block::new());
    }

    /// Close the innermost block, emitting anything left in it.
    fn close(&self) -> Block {
        self.flush();
        self.blocks.borrow_mut().pop().unwrap_or_default()
    }

    /// The finished function, its body being the outermost block.
    fn finish(self) -> Function {
        let body = self.close();
        let mut function = self.function.into_inner();
        function.expressions = self.exprs.into_inner();
        function.body = body;
        function
    }

    // ── values ──────────────────────────────────────────────────────────────

    fn argument(&self, index: usize) -> Expr {
        let position = u32::try_from(index).unwrap_or(0);
        self.arguments
            .get(index)
            .copied()
            .unwrap_or_else(|| self.expr(Expression::FunctionArgument(position)))
    }

    /// A `vec2<u32>` parameter's two lanes.
    fn pair_argument(&self, index: usize) -> Pair {
        let argument = self.argument(index);
        self.pair(argument)
    }

    /// A local variable of `ty`, and the pointer expression naming it.
    fn local(&self, ty: Handle<Type>, name: &str) -> Expr {
        let local = self.function.borrow_mut().local_variables.append(
            LocalVariable {
                name: Some(name.to_string()),
                ty,
                init: None,
            },
            naga::Span::UNDEFINED,
        );
        self.expr(Expression::LocalVariable(local))
    }

    fn u32_lit(&self, value: u32) -> Expr {
        self.expr(Expression::Literal(Literal::U32(value)))
    }

    fn i32_lit(&self, value: i32) -> Expr {
        self.expr(Expression::Literal(Literal::I32(value)))
    }

    fn binary(&self, op: BinaryOperator, left: Expr, right: Expr) -> Expr {
        self.expr(Expression::Binary { op, left, right })
    }

    fn add(&self, left: Expr, right: Expr) -> Expr {
        self.binary(BinaryOperator::Add, left, right)
    }

    fn sub(&self, left: Expr, right: Expr) -> Expr {
        self.binary(BinaryOperator::Subtract, left, right)
    }

    fn mul(&self, left: Expr, right: Expr) -> Expr {
        self.binary(BinaryOperator::Multiply, left, right)
    }

    fn and(&self, left: Expr, right: Expr) -> Expr {
        self.binary(BinaryOperator::And, left, right)
    }

    fn or(&self, left: Expr, right: Expr) -> Expr {
        self.binary(BinaryOperator::InclusiveOr, left, right)
    }

    fn xor(&self, left: Expr, right: Expr) -> Expr {
        self.binary(BinaryOperator::ExclusiveOr, left, right)
    }

    fn shl(&self, value: Expr, amount: Expr) -> Expr {
        self.binary(BinaryOperator::ShiftLeft, value, amount)
    }

    fn shr(&self, value: Expr, amount: Expr) -> Expr {
        self.binary(BinaryOperator::ShiftRight, value, amount)
    }

    fn less(&self, left: Expr, right: Expr) -> Expr {
        self.binary(BinaryOperator::Less, left, right)
    }

    fn greater_equal(&self, left: Expr, right: Expr) -> Expr {
        self.binary(BinaryOperator::GreaterEqual, left, right)
    }

    fn equal(&self, left: Expr, right: Expr) -> Expr {
        self.binary(BinaryOperator::Equal, left, right)
    }

    fn not_equal(&self, left: Expr, right: Expr) -> Expr {
        self.binary(BinaryOperator::NotEqual, left, right)
    }

    /// `value != 0`, the condition a select tests.
    fn nz(&self, value: Expr) -> Expr {
        let zero = self.u32_lit(0);
        self.not_equal(value, zero)
    }

    /// A condition as the `0`/`1` the reference model computes.
    fn as_u32(&self, condition: Expr) -> Expr {
        let one = self.u32_lit(1);
        let zero = self.u32_lit(0);
        self.select(condition, one, zero)
    }

    /// `1 - value`, the `0`/`1` complement of a flag.
    fn complement(&self, value: Expr) -> Expr {
        let one = self.u32_lit(1);
        self.sub(one, value)
    }

    fn select(&self, condition: Expr, accept: Expr, reject: Expr) -> Expr {
        self.expr(Expression::Select {
            condition,
            accept,
            reject,
        })
    }

    /// `flag != 0 ? accept : reject`, the reference model's `sel_u32`.
    fn select_flag(&self, flag: Expr, accept: Expr, reject: Expr) -> Expr {
        let condition = self.nz(flag);
        self.select(condition, accept, reject)
    }

    /// `flag != 0 ? accept : reject` over a pair.
    fn select_pair(&self, flag: Expr, accept: Pair, reject: Pair) -> Pair {
        let low = self.select_flag(flag, accept.0, reject.0);
        let high = self.select_flag(flag, accept.1, reject.1);
        (low, high)
    }

    /// The same bits read as another scalar kind.
    fn cast(&self, value: Expr, kind: ScalarKind) -> Expr {
        self.expr(Expression::As {
            expr: value,
            kind,
            convert: None,
        })
    }

    fn as_signed(&self, value: Expr) -> Expr {
        self.cast(value, ScalarKind::Sint)
    }

    fn as_unsigned(&self, value: Expr) -> Expr {
        self.cast(value, ScalarKind::Uint)
    }

    fn lane(&self, value: Expr, index: u32) -> Expr {
        self.expr(Expression::AccessIndex { base: value, index })
    }

    /// Lanes 0 and 1 of a two-lane value.
    fn pair(&self, value: Expr) -> Pair {
        (self.lane(value, 0), self.lane(value, 1))
    }

    fn compose(&self, ty: Handle<Type>, components: Vec<Expr>) -> Expr {
        self.expr(Expression::Compose { ty, components })
    }

    fn pair_value(&self, value: Pair) -> Expr {
        self.compose(self.types.vec2u, vec![value.0, value.1])
    }

    fn math(&self, fun: MathFunction, arg: Expr, arg1: Option<Expr>) -> Expr {
        self.expr(Expression::Math {
            fun,
            arg,
            arg1,
            arg2: None,
            arg3: None,
        })
    }

    fn clz32(&self, value: Expr) -> Expr {
        self.math(MathFunction::CountLeadingZeros, value, None)
    }

    fn max_signed(&self, left: Expr, right: Expr) -> Expr {
        self.math(MathFunction::Max, left, Some(right))
    }

    fn max_unsigned(&self, left: Expr, right: Expr) -> Expr {
        self.math(MathFunction::Max, left, Some(right))
    }

    /// A flag as an all-ones or all-zeroes lane mask.
    fn mask(&self, flag: Expr) -> Expr {
        let ones = self.u32_lit(u32::MAX);
        let zero = self.u32_lit(0);
        self.select_flag(flag, ones, zero)
    }

    /// The canonical quiet NaN both sides produce.
    fn canonical_nan(&self) -> Pair {
        let low = self.u32_lit(CANONICAL_NAN.0);
        let high = self.u32_lit(CANONICAL_NAN.1);
        (low, high)
    }

    /// A helper call. Its `CallResult` is evaluated by the statement, never by an
    /// `Emit`, so the pending run is closed first.
    fn call(&self, function: Handle<Function>, arguments: Vec<Expr>) -> Expr {
        self.flush();
        let result = self.expr(Expression::CallResult(function));
        self.emitted.set(self.exprs.borrow().len());
        self.introduce(Statement::Call {
            function,
            arguments,
            result: Some(result),
        });
        result
    }

    /// A call returning a `vec2<u32>`.
    fn call_pair(&self, function: Handle<Function>, arguments: Vec<Expr>) -> Pair {
        let result = self.call(function, arguments);
        self.pair(result)
    }

    /// A call returning a `u32`.
    fn call_u32(&self, function: Handle<Function>, arguments: Vec<Expr>) -> Expr {
        self.call(function, arguments)
    }

    /// A call returning an unpacked double, split into its parts.
    fn call_unpacked(&self, function: Handle<Function>, arguments: Vec<Expr>) -> Decoded {
        let raw = self.call(function, arguments);
        let sign = self.lane(raw, 0);
        let e = self.lane(raw, 1);
        let sig = (self.lane(raw, 2), self.lane(raw, 3));
        Decoded { raw, sign, e, sig }
    }

    /// Store into a local variable.
    fn store(&self, pointer: Expr, value: Expr) {
        self.push(Statement::Store { pointer, value });
    }

    /// Load from a local variable.
    fn load(&self, pointer: Expr) -> Expr {
        self.expr(Expression::Load { pointer })
    }
}

/// Build one helper function: parameters, body, and the handle callers use.
fn define(
    types: &Types,
    functions: &mut Arena<Function>,
    name: &str,
    params: &[Handle<Type>],
    result: Option<Handle<Type>>,
    body: impl FnOnce(&FunctionBuilder<'_>) -> Option<Expr>,
) -> Handle<Function> {
    let builder = FunctionBuilder::new(types, name, params, result);
    let value = body(&builder);
    let mut function = builder.finish();
    if let Some(value) = value {
        function.body.push(
            Statement::Return { value: Some(value) },
            naga::Span::UNDEFINED,
        );
    }
    functions.append(function, naga::Span::UNDEFINED)
}

// ── the helper set ──────────────────────────────────────────────────────────

/// Every Metal function a module with double operations calls.
#[derive(Clone, Copy)]
pub(super) struct Helpers {
    ops: ops::Ops,
}

impl Helpers {
    /// Build the whole helper graph into `functions`.
    pub(super) fn build(types: &Types, functions: &mut Arena<Function>) -> Self {
        let limb = limb::build(types, functions);
        let ops = ops::build(types, functions, &limb);
        Self { ops }
    }
}

// ── lowering a guest instruction ────────────────────────────────────────────

impl Builder<'_> {
    /// Lower `expression`'s double operation into `block`, in four lanes.
    ///
    /// The result is `[double0.lo, double0.hi, double1.lo, double1.hi]`: a bit
    /// pattern in every lane, which the caller reinterprets as `f32`.
    pub(super) fn double_operation(
        &mut self,
        expression: &IrExpr,
        block: &mut Block,
    ) -> Result<Val, ShaderError> {
        let IrExpr::Double { op, a, b, c } = expression else {
            return Err(ShaderError::Lowering {
                what: "a double lowering was handed something that is not one".to_string(),
            });
        };
        let helpers = self.double_helpers();
        let left = self.double_operand(a)?;
        let right = match b {
            Some(operand) => Some(self.double_operand(operand)?),
            None => None,
        };
        let third = match c {
            Some(operand) => Some(self.double_operand(operand)?),
            None => None,
        };
        let missing = || ShaderError::Lowering {
            what: format!("{op:?} without its value operands"),
        };
        let lanes = match op {
            DoubleOp::Mov => [left.0.0, left.0.1, left.1.0, left.1.1],
            DoubleOp::Movc => {
                // One condition lane per double: `.x` decides `.xy`, `.z`
                // decides `.zw`, matching how the operand selects its halves.
                let (accept, reject) = (right.ok_or_else(missing)?, third.ok_or_else(missing)?);
                let low = self.select_flag(left.0.0, accept.0.0, reject.0.0);
                let high = self.select_flag(left.0.0, accept.0.1, reject.0.1);
                let other_low = self.select_flag(left.1.0, accept.1.0, reject.1.0);
                let other_high = self.select_flag(left.1.0, accept.1.1, reject.1.1);
                [low, high, other_low, other_high]
            }
            DoubleOp::Add | DoubleOp::Mul | DoubleOp::Div => {
                let function = match op {
                    DoubleOp::Add => helpers.ops.add,
                    DoubleOp::Mul => helpers.ops.mul,
                    _ => helpers.ops.div,
                };
                let right = right.ok_or_else(missing)?;
                let low = self.pair_call(function, left.0, Some(right.0), block);
                let high = self.pair_call(function, left.1, Some(right.1), block);
                [low.0, low.1, high.0, high.1]
            }
            DoubleOp::Min | DoubleOp::Max => {
                let function = match op {
                    DoubleOp::Min => helpers.ops.min,
                    _ => helpers.ops.max,
                };
                let right = right.ok_or_else(missing)?;
                let low = self.pair_call(function, left.0, Some(right.0), block);
                let high = self.pair_call(function, left.1, Some(right.1), block);
                [low.0, low.1, high.0, high.1]
            }
            DoubleOp::Rcp => {
                let low = self.pair_call(helpers.ops.reciprocal, left.0, None, block);
                let high = self.pair_call(helpers.ops.reciprocal, left.1, None, block);
                [low.0, low.1, high.0, high.1]
            }
            DoubleOp::Eq | DoubleOp::Ne | DoubleOp::Lt | DoubleOp::Ge => {
                let right = right.ok_or_else(missing)?;
                let low = self.comparison(helpers.ops.compare, left.0, right.0, block, *op);
                let high = self.comparison(helpers.ops.compare, left.1, right.1, block, *op);
                [low, low, high, high]
            }
            DoubleOp::DtoF | DoubleOp::DtoI | DoubleOp::DtoU => {
                let function = match op {
                    DoubleOp::DtoF => helpers.ops.to_f32,
                    DoubleOp::DtoI => helpers.ops.to_i32,
                    _ => helpers.ops.to_u32,
                };
                let low = self.scalar_of_pair(function, left.0, block);
                let high = self.scalar_of_pair(function, left.1, block);
                [low, low, high, high]
            }
            DoubleOp::FtoD | DoubleOp::ItoD | DoubleOp::UtoD => {
                let function = match op {
                    DoubleOp::FtoD => helpers.ops.from_f32,
                    DoubleOp::ItoD => helpers.ops.from_i32,
                    _ => helpers.ops.from_u32,
                };
                let low = self.pair_of_scalar(function, left.0.0, block);
                let high = self.pair_of_scalar(function, left.1.0, block);
                [low.0, low.1, high.0, high.1]
            }
        };
        let composed = self.compose(self.types.vec4u, lanes.to_vec());
        Ok(Val {
            handle: self.bitcast(composed, ScalarKind::Float),
            kind: LaneKind::Float,
        })
    }

    /// The helper set, built the first time a double operation needs it.
    fn double_helpers(&mut self) -> Helpers {
        if let Some(helpers) = self.soft_float {
            return helpers;
        }
        let types = self.types;
        let helpers = Helpers::build(types, &mut *self.functions);
        self.soft_float = Some(helpers);
        helpers
    }

    /// One operand's two doubles, read as bit patterns.
    fn double_operand(&mut self, operand: &IrExpr) -> Result<(Pair, Pair), ShaderError> {
        let value = self.value(operand)?;
        let bits = self.as_kind(value, LaneKind::Uint);
        let low = self.lanes(bits, 0);
        let high = self.lanes(bits, 2);
        Ok((low, high))
    }

    /// Lanes `index` and `index + 1` of a four-lane value.
    fn lanes(&mut self, value: Expr, index: u32) -> Pair {
        let low = self.lane(value, index);
        let high = self.lane(value, index + 1);
        (low, high)
    }

    /// `helper(a, b)` returning a pair.
    fn pair_call(
        &mut self,
        function: Handle<Function>,
        argument: Pair,
        other: Option<Pair>,
        block: &mut Block,
    ) -> Pair {
        let mut arguments = vec![self.compose(self.types.vec2u, vec![argument.0, argument.1])];
        if let Some(other) = other {
            arguments.push(self.compose(self.types.vec2u, vec![other.0, other.1]));
        }
        let result = self.helper_call(function, arguments, block);
        self.split_pair(result)
    }

    /// `helper(a)` returning a `u32`.
    fn scalar_of_pair(
        &mut self,
        function: Handle<Function>,
        argument: Pair,
        block: &mut Block,
    ) -> Expr {
        let value = self.compose(self.types.vec2u, vec![argument.0, argument.1]);
        self.helper_call(function, vec![value], block)
    }

    /// `helper(a)` returning a pair, from one `u32`.
    fn pair_of_scalar(
        &mut self,
        function: Handle<Function>,
        argument: Expr,
        block: &mut Block,
    ) -> Pair {
        let result = self.helper_call(function, vec![argument], block);
        self.split_pair(result)
    }

    /// A comparison's lane mask for `op`.
    fn comparison(
        &mut self,
        function: Handle<Function>,
        left: Pair,
        right: Pair,
        block: &mut Block,
        op: DoubleOp,
    ) -> Expr {
        let left = self.compose(self.types.vec2u, vec![left.0, left.1]);
        let right = self.compose(self.types.vec2u, vec![right.0, right.1]);
        let result = self.helper_call(function, vec![left, right], block);
        let equal = self.lane(result, 0);
        let less = self.lane(result, 1);
        let unordered = self.lane(result, 2);
        match op {
            DoubleOp::Eq => equal,
            DoubleOp::Ne => {
                let ones = self.literal_u32(u32::MAX);
                self.emit(Expression::Binary {
                    op: BinaryOperator::ExclusiveOr,
                    left: equal,
                    right: ones,
                })
            }
            DoubleOp::Lt => less,
            _ => {
                // `dge` is false when either operand is a NaN, so the unordered
                // mask is folded in before the complement.
                let ones = self.literal_u32(u32::MAX);
                let neither = self.emit(Expression::Binary {
                    op: BinaryOperator::InclusiveOr,
                    left: less,
                    right: unordered,
                });
                self.emit(Expression::Binary {
                    op: BinaryOperator::ExclusiveOr,
                    left: neither,
                    right: ones,
                })
            }
        }
    }

    /// `flag != 0 ? accept : reject`.
    fn select_flag(&mut self, flag: Expr, accept: Expr, reject: Expr) -> Expr {
        let zero = self.literal_u32(0);
        let condition = self.emit(Expression::Binary {
            op: BinaryOperator::NotEqual,
            left: flag,
            right: zero,
        });
        self.emit(Expression::Select {
            condition,
            accept,
            reject,
        })
    }

    /// Lanes 0 and 1 of a two-lane expression.
    fn split_pair(&mut self, value: Expr) -> Pair {
        let low = self.lane(value, 0);
        let high = self.lane(value, 1);
        (low, high)
    }

    /// A helper call inside the entry point: its `CallResult` is evaluated by the
    /// call, so it never falls inside an `Emit` range.
    fn helper_call(
        &mut self,
        function: Handle<Function>,
        arguments: Vec<Expr>,
        block: &mut Block,
    ) -> Expr {
        self.flush(block);
        let result = self.emit(Expression::CallResult(function));
        self.emitted = self.function.expressions.len();
        block.push(
            Statement::Call {
                function,
                arguments,
                result: Some(result),
            },
            naga::Span::UNDEFINED,
        );
        result
    }
}
