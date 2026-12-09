//! One compile error, with the source position it was found at.
//!
//! `d3dcompiler` reports errors as a text blob a caller prints or parses, so the
//! only thing that matters is that the rendered form names the file, the line,
//! the column and what was wrong — the shape the guest's own
//! `D3DCompile`-failure handler expects.

/// A diagnostic produced while preprocessing, parsing or assembling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Diagnostic {
    /// The file the error is in: the entry file, or an `#include`d one.
    pub(super) file: String,
    /// 1-based line.
    pub(super) line: u32,
    /// 1-based column.
    pub(super) column: u32,
    /// What was wrong, without a trailing period.
    pub(super) message: String,
}

impl Diagnostic {
    /// A diagnostic at `file:line:column`.
    pub(super) fn new(
        file: impl Into<String>,
        line: u32,
        column: u32,
        message: impl Into<String>,
    ) -> Self {
        Self {
            file: file.into(),
            line,
            column,
            message: message.into(),
        }
    }

    /// The first line of the error blob `d3dcompiler` would hand back:
    /// `file(line,col): error: message`.
    pub(super) fn render(&self) -> String {
        format!(
            "{}({},{}-{}): error: {}\n",
            self.file, self.line, self.column, self.column, self.message
        )
    }
}
