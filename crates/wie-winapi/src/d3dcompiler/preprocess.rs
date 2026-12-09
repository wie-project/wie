//! The HLSL preprocessor: directives, macros and `#include`.
//!
//! # Shape
//!
//! The preprocessor is textual: it consumes source lines and produces the text
//! the lexer reads. That is the same division `d3dcompiler` documents — a
//! `#define` replacement is not required to be a well-formed expression until
//! the parser sees where it landed — and it is what makes `D3DPreprocess`
//! (whose whole contract is *text* out) and `D3DCompile` share one
//! implementation instead of two parsers that disagree.
//!
//! Supported directives: `#define` (object-like and function-like), `#undef`,
//! `#if` / `#ifdef` / `#ifndef` / `#elif` / `#else` / `#endif`, `#include`,
//! `#line`, `#error`, and `#pragma` (parsed and ignored, which is what every
//! `#pragma pack`/`warning` in real HLSL expects from a compiler that has
//! nothing to pack).
//!
//! # Line numbers survive
//!
//! Diagnostics name the guest's own lines, so the output carries `#line N "file"`
//! markers: one before an `#include`d file's text, one after it restoring the
//! includer's numbering. The lexer honours them, which is why an error inside an
//! included header still points into that header.
//!
//! # `#include`
//!
//! Inclusion goes through [`Include`], the seam the handler fills from the
//! bottle's volume map (the same lookup `D3DReadFileToBlob` and
//! `D3DCompileFromFile` use). A guest-supplied `ID3DInclude` cannot be called
//! from inside the preprocessor's single pass — a handler cannot re-enter guest
//! code synchronously — so a custom implementation is answered by the standard
//! file lookup instead. `D3D_COMPILE_STANDARD_FILE_INCLUDE`, the sentinel that
//! asks for exactly that behaviour, is therefore the case WIE implements
//! exactly.

use std::collections::HashSet;

use super::diag::Diagnostic;

/// Cap on nesting: `#include` depth, and separately macro expansion depth.
const MAX_DEPTH: usize = 32;
/// Cap on the preprocessed text, in bytes.
const MAX_OUTPUT: usize = 16 * 1024 * 1024;
/// Cap on the directives one translation unit may contain.
const MAX_DIRECTIVES: usize = 1 << 16;

/// Resolves `#include` requests to file text.
pub(super) trait Include {
    /// The text of `requested`, as included from `from` (the including file, or
    /// `None` for the entry source).
    ///
    /// # Errors
    ///
    /// The message a diagnostic reports: a missing file, a path outside every
    /// mounted volume, or an unreadable one.
    fn open(&mut self, requested: &str, from: Option<&str>) -> Result<String, String>;
}

/// One `#define`d macro.
#[derive(Clone, Debug)]
struct Macro {
    name: String,
    /// `Some(params)` for a function-like macro.
    params: Option<Vec<String>>,
    body: String,
}

/// One open `#if` nesting level.
#[derive(Clone, Copy, Debug)]
struct Conditional {
    /// Whether the enclosing level was active, so this one can be.
    parent_active: bool,
    /// Whether the branch currently being read is emitting.
    active: bool,
    /// Whether any branch of this `#if` has been taken yet.
    taken: bool,
    /// Whether `#else` has been seen (a second one is an error).
    seen_else: bool,
}

impl Conditional {
    /// Whether text at this level is being emitted at all.
    const fn emitting(self) -> bool {
        self.parent_active && self.active
    }
}

/// The preprocessor's state.
struct Preprocessor<'a> {
    macros: Vec<Macro>,
    include: Option<&'a mut dyn Include>,
    /// Names currently being expanded, which stops `#define A A` from looping.
    expanding: HashSet<String>,
    /// The `#if` stack.
    conditionals: Vec<Conditional>,
    /// Current file, for diagnostics and `#line`.
    file: String,
    /// Current line, 1-based.
    line: u32,
    output: String,
    directives: usize,
    depth: usize,
}

/// Preprocess `source`.
///
/// `macros` are the caller's `D3D_SHADER_MACRO` entries: `(name, definition)`,
/// where an empty definition defines the name as an empty replacement list (what
/// a NULL `Definition` means to `d3dcompiler`).
///
/// # Errors
///
/// An unknown directive, an unbalanced `#if`, a malformed macro, an unreadable
/// `#include`, a `#error`, or a source over the size caps.
pub(super) fn preprocess(
    source: &str,
    file: &str,
    macros: &[(String, String)],
    include: Option<&mut dyn Include>,
) -> Result<String, Diagnostic> {
    let mut preprocessor = Preprocessor {
        macros: macros
            .iter()
            .map(|(name, body)| Macro {
                name: name.clone(),
                params: None,
                body: body.clone(),
            })
            .collect(),
        include,
        expanding: HashSet::new(),
        conditionals: Vec::new(),
        file: file.to_string(),
        line: 1,
        output: String::new(),
        directives: 0,
        depth: 0,
    };
    preprocessor.run(source, file)?;
    Ok(preprocessor.output)
}

impl Preprocessor<'_> {
    /// Preprocess one file's text.
    fn run(&mut self, source: &str, file: &str) -> Result<(), Diagnostic> {
        if self.depth >= MAX_DEPTH {
            return Err(self.error(format!(
                "`#include` nesting deeper than {MAX_DEPTH} levels"
            )));
        }
        self.depth = self.depth.saturating_add(1);
        let outer_file = std::mem::replace(&mut self.file, file.to_string());
        self.output.push_str(&format!("#line 1 \"{file}\"\n"));
        // `\r\n` and `\r` both end a line, as in `d3dcompiler`.
        let mut line_number = 0u32;
        for raw in source.split_inclusive('\n') {
            let line = raw.trim_end_matches(['\n', '\r']);
            line_number = line_number.saturating_add(1);
            self.line = line_number;
            self.line(line)?;
        }
        self.depth = self.depth.saturating_sub(1);
        self.file = outer_file;
        if self.depth == 0 {
            self.output.push_str(&format!("#line 1 \"{}\"\n", self.file));
        } else {
            // Restore the includer's numbering: the `#include` line already
            // counted, so the includer continues on the next line.
            self.output
                .push_str(&format!("#line {} \"{}\"\n", self.line + 1, self.file));
        }
        Ok(())
    }

    /// Check whether the innermost `#if` level is emitting.
    fn emitting(&self) -> bool {
        self.conditionals.last().is_none_or(|frame| frame.emitting())
    }

    /// One source line: a directive, or text to expand and emit.
    fn line(&mut self, line: &str) -> Result<(), Diagnostic> {
        let trimmed = line.trim_start();
        if let Some(directive) = trimmed.strip_prefix('#') {
            self.directives = self.directives.saturating_add(1);
            if self.directives > MAX_DIRECTIVES {
                return Err(self.error("more than 65536 preprocessor directives"));
            }
            return self.directive(directive.trim_start());
        }
        if !self.emitting() {
            // A skipped branch still has to keep the output's line numbering, so
            // an empty line takes its place.
            self.output.push('\n');
            return Ok(());
        }
        let expanded = self.expand(line, 0)?;
        self.output.push_str(&expanded);
        self.output.push('\n');
        if self.output.len() > MAX_OUTPUT {
            self.output.truncate(MAX_OUTPUT);
            return Err(self.error("preprocessed output exceeds 16 MiB"));
        }
        Ok(())
    }

    /// One directive, its `#` already stripped.
    fn directive(&mut self, directive: &str) -> Result<(), Diagnostic> {
        let (name, rest) = split_word(directive);
        match name {
            "if" => {
                let value = self.eval_conditional(rest)?;
                self.open_conditional(value != 0)
            }
            "ifdef" => {
                let symbol = split_word(rest).0.to_string();
                self.open_conditional(self.lookup_macro(&symbol).is_some())
            }
            "ifndef" => {
                let symbol = split_word(rest).0.to_string();
                self.open_conditional(self.lookup_macro(&symbol).is_none())
            }
            "elif" => {
                let Some(frame) = self.conditionals.last().copied() else {
                    return Err(self.error("`#elif` without `#if`"));
                };
                if frame.seen_else {
                    return Err(self.error("`#elif` after `#else`"));
                }
                let take = frame.parent_active && !frame.taken;
                let value = if take {
                    self.eval_conditional(rest)? != 0
                } else {
                    false
                };
                if let Some(frame) = self.conditionals.last_mut() {
                    frame.active = value;
                    frame.taken = frame.taken || value;
                }
                Ok(())
            }
            "else" => {
                let Some(frame) = self.conditionals.last_mut() else {
                    return Err(self.error("`#else` without `#if`"));
                };
                if frame.seen_else {
                    return Err(self.error("`#else` after `#else`"));
                }
                frame.active = frame.parent_active && !frame.taken;
                frame.taken = true;
                frame.seen_else = true;
                Ok(())
            }
            "endif" => {
                if self.conditionals.pop().is_none() {
                    return Err(self.error("`#endif` without `#if`"));
                }
                Ok(())
            }
            "define" => {
                if !self.emitting() {
                    return Ok(());
                }
                self.define(rest)
            }
            "undef" => {
                if !self.emitting() {
                    return Ok(());
                }
                let symbol = split_word(rest).0.to_string();
                self.macros.retain(|entry| entry.name != symbol);
                Ok(())
            }
            "include" => {
                if !self.emitting() {
                    return Ok(());
                }
                self.include(rest)
            }
            "line" => {
                let (token, _) = split_word(rest);
                let file = self.file.clone();
                let line = token.parse::<u32>().unwrap_or(0);
                if line > 0 {
                    self.output
                        .push_str(&format!("#line {line} \"{file}\"\n"));
                }
                Ok(())
            }
            "error" => {
                if !self.emitting() {
                    return Ok(());
                }
                Err(self.error(format!("#error {}", rest.trim())))
            }
            // `#pragma`, `#warning`, and any other directive this compiler has
            // nothing to do for: parsed, and deliberately not an error.
            _ => Ok(()),
        }
    }

    /// Push one `#if` level.
    fn open_conditional(&mut self, value: bool) -> Result<(), Diagnostic> {
        if self.conditionals.len() >= MAX_DEPTH {
            return Err(self.error("`#if` nesting deeper than 32 levels"));
        }
        let parent_active = self.emitting();
        self.conditionals.push(Conditional {
            parent_active,
            active: value,
            taken: value,
            seen_else: false,
        });
        Ok(())
    }

    /// `#define NAME body` or `#define NAME(a, b) body`.
    fn define(&mut self, rest: &str) -> Result<(), Diagnostic> {
        let (name, after) = split_word(rest);
        if name.is_empty() {
            return Err(self.error("`#define` without a name"));
        }
        // A function-like macro's `(` must follow the name with no space.
        let params = if after.starts_with('(') {
            let close = after.find(')').ok_or_else(|| self.error("unterminated macro parameter list"))?;
            let list = after.get(1..close).unwrap_or("");
            let params = list
                .split(',')
                .map(str::trim)
                .filter(|param| !param.is_empty())
                .map(str::to_string)
                .collect();
            Some((params, after.get(close + 1..).unwrap_or("")))
        } else {
            None
        };
        let (params, body) = match params {
            Some((params, body)) => (Some(params), body.trim_start().to_string()),
            None => (None, after.trim_start().to_string()),
        };
        let macro_entry = Macro {
            name: name.to_string(),
            params,
            body,
        };
        self.macros.retain(|entry| entry.name != macro_entry.name);
        self.macros.push(macro_entry);
        Ok(())
    }

    /// `#include "name"` or `#include <name>`, or `#include MACRO`.
    fn include(&mut self, rest: &str) -> Result<(), Diagnostic> {
        let argument = rest.trim();
        let requested = if let Some(name) = argument.strip_prefix('"') {
            name.split('"').next().unwrap_or("").to_string()
        } else if let Some(name) = argument.strip_prefix('<') {
            name.split('>').next().unwrap_or("").to_string()
        } else {
            // A macro that expands to `"name"` or `<name>`.
            self.expand(argument, 0)?.trim().to_string()
        };
        let requested = if let Some(name) = requested.strip_prefix('"') {
            name.split('"').next().unwrap_or("").to_string()
        } else if let Some(name) = requested.strip_prefix('<') {
            name.split('>').next().unwrap_or("").to_string()
        } else {
            requested
        };
        if requested.is_empty() {
            return Err(self.error("`#include` without a file name"));
        }
        let from = self.file.clone();
        let Some(include) = self.include.as_mut() else {
            return Err(self.error(format!(
                "`#include \"{requested}\"` with no include resolver"
            )));
        };
        let text = include
            .open(&requested, Some(&from))
            .map_err(|message| self.error(message))?;
        self.run(&text, &requested)
    }

    /// The macro named `name`, if one is defined.
    fn lookup_macro(&self, name: &str) -> Option<&Macro> {
        self.macros.iter().find(|entry| entry.name == name)
    }

    /// Expand every macro reference in `text`, to a bounded depth.
    fn expand(&mut self, text: &str, depth: usize) -> Result<String, Diagnostic> {
        if depth > MAX_DEPTH {
            return Err(self.error(format!(
                "macro expansion deeper than {MAX_DEPTH} levels"
            )));
        }
        let mut out = String::with_capacity(text.len());
        let bytes = text.as_bytes();
        let mut index = 0usize;
        while index < bytes.len() {
            let Some(&byte) = bytes.get(index) else {
                break;
            };
            if !(byte.is_ascii_alphabetic() || byte == b'_') {
                out.push(char::from(byte));
                index = index.saturating_add(1);
                continue;
            }
            let start = index;
            while bytes
                .get(index)
                .is_some_and(|next| next.is_ascii_alphanumeric() || *next == b'_')
            {
                index = index.saturating_add(1);
            }
            let word = text.get(start..index).unwrap_or("");
            let Some(entry) = self.lookup_macro(word).cloned() else {
                out.push_str(word);
                continue;
            };
            if self.expanding.contains(word) {
                out.push_str(word);
                continue;
            }
            match entry.params {
                None => {
                    self.expanding.insert(word.to_string());
                    let expanded = self.expand(&entry.body, depth.saturating_add(1))?;
                    self.expanding.remove(word);
                    out.push_str(&expanded);
                }
                Some(params) => {
                    let open = skip_ascii_whitespace(bytes, index);
                    if bytes.get(open) != Some(&b'(') {
                        // A function-like macro's name without a call is just a
                        // name; C leaves it alone and so does this.
                        out.push_str(word);
                        continue;
                    }
                    let (arguments, next) = split_arguments(text, open)?;
                    index = next;
                    let substituted = substitute(&entry.body, &params, &arguments);
                    self.expanding.insert(word.to_string());
                    let expanded = self.expand(&substituted, depth.saturating_add(1))?;
                    self.expanding.remove(word);
                    out.push_str(&expanded);
                }
            }
        }
        Ok(out)
    }

    /// Evaluate a `#if`/`#elif` expression to an integer.
    fn eval_conditional(&mut self, expression: &str) -> Result<i64, Diagnostic> {
        // `defined X` / `defined(X)` must be resolved before macro expansion,
        // or an undefined name would expand to nothing and change the answer.
        let resolved = self.resolve_defined(expression)?;
        let expanded = self.expand(&resolved, 0)?;
        let tokens = condition_tokens(&expanded);
        let mut cursor = ConditionParser {
            tokens: &tokens,
            position: 0,
        };
        let value = cursor.parse().map_err(|message| self.error(message))?;
        if cursor.position < tokens.len() {
            return Err(self.error("trailing tokens in a `#if` expression"));
        }
        Ok(value)
    }

    /// Replace every `defined NAME` / `defined(NAME)` with `1` or `0`.
    fn resolve_defined(&mut self, expression: &str) -> Result<String, Diagnostic> {
        let mut out = String::with_capacity(expression.len());
        let bytes = expression.as_bytes();
        let mut index = 0usize;
        while index < bytes.len() {
            let Some(&byte) = bytes.get(index) else {
                break;
            };
            if !(byte.is_ascii_alphabetic() || byte == b'_') {
                out.push(char::from(byte));
                index = index.saturating_add(1);
                continue;
            }
            let start = index;
            while bytes
                .get(index)
                .is_some_and(|next| next.is_ascii_alphanumeric() || *next == b'_')
            {
                index = index.saturating_add(1);
            }
            let word = expression.get(start..index).unwrap_or("");
            if word != "defined" {
                out.push_str(word);
                continue;
            }
            let open = skip_ascii_whitespace(bytes, index);
            let (symbol, next) = if bytes.get(open) == Some(&b'(') {
                let close = expression
                    .get(open..)
                    .and_then(|rest| rest.find(')'))
                    .map(|offset| open + offset)
                    .ok_or_else(|| self.error("unterminated `defined(`"))?;
                let symbol = expression
                    .get(open + 1..close)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                (symbol, close + 1)
            } else {
                let (symbol, rest) = split_word(expression.get(open..).unwrap_or(""));
                let symbol = symbol.to_string();
                (symbol, expression.len().saturating_sub(rest.len()))
            };
            index = next;
            out.push(if self.lookup_macro(&symbol).is_some() {
                '1'
            } else {
                '0'
            });
        }
        Ok(out)
    }

    /// A diagnostic at the current file and line.
    fn error(&self, message: impl Into<String>) -> Diagnostic {
        Diagnostic::new(self.file.clone(), self.line, 1, message)
    }
}

/// Split off the first whitespace-delimited word, returning it and the rest.
fn split_word(text: &str) -> (&str, &str) {
    let trimmed = text.trim_start();
    let end = trimmed
        .find(|byte: char| !(byte.is_ascii_alphanumeric() || byte == '_'))
        .unwrap_or(trimmed.len());
    let (word, rest) = trimmed.split_at(end);
    (word, rest)
}

/// The first index at or after `index` that is not an ASCII space or tab.
fn skip_ascii_whitespace(bytes: &[u8], index: usize) -> usize {
    let mut cursor = index;
    while bytes
        .get(cursor)
        .is_some_and(|byte| matches!(byte, b' ' | b'\t'))
    {
        cursor = cursor.saturating_add(1);
    }
    cursor
}

/// Split the macro argument list whose `(` is at `open`, returning the arguments
/// and the index just past the closing `)`.
fn split_arguments(text: &str, open: usize) -> Result<(Vec<String>, usize), Diagnostic> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut arguments = Vec::new();
    let mut start = open.saturating_add(1);
    let mut index = start;
    while index < bytes.len() {
        match bytes.get(index) {
            Some(b'(') => depth = depth.saturating_add(1),
            Some(b')') => {
                if depth == 0 {
                    arguments.push(text.get(start..index).unwrap_or("").trim().to_string());
                    return Ok((arguments, index.saturating_add(1)));
                }
                depth = depth.saturating_sub(1);
            }
            Some(b',') if depth == 0 => {
                arguments.push(text.get(start..index).unwrap_or("").trim().to_string());
                start = index.saturating_add(1);
            }
            _ => {}
        }
        index = index.saturating_add(1);
    }
    Err(Diagnostic::new(
        "<source>",
        0,
        0,
        "unterminated macro argument list",
    ))
}

/// Replace the parameters of a function-like macro's body with `arguments`.
///
/// A parameter with no matching argument expands to nothing, which is what C
/// does with a short argument list.
fn substitute(body: &str, params: &[String], arguments: &[String]) -> String {
    let bytes = body.as_bytes();
    let mut out = String::with_capacity(body.len());
    let mut index = 0usize;
    while index < bytes.len() {
        let Some(&byte) = bytes.get(index) else {
            break;
        };
        if !(byte.is_ascii_alphabetic() || byte == b'_') {
            out.push(char::from(byte));
            index = index.saturating_add(1);
            continue;
        }
        let start = index;
        while bytes
            .get(index)
            .is_some_and(|next| next.is_ascii_alphanumeric() || *next == b'_')
        {
            index = index.saturating_add(1);
        }
        let word = body.get(start..index).unwrap_or("");
        match params.iter().position(|param| param == word) {
            Some(position) => {
                if let Some(argument) = arguments.get(position) {
                    out.push_str(argument);
                }
            }
            None => out.push_str(word),
        }
    }
    out
}

/// One token of a `#if` expression.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ConditionToken {
    Number(i64),
    Ident,
    Punct(&'static str),
}

/// Tokenise a `#if` expression. Identifiers that survived expansion are `0`, as
/// in C.
fn condition_tokens(text: &str) -> Vec<ConditionToken> {
    const PUNCT: &[&str] = &[
        "||", "&&", "==", "!=", "<=", ">=", "<<", ">>", "(", ")", "!", "<", ">", "+", "-", "*", "/",
        "%", "&", "|", "^", "~",
    ];
    let bytes = text.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        let Some(&byte) = bytes.get(index) else {
            break;
        };
        if byte.is_ascii_whitespace() {
            index = index.saturating_add(1);
            continue;
        }
        if byte.is_ascii_digit() {
            let start = index;
            while bytes
                .get(index)
                .is_some_and(|next| next.is_ascii_alphanumeric())
            {
                index = index.saturating_add(1);
            }
            let digits = text.get(start..index).unwrap_or("0");
            let value = if let Some(hex) = digits
                .strip_prefix("0x")
                .or_else(|| digits.strip_prefix("0X"))
            {
                i64::from_str_radix(hex.trim_end_matches(['u', 'U', 'l', 'L']), 16).unwrap_or(0)
            } else {
                digits
                    .trim_end_matches(['u', 'U', 'l', 'L'])
                    .parse::<i64>()
                    .unwrap_or(0)
            };
            tokens.push(ConditionToken::Number(value));
            continue;
        }
        if byte.is_ascii_alphabetic() || byte == b'_' {
            while bytes
                .get(index)
                .is_some_and(|next| next.is_ascii_alphanumeric() || *next == b'_')
            {
                index = index.saturating_add(1);
            }
            tokens.push(ConditionToken::Ident);
            continue;
        }
        let rest = text.get(index..).unwrap_or("");
        match PUNCT.iter().find(|candidate| rest.starts_with(**candidate)) {
            Some(punct) => {
                tokens.push(ConditionToken::Punct(punct));
                index = index.saturating_add(punct.len());
            }
            None => index = index.saturating_add(1),
        }
    }
    tokens
}

/// A recursive-descent evaluator for `#if` expressions: C precedence, integer
/// arithmetic, and a division by zero that answers `0` rather than failing the
/// compile (the guest's branch decision is what matters, not our arithmetic).
struct ConditionParser<'a> {
    tokens: &'a [ConditionToken],
    position: usize,
}

impl ConditionParser<'_> {
    /// Parse the whole expression.
    fn parse(&mut self) -> Result<i64, String> {
        self.logical_or()
    }

    fn peek(&self) -> Option<&ConditionToken> {
        self.tokens.get(self.position)
    }

    fn eat(&mut self, punct: &'static str) -> bool {
        if matches!(self.peek(), Some(&ConditionToken::Punct(found)) if found == punct) {
            self.position += 1;
            return true;
        }
        false
    }

    fn logical_or(&mut self) -> Result<i64, String> {
        let mut value = self.logical_and()?;
        while self.eat("||") {
            let right = self.logical_and()?;
            value = i64::from(value != 0 || right != 0);
        }
        Ok(value)
    }

    fn logical_and(&mut self) -> Result<i64, String> {
        let mut value = self.equality()?;
        while self.eat("&&") {
            let right = self.equality()?;
            value = i64::from(value != 0 && right != 0);
        }
        Ok(value)
    }

    fn equality(&mut self) -> Result<i64, String> {
        let mut value = self.relational()?;
        loop {
            if self.eat("==") {
                value = i64::from(value == self.relational()?);
            } else if self.eat("!=") {
                value = i64::from(value != self.relational()?);
            } else {
                return Ok(value);
            }
        }
    }

    fn relational(&mut self) -> Result<i64, String> {
        let mut value = self.shift()?;
        loop {
            if self.eat("<=") {
                value = i64::from(value <= self.shift()?);
            } else if self.eat(">=") {
                value = i64::from(value >= self.shift()?);
            } else if self.eat("<") {
                value = i64::from(value < self.shift()?);
            } else if self.eat(">") {
                value = i64::from(value > self.shift()?);
            } else {
                return Ok(value);
            }
        }
    }

    fn shift(&mut self) -> Result<i64, String> {
        let mut value = self.additive()?;
        loop {
            if self.eat("<<") {
                let shift = self.additive()?;
                value = value.wrapping_shl(u32::try_from(shift).unwrap_or(0).min(63));
            } else if self.eat(">>") {
                let shift = self.additive()?;
                value = value.wrapping_shr(u32::try_from(shift).unwrap_or(0).min(63));
            } else {
                return Ok(value);
            }
        }
    }

    fn additive(&mut self) -> Result<i64, String> {
        let mut value = self.multiplicative()?;
        loop {
            if self.eat("+") {
                value = value.wrapping_add(self.multiplicative()?);
            } else if self.eat("-") {
                value = value.wrapping_sub(self.multiplicative()?);
            } else {
                return Ok(value);
            }
        }
    }

    fn multiplicative(&mut self) -> Result<i64, String> {
        let mut value = self.unary()?;
        loop {
            if self.eat("*") {
                value = value.wrapping_mul(self.unary()?);
            } else if self.eat("/") {
                let divisor = self.unary()?;
                value = if divisor == 0 { 0 } else { value / divisor };
            } else if self.eat("%") {
                let divisor = self.unary()?;
                value = if divisor == 0 { 0 } else { value % divisor };
            } else {
                return Ok(value);
            }
        }
    }

    fn unary(&mut self) -> Result<i64, String> {
        if self.eat("!") {
            return Ok(i64::from(self.unary()? == 0));
        }
        if self.eat("-") {
            return Ok(self.unary()?.wrapping_neg());
        }
        if self.eat("~") {
            return Ok(!self.unary()?);
        }
        if self.eat("+") {
            return self.unary();
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<i64, String> {
        match self.peek() {
            Some(ConditionToken::Number(value)) => {
                let value = *value;
                self.position += 1;
                Ok(value)
            }
            Some(ConditionToken::Ident) => {
                self.position += 1;
                Ok(0)
            }
            Some(ConditionToken::Punct("(")) => {
                self.position += 1;
                let value = self.logical_or()?;
                if !self.eat(")") {
                    return Err("unbalanced parentheses in a `#if` expression".to_string());
                }
                Ok(value)
            }
            _ => Err("malformed `#if` expression".to_string()),
        }
    }
}
