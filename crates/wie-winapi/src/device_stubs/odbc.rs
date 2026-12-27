//! `ODBC32.dll` — connection management, statement execution, bound fetches and
//! diagnostics over the session's in-memory engine ([`super::sql`]).

use anyhow::Result;

use crate::guest_memory::{read_bytes, write_bytes, write_u16, write_u32, write_u64};
use crate::kernel32::read_wide_string_from_cpu;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

use super::sql;
use super::wide_multistring;

pub(crate) const SQL_SUCCESS: u64 = 0;
pub(crate) const SQL_NO_DATA: u64 = 100;
pub(crate) const SQL_ERROR: u64 = 0xFFFF; // (SQLRETURN)(-1)
pub(crate) const SQL_INVALID_HANDLE: u64 = 0xFFFE; // (SQLRETURN)(-2)

pub(crate) const SQL_HANDLE_ENV: u16 = 1;
pub(crate) const SQL_HANDLE_DBC: u16 = 2;
pub(crate) const SQL_HANDLE_STMT: u16 = 3;
pub(crate) const SQL_HANDLE_DESC: u16 = 4;

const SQL_C_WCHAR: i16 = -8;
const SQL_C_BINARY: i16 = -2;
const SQL_C_SLONG: i16 = 4;
const SQL_C_SHORT: i16 = 5;
const SQL_C_FLOAT: i16 = 7;
const SQL_C_DOUBLE: i16 = 8;
const SQL_NULL_DATA: i64 = -1;

/// One diagnostic record: an SQLSTATE and its message.
#[derive(Debug, Clone)]
pub(crate) struct Diagnostic {
    pub(crate) sqlstate: [u8; 5],
    pub(crate) message: String,
}

impl Diagnostic {
    pub(crate) fn new(sqlstate: &str, message: impl Into<String>) -> Self {
        let mut state = *b"HY000";
        for (slot, byte) in state.iter_mut().zip(sqlstate.as_bytes().iter().take(5)) {
            *slot = *byte;
        }
        Self {
            sqlstate: state,
            message: message.into(),
        }
    }
}

/// One `SQLBindCol` registration.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ColumnBinding {
    /// `SQL_C_*` target type.
    pub(crate) c_type: i16,
    /// Guest address the value is written to.
    pub(crate) buffer: u64,
    /// The buffer's capacity in bytes.
    pub(crate) buffer_len: u64,
    /// Guest `SQLLEN` the length (or `SQL_NULL_DATA`) is written to.
    pub(crate) indicator: u64,
}

/// One `SQLHSTMT`: the statement text, its result set, and its cursor.
#[derive(Debug, Default)]
pub(crate) struct Statement {
    /// The connection the statement belongs to.
    pub(crate) connection: u64,
    /// The SQL text, as prepared or executed.
    pub(crate) text: String,
    /// The result set's columns (empty for a statement with no rows).
    pub(crate) columns: Vec<sql::Column>,
    /// The result set's rows.
    pub(crate) rows: Vec<Vec<sql::Value>>,
    /// The current row index; `-1` before the first `SQLFetch`.
    pub(crate) cursor: isize,
    /// The last `SQLRowCount`.
    pub(crate) affected: usize,
    /// The result set is open (a `SQLFetch` may advance it).
    pub(crate) open: bool,
    /// The statement was prepared but not executed.
    pub(crate) prepared_only: bool,
    /// Column bindings, keyed by 1-based column number.
    pub(crate) bindings: foldhash::HashMap<u16, ColumnBinding>,
}

impl Statement {
    /// The row the cursor points at, if any.
    pub(crate) fn current_row(&self) -> Option<&Vec<sql::Value>> {
        usize::try_from(self.cursor)
            .ok()
            .and_then(|index| self.rows.get(index))
    }

    /// Clear the result set and rewind the cursor: what `SQLCloseCursor` and a
    /// re-execute do.
    pub(crate) fn close_result(&mut self) {
        self.columns.clear();
        self.rows.clear();
        self.cursor = -1;
        self.open = false;
    }
}

/// One allocated ODBC handle (`SQLHANDLE`).
#[derive(Debug)]
pub(crate) struct OdbcHandle {
    pub(crate) kind: u16,
    pub(crate) parent: u64,
    pub(crate) odbc_version: u32,
    pub(crate) connected: bool,
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) statement: Option<Statement>,
}

impl OdbcHandle {
    fn new(kind: u16, parent: u64) -> Self {
        Self {
            kind,
            parent,
            odbc_version: 3,
            connected: false,
            diagnostics: Vec::new(),
            statement: None,
        }
    }

    /// A handle of `kind` for the tests that only exercise the tables.
    #[cfg(test)]
    pub(crate) fn new_for_test(kind: u16, parent: u64) -> Self {
        Self::new(kind, parent)
    }

    /// Replace the diagnostic records with one failure.
    fn fail(&mut self, sqlstate: &str, message: impl Into<String>) {
        self.diagnostics = vec![Diagnostic::new(sqlstate, message)];
    }

    /// Clear the diagnostics: a successful call retires the last error.
    fn clear(&mut self) {
        self.diagnostics.clear();
    }
}

/// `SQLRETURN SQLAllocHandle(SQLSMALLINT HandleType, SQLHANDLE InputHandle,
/// SQLHANDLE *OutputHandlePtr)`
///
/// The handle-kind chain is enforced (`ENV` → `DBC` → `STMT`), as ODBC documents:
/// a statement allocated off a statement is an error, not a handle.
pub(super) fn handle_alloc_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle_type = (ctx.engine.read_rcx()? & 0xFFFF) as u16;
    let input_handle = ctx.engine.read_rdx()?;
    let out_ptr = ctx.engine.read_r8()?;
    if out_ptr == 0 {
        return ctx.finish(SQL_ERROR);
    }
    match handle_type {
        SQL_HANDLE_ENV => {}
        SQL_HANDLE_DBC | SQL_HANDLE_STMT | SQL_HANDLE_DESC => {
            let Some(parent) = ctx.state.devices().odbc_handles.get(&input_handle) else {
                write_u64(&mut *ctx.engine, out_ptr, 0)?;
                return ctx.finish(SQL_INVALID_HANDLE);
            };
            let expected = match handle_type {
                SQL_HANDLE_DBC => SQL_HANDLE_ENV,
                _ => SQL_HANDLE_DBC,
            };
            if parent.kind != expected {
                write_u64(&mut *ctx.engine, out_ptr, 0)?;
                return ctx.finish(SQL_ERROR);
            }
        }
        _ => {
            write_u64(&mut *ctx.engine, out_ptr, 0)?;
            return ctx.finish(SQL_ERROR);
        }
    }
    let h = ctx.state.devices().alloc_handle();
    let mut handle = OdbcHandle::new(handle_type, input_handle);
    if handle_type == SQL_HANDLE_STMT {
        handle.statement = Some(Statement {
            connection: input_handle,
            cursor: -1,
            ..Statement::default()
        });
    }
    ctx.state.devices().odbc_handles.insert(h, handle);
    write_u64(&mut *ctx.engine, out_ptr, h)?;
    ctx.finish(SQL_SUCCESS)
}

/// `SQLRETURN SQLFreeHandle(SQLSMALLINT HandleType, SQLHANDLE Handle)`
pub(super) fn handle_free_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rdx()?;
    let removed = ctx.state.devices().odbc_handles.remove(&handle).is_some();
    if removed {
        ctx.state
            .devices()
            .odbc_handles
            .retain(|_, candidate| candidate.parent != handle);
    }
    ctx.finish(if removed {
        SQL_SUCCESS
    } else {
        SQL_INVALID_HANDLE
    })
}

/// `SQLRETURN SQLFreeStmt(SQLHSTMT hstmt, SQLUSMALLINT fOption)`
///
/// `SQL_CLOSE` empties the result set, `SQL_DROP` retires the statement,
/// `SQL_UNBIND` clears the bindings and `SQL_RESET_PARAMS` is accepted (this
/// engine has no parameter arrays).
pub(super) fn handle_free_stmt(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let option = (ctx.engine.read_rdx()? & 0xFFFF) as u16;
    match option {
        0 => handle_close_cursor(ctx),
        1 => handle_free_handle(ctx),
        2 => {
            let h = ctx.engine.read_rcx()?;
            let Some(handle) = ctx.state.devices().odbc_handles.get_mut(&h) else {
                return ctx.finish(SQL_INVALID_HANDLE);
            };
            let Some(statement) = handle.statement.as_mut() else {
                return ctx.finish(SQL_INVALID_HANDLE);
            };
            statement.bindings.clear();
            ctx.finish(SQL_SUCCESS)
        }
        3 => ctx.finish(SQL_SUCCESS),
        _ => ctx.finish(SQL_ERROR),
    }
}

/// `SQLRETURN SQLSetEnvAttr(SQLHENV EnvironmentHandle, SQLINTEGER Attribute,
/// SQLPOINTER ValuePtr, SQLINTEGER StringLength)`
pub(super) fn handle_set_env_attr(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let attr = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SQLSetEnvAttr")?;
    let val = ctx.engine.read_r8()?;
    let Some(entry) = ctx.state.devices().odbc_handles.get_mut(&h) else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    if attr == 200 {
        // SQL_ATTR_ODBC_VERSION
        entry.odbc_version = (val & 0xFFFF_FFFF) as u32;
    }
    ctx.finish(SQL_SUCCESS)
}

/// `SQLRETURN SQLGetEnvAttr(SQLHENV EnvironmentHandle, SQLINTEGER Attribute,
/// SQLPOINTER ValuePtr, SQLINTEGER BufferLength, SQLINTEGER *StringLength)`
pub(super) fn handle_get_env_attr(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let val_ptr = ctx.engine.read_r8()?;
    let len_ptr = arg(&mut *ctx.engine, 4)?;
    let Some(ver) = ctx
        .state
        .devices()
        .odbc_handles
        .get(&h)
        .map(|entry| entry.odbc_version)
    else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    if val_ptr != 0 {
        write_u32(&mut *ctx.engine, val_ptr, ver)?;
    }
    if len_ptr != 0 {
        write_u32(&mut *ctx.engine, len_ptr, 4)?;
    }
    ctx.finish(SQL_SUCCESS)
}

/// `SQLRETURN SQLSetConnectAttr(SQLHDBC ConnectionHandle, SQLINTEGER Attribute,
/// SQLPOINTER ValuePtr, SQLINTEGER StringLength)`
pub(super) fn handle_set_connect_attr(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    if !ctx.state.devices().odbc_handles.contains_key(&h) {
        return ctx.finish(SQL_INVALID_HANDLE);
    }
    ctx.finish(SQL_SUCCESS)
}

/// `SQLRETURN SQLGetConnectAttr(SQLHDBC ConnectionHandle, SQLINTEGER Attribute,
/// SQLPOINTER ValuePtr, SQLINTEGER BufferLength, SQLINTEGER *StringLengthPtr)`
pub(super) fn handle_get_connect_attr(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let val_ptr = ctx.engine.read_r8()?;
    let len_ptr = arg(&mut *ctx.engine, 4)?;
    if !ctx.state.devices().odbc_handles.contains_key(&h) {
        return ctx.finish(SQL_INVALID_HANDLE);
    }
    if val_ptr != 0 {
        write_u32(&mut *ctx.engine, val_ptr, 0)?;
    }
    if len_ptr != 0 {
        write_u32(&mut *ctx.engine, len_ptr, 4)?;
    }
    ctx.finish(SQL_SUCCESS)
}

/// `SQLRETURN SQLConnect(SQLHDBC ConnectionHandle, SQLCHAR *ServerName,
/// SQLSMALLINT NameLength1, SQLCHAR *UserName, SQLSMALLINT NameLength2,
/// SQLCHAR *Authentication, SQLSMALLINT NameLength3)`
///
/// Connects the handle to the session's in-memory database. Every name reaches the
/// same engine: there is one database per session, and a driver manager would only
/// add indirection.
pub(super) fn handle_connect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let Some(entry) = ctx.state.devices().odbc_handles.get_mut(&h) else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    if entry.kind != SQL_HANDLE_DBC {
        entry.fail("HY000", "[WIE ODBC] Not a connection handle");
        return ctx.finish(SQL_ERROR);
    }
    entry.connected = true;
    entry.clear();
    ctx.finish(SQL_SUCCESS)
}

/// `SQLRETURN SQLDriverConnect(SQLHDBC hdbc, SQLHWND hwnd, SQLCHAR *szConnStrIn,
/// SQLSMALLINT cbConnStrIn, SQLCHAR *szConnStrOut, SQLSMALLINT cbConnStrOutMax,
/// SQLSMALLINT *pcbConnStrOut, SQLUSMALLINT fDriverCompletion)`
///
/// There is no dialog to show, so every connection string is accepted as-is and
/// the driver reports its own name back.
pub(super) fn handle_driver_connect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let out_ptr = arg(&mut *ctx.engine, 4)?;
    let out_max = arg(&mut *ctx.engine, 5)?;
    let out_len_ptr = arg(&mut *ctx.engine, 6)?;
    let Some(entry) = ctx.state.devices().odbc_handles.get_mut(&h) else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    if entry.kind != SQL_HANDLE_DBC {
        entry.fail("HY000", "[WIE ODBC] Not a connection handle");
        return ctx.finish(SQL_ERROR);
    }
    entry.connected = true;
    entry.clear();
    let name = b"DSN=WIE;DBQ=:memory:\0";
    if out_len_ptr != 0 {
        write_u16(
            &mut *ctx.engine,
            out_len_ptr,
            u16::try_from(name.len()).unwrap_or(u16::MAX),
        )?;
    }
    if out_ptr != 0 && out_max != 0 {
        let cap = (out_max & 0xFFFF) as usize;
        let take = name.len().min(cap);
        if let Some(slice) = name.get(..take) {
            write_bytes(&mut *ctx.engine, out_ptr, slice)?;
        }
    }
    ctx.finish(SQL_SUCCESS)
}

/// `SQLRETURN SQLDisconnect(SQLHDBC ConnectionHandle)`
pub(super) fn handle_disconnect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let Some(entry) = ctx.state.devices().odbc_handles.get_mut(&h) else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    entry.connected = false;
    entry.clear();
    ctx.finish(SQL_SUCCESS)
}

/// Read a statement's text: a counted ANSI/UTF-16 buffer, or a NUL-terminated
/// string when the caller passes `SQL_NTS` (a negative length).
fn read_text(
    ctx: &mut HandlerContext<'_>,
    pointer: u64,
    length: i16,
    wide: bool,
) -> Result<String> {
    if pointer == 0 {
        return Ok(String::new());
    }
    if length < 0 {
        return if wide {
            read_wide_string_from_cpu(&mut *ctx.engine, pointer, 8192)
        } else {
            crate::guest_string::read_arg_string(&mut *ctx.engine, pointer, false)
        };
    }
    let count = usize::try_from(length).unwrap_or(0);
    let mut raw = vec![0u8; if wide { count * 2 } else { count }];
    if count != 0 {
        read_bytes(&mut *ctx.engine, pointer, &mut raw)?;
    }
    Ok(if wide {
        let units: Vec<u16> = raw
            .chunks(2)
            .filter_map(|pair| <[u8; 2]>::try_from(pair).ok())
            .map(u16::from_le_bytes)
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(&raw).into_owned()
    })
}

/// Run `text` on statement `h` and install its result set.
fn execute_statement(
    ctx: &mut HandlerContext<'_>,
    h: u64,
    text: &str,
) -> Result<WinApiHandlerResult> {
    let Some(entry) = ctx.state.devices().odbc_handles.get(&h) else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    if entry.kind != SQL_HANDLE_STMT {
        return ctx.finish(SQL_INVALID_HANDLE);
    }
    let connection = entry
        .statement
        .as_ref()
        .map(|statement| statement.connection)
        .unwrap_or(0);
    if !ctx
        .state
        .devices()
        .odbc_handles
        .get(&connection)
        .is_some_and(|dbc| dbc.connected)
    {
        if let Some(entry) = ctx.state.devices().odbc_handles.get_mut(&h) {
            entry.fail("08003", "[WIE ODBC] Connection does not exist");
        }
        return ctx.finish(SQL_ERROR);
    }
    let outcome = ctx.state.devices().database.execute(text);
    let Some(entry) = ctx.state.devices().odbc_handles.get_mut(&h) else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    let Some(statement) = entry.statement.as_mut() else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    statement.text = text.to_string();
    statement.prepared_only = false;
    statement.close_result();
    match outcome {
        Ok(sql::Outcome::Rows { columns, rows }) => {
            statement.affected = rows.len();
            statement.columns = columns;
            statement.rows = rows;
            statement.open = true;
            statement.cursor = -1;
            entry.clear();
            ctx.finish(SQL_SUCCESS)
        }
        Ok(sql::Outcome::Affected(count)) => {
            statement.affected = count;
            entry.clear();
            ctx.finish(SQL_SUCCESS)
        }
        Err(error) => {
            statement.affected = 0;
            entry.fail(error.sqlstate, format!("[WIE ODBC] {}", error.message));
            ctx.finish(SQL_ERROR)
        }
    }
}

/// `SQLRETURN SQLExecDirect(SQLHSTMT StatementHandle, SQLCHAR *StatementText,
/// SQLINTEGER TextLength)` / `SQLExecDirectW`.
pub(super) fn handle_exec_direct(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    exec_direct(ctx, false)
}

/// `SQLExecDirectW` — the UTF-16 spelling of [`handle_exec_direct`].
pub(super) fn handle_exec_direct_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    exec_direct(ctx, true)
}

fn exec_direct(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let text_ptr = ctx.engine.read_rdx()?;
    let length = (ctx.engine.read_r8()? & 0xFFFF) as i16;
    let text = read_text(ctx, text_ptr, length, wide)?;
    execute_statement(ctx, h, &text)
}

/// `SQLRETURN SQLPrepare(SQLHSTMT StatementHandle, SQLCHAR *StatementText,
/// SQLINTEGER TextLength)` — stores the text without running it.
pub(super) fn handle_prepare(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    prepare(ctx, false)
}

/// `SQLPrepareW` — the UTF-16 spelling of [`handle_prepare`].
pub(super) fn handle_prepare_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    prepare(ctx, true)
}

fn prepare(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let text_ptr = ctx.engine.read_rdx()?;
    let length = (ctx.engine.read_r8()? & 0xFFFF) as i16;
    let text = read_text(ctx, text_ptr, length, wide)?;
    let Some(handle) = ctx.state.devices().odbc_handles.get_mut(&h) else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    let Some(statement) = handle.statement.as_mut() else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    statement.text = text;
    statement.prepared_only = true;
    statement.close_result();
    handle.clear();
    ctx.finish(SQL_SUCCESS)
}

/// `SQLRETURN SQLExecute(SQLHSTMT StatementHandle)` — runs the prepared text.
pub(super) fn handle_execute(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let text = ctx
        .state
        .devices()
        .odbc_handles
        .get(&h)
        .and_then(|handle| handle.statement.as_ref())
        .map(|statement| statement.text.clone())
        .unwrap_or_default();
    if text.trim().is_empty() {
        if let Some(handle) = ctx.state.devices().odbc_handles.get_mut(&h) {
            handle.fail("HY010", "[WIE ODBC] No statement was prepared");
        }
        return ctx.finish(SQL_ERROR);
    }
    execute_statement(ctx, h, &text)
}

/// `SQLRETURN SQLBindCol(SQLHSTMT StatementHandle, SQLUSMALLINT ColumnNumber,
/// SQLSMALLINT TargetType, SQLPOINTER TargetValuePtr, SQLLEN BufferLength,
/// SQLLEN *StrLen_or_Ind)`
pub(super) fn handle_bind_col(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let column = (ctx.engine.read_rdx()? & 0xFFFF) as u16;
    let target_type = (ctx.engine.read_r8()? & 0xFFFF) as i16;
    let buffer = ctx.engine.read_r9()?;
    let buffer_len = arg(&mut *ctx.engine, 4)?;
    let indicator = arg(&mut *ctx.engine, 5)?;
    let Some(handle) = ctx.state.devices().odbc_handles.get_mut(&h) else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    let Some(statement) = handle.statement.as_mut() else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    if column == 0 {
        statement.bindings.clear();
        return ctx.finish(SQL_SUCCESS);
    }
    statement.bindings.insert(
        column,
        ColumnBinding {
            c_type: target_type,
            buffer,
            buffer_len,
            indicator,
        },
    );
    ctx.finish(SQL_SUCCESS)
}

/// `SQLRETURN SQLFetch(SQLHSTMT StatementHandle)`
///
/// Advances the cursor one row and writes every bound column into the guest's
/// buffers — the loop a bound ODBC application runs.
pub(super) fn handle_fetch(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let Some(handle) = ctx.state.devices().odbc_handles.get_mut(&h) else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    let Some(statement) = handle.statement.as_mut() else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    if !statement.open {
        return ctx.finish(SQL_NO_DATA);
    }
    let next = statement.cursor.saturating_add(1);
    if usize::try_from(next)
        .ok()
        .is_none_or(|index| index >= statement.rows.len())
    {
        statement.cursor = statement.rows.len() as isize - 1;
        return ctx.finish(SQL_NO_DATA);
    }
    statement.cursor = next;
    let row = statement.current_row().cloned().unwrap_or_default();
    let bindings: Vec<(u16, ColumnBinding)> = statement
        .bindings
        .iter()
        .map(|(column, binding)| (*column, *binding))
        .collect();
    for (column, binding) in bindings {
        let index = usize::from(column).saturating_sub(1);
        let Some(value) = row.get(index) else {
            continue;
        };
        write_bound_value(ctx, value, &binding)?;
    }
    ctx.finish(SQL_SUCCESS)
}

/// `SQLRETURN SQLGetData(SQLHSTMT StatementHandle, SQLUSMALLINT Col_or_Param_Num,
/// SQLSMALLINT TargetType, SQLPOINTER TargetValuePtr, SQLLEN BufferLength,
/// SQLLEN *StrLen_or_IndPtr)`
pub(super) fn handle_get_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let column = (ctx.engine.read_rdx()? & 0xFFFF) as u16;
    let target_type = (ctx.engine.read_r8()? & 0xFFFF) as i16;
    let buffer = ctx.engine.read_r9()?;
    let buffer_len = arg(&mut *ctx.engine, 4)?;
    let indicator = arg(&mut *ctx.engine, 5)?;
    let Some(handle) = ctx.state.devices().odbc_handles.get(&h) else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    let Some(statement) = handle.statement.as_ref() else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    let Some(row) = statement.current_row() else {
        return ctx.finish(SQL_NO_DATA);
    };
    let index = usize::from(column).saturating_sub(1);
    let Some(value) = row.get(index).cloned() else {
        return ctx.finish(SQL_ERROR);
    };
    let binding = ColumnBinding {
        c_type: target_type,
        buffer,
        buffer_len,
        indicator,
    };
    write_bound_value(ctx, &value, &binding)?;
    ctx.finish(SQL_SUCCESS)
}

/// Convert one value into the caller's bound buffer, honouring the `SQL_C_*`
/// target type and writing the length/indicator alongside it.
pub(crate) fn write_bound_value(
    ctx: &mut HandlerContext<'_>,
    value: &sql::Value,
    binding: &ColumnBinding,
) -> Result<()> {
    if value == &sql::Value::Null {
        if binding.indicator != 0 {
            write_bytes(
                &mut *ctx.engine,
                binding.indicator,
                &SQL_NULL_DATA.to_le_bytes(),
            )?;
        }
        return Ok(());
    }
    let length: i64 = match binding.c_type {
        SQL_C_SLONG => {
            let narrowed = i32::try_from(value.to_int().unwrap_or(0)).unwrap_or(0);
            if binding.buffer != 0 {
                write_bytes(&mut *ctx.engine, binding.buffer, &narrowed.to_le_bytes())?;
            }
            4
        }
        SQL_C_SHORT => {
            let narrowed = i16::try_from(value.to_int().unwrap_or(0)).unwrap_or(0);
            if binding.buffer != 0 {
                write_bytes(&mut *ctx.engine, binding.buffer, &narrowed.to_le_bytes())?;
            }
            2
        }
        SQL_C_FLOAT => {
            let number = value.to_int().map_or(0.0, |int| int as f64) as f32;
            if binding.buffer != 0 {
                write_bytes(&mut *ctx.engine, binding.buffer, &number.to_le_bytes())?;
            }
            4
        }
        SQL_C_DOUBLE => {
            let number = value.to_int().map_or(0.0, |int| int as f64);
            if binding.buffer != 0 {
                write_bytes(&mut *ctx.engine, binding.buffer, &number.to_le_bytes())?;
            }
            8
        }
        SQL_C_WCHAR => {
            let units: Vec<u8> = value
                .to_text()
                .encode_utf16()
                .flat_map(|unit| unit.to_le_bytes())
                .collect();
            let full = units.len();
            let capacity = usize::try_from(binding.buffer_len).unwrap_or(0);
            let take = full.min(capacity.saturating_sub(2) & !1);
            if binding.buffer != 0 {
                if let Some(slice) = units.get(..take) {
                    write_bytes(&mut *ctx.engine, binding.buffer, slice)?;
                }
                let after = binding
                    .buffer
                    .wrapping_add(u64::try_from(take).unwrap_or(0));
                write_bytes(&mut *ctx.engine, after, &0u16.to_le_bytes())?;
            }
            i64::try_from(full / 2).unwrap_or(0)
        }
        SQL_C_BINARY => {
            let bytes = value.to_text().into_bytes();
            let capacity = usize::try_from(binding.buffer_len).unwrap_or(0);
            let take = bytes.len().min(capacity);
            if binding.buffer != 0
                && let Some(slice) = bytes.get(..take)
            {
                write_bytes(&mut *ctx.engine, binding.buffer, slice)?;
            }
            i64::try_from(bytes.len()).unwrap_or(0)
        }
        // `SQL_C_CHAR` and every type this engine does not specialise.
        _ => {
            let mut bytes = value.to_text().into_bytes();
            let length = i64::try_from(bytes.len()).unwrap_or(0);
            let capacity = usize::try_from(binding.buffer_len).unwrap_or(0);
            bytes.truncate(bytes.len().min(capacity.saturating_sub(1)));
            bytes.push(0);
            if binding.buffer != 0 {
                write_bytes(&mut *ctx.engine, binding.buffer, &bytes)?;
            }
            length
        }
    };
    if binding.indicator != 0 {
        write_bytes(&mut *ctx.engine, binding.indicator, &length.to_le_bytes())?;
    }
    Ok(())
}

/// `SQLRETURN SQLNumResultCols(SQLHSTMT StatementHandle, SQLSMALLINT *ColumnCount)`
pub(super) fn handle_num_result_cols(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_rdx()?;
    let Some(handle) = ctx.state.devices().odbc_handles.get(&h) else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    let Some(statement) = handle.statement.as_ref() else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    if out != 0 {
        write_u16(
            &mut *ctx.engine,
            out,
            u16::try_from(statement.columns.len()).unwrap_or(0),
        )?;
    }
    ctx.finish(SQL_SUCCESS)
}

/// `SQLRETURN SQLRowCount(SQLHSTMT StatementHandle, SQLLEN *RowCountPtr)`
pub(super) fn handle_row_count(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_rdx()?;
    let Some(handle) = ctx.state.devices().odbc_handles.get(&h) else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    let affected = handle
        .statement
        .as_ref()
        .map(|statement| statement.affected)
        .unwrap_or(0);
    if out != 0 {
        write_bytes(
            &mut *ctx.engine,
            out,
            &i64::try_from(affected).unwrap_or(0).to_le_bytes(),
        )?;
    }
    ctx.finish(SQL_SUCCESS)
}

/// `SQLRETURN SQLDescribeCol(SQLHSTMT StatementHandle, SQLUSMALLINT ColumnNumber,
/// SQLCHAR *ColumnName, SQLSMALLINT BufferLength, SQLSMALLINT *NameLengthPtr,
/// SQLSMALLINT *DataTypePtr, SQLULEN *ColumnSizePtr,
/// SQLSMALLINT *DecimalDigitsPtr, SQLSMALLINT *NullablePtr)`
pub(super) fn handle_describe_col(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    describe_col(ctx, false)
}

/// `SQLDescribeColW` — the UTF-16 spelling of [`handle_describe_col`].
pub(super) fn handle_describe_col_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    describe_col(ctx, true)
}

fn describe_col(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let column = (ctx.engine.read_rdx()? & 0xFFFF) as u16;
    let name_ptr = ctx.engine.read_r8()?;
    let name_cap = (ctx.engine.read_r9()? & 0xFFFF) as usize;
    let name_len_ptr = arg(&mut *ctx.engine, 4)?;
    let type_ptr = arg(&mut *ctx.engine, 5)?;
    let size_ptr = arg(&mut *ctx.engine, 6)?;
    let digits_ptr = arg(&mut *ctx.engine, 7)?;
    let nullable_ptr = arg(&mut *ctx.engine, 8)?;
    let Some(handle) = ctx.state.devices().odbc_handles.get(&h) else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    let Some(statement) = handle.statement.as_ref() else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    let index = usize::from(column).saturating_sub(1);
    let Some(descriptor) = statement.columns.get(index) else {
        return ctx.finish(SQL_ERROR);
    };
    let name = descriptor.name.clone();
    let sql_type = descriptor.kind.sql_type();
    let size = descriptor.kind.size(descriptor.width);
    if name_len_ptr != 0 {
        write_u16(
            &mut *ctx.engine,
            name_len_ptr,
            u16::try_from(name.len()).unwrap_or(u16::MAX),
        )?;
    }
    if name_ptr != 0 && name_cap != 0 {
        if wide {
            let raw = wide_multistring(&[name.as_str()]);
            let take = raw.len().min(name_cap * 2);
            if let Some(slice) = raw.get(..take) {
                write_bytes(&mut *ctx.engine, name_ptr, slice)?;
            }
        } else {
            let mut bytes = name.clone().into_bytes();
            bytes.truncate(name_cap.saturating_sub(1));
            bytes.push(0);
            write_bytes(&mut *ctx.engine, name_ptr, &bytes)?;
        }
    }
    if type_ptr != 0 {
        write_u16(&mut *ctx.engine, type_ptr, sql_type)?;
    }
    if size_ptr != 0 {
        write_bytes(&mut *ctx.engine, size_ptr, &u64::from(size).to_le_bytes())?;
    }
    if digits_ptr != 0 {
        write_u16(&mut *ctx.engine, digits_ptr, 0)?;
    }
    if nullable_ptr != 0 {
        write_u16(&mut *ctx.engine, nullable_ptr, 2)?; // SQL_NULLABLE
    }
    ctx.finish(SQL_SUCCESS)
}

/// `SQLRETURN SQLTables(SQLHSTMT StatementHandle, SQLCHAR *CatalogName,
/// SQLSMALLINT NameLength1, SQLCHAR *SchemaName, SQLSMALLINT NameLength2,
/// SQLCHAR *TableName, SQLSMALLINT NameLength3, SQLCHAR *TableType,
/// SQLSMALLINT NameLength4)`
///
/// Enumerates the session's tables as a result set of `TABLE_CAT`, `TABLE_SCHEM`,
/// `TABLE_NAME`, `TABLE_TYPE` — the catalog query a generic browser issues.
pub(super) fn handle_tables(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    if !ctx.state.devices().odbc_handles.contains_key(&h) {
        return ctx.finish(SQL_INVALID_HANDLE);
    }
    let catalog = ctx.state.devices().database.catalog();
    let columns = vec![
        sql::Column::text("TABLE_CAT", 128),
        sql::Column::text("TABLE_SCHEM", 128),
        sql::Column::text("TABLE_NAME", 128),
        sql::Column::text("TABLE_TYPE", 32),
    ];
    let rows: Vec<Vec<sql::Value>> = catalog
        .iter()
        .map(|(name, _)| {
            vec![
                sql::Value::Null,
                sql::Value::Null,
                sql::Value::Text(name.clone()),
                sql::Value::Text("TABLE".to_string()),
            ]
        })
        .collect();
    let count = rows.len();
    let Some(handle) = ctx.state.devices().odbc_handles.get_mut(&h) else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    let Some(statement) = handle.statement.as_mut() else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    statement.close_result();
    statement.columns = columns;
    statement.rows = rows;
    statement.affected = count;
    statement.open = true;
    statement.cursor = -1;
    handle.clear();
    ctx.finish(SQL_SUCCESS)
}

/// `SQLRETURN SQLCloseCursor(SQLHSTMT StatementHandle)`
pub(super) fn handle_close_cursor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let Some(handle) = ctx.state.devices().odbc_handles.get_mut(&h) else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    let Some(statement) = handle.statement.as_mut() else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    statement.close_result();
    handle.clear();
    ctx.finish(SQL_SUCCESS)
}

/// `SQLRETURN SQLSetStmtAttr(...)` — accepted: the engine has no statement
/// attributes to configure.
pub(super) fn handle_success(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(SQL_SUCCESS)
}

/// `SQLEndTran` / `SQLDataSources` / `SQLDrivers` with nothing to enumerate.
pub(super) fn handle_no_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(SQL_NO_DATA)
}

/// `SQLRETURN SQLGetDiagRec(SQLSMALLINT HandleType, SQLHANDLE Handle,
/// SQLSMALLINT RecNumber, SQLCHAR *Sqlstate, SQLINTEGER *NativeError,
/// SQLCHAR *MessageText, SQLSMALLINT BufferLength, SQLSMALLINT *TextLength)`
pub(super) fn handle_get_diag_rec_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    write_diag_rec(ctx, false)
}

/// The wide form of [`handle_get_diag_rec_a`].
pub(super) fn handle_get_diag_rec_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    write_diag_rec(ctx, true)
}

fn write_diag_rec(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rdx()?;
    let record = (ctx.engine.read_r8()? & 0xFFFF) as u16;
    let state_ptr = ctx.engine.read_r9()?;
    let native_ptr = arg(&mut *ctx.engine, 4)?;
    let message_ptr = arg(&mut *ctx.engine, 5)?;
    let message_cap = (arg(&mut *ctx.engine, 6)? & 0xFFFF) as usize;
    let text_len_ptr = arg(&mut *ctx.engine, 7)?;
    let Some(records) = ctx
        .state
        .devices()
        .odbc_handles
        .get(&h)
        .map(|entry| entry.diagnostics.clone())
    else {
        return ctx.finish(SQL_INVALID_HANDLE);
    };
    let index = usize::from(record).saturating_sub(1);
    let Some(diagnostic) = records.get(index).cloned() else {
        return ctx.finish(SQL_NO_DATA);
    };
    if state_ptr != 0 {
        let mut raw = [0u8; 6];
        raw[..5].copy_from_slice(&diagnostic.sqlstate);
        if wide {
            let units: Vec<u8> = raw
                .iter()
                .flat_map(|byte| u16::from(*byte).to_le_bytes())
                .collect();
            write_bytes(&mut *ctx.engine, state_ptr, &units)?;
        } else {
            write_bytes(&mut *ctx.engine, state_ptr, &raw)?;
        }
    }
    if native_ptr != 0 {
        write_u32(&mut *ctx.engine, native_ptr, 0)?;
    }
    let message = diagnostic.message;
    if wide {
        let units: Vec<u8> = message
            .encode_utf16()
            .flat_map(|unit| unit.to_le_bytes())
            .collect();
        let units_count = units.len() / 2;
        if text_len_ptr != 0 {
            write_u16(
                &mut *ctx.engine,
                text_len_ptr,
                u16::try_from(units_count).unwrap_or(u16::MAX),
            )?;
        }
        if message_ptr != 0 && message_cap > 0 {
            let take = units_count.min(message_cap.saturating_sub(1)) * 2;
            if let Some(slice) = units.get(..take) {
                write_bytes(&mut *ctx.engine, message_ptr, slice)?;
            }
            let at = message_ptr.wrapping_add(u64::try_from(take).unwrap_or(0));
            write_bytes(&mut *ctx.engine, at, &0u16.to_le_bytes())?;
        }
    } else {
        let bytes = message.as_bytes();
        if text_len_ptr != 0 {
            write_u16(
                &mut *ctx.engine,
                text_len_ptr,
                u16::try_from(bytes.len()).unwrap_or(u16::MAX),
            )?;
        }
        if message_ptr != 0 && message_cap > 0 {
            let take = bytes.len().min(message_cap.saturating_sub(1));
            let mut out = bytes.get(..take).map(<[u8]>::to_vec).unwrap_or_default();
            out.push(0);
            write_bytes(&mut *ctx.engine, message_ptr, &out)?;
        }
    }
    ctx.finish(SQL_SUCCESS)
}
