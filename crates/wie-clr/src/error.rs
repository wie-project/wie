//! The crate's single error type.
//!
//! Everything here is guest-reachable: a malformed assembly, a bad token, a
//! CIL stack underflow. One enum keeps `?` usable across the metadata reader,
//! the decoder and the VM without any of them owning a private error type that
//! callers would have to match twice.

/// Anything the CLR runtime can fail with.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClrError {
    /// The ECMA-335 metadata root or one of its heaps/tables is malformed.
    #[error("invalid metadata: {0}")]
    Metadata(String),

    /// A CIL method body header, instruction stream, or exception table is
    /// malformed.
    #[error("invalid CIL: {0}")]
    Cil(String),

    /// A signature blob or a type token does not describe a usable type.
    #[error("invalid type: {0}")]
    Type(String),

    /// A token, type, method, field or assembly could not be resolved.
    #[error("not found: {0}")]
    NotFound(String),

    /// The evaluation stack was popped below empty, or a frame's locals were
    /// indexed out of range.
    #[error("evaluation stack: {0}")]
    Stack(String),

    /// The GC handle is stale (the object was collected) or out of range.
    #[error("managed heap: {0}")]
    Heap(String),

    /// The host bridge refused or failed a request (P/Invoke, assembly load).
    #[error("host bridge: {0}")]
    Host(String),

    /// A CIL opcode or metadata construct this runtime does not implement.
    #[error("unsupported: {0}")]
    Unsupported(String),

    /// A managed exception reached the bottom of the call stack.
    #[error("unhandled managed exception: {0}")]
    UnhandledException(String),
}

impl ClrError {
    /// Build a [`ClrError::Metadata`] from anything printable.
    pub(crate) fn metadata(message: impl Into<String>) -> Self {
        Self::Metadata(message.into())
    }

    /// Build a [`ClrError::Cil`] from anything printable.
    pub(crate) fn cil(message: impl Into<String>) -> Self {
        Self::Cil(message.into())
    }

    /// Build a [`ClrError::Type`] from anything printable.
    pub(crate) fn type_error(message: impl Into<String>) -> Self {
        Self::Type(message.into())
    }

    /// Build a [`ClrError::NotFound`] from anything printable.
    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self::NotFound(message.into())
    }

    /// Build a [`ClrError::Stack`] from anything printable.
    pub(crate) fn stack(message: impl Into<String>) -> Self {
        Self::Stack(message.into())
    }

    /// Build a [`ClrError::Heap`] from anything printable.
    pub(crate) fn heap(message: impl Into<String>) -> Self {
        Self::Heap(message.into())
    }

    /// Build a [`ClrError::Unsupported`] from anything printable.
    pub(crate) fn unsupported(message: impl Into<String>) -> Self {
        Self::Unsupported(message.into())
    }

    /// Build a [`ClrError::Host`] from anything printable.
    pub(crate) fn host(message: impl Into<String>) -> Self {
        Self::Host(message.into())
    }
}

/// `Result` with [`ClrError`] as the failure type.
pub type ClrResult<T> = Result<T, ClrError>;
