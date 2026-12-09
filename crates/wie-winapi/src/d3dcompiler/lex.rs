//! The HLSL lexer: preprocessed text to a token stream.
//!
//! The preprocessor is textual (`preprocess.rs`), so this is the first pass that
//! knows about HLSL at all. It keeps the physical line of every token so a parse
//! error can name a line of the guest's own source, and it honours the `#line`
//! directives the preprocessor leaves behind — that is how a token from an
//! `#include`d file still reports the line the guest wrote it on.
//!
//! Only the token shapes the parser needs exist: identifiers, numeric literals,
//! and punctuation. HLSL has no string literals in shader code (the preprocessor
//! consumes the ones in `#include`), so a stray `"` is a lexical error rather
//! than a token nothing consumes.

/// One punctuation run: the longest spelling the lexer matches.
///
/// Ordered longest-first wherever one spelling is a prefix of another, which is
/// what makes `<=` win over `<`.
const PUNCTUATION: &[&str] = &[
    "<<=", ">>=", "==", "!=", "<=", ">=", "&&", "||", "++", "--", "+=", "-=", "*=", "/=", "%=",
    "<<", ">>", "&=", "|=", "^=", "::", "(", ")", "{", "}", "[", "]", ";", ",", ".", ":", "?", "+",
    "-", "*", "/", "%", "=", "<", ">", "!", "&", "|", "^", "~",
];

/// A numeric literal: an integer value or a floating one.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Number {
    /// An integer literal, already sign-extended for a `u`-suffixed value.
    Int(i64),
    /// A floating literal (a `1.0` or an `f`/`h` suffix).
    Float(f64),
}

/// One token.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Token {
    Ident(String),
    Number(Number),
    /// A punctuation run, borrowed from [`PUNCTUATION`].
    Punct(&'static str),
    /// End of input.
    End,
}

/// A token and where it came from.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Lexed {
    pub(super) token: Token,
    pub(super) line: u32,
    pub(super) column: u32,
}

/// A lexical error, naming the line and column it was found on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LexError {
    pub(super) line: u32,
    pub(super) column: u32,
    pub(super) message: String,
}

/// Cap on the token count of one translation unit: a bound on host memory for a
/// guest-supplied source, matching the 16 MiB blob cap the rest of this module
/// works under.
const MAX_TOKENS: usize = 1 << 20;

/// Tokenise `text`.
///
/// # Errors
///
/// An unterminated block comment, a stray character (a string literal, a `$`),
/// a malformed numeric literal, or a source over [`MAX_TOKENS`] tokens.
pub(super) fn lex(text: &str) -> Result<Vec<Lexed>, LexError> {
    let bytes = text.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0usize;
    let mut line = 1u32;
    // A `#line N` directive renumbers the *next* line as N.
    let mut renumber_next: Option<u32> = None;
    let mut at_line_start = true;
    while index < bytes.len() {
        let Some(&byte) = bytes.get(index) else {
            break;
        };
        if byte == b'\n' {
            index += 1;
            line = line.saturating_add(1);
            if let Some(next) = renumber_next.take() {
                line = next;
            }
            at_line_start = true;
            continue;
        }
        if byte.is_ascii_whitespace() || byte == b'\r' {
            index += 1;
            continue;
        }
        if byte == b'/' {
            match bytes.get(index + 1) {
                Some(b'/') => {
                    while let Some(&next) = bytes.get(index) {
                        index += 1;
                        if next == b'\n' {
                            line = line.saturating_add(1);
                            if let Some(next) = renumber_next.take() {
                                line = next;
                            }
                            break;
                        }
                    }
                    continue;
                }
                Some(b'*') => {
                    let start_column = column_of(bytes, index);
                    index += 2;
                    let mut closed = false;
                    while index < bytes.len() {
                        if bytes.get(index) == Some(&b'*') && bytes.get(index + 1) == Some(&b'/') {
                            index += 2;
                            closed = true;
                            break;
                        }
                        if bytes.get(index) == Some(&b'\n') {
                            line = line.saturating_add(1);
                        }
                        index += 1;
                    }
                    if !closed {
                        return Err(LexError {
                            line,
                            column: start_column,
                            message: "unterminated block comment".to_string(),
                        });
                    }
                    continue;
                }
                _ => {}
            }
        }
        if byte == b'#' && at_line_start {
            // A directive the preprocessor left in place (`#line`), or one no
            // pass consumed. Either way it ends at the newline.
            let rest_end = bytes[index..]
                .iter()
                .position(|&c| c == b'\n')
                .map_or(bytes.len(), |offset| index + offset);
            let directive = text.get(index..rest_end).unwrap_or("");
            if let Some(rest) = directive.strip_prefix("#line")
                && let Some(number) = rest
                    .split_whitespace()
                    .find_map(|word| word.parse::<u32>().ok())
            {
                renumber_next = Some(number);
            }
            index = rest_end;
            continue;
        }
        at_line_start = false;
        let column = column_of(bytes, index);
        if byte.is_ascii_alphabetic() || byte == b'_' {
            let start = index;
            while let Some(&next) = bytes.get(index) {
                if next.is_ascii_alphanumeric() || next == b'_' {
                    index += 1;
                } else {
                    break;
                }
            }
            let word = text.get(start..index).unwrap_or("");
            tokens.push(Lexed {
                token: Token::Ident(word.to_string()),
                line,
                column,
            });
            continue;
        }
        if byte.is_ascii_digit() || (byte == b'.' && starts_number(bytes, index)) {
            let (number, next) = lex_number(text, index, line, column)?;
            index = next;
            tokens.push(Lexed {
                token: Token::Number(number),
                line,
                column,
            });
            continue;
        }
        let rest = text.get(index..).unwrap_or("");
        let Some(punct) = PUNCTUATION
            .iter()
            .find(|candidate| rest.starts_with(**candidate))
        else {
            return Err(LexError {
                line,
                column,
                message: format!("unexpected character '{}'", char::from(byte)),
            });
        };
        index = index.saturating_add(punct.len());
        tokens.push(Lexed {
            token: Token::Punct(punct),
            line,
            column,
        });
        if tokens.len() > MAX_TOKENS {
            return Err(LexError {
                line,
                column,
                message: "source has more than 1048576 tokens".to_string(),
            });
        }
    }
    tokens.push(Lexed {
        token: Token::End,
        line,
        column: 1,
    });
    Ok(tokens)
}

/// Whether the `.` at `index` opens a floating literal like `.5`.
fn starts_number(bytes: &[u8], index: usize) -> bool {
    bytes
        .get(index + 1)
        .is_some_and(|next| next.is_ascii_digit())
}

/// The 1-based column of `index` on its line.
fn column_of(bytes: &[u8], index: usize) -> u32 {
    let start = bytes
        .get(..index)
        .and_then(|prefix| prefix.iter().rposition(|&byte| byte == b'\n'))
        .map_or(0, |offset| offset + 1);
    u32::try_from(index.saturating_sub(start))
        .unwrap_or(1)
        .max(1)
        + 1
}

/// Read one numeric literal starting at `index`, returning it and the index just
/// past it.
fn lex_number(
    text: &str,
    index: usize,
    line: u32,
    column: u32,
) -> Result<(Number, usize), LexError> {
    let bytes = text.as_bytes();
    let start = index;
    let mut cursor = index;
    let mut floating = false;
    let hex = bytes.get(cursor) == Some(&b'0')
        && matches!(
            bytes.get(cursor + 1),
            Some(b'x' | b'X' | b'A'..=b'F' | b'a'..=b'f')
        );
    if hex {
        cursor += 2;
        while bytes.get(cursor).is_some_and(u8::is_ascii_hexdigit) {
            cursor += 1;
        }
    } else {
        while bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
            cursor += 1;
        }
        if bytes.get(cursor) == Some(&b'.') {
            floating = true;
            cursor += 1;
            while bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
                cursor += 1;
            }
        }
        if matches!(bytes.get(cursor), Some(b'e' | b'E')) {
            let mut exponent = cursor + 1;
            if matches!(bytes.get(exponent), Some(b'+' | b'-')) {
                exponent += 1;
            }
            if bytes.get(exponent).is_some_and(u8::is_ascii_digit) {
                floating = true;
                cursor = exponent;
                while bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
                    cursor += 1;
                }
            }
        }
    }
    // A `f`/`h` suffix makes the literal floating; `u`/`l` keep it integral.
    let mut suffix_float = false;
    if let Some(suffix) = bytes.get(cursor) {
        if matches!(suffix, b'f' | b'F' | b'h' | b'H') {
            suffix_float = true;
            cursor += 1;
        } else if matches!(suffix, b'u' | b'U' | b'l' | b'L') {
            cursor += 1;
            if matches!(bytes.get(cursor), Some(b'u' | b'U' | b'l' | b'L')) {
                cursor += 1;
            }
        }
    }
    let digits = text.get(start..cursor).unwrap_or("");
    let trimmed = digits
        .trim_end_matches(['u', 'U', 'l', 'L', 'f', 'F', 'h', 'H'])
        .trim_end();
    if floating || suffix_float {
        let value = trimmed.parse::<f64>().map_err(|_| LexError {
            line,
            column,
            message: format!("`{digits}` is not a floating literal"),
        })?;
        return Ok((Number::Float(value), cursor));
    }
    let value = if hex {
        let body = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
            .unwrap_or(trimmed);
        i64::from_str_radix(body, 16).map_err(|_| LexError {
            line,
            column,
            message: format!("`{digits}` is not a hexadecimal literal"),
        })?
    } else {
        trimmed.parse::<i64>().map_err(|_| LexError {
            line,
            column,
            message: format!("`{digits}` does not fit a 64-bit integer"),
        })?
    };
    Ok((Number::Int(value), cursor))
}
