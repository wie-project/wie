//! The HLSL parser: tokens to a [`TranslationUnit`].
//!
//! Recursive descent, with the two places HLSL's grammar is genuinely ambiguous
//! resolved by lookahead rather than by a symbol table:
//!
//! * *Function or global?* — a declaration whose declarator is followed by `(`
//!   is a function, anything else is a variable list. That is the whole rule.
//! * *Declaration or expression statement?* — a statement starts a declaration
//!   when its first token is a type name the compiler knows *and* the token after
//!   it is an identifier. `x * y;` is therefore an expression, and `float3 x;` a
//!   declaration, which is what the grammar says too.
//!
//! A construct outside the supported subset is an error naming it, never a
//! silent skip: a shader that compiles to something other than what it says is
//! worse than one that fails.

use super::ast::{
    BinOp, CBuffer, Declaration, Expr, Function, LegacyShape, Object, Parameter, Register,
    RegisterClass, Scalar, Semantic, Stmt, StructDecl, TranslationUnit, Type, UnOp,
};
use super::diag::Diagnostic;
use super::lex::{Lexed, Number, Token};

/// Cap on nesting inside one function body: a bound for a recursive-descent
/// parse of guest-supplied source.
const MAX_NESTING: usize = 128;

/// Parse `tokens` into a translation unit.
///
/// # Errors
///
/// Any syntax error, naming the file, line and column and what was expected.
pub(super) fn parse(tokens: Vec<Lexed>, file: &str) -> Result<TranslationUnit, Diagnostic> {
    let mut parser = Parser {
        tokens,
        position: 0,
        file: file.to_string(),
        structs: Vec::new(),
        nesting: 0,
    };
    parser.unit()
}

/// The parser's cursor and the structs it has already named.
struct Parser {
    tokens: Vec<Lexed>,
    position: usize,
    file: String,
    /// Struct names in declaration order, so a type can be resolved later.
    structs: Vec<String>,
    nesting: usize,
}

impl Parser {
    // ── cursor ──────────────────────────────────────────────────────────────

    fn peek(&self) -> &Token {
        self.tokens
            .get(self.position)
            .map_or(&Token::End, |entry| &entry.token)
    }

    fn peek_at(&self, ahead: usize) -> &Token {
        self.tokens
            .get(self.position.saturating_add(ahead))
            .map_or(&Token::End, |entry| &entry.token)
    }

    fn line(&self) -> u32 {
        self.tokens.get(self.position).map_or(0, |entry| entry.line)
    }

    fn column(&self) -> u32 {
        self.tokens
            .get(self.position)
            .map_or(0, |entry| entry.column)
    }

    fn advance(&mut self) -> Token {
        let token = self.peek().clone();
        if self.position < self.tokens.len() {
            self.position += 1;
        }
        token
    }

    fn at_punct(&self, punct: &str) -> bool {
        matches!(self.peek(), Token::Punct(found) if *found == punct)
    }

    fn at_ident(&self, word: &str) -> bool {
        matches!(self.peek(), Token::Ident(found) if found == word)
    }

    /// Consume `punct` when it is next.
    fn eat(&mut self, punct: &str) -> bool {
        if self.at_punct(punct) {
            self.position += 1;
            return true;
        }
        false
    }

    fn expect(&mut self, punct: &str) -> Result<(), Diagnostic> {
        if self.eat(punct) {
            return Ok(());
        }
        Err(self.error(format!("expected `{punct}`")))
    }

    fn expect_ident(&mut self) -> Result<String, Diagnostic> {
        match self.peek().clone() {
            Token::Ident(name) => {
                self.position += 1;
                Ok(name)
            }
            other => Err(self.error(format!("expected an identifier, found {other:?}"))),
        }
    }

    fn error(&self, message: impl Into<String>) -> Diagnostic {
        Diagnostic::new(self.file.clone(), self.line(), self.column(), message)
    }

    // ── top level ───────────────────────────────────────────────────────────

    /// Parse every top-level declaration.
    fn unit(&mut self) -> Result<TranslationUnit, Diagnostic> {
        let mut unit = TranslationUnit::default();
        while !matches!(self.peek(), Token::End) {
            if self.eat(";") {
                continue;
            }
            if self.at_ident("struct") {
                let declaration = self.structure()?;
                self.structs.push(declaration.name.clone());
                unit.structs.push(declaration);
                continue;
            }
            if self.at_ident("cbuffer") || self.at_ident("tbuffer") {
                unit.cbuffers.push(self.cbuffer()?);
                continue;
            }
            if self.at_punct("[") {
                if let Some(threads) = self.attribute()? {
                    unit.numthreads = Some(threads);
                }
                continue;
            }
            if self.at_ident("typedef") {
                return Err(self.error("`typedef` is not supported"));
            }
            if self.at_ident("technique") || self.at_ident("pass") || self.at_ident("sampler_state")
            {
                return Err(self.error("effect-framework syntax is not supported"));
            }
            // `static const` / `const` globals: parsed as ordinary globals,
            // with `static` remembered because it changes where the value lives.
            let mut is_static = false;
            while self.at_ident("static")
                || self.at_ident("const")
                || self.at_ident("uniform")
                || self.at_ident("extern")
                || self.at_ident("row_major")
                || self.at_ident("column_major")
            {
                if self.at_ident("static") {
                    is_static = true;
                }
                self.position += 1;
            }
            let ty = self.type_name()?;
            let name = self.expect_ident()?;
            if self.at_punct("(") {
                unit.functions.push(self.function(ty, name)?);
            } else {
                let declarations = self.declarators(ty, name, is_static)?;
                unit.globals.extend(declarations);
            }
        }
        if unit.functions.is_empty() {
            return Err(self.error("the translation unit defines no function"));
        }
        Ok(unit)
    }

    /// `struct Name { … };`
    fn structure(&mut self) -> Result<StructDecl, Diagnostic> {
        self.position += 1;
        let name = self.expect_ident()?;
        self.expect("{")?;
        let mut fields = Vec::new();
        while !self.eat("}") {
            if matches!(self.peek(), Token::End) {
                return Err(self.error("unterminated `struct`"));
            }
            let ty = self.type_name()?;
            let field = self.expect_ident()?;
            let declarations = self.declarators(ty, field, false)?;
            fields.extend(declarations);
            let _ = self.eat(";");
        }
        let _ = self.eat(";");
        Ok(StructDecl { name, fields })
    }

    /// `cbuffer Name : register(b0) { … }`
    fn cbuffer(&mut self) -> Result<CBuffer, Diagnostic> {
        self.position += 1;
        let name = self.expect_ident()?;
        let register = self.register_clause()?;
        self.expect("{")?;
        let mut members = Vec::new();
        while !self.eat("}") {
            if matches!(self.peek(), Token::End) {
                return Err(self.error("unterminated `cbuffer`"));
            }
            while self.at_ident("row_major") || self.at_ident("column_major") {
                self.position += 1;
            }
            let ty = self.type_name()?;
            let member = self.expect_ident()?;
            let declarations = self.declarators(ty, member, false)?;
            members.extend(declarations);
            let _ = self.eat(";");
        }
        let _ = self.eat(";");
        Ok(CBuffer {
            name,
            register,
            members,
        })
    }

    /// One or more declarators introduced by `ty name`, up to `;`.
    ///
    /// `is_static` is whether the introducing qualifier list carried `static`:
    /// only a `static` global may carry an initializer, since a `cbuffer`-backed
    /// uniform's value comes from the guest, not the source.
    fn declarators(
        &mut self,
        ty: Type,
        first: String,
        is_static: bool,
    ) -> Result<Vec<Declaration>, Diagnostic> {
        let mut out = Vec::new();
        let mut name = first;
        loop {
            let array = self.array_size()?;
            let semantic = self.semantic_clause()?;
            let register = self.register_clause()?;
            // `: packoffset(c0)` is a layout hint this compiler does its own
            // packing for; it is parsed and dropped.
            if self.at_punct(":") {
                self.position += 1;
                drop(self.advance());
                if self.at_punct("(") {
                    self.skip_parenthesised()?;
                }
            }
            let init = if self.at_punct("=") {
                if !is_static {
                    return Err(self.error("an initializer is only supported on a `static` global"));
                }
                self.position += 1;
                Some(self.expression()?)
            } else {
                None
            };
            out.push(Declaration {
                ty: ty.clone(),
                name,
                semantic,
                register,
                array,
                is_static,
                init,
            });
            if !self.eat(",") {
                break;
            }
            name = self.expect_ident()?;
        }
        let _ = self.eat(";");
        Ok(out)
    }

    /// `[N]`, when present.
    fn array_size(&mut self) -> Result<Option<u32>, Diagnostic> {
        if !self.eat("[") {
            return Ok(None);
        }
        let size = match self.peek().clone() {
            Token::Number(Number::Int(value)) if value >= 0 => u32::try_from(value).unwrap_or(0),
            _ => return Err(self.error("an array size must be an integer constant")),
        };
        self.position += 1;
        self.expect("]")?;
        Ok(Some(size))
    }

    /// `: SEMANTIC`, when present.
    fn semantic_clause(&mut self) -> Result<Option<Semantic>, Diagnostic> {
        if !self.at_punct(":") {
            return Ok(None);
        }
        // `: register(…)` is a binding, not a semantic.
        if let Token::Ident(word) = self.peek_at(1)
            && (word == "register" || word == "packoffset")
        {
            return Ok(None);
        }
        self.position += 1;
        let word = self.expect_ident()?;
        Ok(Some(Semantic::parse(&word)))
    }

    /// `: register(b0, space0)`, when present.
    fn register_clause(&mut self) -> Result<Option<Register>, Diagnostic> {
        if !self.at_punct(":")
            || !matches!(self.peek_at(1), Token::Ident(word) if word == "register")
        {
            return Ok(None);
        }
        self.position += 2;
        self.expect("(")?;
        // `b0` lexes as one identifier, so the class letter and the index are
        // split here rather than read as two tokens.
        let name = self.expect_ident()?;
        let mut letters = name.chars();
        let class_letter = letters.next().unwrap_or(' ');
        let digits: String = letters.collect();
        let class = match class_letter {
            'b' => RegisterClass::Buffer,
            'c' => RegisterClass::Constant,
            't' => RegisterClass::Texture,
            's' => RegisterClass::Sampler,
            'u' => RegisterClass::Uav,
            _ => {
                return Err(self.error(format!("unknown register class `{name}`")));
            }
        };
        if digits.is_empty() {
            return Err(self.error(format!("`{name}` names no register index")));
        }
        let index = digits
            .parse::<u32>()
            .map_err(|_| self.error(format!("`{name}` has no register index")))?;
        let mut space = 0;
        if self.eat(",") {
            if self.at_ident("space") {
                self.position += 1;
            }
            if let Token::Number(Number::Int(value)) = self.peek().clone() {
                self.position += 1;
                space = u32::try_from(value).unwrap_or(0);
            }
        }
        self.expect(")")?;
        Ok(Some(Register {
            class,
            index,
            space,
        }))
    }

    /// `( params ) : SEMANTIC { body }`, for the name and return type already
    /// read.
    fn function(&mut self, ret: Type, name: String) -> Result<Function, Diagnostic> {
        self.expect("(")?;
        let mut params = Vec::new();
        if !self.at_punct(")") {
            loop {
                // `in`/`out`/`inout` and the storage qualifiers are accepted
                // and dropped: every parameter this compiler lowers is an input.
                while self.at_ident("in")
                    || self.at_ident("out")
                    || self.at_ident("inout")
                    || self.at_ident("uniform")
                    || self.at_ident("const")
                {
                    self.position += 1;
                }
                let ty = self.type_name()?;
                let param_name = self.expect_ident()?;
                let semantic = self.semantic_clause()?;
                params.push(Parameter {
                    ty,
                    name: param_name,
                    semantic,
                });
                if !self.eat(",") {
                    break;
                }
            }
        }
        self.expect(")")?;
        let ret_semantic = self.semantic_clause()?;
        let body = self.block()?;
        Ok(Function {
            name,
            ret,
            ret_semantic,
            params,
            body,
        })
    }

    // ── types ───────────────────────────────────────────────────────────────

    /// A type name, including the `<T>` of a typed buffer, which is dropped.
    fn type_name(&mut self) -> Result<Type, Diagnostic> {
        let word = self.expect_ident()?;
        let ty = self.resolve_type(&word)?;
        if self.at_punct("<") {
            // The element type only affects the stride, which is 16 bytes for
            // every `struct`-shaped element this compiler emits, so the
            // parameter list is skipped and the object keeps its own shape.
            self.skip_angle_brackets()?;
        }
        Ok(ty)
    }

    /// Resolve one type word.
    fn resolve_type(&mut self, word: &str) -> Result<Type, Diagnostic> {
        if let Some(ty) = builtin_scalar(word) {
            return Ok(ty);
        }
        if let Some(ty) = builtin_vector_or_matrix(word) {
            return Ok(ty);
        }
        if let Some(object) = builtin_object(word) {
            return Ok(Type::Object(object));
        }
        if self.structs.iter().any(|name| name == word) {
            return Ok(Type::Struct(word.to_string()));
        }
        Err(self.error(format!("unknown type `{word}`")))
    }

    fn skip_angle_brackets(&mut self) -> Result<(), Diagnostic> {
        let mut depth = 0usize;
        loop {
            match self.advance() {
                Token::Punct("<") => depth = depth.saturating_add(1),
                Token::Punct(">") => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Ok(());
                    }
                }
                Token::End => return Err(self.error("unterminated type argument list")),
                _ => {}
            }
        }
    }

    fn skip_parenthesised(&mut self) -> Result<(), Diagnostic> {
        self.expect("(")?;
        let mut depth = 1usize;
        loop {
            match self.advance() {
                Token::Punct("(") => depth = depth.saturating_add(1),
                Token::Punct(")") => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Ok(());
                    }
                }
                Token::End => return Err(self.error("unterminated parenthesis")),
                _ => {}
            }
        }
    }

    // ── statements ──────────────────────────────────────────────────────────

    /// `{ … }`.
    fn block(&mut self) -> Result<Vec<Stmt>, Diagnostic> {
        self.nesting = self.nesting.saturating_add(1);
        if self.nesting > MAX_NESTING {
            return Err(self.error("statements nested deeper than 128 levels"));
        }
        self.expect("{")?;
        let mut body = Vec::new();
        while !self.eat("}") {
            if matches!(self.peek(), Token::End) {
                return Err(self.error("unterminated block"));
            }
            body.push(self.statement()?);
        }
        self.nesting = self.nesting.saturating_sub(1);
        Ok(body)
    }

    /// One statement.
    fn statement(&mut self) -> Result<Stmt, Diagnostic> {
        if self.eat(";") {
            return Ok(Stmt::Block(Vec::new()));
        }
        if self.at_punct("{") {
            return Ok(Stmt::Block(self.block()?));
        }
        if self.at_ident("if") {
            self.position += 1;
            self.expect("(")?;
            let cond = self.expression()?;
            self.expect(")")?;
            let then_body = self.statement_body()?;
            let else_body = if self.at_ident("else") {
                self.position += 1;
                self.statement_body()?
            } else {
                Vec::new()
            };
            return Ok(Stmt::If {
                cond,
                then_body,
                else_body,
            });
        }
        if self.at_ident("for") {
            self.position += 1;
            self.expect("(")?;
            let init = if self.eat(";") {
                None
            } else {
                Some(Box::new(self.simple_statement()?))
            };
            let cond = if self.at_punct(";") {
                None
            } else {
                Some(self.expression()?)
            };
            self.expect(";")?;
            let step = if self.at_punct(")") {
                None
            } else {
                Some(Box::new(self.simple_statement()?))
            };
            self.expect(")")?;
            let body = self.statement_body()?;
            return Ok(Stmt::For {
                init,
                cond,
                step,
                body,
            });
        }
        if self.at_ident("while") {
            self.position += 1;
            self.expect("(")?;
            let cond = self.expression()?;
            self.expect(")")?;
            let body = self.statement_body()?;
            return Ok(Stmt::While { cond, body });
        }
        if self.at_ident("do") {
            self.position += 1;
            let body = self.statement_body()?;
            if !self.at_ident("while") {
                return Err(self.error("expected `while` after a `do` block"));
            }
            self.position += 1;
            self.expect("(")?;
            let cond = self.expression()?;
            self.expect(")")?;
            let _ = self.eat(";");
            return Ok(Stmt::DoWhile { body, cond });
        }
        if self.at_ident("return") {
            self.position += 1;
            if self.eat(";") {
                return Ok(Stmt::Return(None));
            }
            let value = self.expression()?;
            self.expect(";")?;
            return Ok(Stmt::Return(Some(value)));
        }
        if self.at_ident("discard") {
            self.position += 1;
            let _ = self.eat(";");
            return Ok(Stmt::Discard);
        }
        if self.at_ident("break") {
            self.position += 1;
            let _ = self.eat(";");
            return Ok(Stmt::Break);
        }
        if self.at_ident("continue") {
            self.position += 1;
            let _ = self.eat(";");
            return Ok(Stmt::Continue);
        }
        // Attribute prefixes on a statement (`[unroll]`, `[branch]`).
        while self.at_punct("[") {
            self.skip_bracket_attribute()?;
        }
        if self.at_ident("switch") {
            return Err(self.error("`switch` is not supported"));
        }
        self.simple_statement()
    }

    /// The body of an `if`/`for`/`while`: one statement.
    fn statement_body(&mut self) -> Result<Vec<Stmt>, Diagnostic> {
        if self.at_punct("{") {
            return self.block();
        }
        // A `[unroll]`-style attribute may also sit before a loop body.
        while self.at_punct("[") {
            self.skip_bracket_attribute()?;
        }
        Ok(vec![self.statement()?])
    }

    /// One `[attribute]`, returning `numthreads`' sizes when it is that.
    fn attribute(&mut self) -> Result<Option<[u32; 3]>, Diagnostic> {
        self.expect("[")?;
        let word = self.expect_ident()?;
        let mut threads = None;
        if word == "numthreads" && self.at_punct("(") {
            self.position += 1;
            let mut sizes = [1u32; 3];
            for slot in &mut sizes {
                match self.peek().clone() {
                    Token::Number(Number::Int(value)) if value >= 0 => {
                        self.position += 1;
                        *slot = u32::try_from(value).unwrap_or(1).max(1);
                    }
                    _ => return Err(self.error("`numthreads` needs three integers")),
                }
                let _ = self.eat(",");
            }
            self.expect(")")?;
            threads = Some(sizes);
        } else if self.at_punct("(") {
            self.skip_parenthesised()?;
        }
        self.expect("]")?;
        Ok(threads)
    }

    fn skip_bracket_attribute(&mut self) -> Result<(), Diagnostic> {
        self.expect("[")?;
        let mut depth = 1usize;
        loop {
            match self.advance() {
                Token::Punct("[") => depth = depth.saturating_add(1),
                Token::Punct("]") => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Ok(());
                    }
                }
                Token::End => return Err(self.error("unterminated attribute")),
                _ => {}
            }
        }
    }

    /// A statement with no trailing construct: a declaration, an assignment or
    /// an expression.
    fn simple_statement(&mut self) -> Result<Stmt, Diagnostic> {
        // A declaration: `<type> <name>` with a type this compiler knows.
        if let Token::Ident(word) = self.peek().clone()
            && self.is_type_word(&word)
            && matches!(self.peek_at(1), Token::Ident(_))
            && !matches!(self.peek_at(2), Token::Punct("("))
        {
            while self.at_ident("static") || self.at_ident("const") || self.at_ident("uniform") {
                self.position += 1;
            }
            let ty = self.type_name()?;
            let name = self.expect_ident()?;
            let array = self.array_size()?;
            if array.is_some() {
                return Err(self.error("local arrays are not supported"));
            }
            // A local's own semantic names nothing a program chunk records;
            // the function's return and parameter semantics are what carry.
            drop(self.semantic_clause()?);
            let init = if self.eat("=") {
                Some(self.expression()?)
            } else {
                None
            };
            self.expect(";")?;
            return Ok(Stmt::Decl { ty, name, init });
        }
        let target = self.expression()?;
        let op = if self.at_punct("=") {
            self.position += 1;
            None
        } else if let Token::Punct(punct) = self.peek().clone()
            && matches!(punct, "+=" | "-=" | "*=" | "/=")
        {
            self.position += 1;
            Some(match punct {
                "+=" => BinOp::Add,
                "-=" => BinOp::Sub,
                "*=" => BinOp::Mul,
                _ => BinOp::Div,
            })
        } else {
            self.expect(";")?;
            return Ok(Stmt::Expr(target));
        };
        let value = self.expression()?;
        self.expect(";")?;
        Ok(Stmt::Assign { target, op, value })
    }

    /// Whether `word` opens a type name.
    fn is_type_word(&self, word: &str) -> bool {
        builtin_scalar(word).is_some()
            || builtin_vector_or_matrix(word).is_some()
            || builtin_object(word).is_some()
            || self.structs.iter().any(|name| name == word)
    }

    // ── expressions ─────────────────────────────────────────────────────────

    fn expression(&mut self) -> Result<Expr, Diagnostic> {
        self.ternary()
    }

    fn ternary(&mut self) -> Result<Expr, Diagnostic> {
        let cond = self.logical_or()?;
        if !self.eat("?") {
            return Ok(cond);
        }
        let yes = self.expression()?;
        self.expect(":")?;
        let no = self.expression()?;
        Ok(Expr::Ternary(Box::new(cond), Box::new(yes), Box::new(no)))
    }

    fn logical_or(&mut self) -> Result<Expr, Diagnostic> {
        let mut left = self.logical_and()?;
        while self.eat("||") {
            let right = self.logical_and()?;
            left = Expr::Binary(BinOp::Or, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn logical_and(&mut self) -> Result<Expr, Diagnostic> {
        let mut left = self.bit_or()?;
        while self.eat("&&") {
            let right = self.bit_or()?;
            left = Expr::Binary(BinOp::And, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn bit_or(&mut self) -> Result<Expr, Diagnostic> {
        let mut left = self.bit_xor()?;
        while self.eat("|") {
            let right = self.bit_xor()?;
            left = Expr::Binary(BinOp::BitOr, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn bit_xor(&mut self) -> Result<Expr, Diagnostic> {
        let mut left = self.bit_and()?;
        while self.eat("^") {
            let right = self.bit_and()?;
            left = Expr::Binary(BinOp::BitXor, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn bit_and(&mut self) -> Result<Expr, Diagnostic> {
        let mut left = self.equality()?;
        while self.eat("&") {
            let right = self.equality()?;
            left = Expr::Binary(BinOp::BitAnd, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn equality(&mut self) -> Result<Expr, Diagnostic> {
        let mut left = self.relational()?;
        loop {
            let op = if self.eat("==") {
                BinOp::Equal
            } else if self.eat("!=") {
                BinOp::NotEqual
            } else {
                return Ok(left);
            };
            let right = self.relational()?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
    }

    fn relational(&mut self) -> Result<Expr, Diagnostic> {
        let mut left = self.shift()?;
        loop {
            let op = if self.eat("<=") {
                BinOp::LessEqual
            } else if self.eat(">=") {
                BinOp::GreaterEqual
            } else if self.eat("<") {
                BinOp::Less
            } else if self.eat(">") {
                BinOp::Greater
            } else {
                return Ok(left);
            };
            let right = self.shift()?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
    }

    fn shift(&mut self) -> Result<Expr, Diagnostic> {
        let mut left = self.additive()?;
        loop {
            let op = if self.eat("<<") {
                BinOp::ShiftLeft
            } else if self.eat(">>") {
                BinOp::ShiftRight
            } else {
                return Ok(left);
            };
            let right = self.additive()?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
    }

    fn additive(&mut self) -> Result<Expr, Diagnostic> {
        let mut left = self.multiplicative()?;
        loop {
            let op = if self.eat("+") {
                BinOp::Add
            } else if self.eat("-") {
                BinOp::Sub
            } else {
                return Ok(left);
            };
            let right = self.multiplicative()?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
    }

    fn multiplicative(&mut self) -> Result<Expr, Diagnostic> {
        let mut left = self.unary()?;
        loop {
            let op = if self.eat("*") {
                BinOp::Mul
            } else if self.eat("/") {
                BinOp::Div
            } else if self.eat("%") {
                BinOp::Modulo
            } else {
                return Ok(left);
            };
            let right = self.unary()?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
    }

    fn unary(&mut self) -> Result<Expr, Diagnostic> {
        if self.eat("-") {
            let value = self.unary()?;
            return Ok(Expr::Unary(UnOp::Negate, Box::new(value)));
        }
        if self.eat("+") {
            let value = self.unary()?;
            return Ok(Expr::Unary(UnOp::Plus, Box::new(value)));
        }
        if self.eat("!") {
            let value = self.unary()?;
            return Ok(Expr::Unary(UnOp::Not, Box::new(value)));
        }
        if self.eat("~") {
            let value = self.unary()?;
            return Ok(Expr::Unary(UnOp::BitNot, Box::new(value)));
        }
        if self.eat("++") {
            let value = self.unary()?;
            return Ok(Expr::Increment(Box::new(value), 1));
        }
        if self.eat("--") {
            let value = self.unary()?;
            return Ok(Expr::Increment(Box::new(value), -1));
        }
        // A cast: `(float3)x`, but not `(a + b) * c`.
        if self.at_punct("(")
            && let Token::Ident(word) = self.peek_at(1).clone()
            && self.is_type_word(&word)
            && matches!(self.peek_at(2), Token::Punct(")"))
        {
            self.position += 2;
            let ty = self.type_name()?;
            self.expect(")")?;
            let value = self.unary()?;
            return Ok(Expr::Cast(ty, Box::new(value)));
        }
        self.postfix()
    }

    fn postfix(&mut self) -> Result<Expr, Diagnostic> {
        let mut value = self.primary()?;
        loop {
            if self.eat(".") {
                let field = self.expect_ident()?;
                if self.at_punct("(") {
                    let arguments = self.arguments()?;
                    value = Expr::Method(Box::new(value), field, arguments);
                } else {
                    value = Expr::Field(Box::new(value), field);
                }
                continue;
            }
            if self.eat("[") {
                let index = self.expression()?;
                self.expect("]")?;
                value = Expr::Index(Box::new(value), Box::new(index));
                continue;
            }
            if self.at_punct("++") || self.at_punct("--") {
                let increment = self.at_punct("++");
                self.position += 1;
                value = Expr::Increment(Box::new(value), i64::from(increment));
                continue;
            }
            return Ok(value);
        }
    }

    fn primary(&mut self) -> Result<Expr, Diagnostic> {
        match self.peek().clone() {
            Token::Number(number) => {
                self.position += 1;
                Ok(match number {
                    Number::Int(value) => Expr::Int(value),
                    Number::Float(value) => Expr::Float(value),
                })
            }
            Token::Ident(word) => {
                self.position += 1;
                match word.as_str() {
                    "true" => Ok(Expr::Bool(true)),
                    "false" => Ok(Expr::Bool(false)),
                    _ => {
                        if self.at_punct("(") {
                            let arguments = self.arguments()?;
                            Ok(Expr::Call(word, arguments))
                        } else {
                            Ok(Expr::Ident(word))
                        }
                    }
                }
            }
            Token::Punct("(") => {
                self.position += 1;
                let value = self.expression()?;
                self.expect(")")?;
                Ok(value)
            }
            Token::End => Err(self.error("unexpected end of file")),
            other => Err(self.error(format!("unexpected {other:?}"))),
        }
    }

    /// `( a, b )`.
    fn arguments(&mut self) -> Result<Vec<Expr>, Diagnostic> {
        self.expect("(")?;
        let mut arguments = Vec::new();
        if !self.at_punct(")") {
            loop {
                arguments.push(self.expression()?);
                if !self.eat(",") {
                    break;
                }
            }
        }
        self.expect(")")?;
        Ok(arguments)
    }
}

/// Resolve a type word: a scalar, a vector/matrix, or a resource object.
///
/// This is what tells a constructor (`float3(1, 2, 3)`) from a call.
pub(super) fn builtin_type(word: &str) -> Option<Type> {
    builtin_scalar(word)
        .or_else(|| builtin_vector_or_matrix(word))
        .or_else(|| builtin_object(word).map(Type::Object))
}

/// `void`, `bool`, `int`, `uint`, and the float spellings HLSL accepts.
fn builtin_scalar(word: &str) -> Option<Type> {
    Some(match word {
        "void" => Type::Void,
        "bool" => Type::Scalar(Scalar::Bool),
        "int" | "dword" | "min16int" => Type::Scalar(Scalar::Int),
        "uint" | "min16uint" => Type::Scalar(Scalar::Uint),
        // `half`, `double` and the 16-bit floats all lower to `float` here: a
        // Metal target has no 16-bit ALU contract WIE promises, and narrowing
        // would change results.
        "float" | "half" | "double" | "min16float" | "min10float" => Type::Scalar(Scalar::Float),
        _ => return None,
    })
}

/// `float3`, `int2`, `uint4`, `bool2`, and the `RxC` matrix spellings.
fn builtin_vector_or_matrix(word: &str) -> Option<Type> {
    let (scalar, rest) = [
        ("bool", Scalar::Bool),
        ("int", Scalar::Int),
        ("uint", Scalar::Uint),
        ("float", Scalar::Float),
        ("half", Scalar::Float),
        ("double", Scalar::Float),
    ]
    .into_iter()
    .find_map(|(prefix, scalar)| {
        word.strip_prefix(prefix)
            .map(|rest| (scalar, rest.to_string()))
    })?;
    if rest.len() == 1 {
        let lanes = rest.parse::<u8>().ok()?;
        return (2..=4)
            .contains(&lanes)
            .then_some(Type::Vector(scalar, lanes));
    }
    let (rows, columns) = rest.split_once('x')?;
    let rows = rows.parse::<u8>().ok()?;
    let columns = columns.parse::<u8>().ok()?;
    if !(1..=4).contains(&rows) || !(1..=4).contains(&columns) {
        return None;
    }
    Some(Type::Matrix(scalar, rows, columns))
}

/// The resource object spellings.
fn builtin_object(word: &str) -> Option<Object> {
    let texture = |dimensions: u8, cube: bool, arrayed: bool, read_write: bool| Object::Texture {
        dimensions,
        cube,
        arrayed,
        read_write,
    };
    Some(match word {
        "Texture1D" => texture(1, false, false, false),
        "Texture2D" => texture(2, false, false, false),
        "Texture3D" => texture(3, false, false, false),
        "TextureCube" => texture(2, true, false, false),
        "Texture1DArray" => texture(1, false, true, false),
        "Texture2DArray" => texture(2, false, true, false),
        "TextureCubeArray" => texture(2, true, true, false),
        "RWTexture1D" => texture(1, false, false, true),
        "RWTexture2D" => texture(2, false, false, true),
        "RWTexture3D" => texture(3, false, false, true),
        "SamplerState" | "SamplerComparisonState" => Object::Sampler {
            legacy: LegacyShape::SamplerState,
        },
        "sampler" | "sampler2D" => Object::Sampler {
            legacy: LegacyShape::Tex2d,
        },
        "sampler1D" => Object::Sampler {
            legacy: LegacyShape::Tex1d,
        },
        "sampler3D" => Object::Sampler {
            legacy: LegacyShape::Tex3d,
        },
        "samplerCUBE" => Object::Sampler {
            legacy: LegacyShape::Cube,
        },
        "Buffer" => Object::Buffer {
            structured: false,
            raw: false,
            read_write: false,
        },
        "RWBuffer" => Object::Buffer {
            structured: false,
            raw: false,
            read_write: true,
        },
        "StructuredBuffer" | "AppendStructuredBuffer" => Object::Buffer {
            structured: true,
            raw: false,
            read_write: false,
        },
        "RWStructuredBuffer" | "ConsumeStructuredBuffer" => Object::Buffer {
            structured: true,
            raw: false,
            read_write: true,
        },
        "ByteAddressBuffer" => Object::Buffer {
            structured: false,
            raw: true,
            read_write: false,
        },
        "RWByteAddressBuffer" => Object::Buffer {
            structured: false,
            raw: true,
            read_write: true,
        },
        _ => return None,
    })
}
