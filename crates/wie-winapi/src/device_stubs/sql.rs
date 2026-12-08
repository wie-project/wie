//! The in-memory relational engine behind `odbc32.dll`.
//!
//! WIE has no ODBC driver manager and no database to reach, so the ODBC exports
//! are backed by a real (if small) SQL engine living in the session state: tables
//! with typed columns, rows, a single-table `SELECT` with `WHERE`/`ORDER BY`,
//! `INSERT`/`UPDATE`/`DELETE`, and the `CREATE`/`DROP` pair. That makes a guest's
//! `SQLExecDirect` → `SQLFetch` loop produce rows it inserted, instead of an
//! `IM002` "data source not found" it has to special-case.
//!
//! The grammar is the subset a small ODBC application writes — deliberately not a
//! general SQL parser. Anything outside it is a syntax error with an SQLSTATE, so
//! a caller is told what went wrong rather than handed an empty result set that
//! looks like "no rows".

use std::cmp::Ordering;
use std::collections::BTreeMap;

/// One column value.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    /// SQL `NULL`.
    Null,
    /// An integer (`SQL_INTEGER` / `SQL_BIGINT`).
    Int(i64),
    /// A floating-point value (`SQL_DOUBLE`).
    Real(f64),
    /// A character value (`SQL_VARCHAR` / `SQL_CHAR`).
    Text(String),
}

impl Value {
    /// The value as text, for a bound character column or `SQLGetData`.
    pub(crate) fn to_text(&self) -> String {
        match self {
            Self::Null => String::new(),
            Self::Int(value) => value.to_string(),
            Self::Real(value) => format!("{value}"),
            Self::Text(value) => value.clone(),
        }
    }

    /// The value as an integer, or `None` when it has no integer reading.
    pub(crate) fn to_int(&self) -> Option<i64> {
        match self {
            Self::Null => None,
            Self::Int(value) => Some(*value),
            Self::Real(value) => Some(*value as i64),
            Self::Text(value) => value.trim().parse().ok(),
        }
    }

    /// The ordering two values are compared by: numeric when both are numeric,
    /// lexicographic when both are text, and `NULL` never compares equal.
    fn compare(&self, other: &Self) -> Option<Ordering> {
        match (self, other) {
            (Self::Null, _) | (_, Self::Null) => None,
            (Self::Int(left), Self::Int(right)) => Some(left.cmp(right)),
            (Self::Int(left), Self::Real(right)) => (*left as f64).partial_cmp(right),
            (Self::Real(left), Self::Int(right)) => left.partial_cmp(&(*right as f64)),
            (Self::Real(left), Self::Real(right)) => left.partial_cmp(right),
            _ => Some(self.to_text().cmp(&other.to_text())),
        }
    }

    /// Whether the value satisfies `column <op> value`; SQL's three-valued logic
    /// makes a `NULL` operand match nothing.
    fn matches(&self, operator: Operator, other: &Self) -> bool {
        let Some(ordering) = self.compare(other) else {
            return false;
        };
        match operator {
            Operator::Eq => ordering == Ordering::Equal,
            Operator::Ne => ordering != Ordering::Equal,
            Operator::Lt => ordering == Ordering::Less,
            Operator::Le => ordering != Ordering::Greater,
            Operator::Gt => ordering == Ordering::Greater,
            Operator::Ge => ordering != Ordering::Less,
        }
    }
}

/// The comparison operators a `WHERE` clause accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operator {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// A column's SQL type, which is what `SQLDescribeCol` reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColumnType {
    /// `SQL_INTEGER` (4).
    Integer,
    /// `SQL_DOUBLE` (8).
    Real,
    /// `SQL_VARCHAR` (12).
    Text,
}

impl ColumnType {
    /// The `SQL_*` type code `SQLDescribeCol` reports.
    pub(crate) const fn sql_type(self) -> u16 {
        match self {
            Self::Integer => 4,
            Self::Real => 8,
            Self::Text => 12,
        }
    }

    /// The declared size a column reports: 4/8 bytes for the numeric types, and
    /// the declared width for text.
    pub(crate) const fn size(self, width: u32) -> u32 {
        match self {
            Self::Integer => 4,
            Self::Real => 8,
            Self::Text => width,
        }
    }
}

/// One column: its name as declared, its type, and its declared width.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Column {
    /// The column name, in the case the schema declared.
    pub(crate) name: String,
    /// The column's SQL type.
    pub(crate) kind: ColumnType,
    /// Declared width for text columns (`VARCHAR(n)`); ignored for numbers.
    pub(crate) width: u32,
}

impl Column {
    fn new(name: &str, kind: ColumnType, width: u32) -> Self {
        Self {
            name: name.to_string(),
            kind,
            width,
        }
    }

    /// A text column of the given declared width — what a catalog result set
    /// (`SQLTables`) needs.
    pub(crate) fn text(name: &str, width: u32) -> Self {
        Self::new(name, ColumnType::Text, width)
    }
}

/// One table: its schema and its rows, each row one value per column.
#[derive(Debug, Clone, Default)]
struct Table {
    /// The table's name, in the case its `CREATE TABLE` declared.
    name: String,
    columns: Vec<Column>,
    rows: Vec<Vec<Value>>,
}

impl Table {
    /// The index of the column called `name` (case-insensitively).
    fn column_index(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|column| column.name.eq_ignore_ascii_case(name))
    }
}

/// An error with the SQLSTATE a real driver would report for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SqlError {
    /// The five-character SQLSTATE (`42000` syntax, `42S02` no such table, …).
    pub(crate) sqlstate: &'static str,
    /// The human-readable diagnostic message.
    pub(crate) message: String,
}

impl SqlError {
    fn syntax(message: impl Into<String>) -> Self {
        Self {
            sqlstate: "42000",
            message: message.into(),
        }
    }

    fn no_table(name: &str) -> Self {
        Self {
            sqlstate: "42S02",
            message: format!("Table `{name}` does not exist"),
        }
    }

    fn no_column(name: &str) -> Self {
        Self {
            sqlstate: "42S22",
            message: format!("Column `{name}` does not exist"),
        }
    }

    fn exists(name: &str) -> Self {
        Self {
            sqlstate: "42S01",
            message: format!("Table `{name}` already exists"),
        }
    }
}

/// What executing one statement produced.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Outcome {
    /// A result set: the columns and the rows, in cursor order.
    Rows {
        /// The result set's columns.
        columns: Vec<Column>,
        /// The rows, each one value per column.
        rows: Vec<Vec<Value>>,
    },
    /// A statement with no result set: the number of rows it changed.
    Affected(usize),
}

/// The session's database: one namespace of tables, keyed case-insensitively.
#[derive(Debug, Default)]
pub(crate) struct Database {
    tables: BTreeMap<String, Table>,
}

impl Database {
    /// The schema of every table, for `SQLTables`.
    pub(crate) fn catalog(&self) -> Vec<(String, Vec<Column>)> {
        self.tables
            .values()
            .map(|table| (table.name.clone(), table.columns.clone()))
            .collect()
    }

    /// Execute one SQL statement.
    pub(crate) fn execute(&mut self, text: &str) -> Result<Outcome, SqlError> {
        let tokens = lex(text)?;
        let mut parser = Parser { tokens, pos: 0 };
        let outcome = parser.statement(self)?;
        if parser.pos != parser.tokens.len() {
            return Err(SqlError::syntax(format!(
                "unexpected `{}` after the end of the statement",
                parser.describe_rest()
            )));
        }
        Ok(outcome)
    }
}

// ── Lexer ───────────────────────────────────────────────────────────────────

/// One lexical token.
#[derive(Debug, Clone, PartialEq)]
enum Token {
    /// A bare word: keyword or identifier.
    Word(String),
    /// `"quoted identifier"` or `` `quoted` ``.
    Quoted(String),
    /// An integer literal.
    Integer(i64),
    /// A floating-point literal.
    Real(f64),
    /// A `'string literal'`.
    Text(String),
    /// One punctuation character.
    Punct(char),
}

impl Token {
    fn describe(&self) -> String {
        match self {
            Self::Word(word) | Self::Quoted(word) => word.clone(),
            Self::Integer(value) => value.to_string(),
            Self::Real(value) => value.to_string(),
            Self::Text(value) => format!("'{value}'"),
            Self::Punct(ch) => ch.to_string(),
        }
    }
}

/// Split `text` into tokens; `--` and `;` end a statement's text.
fn lex(text: &str) -> Result<Vec<Token>, SqlError> {
    let mut tokens = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.peek().copied() {
        match ch {
            c if c.is_whitespace() => {
                let _consumed = chars.next();
            }
            ';' => {
                // One statement per call: the terminator is simply the end.
                let _consumed = chars.next();
            }
            '-' => {
                let mut lookahead = chars.clone();
                let _dash = lookahead.next();
                if lookahead.next() == Some('-') {
                    // `--` starts a line comment: skip to the end of that line and
                    // keep lexing the rest of the text.
                    let _first = chars.next();
                    let _second = chars.next();
                    for next in chars.by_ref() {
                        if next == '\n' {
                            break;
                        }
                    }
                    continue;
                }
                if !lookahead.next().is_some_and(|next| next.is_ascii_digit()) {
                    return Err(SqlError::syntax("unexpected `-`"));
                }
                let _dash = chars.next();
                let mut digits = String::from("-");
                while let Some(next) = chars.peek().copied() {
                    if next.is_ascii_digit() {
                        digits.push(next);
                        let _digit = chars.next();
                    } else {
                        break;
                    }
                }
                let value: i64 = digits
                    .parse()
                    .map_err(|_| SqlError::syntax(format!("bad number `{digits}`")))?;
                tokens.push(Token::Integer(value));
            }
            '\'' => {
                let _quote = chars.next();
                let mut value = String::new();
                loop {
                    match chars.next() {
                        Some('\'') => {
                            // A doubled quote is an escaped quote.
                            if chars.peek() == Some(&'\'') {
                                let _escaped = chars.next();
                                value.push('\'');
                                continue;
                            }
                            break;
                        }
                        Some(other) => value.push(other),
                        None => {
                            return Err(SqlError::syntax("unterminated string literal"));
                        }
                    }
                }
                tokens.push(Token::Text(value));
            }
            '"' | '`' => {
                let quote = ch;
                let _open = chars.next();
                let mut value = String::new();
                loop {
                    match chars.next() {
                        Some(c) if c == quote => break,
                        Some(other) => value.push(other),
                        None => {
                            return Err(SqlError::syntax("unterminated quoted identifier"));
                        }
                    }
                }
                tokens.push(Token::Quoted(value));
            }
            c if c.is_ascii_digit() => {
                let mut digits = String::new();
                let mut real = false;
                while let Some(next) = chars.peek().copied() {
                    if next.is_ascii_digit() {
                        digits.push(next);
                        let _digit = chars.next();
                    } else if next == '.' && !real {
                        real = true;
                        digits.push('.');
                        let _dot = chars.next();
                    } else {
                        break;
                    }
                }
                if real {
                    let value: f64 = digits
                        .parse()
                        .map_err(|_| SqlError::syntax(format!("bad number `{digits}`")))?;
                    tokens.push(Token::Real(value));
                } else {
                    let value: i64 = digits
                        .parse()
                        .map_err(|_| SqlError::syntax(format!("bad number `{digits}`")))?;
                    tokens.push(Token::Integer(value));
                }
            }
            c if c.is_alphanumeric() || c == '_' || c == '.' || c == '$' => {
                let mut word = String::new();
                while let Some(next) = chars.peek().copied() {
                    if next.is_alphanumeric() || next == '_' || next == '.' || next == '$' {
                        word.push(next);
                        let _word = chars.next();
                    } else {
                        break;
                    }
                }
                tokens.push(Token::Word(word));
            }
            '<' | '>' | '!' | '=' => {
                let _op = chars.next();
                let mut operator = String::from(ch);
                match chars.peek().copied() {
                    Some('=') => {
                        operator.push('=');
                        let _eq = chars.next();
                    }
                    Some('>') if ch == '<' => {
                        operator.push('>');
                        let _gt = chars.next();
                    }
                    _ => {}
                }
                for symbol in operator.chars() {
                    tokens.push(Token::Punct(symbol));
                }
            }
            other => {
                let _punct = chars.next();
                if matches!(other, '(' | ')' | ',' | '*' | '.' | '+') {
                    tokens.push(Token::Punct(other));
                } else {
                    return Err(SqlError::syntax(format!("unexpected character `{other}`")));
                }
            }
        }
    }
    Ok(tokens)
}

// ── Parser ──────────────────────────────────────────────────────────────────

/// A `WHERE` term: a column, an operator, and a literal.
#[derive(Debug, Clone)]
struct Condition {
    column: String,
    operator: Operator,
    value: Value,
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.pos).cloned();
        if token.is_some() {
            self.pos = self.pos.saturating_add(1);
        }
        token
    }

    fn describe_rest(&self) -> String {
        self.peek().map_or_else(String::new, Token::describe)
    }

    /// The next word, upper-cased, without consuming it.
    fn peek_word(&self) -> Option<String> {
        match self.peek() {
            Some(Token::Word(word)) => Some(word.to_ascii_uppercase()),
            _ => None,
        }
    }

    /// Consume `word` (case-insensitively) when it is next.
    fn eat_word(&mut self, word: &str) -> bool {
        if self.peek_word().as_deref() == Some(word) {
            self.pos = self.pos.saturating_add(1);
            return true;
        }
        false
    }

    fn expect_word(&mut self, word: &str) -> Result<(), SqlError> {
        if self.eat_word(word) {
            return Ok(());
        }
        Err(SqlError::syntax(format!(
            "expected `{word}`, found `{}`",
            self.peek().map_or_else(String::new, Token::describe)
        )))
    }

    fn expect_punct(&mut self, ch: char) -> Result<(), SqlError> {
        if self.peek() == Some(&Token::Punct(ch)) {
            self.pos = self.pos.saturating_add(1);
            return Ok(());
        }
        Err(SqlError::syntax(format!(
            "expected `{ch}`, found `{}`",
            self.peek().map_or_else(String::new, Token::describe)
        )))
    }

    fn eat_punct(&mut self, ch: char) -> bool {
        if self.peek() == Some(&Token::Punct(ch)) {
            self.pos = self.pos.saturating_add(1);
            return true;
        }
        false
    }

    /// An identifier: bare word, or a quoted one.
    fn identifier(&mut self) -> Result<String, SqlError> {
        match self.next() {
            Some(Token::Word(word)) => Ok(word),
            Some(Token::Quoted(word)) => Ok(word),
            other => Err(SqlError::syntax(format!(
                "expected an identifier, found `{}`",
                other.map_or_else(String::new, |token| token.describe())
            ))),
        }
    }

    /// One statement.
    fn statement(&mut self, database: &mut Database) -> Result<Outcome, SqlError> {
        match self.peek_word().as_deref() {
            Some("SELECT") => self.select(database),
            Some("INSERT") => self.insert(database),
            Some("UPDATE") => self.update(database),
            Some("DELETE") => self.delete(database),
            Some("CREATE") => self.create(database),
            Some("DROP") => self.drop_table(database),
            Some(other) => Err(SqlError::syntax(format!("unsupported statement `{other}`"))),
            None => Err(SqlError::syntax("empty statement")),
        }
    }

    /// `SELECT <columns|*> FROM <table> [WHERE ...] [ORDER BY <col> [ASC|DESC]]`
    fn select(&mut self, database: &mut Database) -> Result<Outcome, SqlError> {
        self.expect_word("SELECT")?;
        let mut projection: Vec<String> = Vec::new();
        let mut select_all = false;
        loop {
            if self.eat_punct('*') {
                select_all = true;
            } else {
                projection.push(self.identifier()?);
            }
            if !self.eat_punct(',') {
                break;
            }
        }
        self.expect_word("FROM")?;
        let table_name = self.identifier()?;
        let Some(table) = database.tables.get(&table_name.to_ascii_lowercase()) else {
            return Err(SqlError::no_table(&table_name));
        };

        let mut rows = table.rows.clone();
        let columns = table.columns.clone();
        if self.eat_word("WHERE") {
            let conditions = self.conditions()?;
            rows.retain(|row| {
                conditions.iter().all(|condition| {
                    columns
                        .iter()
                        .position(|column| column.name.eq_ignore_ascii_case(&condition.column))
                        .and_then(|index| row.get(index))
                        .is_some_and(|value| value.matches(condition.operator, &condition.value))
                })
            });
        }
        if self.eat_word("ORDER") {
            self.expect_word("BY")?;
            let column_name = self.identifier()?;
            let descending = if self.eat_word("DESC") {
                true
            } else {
                let _ascending = self.eat_word("ASC");
                false
            };
            let Some(index) = table.column_index(&column_name) else {
                return Err(SqlError::no_column(&column_name));
            };
            rows.sort_by(|left, right| {
                let ordering = left
                    .get(index)
                    .and_then(|value| value.compare(right.get(index).unwrap_or(&Value::Null)))
                    .unwrap_or(Ordering::Equal);
                if descending {
                    ordering.reverse()
                } else {
                    ordering
                }
            });
        }

        if select_all {
            return Ok(Outcome::Rows { columns, rows });
        }
        let mut selected = Vec::with_capacity(projection.len());
        let mut indices = Vec::with_capacity(projection.len());
        for name in &projection {
            let Some(index) = table.column_index(name) else {
                return Err(SqlError::no_column(name));
            };
            let Some(column) = columns.get(index) else {
                return Err(SqlError::no_column(name));
            };
            selected.push(column.clone());
            indices.push(index);
        }
        let projected = rows
            .into_iter()
            .map(|row| {
                indices
                    .iter()
                    .map(|index| row.get(*index).cloned().unwrap_or(Value::Null))
                    .collect()
            })
            .collect();
        Ok(Outcome::Rows {
            columns: selected,
            rows: projected,
        })
    }

    /// `INSERT INTO <table> [(<columns>)] VALUES (<values>) [, (<values>)]`
    fn insert(&mut self, database: &mut Database) -> Result<Outcome, SqlError> {
        self.expect_word("INSERT")?;
        self.expect_word("INTO")?;
        let table_name = self.identifier()?;
        let key = table_name.to_ascii_lowercase();
        let Some(table) = database.tables.get(&key) else {
            return Err(SqlError::no_table(&table_name));
        };
        let mut targets: Vec<usize> = Vec::new();
        if self.eat_punct('(') {
            loop {
                let name = self.identifier()?;
                let Some(index) = table.column_index(&name) else {
                    return Err(SqlError::no_column(&name));
                };
                targets.push(index);
                if !self.eat_punct(',') {
                    break;
                }
            }
            self.expect_punct(')')?;
        } else {
            targets = (0..table.columns.len()).collect();
        }
        self.expect_word("VALUES")?;
        let mut inserted = 0usize;
        loop {
            self.expect_punct('(')?;
            let mut values = Vec::new();
            loop {
                values.push(self.literal()?);
                if !self.eat_punct(',') {
                    break;
                }
            }
            self.expect_punct(')')?;
            if values.len() != targets.len() {
                return Err(SqlError::syntax(format!(
                    "{} values for {} columns",
                    values.len(),
                    targets.len()
                )));
            }
            let Some(table) = database.tables.get_mut(&key) else {
                return Err(SqlError::no_table(&table_name));
            };
            let mut row = vec![Value::Null; table.columns.len()];
            for (index, value) in targets.iter().zip(values) {
                if let Some(slot) = row.get_mut(*index) {
                    *slot = value;
                }
            }
            table.rows.push(row);
            inserted = inserted.saturating_add(1);
            if !self.eat_punct(',') {
                break;
            }
        }
        Ok(Outcome::Affected(inserted))
    }

    /// `UPDATE <table> SET <col> = <value>[, ...] [WHERE ...]`
    fn update(&mut self, database: &mut Database) -> Result<Outcome, SqlError> {
        self.expect_word("UPDATE")?;
        let table_name = self.identifier()?;
        let key = table_name.to_ascii_lowercase();
        let Some(table) = database.tables.get(&key) else {
            return Err(SqlError::no_table(&table_name));
        };
        self.expect_word("SET")?;
        let mut assignments: Vec<(usize, Value)> = Vec::new();
        loop {
            let name = self.identifier()?;
            let Some(index) = table.column_index(&name) else {
                return Err(SqlError::no_column(&name));
            };
            self.expect_punct('=')?;
            let value = self.literal()?;
            assignments.push((index, value));
            if !self.eat_punct(',') {
                break;
            }
        }
        let conditions = if self.eat_word("WHERE") {
            self.conditions()?
        } else {
            Vec::new()
        };
        let columns = table.columns.clone();
        let Some(table) = database.tables.get_mut(&key) else {
            return Err(SqlError::no_table(&table_name));
        };
        let mut changed = 0usize;
        for row in &mut table.rows {
            let matches = conditions.iter().all(|condition| {
                columns
                    .iter()
                    .position(|column| column.name.eq_ignore_ascii_case(&condition.column))
                    .and_then(|index| row.get(index))
                    .is_some_and(|value| value.matches(condition.operator, &condition.value))
            });
            if !matches {
                continue;
            }
            for (index, value) in &assignments {
                if let Some(slot) = row.get_mut(*index) {
                    *slot = value.clone();
                }
            }
            changed = changed.saturating_add(1);
        }
        Ok(Outcome::Affected(changed))
    }

    /// `DELETE FROM <table> [WHERE ...]`
    fn delete(&mut self, database: &mut Database) -> Result<Outcome, SqlError> {
        self.expect_word("DELETE")?;
        self.expect_word("FROM")?;
        let table_name = self.identifier()?;
        let key = table_name.to_ascii_lowercase();
        let Some(table) = database.tables.get(&key) else {
            return Err(SqlError::no_table(&table_name));
        };
        let conditions = if self.eat_word("WHERE") {
            self.conditions()?
        } else {
            Vec::new()
        };
        let columns = table.columns.clone();
        let Some(table) = database.tables.get_mut(&key) else {
            return Err(SqlError::no_table(&table_name));
        };
        let before = table.rows.len();
        table.rows.retain(|row| {
            !conditions.iter().all(|condition| {
                columns
                    .iter()
                    .position(|column| column.name.eq_ignore_ascii_case(&condition.column))
                    .and_then(|index| row.get(index))
                    .is_some_and(|value| value.matches(condition.operator, &condition.value))
            })
        });
        Ok(Outcome::Affected(before.saturating_sub(table.rows.len())))
    }

    /// `CREATE TABLE <name> (<column> <type>[(<width>)], ...)`
    ///
    /// `CREATE INDEX` / `CREATE VIEW` are accepted and ignored: they change no
    /// result, and a caller that issues them is not asking for anything this
    /// engine would have to provide.
    fn create(&mut self, database: &mut Database) -> Result<Outcome, SqlError> {
        self.expect_word("CREATE")?;
        if self.eat_word("INDEX") || self.eat_word("UNIQUE") || self.eat_word("VIEW") {
            return Ok(Outcome::Affected(0));
        }
        self.expect_word("TABLE")?;
        let table_name = self.identifier()?;
        let key = table_name.to_ascii_lowercase();
        if database.tables.contains_key(&key) {
            return Err(SqlError::exists(&table_name));
        }
        self.expect_punct('(')?;
        let mut columns = Vec::new();
        loop {
            let name = self.identifier()?;
            let type_word = self.identifier()?.to_ascii_uppercase();
            let mut width = 0u32;
            if self.eat_punct('(') {
                match self.next() {
                    Some(Token::Integer(value)) => {
                        width = u32::try_from(value).unwrap_or(0);
                    }
                    other => {
                        return Err(SqlError::syntax(format!(
                            "expected a type width, found `{}`",
                            other.map_or_else(String::new, |token| token.describe())
                        )));
                    }
                }
                self.expect_punct(')')?;
            }
            let kind = match type_word.as_str() {
                "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "LONG" => ColumnType::Integer,
                "REAL" | "FLOAT" | "DOUBLE" | "DECIMAL" | "NUMERIC" => ColumnType::Real,
                _ => ColumnType::Text,
            };
            let width = if kind == ColumnType::Text && width == 0 {
                255
            } else {
                width
            };
            columns.push(Column::new(&name, kind, width));
            if !self.eat_punct(',') {
                break;
            }
        }
        self.expect_punct(')')?;
        if columns.is_empty() {
            return Err(SqlError::syntax("a table needs at least one column"));
        }
        database.tables.insert(
            key,
            Table {
                name: table_name,
                columns,
                rows: Vec::new(),
            },
        );
        Ok(Outcome::Affected(0))
    }

    /// `DROP TABLE <name>`
    fn drop_table(&mut self, database: &mut Database) -> Result<Outcome, SqlError> {
        self.expect_word("DROP")?;
        self.expect_word("TABLE")?;
        let table_name = self.identifier()?;
        let key = table_name.to_ascii_lowercase();
        if database.tables.remove(&key).is_none() {
            return Err(SqlError::no_table(&table_name));
        }
        Ok(Outcome::Affected(0))
    }

    /// `(<condition> [AND <condition>]*)` — one or more `column <op> value` terms.
    fn conditions(&mut self) -> Result<Vec<Condition>, SqlError> {
        let mut conditions = Vec::new();
        loop {
            // A parenthesised group is flattened: the grammar is conjunctive and
            // an `OR` would change its meaning, so it is refused below.
            let _open = self.eat_punct('(');
            let column = self.identifier()?;
            let operator = self.operator()?;
            let value = self.literal()?;
            conditions.push(Condition {
                column,
                operator,
                value,
            });
            let _close = self.eat_punct(')');
            if self.eat_word("AND") {
                continue;
            }
            if self.peek_word().as_deref() == Some("OR") {
                return Err(SqlError::syntax(
                    "`OR` is not supported in a WHERE clause; use separate statements",
                ));
            }
            return Ok(conditions);
        }
    }

    fn operator(&mut self) -> Result<Operator, SqlError> {
        let first = match self.next() {
            Some(Token::Punct(ch)) => ch,
            other => {
                return Err(SqlError::syntax(format!(
                    "expected a comparison, found `{}`",
                    other.map_or_else(String::new, |token| token.describe())
                )));
            }
        };
        let second = match self.peek() {
            Some(Token::Punct(ch)) => Some(*ch),
            _ => None,
        };
        match (first, second) {
            ('=', _) => Ok(Operator::Eq),
            ('<', Some('=')) => {
                self.pos = self.pos.saturating_add(1);
                Ok(Operator::Le)
            }
            ('<', Some('>')) => {
                self.pos = self.pos.saturating_add(1);
                Ok(Operator::Ne)
            }
            ('<', _) => Ok(Operator::Lt),
            ('>', Some('=')) => {
                self.pos = self.pos.saturating_add(1);
                Ok(Operator::Ge)
            }
            ('>', _) => Ok(Operator::Gt),
            _ => Err(SqlError::syntax("expected a comparison operator")),
        }
    }

    /// A literal: number, string, `NULL`, `TRUE`, `FALSE`, or a bare word (read as
    /// text, so an unquoted `abc` compares as `'abc'`).
    fn literal(&mut self) -> Result<Value, SqlError> {
        match self.next() {
            Some(Token::Integer(value)) => Ok(Value::Int(value)),
            Some(Token::Real(value)) => Ok(Value::Real(value)),
            Some(Token::Text(value)) | Some(Token::Quoted(value)) => Ok(Value::Text(value)),
            Some(Token::Word(word)) => match word.to_ascii_uppercase().as_str() {
                "NULL" => Ok(Value::Null),
                "TRUE" => Ok(Value::Int(1)),
                "FALSE" => Ok(Value::Int(0)),
                _ => Ok(Value::Text(word)),
            },
            Some(Token::Punct(ch)) => Err(SqlError::syntax(format!(
                "expected a literal, found `{ch}`"
            ))),
            None => Err(SqlError::syntax("expected a literal")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows_of(outcome: Outcome) -> (Vec<String>, Vec<Vec<Value>>) {
        match outcome {
            Outcome::Rows { columns, rows } => (
                columns.into_iter().map(|column| column.name).collect(),
                rows,
            ),
            Outcome::Affected(count) => (Vec::new(), vec![vec![Value::Int(count as i64)]]),
        }
    }

    #[test]
    fn create_insert_and_select_round_trip() {
        let mut database = Database::default();
        let created = database
            .execute("CREATE TABLE people (id INTEGER, name VARCHAR(32), score DOUBLE)")
            .expect("create");
        assert_eq!(created, Outcome::Affected(0));
        let inserted = database
            .execute("INSERT INTO people VALUES (1, 'ada', 9.5), (2, 'grace', 8.25)")
            .expect("insert");
        assert_eq!(inserted, Outcome::Affected(2));
        let selected = database
            .execute("SELECT id, name FROM people")
            .expect("select");
        let (columns, rows) = rows_of(selected);
        assert_eq!(columns, vec!["id".to_string(), "name".to_string()]);
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(1), Value::Text("ada".into())],
                vec![Value::Int(2), Value::Text("grace".into())],
            ]
        );
    }

    #[test]
    fn where_filters_and_order_by_sorts() {
        let mut database = Database::default();
        database
            .execute("CREATE TABLE t (id INTEGER, name VARCHAR(8))")
            .expect("create");
        database
            .execute("INSERT INTO t VALUES (3, 'c'), (1, 'a'), (2, 'b')")
            .expect("insert");
        let filtered = database
            .execute("SELECT name FROM t WHERE id >= 2 AND name <> 'c'")
            .expect("select");
        let (_, rows) = rows_of(filtered);
        assert_eq!(rows, vec![vec![Value::Text("b".into())]]);

        let ordered = database
            .execute("SELECT id FROM t ORDER BY id DESC")
            .expect("select");
        let (_, rows) = rows_of(ordered);
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(3)],
                vec![Value::Int(2)],
                vec![Value::Int(1)],
            ]
        );
    }

    #[test]
    fn update_and_delete_report_touched_rows() {
        let mut database = Database::default();
        database
            .execute("CREATE TABLE t (id INTEGER, name VARCHAR(8))")
            .expect("create");
        database
            .execute("INSERT INTO t VALUES (1, 'a'), (2, 'b')")
            .expect("insert");
        let updated = database
            .execute("UPDATE t SET name = 'z' WHERE id = 2")
            .expect("update");
        assert_eq!(updated, Outcome::Affected(1));
        let selected = database
            .execute("SELECT name FROM t WHERE id = 2")
            .expect("select");
        let (_, rows) = rows_of(selected);
        assert_eq!(rows, vec![vec![Value::Text("z".into())]]);

        let deleted = database
            .execute("DELETE FROM t WHERE id = 1")
            .expect("delete");
        assert_eq!(deleted, Outcome::Affected(1));
        let remaining = database.execute("SELECT id FROM t").expect("select");
        let (_, rows) = rows_of(remaining);
        assert_eq!(rows, vec![vec![Value::Int(2)]]);
    }

    #[test]
    fn column_lists_and_defaults_fill_the_gaps() {
        let mut database = Database::default();
        database
            .execute("CREATE TABLE t (a INTEGER, b INTEGER, c VARCHAR(4))")
            .expect("create");
        database
            .execute("INSERT INTO t (c, a) VALUES ('x', 7)")
            .expect("insert");
        let selected = database.execute("SELECT * FROM t").expect("select");
        let (columns, rows) = rows_of(selected);
        assert_eq!(columns.len(), 3);
        assert_eq!(
            rows,
            vec![vec![Value::Int(7), Value::Null, Value::Text("x".into())]]
        );
    }

    #[test]
    fn errors_carry_the_documented_sqlstate() {
        let mut database = Database::default();
        let missing = database
            .execute("SELECT * FROM nope")
            .expect_err("no table");
        assert_eq!(missing.sqlstate, "42S02");
        let syntax = database.execute("SELECT").expect_err("syntax");
        assert_eq!(syntax.sqlstate, "42000");
        database
            .execute("CREATE TABLE t (a INTEGER)")
            .expect("create");
        let duplicate = database
            .execute("CREATE TABLE t (a INTEGER)")
            .expect_err("exists");
        assert_eq!(duplicate.sqlstate, "42S01");
        let column = database
            .execute("SELECT missing FROM t")
            .expect_err("no column");
        assert_eq!(column.sqlstate, "42S22");
        let or_clause = database
            .execute("DELETE FROM t WHERE a = 1 OR a = 2")
            .expect_err("or");
        assert_eq!(or_clause.sqlstate, "42000");
    }

    #[test]
    fn drop_table_removes_it_and_ordering_compares_text() {
        let mut database = Database::default();
        database
            .execute("CREATE TABLE t (name VARCHAR(8))")
            .expect("create");
        database
            .execute("INSERT INTO t VALUES ('b'), ('a')")
            .expect("insert");
        let ordered = database
            .execute("SELECT name FROM t ORDER BY name ASC")
            .expect("select");
        let (_, rows) = rows_of(ordered);
        assert_eq!(
            rows,
            vec![vec![Value::Text("a".into())], vec![Value::Text("b".into())],]
        );
        database.execute("DROP TABLE t").expect("drop");
        assert!(database.execute("SELECT * FROM t").is_err());
    }

    #[test]
    fn catalog_reports_the_declared_schema() {
        let mut database = Database::default();
        database
            .execute("CREATE TABLE t (id INTEGER, name VARCHAR(16))")
            .expect("create");
        let catalog = database.catalog();
        assert_eq!(catalog.len(), 1);
        let (name, columns) = catalog.first().cloned().expect("one table");
        assert_eq!(name, "t");
        assert_eq!(columns.len(), 2);
        assert_eq!(
            columns.first().map(|column| column.kind),
            Some(ColumnType::Integer)
        );
        assert_eq!(columns.get(1).map(|column| column.width), Some(16));
        assert_eq!(database.catalog().len(), 1);
    }

    #[test]
    fn nulls_never_match_a_comparison() {
        let mut database = Database::default();
        database
            .execute("CREATE TABLE t (a INTEGER)")
            .expect("create");
        database
            .execute("INSERT INTO t VALUES (NULL), (1)")
            .expect("insert");
        let selected = database
            .execute("SELECT a FROM t WHERE a = 1")
            .expect("select");
        let (_, rows) = rows_of(selected);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows.first(), Some(&vec![Value::Int(1)]));
    }

    #[test]
    fn statements_ignore_a_trailing_terminator_and_comments() {
        let mut database = Database::default();
        database
            .execute("CREATE TABLE t (a INTEGER);")
            .expect("create with terminator");
        database
            .execute("-- leading comment\nINSERT INTO t VALUES (4)")
            .expect("insert after comment");
        let selected = database.execute("SELECT a FROM t").expect("select");
        let (_, rows) = rows_of(selected);
        assert_eq!(rows, vec![vec![Value::Int(4)]]);
    }

    #[test]
    fn values_convert_to_text_and_integers() {
        assert_eq!(Value::Int(7).to_text(), "7");
        assert_eq!(Value::Real(1.5).to_text(), "1.5");
        assert_eq!(Value::Text("x".into()).to_int(), None);
        assert_eq!(Value::Text("12".into()).to_int(), Some(12));
        assert_eq!(Value::Null.to_int(), None);
        assert_eq!(Value::Null.to_text(), "");
        assert_eq!(ColumnType::Integer.sql_type(), 4);
        assert_eq!(ColumnType::Text.sql_type(), 12);
        assert_eq!(ColumnType::Text.size(64), 64);
    }
}
