//! The crate's single error type.

use std::fmt;

use crate::pipeline::VertexFormat;

/// Every failure a safe-metal call can report.
///
/// Out-of-range arguments are reported instead of being passed to Metal,
/// which would otherwise read or write outside a resource on the GPU.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// No Metal device is available on this machine.
    NoDevice,
    /// Metal returned no object for a `new…` call.
    Creation(&'static str),
    /// A byte or element range falls outside the resource it addresses.
    OutOfBounds {
        /// What was being addressed (e.g. "buffer write", "vertex fetch").
        what: &'static str,
        /// First byte or element requested.
        start: u64,
        /// Bytes or elements requested.
        len: u64,
        /// Size of the resource in the same unit.
        limit: u64,
    },
    /// An argument is invalid for a reason other than its range.
    InvalidArgument(&'static str),
    /// A required binding (pipeline, buffer, texture) is missing at draw time.
    MissingBinding(&'static str),
    /// A binding is missing at the indexed slot a draw reads it from; holds the
    /// slot so the caller can name the one buffer it forgot.
    MissingBindingAt {
        /// What was being fetched (e.g. "vertex fetch buffer").
        what: &'static str,
        /// The argument index the fetch reads from.
        index: u32,
    },
    /// A shading-language entry point is not in the library; holds its name.
    MissingFunction(String),
    /// An IOSurface operation failed; holds what it was. Kept apart from
    /// [`Error::Creation`] so a Core Video problem is not reported as a Metal
    /// one.
    IoSurface(&'static str),
    /// The Metal shading-language compiler rejected the source; holds its log.
    Compile(String),
    /// Building a pipeline or other state object failed; holds Metal's message.
    Pipeline(String),
    /// A command buffer finished with an error; holds Metal's message.
    CommandBuffer(String),
    /// The device or format does not support the requested feature.
    Unsupported(&'static str),
    /// A vertex descriptor attribute's format cannot feed the shader input the
    /// vertex function declares at that index. Holds the attribute index, the
    /// descriptor format and the shading-language type of the input.
    VertexFormatMismatch {
        /// Metal attribute index, matching the shader's `[[attribute(n)]]`.
        attribute: u32,
        /// The format the vertex descriptor decodes that attribute with.
        format: VertexFormat,
        /// The type the vertex function declares for it, e.g. `float4`.
        shader_type: String,
    },
    /// The vertex function reads an active `[[stage_in]]` attribute the vertex
    /// descriptor declares nothing for. Holds the attribute index and the
    /// shading-language type of the input.
    MissingVertexAttribute {
        /// Metal attribute index, matching the shader's `[[attribute(n)]]`.
        attribute: u32,
        /// The type the vertex function declares for it, e.g. `float4`.
        shader_type: String,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDevice => f.write_str("no Metal device available"),
            Self::Creation(what) => write!(f, "Metal could not create {what}"),
            Self::OutOfBounds {
                what,
                start,
                len,
                limit,
            } => write!(
                f,
                "{what}: range {start}..{start}+{len} exceeds the resource size {limit}"
            ),
            Self::InvalidArgument(why) => write!(f, "invalid argument: {why}"),
            Self::MissingBinding(what) => write!(f, "missing binding: {what}"),
            Self::MissingBindingAt { what, index } => {
                write!(f, "missing binding: {what} at index {index}")
            }
            Self::MissingFunction(name) => write!(f, "no shader function named {name:?}"),
            Self::IoSurface(what) => write!(f, "IOSurface: {what}"),
            Self::Compile(log) => write!(f, "shader compilation failed: {log}"),
            Self::Pipeline(msg) => write!(f, "pipeline creation failed: {msg}"),
            Self::CommandBuffer(msg) => write!(f, "command buffer failed: {msg}"),
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
            Self::VertexFormatMismatch {
                attribute,
                format,
                shader_type,
            } => write!(
                f,
                "vertex attribute {attribute}: a {format:?} descriptor cannot feed a \
                 {shader_type} shader input"
            ),
            Self::MissingVertexAttribute {
                attribute,
                shader_type,
            } => write!(
                f,
                "vertex attribute {attribute}: the shader reads a {shader_type} input the \
                 vertex descriptor does not declare"
            ),
        }
    }
}

impl std::error::Error for Error {}

/// Shorthand for results carrying [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

/// Check that `start..start + len` fits in `limit`, without overflow.
pub(crate) fn check_range(what: &'static str, start: u64, len: u64, limit: u64) -> Result<()> {
    match start.checked_add(len) {
        Some(end) if end <= limit => Ok(()),
        _ => Err(Error::OutOfBounds {
            what,
            start,
            len,
            limit,
        }),
    }
}
