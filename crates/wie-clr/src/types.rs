//! The runtime type system: [`ClrType`], [`ClrValue`], and ECMA-335 signature
//! decoding (Partition II, chapter 23).
//!
//! Metadata gives the VM names and signature blobs; this module turns those
//! blobs into [`ClrType`]s the evaluator can reason about, and gives the heap a
//! stack-value representation whose every variant is a plain `Copy`-able scalar
//! or a GC handle — never a pointer.

use crate::error::{ClrError, ClrResult};
use crate::heap::GcId;
use crate::metadata::{Metadata, compressed_uint};

/// Element type codes (II.23.1.16).
pub mod element_type {
    /// `ELEMENT_TYPE_END`.
    pub const END: u8 = 0x00;
    /// `ELEMENT_TYPE_VOID`.
    pub const VOID: u8 = 0x01;
    /// `ELEMENT_TYPE_BOOLEAN`.
    pub const BOOLEAN: u8 = 0x02;
    /// `ELEMENT_TYPE_CHAR`.
    pub const CHAR: u8 = 0x03;
    /// `ELEMENT_TYPE_I1`.
    pub const I1: u8 = 0x04;
    /// `ELEMENT_TYPE_U1`.
    pub const U1: u8 = 0x05;
    /// `ELEMENT_TYPE_I2`.
    pub const I2: u8 = 0x06;
    /// `ELEMENT_TYPE_U2`.
    pub const U2: u8 = 0x07;
    /// `ELEMENT_TYPE_I4`.
    pub const I4: u8 = 0x08;
    /// `ELEMENT_TYPE_U4`.
    pub const U4: u8 = 0x09;
    /// `ELEMENT_TYPE_I8`.
    pub const I8: u8 = 0x0A;
    /// `ELEMENT_TYPE_U8`.
    pub const U8: u8 = 0x0B;
    /// `ELEMENT_TYPE_R4`.
    pub const R4: u8 = 0x0C;
    /// `ELEMENT_TYPE_R8`.
    pub const R8: u8 = 0x0D;
    /// `ELEMENT_TYPE_STRING`.
    pub const STRING: u8 = 0x0E;
    /// `ELEMENT_TYPE_PTR`.
    pub const PTR: u8 = 0x0F;
    /// `ELEMENT_TYPE_BYREF`.
    pub const BYREF: u8 = 0x10;
    /// `ELEMENT_TYPE_VALUETYPE`.
    pub const VALUETYPE: u8 = 0x11;
    /// `ELEMENT_TYPE_CLASS`.
    pub const CLASS: u8 = 0x12;
    /// `ELEMENT_TYPE_VAR`.
    pub const VAR: u8 = 0x13;
    /// `ELEMENT_TYPE_ARRAY`.
    pub const ARRAY: u8 = 0x14;
    /// `ELEMENT_TYPE_GENERICINST`.
    pub const GENERICINST: u8 = 0x15;
    /// `ELEMENT_TYPE_TYPEDBYREF`.
    pub const TYPEDBYREF: u8 = 0x16;
    /// `ELEMENT_TYPE_I`.
    pub const NATIVE_INT: u8 = 0x18;
    /// `ELEMENT_TYPE_U`.
    pub const NATIVE_UINT: u8 = 0x19;
    /// `ELEMENT_TYPE_FNPTR`.
    pub const FNPTR: u8 = 0x1B;
    /// `ELEMENT_TYPE_OBJECT`.
    pub const OBJECT: u8 = 0x1C;
    /// `ELEMENT_TYPE_SZARRAY`.
    pub const SZARRAY: u8 = 0x1D;
    /// `ELEMENT_TYPE_MVAR`.
    pub const MVAR: u8 = 0x1E;
    /// `ELEMENT_TYPE_CMOD_REQD`.
    pub const CMOD_REQD: u8 = 0x1F;
    /// `ELEMENT_TYPE_CMOD_OPT`.
    pub const CMOD_OPT: u8 = 0x20;
    /// `ELEMENT_TYPE_SENTINEL`.
    pub const SENTINEL: u8 = 0x41;
}

/// A registered runtime type: an index into a `ClrVm`'s type table.
///
/// Two objects whose `TypeId`s match are instances of the same `TypeDef`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TypeId(pub u32);

impl TypeId {
    /// The underlying index.
    #[must_use]
    pub const fn index(self) -> u32 {
        self.0
    }
}

/// The identity of one static field: the type instance that declares it plus the
/// metadata row that declared it.
///
/// A generic instantiation is its own storage (`List<int>.Empty` and
/// `List<string>.Empty` are different fields), which is why `type_id` is part of
/// the key rather than only `(module, field)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StaticKey {
    /// The declaring type instance.
    pub type_id: TypeId,
    /// Index into the VM's module list.
    pub module: u32,
    /// `Field` row.
    pub field: u32,
}

/// Where a managed pointer (`T&`, an `&` on the evaluation stack) points.
///
/// A [`ClrValue::ManagedPtr`] holds an index into the VM's address table; the
/// table's entries are these, so `ldind`/`stind`/`ldfld`/`stobj` can address a
/// local, an object field, an array element, a static field or a boxed payload
/// without the runtime ever forming a host pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Addr {
    /// A local, argument, or temporary slot in the VM's slot arena.
    Slot(usize),
    /// A field of a heap object.
    Field {
        /// The object that owns the field.
        object: GcId,
        /// The field's slot index inside the instance.
        index: usize,
    },
    /// An element of a heap array.
    Element {
        /// The array.
        array: GcId,
        /// The element index.
        index: usize,
    },
    /// A static field.
    Static(StaticKey),
    /// The payload of a boxed value type (`unbox`).
    Boxed(GcId),
    /// A field inside a struct reached through another address (`ldflda` of a
    /// stack struct, whose fields are values rather than object slots).
    Nested {
        /// The address of the containing struct.
        base: u32,
        /// The field index inside it.
        index: usize,
    },
}

/// A value in the CLR type system, as it sits on the evaluation stack.
#[derive(Debug, Clone, PartialEq)]
pub enum ClrValue {
    /// `int32` (and `short`/`byte`/`bool`-by-convention on the stack).
    I4(i32),
    /// `int64`.
    I8(i64),
    /// `float32`.
    R4(f32),
    /// `float64`.
    R8(f64),
    /// `bool` — kept distinct so `stfld` into a `Boolean` field round-trips.
    Bool(bool),
    /// `char` (UTF-16 code unit).
    Char(char),
    /// A managed object reference (`O` on the stack).
    ObjectRef(GcId),
    /// A struct value held inline, one entry per field in layout order.
    Struct {
        /// The struct's runtime type.
        type_id: TypeId,
        /// Field values.
        fields: Vec<ClrValue>,
    },
    /// A value-type instance, boxed one level for storage.
    ValueType(Box<ClrValue>),
    /// A managed pointer: an index into the VM's address table.
    ManagedPtr(u32),
    /// A function pointer produced by `ldftn`/`ldvirtftn`.
    MethodPtr {
        /// Index into the VM's module list.
        module: u32,
        /// `MethodDef` row.
        row: u32,
    },
    /// A `RuntimeTypeHandle` (`ldtoken` of a type, `typeof(T)`).
    TypeHandle(TypeId),
    /// A `RuntimeFieldHandle` (`ldtoken` of a field).
    FieldHandle {
        /// Index into the VM's module list.
        module: u32,
        /// `Field` row.
        field: u32,
    },
    /// A typed reference (`mkrefany`): an address plus the type it points at.
    TypedRef {
        /// The type `mkrefany` was given.
        type_id: TypeId,
        /// The address table entry the reference points at.
        handle: u32,
    },
    /// The null reference (`ldnull`).
    Null,
}

impl ClrValue {
    /// The value as an `i32`, when it is one.
    #[must_use]
    pub fn as_i4(&self) -> Option<i32> {
        match self {
            Self::I4(value) => Some(*value),
            Self::Bool(value) => Some(i32::from(*value)),
            Self::Char(value) => i32::try_from(u32::from(*value)).ok(),
            _ => None,
        }
    }

    /// The value as an `i64`, when it is an integer.
    #[must_use]
    pub fn as_i8(&self) -> Option<i64> {
        match self {
            Self::I4(value) => Some(i64::from(*value)),
            Self::I8(value) => Some(*value),
            Self::Bool(value) => Some(i64::from(*value)),
            Self::Char(value) => Some(i64::from(u32::from(*value))),
            _ => None,
        }
    }

    /// The value as an `f64`, when it is numeric.
    #[must_use]
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::R4(value) => Some(f64::from(*value)),
            Self::R8(value) => Some(*value),
            Self::I4(value) => Some(f64::from(*value)),
            Self::I8(value) => Some(*value as f64),
            _ => None,
        }
    }

    /// The value as a bool, when it is one.
    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            Self::I4(value) => Some(*value != 0),
            _ => None,
        }
    }

    /// The managed reference, when this is one.
    #[must_use]
    pub fn as_object(&self) -> Option<GcId> {
        match self {
            Self::ObjectRef(id) => Some(*id),
            _ => None,
        }
    }

    /// Whether this is the null reference.
    #[must_use]
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Whether the value is an object reference (including null).
    #[must_use]
    pub fn is_reference(&self) -> bool {
        matches!(self, Self::ObjectRef(_) | Self::Null)
    }

    /// A short name for diagnostics.
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::I4(_) => "int32",
            Self::I8(_) => "int64",
            Self::R4(_) => "float32",
            Self::R8(_) => "float64",
            Self::Bool(_) => "bool",
            Self::Char(_) => "char",
            Self::ObjectRef(_) => "object",
            Self::Struct { .. } => "struct",
            Self::ValueType(_) => "value-type",
            Self::ManagedPtr(_) => "managed-ptr",
            Self::MethodPtr { .. } => "method-ptr",
            Self::TypeHandle(_) => "type-handle",
            Self::FieldHandle { .. } => "field-handle",
            Self::TypedRef { .. } => "typed-reference",
            Self::Null => "null",
        }
    }

    /// The value as a struct, when it is one.
    #[must_use]
    pub fn as_struct(&self) -> Option<(TypeId, &[ClrValue])> {
        match self {
            Self::Struct { type_id, fields } => Some((*type_id, fields)),
            _ => None,
        }
    }

    /// Integer coercion used by the arithmetic and conversion opcodes.
    pub fn to_i8(&self) -> ClrResult<i64> {
        self.as_i8()
            .ok_or_else(|| ClrError::type_error(format!("{} is not an integer", self.type_name())))
    }

    /// Floating-point coercion used by `add`/`mul`/... on `R4`/`R8` operands.
    pub fn to_f64(&self) -> ClrResult<f64> {
        self.as_f64()
            .ok_or_else(|| ClrError::type_error(format!("{} is not numeric", self.type_name())))
    }

    /// The default value of a type — what `initlocals` writes when the VM
    /// cannot see the type system.
    ///
    /// A struct's default needs its field list, which only the VM's type
    /// registry has; [`ClrValue::Null`] is the "zeroed" answer here and
    /// [`crate::vm::ClrVm::default_value`] is the one that builds the fields.
    #[must_use]
    pub fn default_of(ty: &ClrType) -> Self {
        match ty {
            ClrType::Boolean => Self::Bool(false),
            ClrType::Char => Self::Char('\0'),
            ClrType::I1 | ClrType::I2 | ClrType::I4 | ClrType::U1 | ClrType::U2 | ClrType::U4 => {
                Self::I4(0)
            }
            ClrType::I8 | ClrType::U8 => Self::I8(0),
            ClrType::R4 => Self::R4(0.0),
            ClrType::R8 => Self::R8(0.0),
            ClrType::NativeInt | ClrType::NativeUInt => Self::I8(0),
            ClrType::ValueType(_) | ClrType::GenericInst { .. } => Self::Null,
            _ => Self::Null,
        }
    }
}

/// A type as the CLR sees it at run time.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ClrType {
    /// `System.Void`.
    Void,
    /// `System.Boolean`.
    Boolean,
    /// `System.Char`.
    Char,
    /// `System.SByte`.
    I1,
    /// `System.Byte`.
    U1,
    /// `System.Int16`.
    I2,
    /// `System.UInt16`.
    U2,
    /// `System.Int32`.
    I4,
    /// `System.UInt32`.
    U4,
    /// `System.Int64`.
    I8,
    /// `System.UInt64`.
    U8,
    /// `System.Single`.
    R4,
    /// `System.Double`.
    R8,
    /// `System.IntPtr`.
    NativeInt,
    /// `System.UIntPtr`.
    NativeUInt,
    /// `System.String`.
    String,
    /// `System.Object`.
    Object,
    /// A reference type, by full name.
    Class(String),
    /// A value type, by full name.
    ValueType(String),
    /// A single-dimensional zero-based array (`T[]`).
    SzArray(Box<ClrType>),
    /// A multi-dimensional array (`T[,]`).
    Array {
        /// Element type.
        element: Box<ClrType>,
        /// Number of dimensions.
        rank: u32,
    },
    /// A managed pointer (`T&`).
    ByRef(Box<ClrType>),
    /// An unmanaged pointer (`T*`).
    Ptr(Box<ClrType>),
    /// A type parameter (`!0`) of the enclosing type.
    Var(u32),
    /// A type parameter (`!!0`) of the enclosing method.
    MVar(u32),
    /// A constructed generic type (`List<int32>`).
    GenericInst {
        /// The generic type definition.
        base: Box<ClrType>,
        /// Type arguments.
        args: Vec<ClrType>,
    },
    /// `System.TypedReference`.
    TypedRef,
    /// A function pointer (`method*`).
    FnPtr(Box<MethodSignature>),
}

impl ClrType {
    /// The CLR name (`System.Int32`, `Foo.Bar[]`, ...).
    #[must_use]
    pub fn name(&self) -> String {
        match self {
            Self::Void => "System.Void".to_owned(),
            Self::Boolean => "System.Boolean".to_owned(),
            Self::Char => "System.Char".to_owned(),
            Self::I1 => "System.SByte".to_owned(),
            Self::U1 => "System.Byte".to_owned(),
            Self::I2 => "System.Int16".to_owned(),
            Self::U2 => "System.UInt16".to_owned(),
            Self::I4 => "System.Int32".to_owned(),
            Self::U4 => "System.UInt32".to_owned(),
            Self::I8 => "System.Int64".to_owned(),
            Self::U8 => "System.UInt64".to_owned(),
            Self::R4 => "System.Single".to_owned(),
            Self::R8 => "System.Double".to_owned(),
            Self::NativeInt => "System.IntPtr".to_owned(),
            Self::NativeUInt => "System.UIntPtr".to_owned(),
            Self::String => "System.String".to_owned(),
            Self::Object => "System.Object".to_owned(),
            Self::Class(name) | Self::ValueType(name) => name.clone(),
            Self::SzArray(element) => format!("{}[]", element.name()),
            Self::Array { element, rank } => {
                let commas = usize::try_from(*rank).unwrap_or(1).saturating_sub(1);
                format!("{}[{}]", element.name(), ",".repeat(commas))
            }
            Self::ByRef(inner) => format!("{}&", inner.name()),
            Self::Ptr(inner) => format!("{}*", inner.name()),
            Self::Var(index) => format!("!{index}"),
            Self::MVar(index) => format!("!!{index}"),
            Self::GenericInst { base, args } => {
                let inner: Vec<String> = args.iter().map(Self::name).collect();
                format!("{}<{}>", base.name(), inner.join(","))
            }
            Self::TypedRef => "System.TypedReference".to_owned(),
            Self::FnPtr(_) => "method*".to_owned(),
        }
    }

    /// Whether this is an integral primitive.
    #[must_use]
    pub const fn is_integer(&self) -> bool {
        matches!(
            self,
            Self::I1
                | Self::U1
                | Self::I2
                | Self::U2
                | Self::I4
                | Self::U4
                | Self::I8
                | Self::U8
                | Self::NativeInt
                | Self::NativeUInt
                | Self::Char
                | Self::Boolean
        )
    }

    /// Whether this is a floating-point primitive.
    #[must_use]
    pub const fn is_float(&self) -> bool {
        matches!(self, Self::R4 | Self::R8)
    }

    /// Whether this is a GC reference type.
    #[must_use]
    pub fn is_reference_type(&self) -> bool {
        match self {
            Self::String
            | Self::Object
            | Self::Class(_)
            | Self::SzArray(_)
            | Self::Array { .. } => true,
            Self::GenericInst { base, .. } => base.is_reference_type(),
            Self::Var(_) | Self::MVar(_) => true,
            _ => false,
        }
    }

    /// Whether the type is stored inline (no GC handle).
    #[must_use]
    pub fn is_value_type(&self) -> bool {
        match self {
            Self::ValueType(_) => true,
            Self::GenericInst { base, .. } => base.is_value_type(),
            _ => {
                self.is_integer() || self.is_float() || matches!(self, Self::Void | Self::TypedRef)
            }
        }
    }

    /// Whether this type mentions a `Var`/`MVar` (a generic parameter).
    #[must_use]
    pub fn has_generic_params(&self) -> bool {
        match self {
            Self::Var(_) | Self::MVar(_) => true,
            Self::SzArray(element) | Self::ByRef(element) | Self::Ptr(element) => {
                element.has_generic_params()
            }
            Self::Array { element, .. } => element.has_generic_params(),
            Self::GenericInst { base, args } => {
                base.has_generic_params() || args.iter().any(Self::has_generic_params)
            }
            Self::FnPtr(signature) => {
                signature.ret.has_generic_params()
                    || signature.params.iter().any(Self::has_generic_params)
            }
            _ => false,
        }
    }

    /// This type with `Var`/`MVar` replaced by the given arguments.
    ///
    /// A `Var` index past the supplied arguments is left alone rather than
    /// failing: a signature can mention the generic parameters of an enclosing
    /// type that the caller did not reify, and a diagnostic later beats an error
    /// here.
    #[must_use]
    pub fn substitute(&self, type_args: &[ClrType], method_args: &[ClrType]) -> Self {
        match self {
            Self::Var(index) => usize::try_from(*index)
                .ok()
                .and_then(|index| type_args.get(index).cloned())
                .unwrap_or_else(|| self.clone()),
            Self::MVar(index) => usize::try_from(*index)
                .ok()
                .and_then(|index| method_args.get(index).cloned())
                .unwrap_or_else(|| self.clone()),
            Self::SzArray(element) => Self::SzArray(Box::new(element.substitute(
                type_args,
                method_args,
            ))),
            Self::ByRef(element) => {
                Self::ByRef(Box::new(element.substitute(type_args, method_args)))
            }
            Self::Ptr(element) => Self::Ptr(Box::new(element.substitute(type_args, method_args))),
            Self::Array { element, rank } => Self::Array {
                element: Box::new(element.substitute(type_args, method_args)),
                rank: *rank,
            },
            Self::GenericInst { base, args } => Self::GenericInst {
                base: Box::new(base.substitute(type_args, method_args)),
                args: args
                    .iter()
                    .map(|arg| arg.substitute(type_args, method_args))
                    .collect(),
            },
            Self::FnPtr(signature) => Self::FnPtr(Box::new(signature.substitute(
                type_args,
                method_args,
            ))),
            _ => self.clone(),
        }
    }

    /// The element type of an array, if this is one.
    #[must_use]
    pub fn element_type(&self) -> Option<&Self> {
        match self {
            Self::SzArray(element) | Self::Array { element, .. } => Some(element),
            _ => None,
        }
    }
}

/// A decoded method signature (II.23.2.1).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MethodSignature {
    /// Whether the signature takes a `this` argument (`HASTHIS`).
    pub has_this: bool,
    /// Number of generic parameters (`GENERIC` + `GenParamCount`).
    pub generic_param_count: u32,
    /// Return type.
    pub ret: ClrType,
    /// Parameter types, `this` excluded.
    pub params: Vec<ClrType>,
}

impl MethodSignature {
    /// Decode a `MethodDef`/`MemberRef`/`MethodSpec` signature blob.
    pub fn parse(blob: &[u8], md: &Metadata<'_>) -> ClrResult<Self> {
        let mut reader = SigReader::new(blob, md);
        let convention = reader.byte()?;
        let has_this = convention & 0x20 != 0;
        let generic = convention & 0x10 != 0;
        let generic_param_count = if generic { reader.compressed()? } else { 0 };
        let param_count = usize::try_from(reader.compressed()?)
            .map_err(|_| ClrError::type_error("parameter count does not fit usize"))?;
        let ret = reader.ty()?;
        let mut params = Vec::with_capacity(param_count);
        for _ in 0..param_count {
            params.push(reader.ty()?);
        }
        Ok(Self {
            has_this,
            generic_param_count,
            ret,
            params,
        })
    }

    /// Number of explicit parameters (`this` excluded).
    #[must_use]
    pub fn param_count(&self) -> usize {
        self.params.len()
    }

    /// This signature with `Var`/`MVar` replaced by the given arguments.
    #[must_use]
    pub fn substitute(&self, type_args: &[ClrType], method_args: &[ClrType]) -> Self {
        Self {
            has_this: self.has_this,
            generic_param_count: self.generic_param_count,
            ret: self.ret.substitute(type_args, method_args),
            params: self
                .params
                .iter()
                .map(|param| param.substitute(type_args, method_args))
                .collect(),
        }
    }
}

/// Decode a bare type from a signature blob (the `TypeSpec` form).
///
/// A `TypeSpec` blob is exactly one type: `ELEMENT_TYPE_GENERICINST`, an array,
/// a `VAR`, or a `TypeDefOrRef` — the same grammar a signature's type slot uses.
pub fn type_from_blob(blob: &[u8], md: &Metadata<'_>) -> ClrResult<ClrType> {
    SigReader::new(blob, md).ty()
}

/// Decode the argument list of a `MethodSpec` instantiation blob (II.23.2.12).
///
/// The blob is `GENRICINST GenArgCount Type*`, so the leading byte is always
/// `ELEMENT_TYPE_GENERICINST` even though no generic type follows.
pub fn instantiation_from_blob(blob: &[u8], md: &Metadata<'_>) -> ClrResult<Vec<ClrType>> {
    let mut reader = SigReader::new(blob, md);
    let kind = reader.byte()?;
    if kind != element_type::GENERICINST {
        return Err(ClrError::type_error(format!(
            "expected an INSTANTIATION (0x{:#04x}) blob, got {kind:#04x}",
            element_type::GENERICINST
        )));
    }
    let count = usize::try_from(reader.compressed()?)
        .map_err(|_| ClrError::type_error("generic argument count does not fit usize"))?;
    let mut args = Vec::with_capacity(count);
    for _ in 0..count {
        args.push(reader.ty()?);
    }
    Ok(args)
}

/// A decoded local-variable signature (`LOCAL_SIG`, II.23.2.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalVarSig {
    /// One entry per local, in slot order.
    pub locals: Vec<ClrType>,
}

impl LocalVarSig {
    /// Decode a `StandAloneSig` blob that holds a local-variable signature.
    pub fn parse(blob: &[u8], md: &Metadata<'_>) -> ClrResult<Self> {
        let mut reader = SigReader::new(blob, md);
        let kind = reader.byte()?;
        if kind != 0x07 {
            return Err(ClrError::type_error(format!(
                "expected a LOCAL_SIG (0x07) blob, got {kind:#04x}"
            )));
        }
        let count = usize::try_from(reader.compressed()?)
            .map_err(|_| ClrError::type_error("local count does not fit usize"))?;
        let mut locals = Vec::with_capacity(count);
        for _ in 0..count {
            locals.push(reader.ty()?);
        }
        Ok(Self { locals })
    }
}

/// A decoded field signature (`FIELD`, II.23.2.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldSignature {
    /// The field's declared type.
    pub field_type: ClrType,
}

impl FieldSignature {
    /// Decode a `Field` table signature blob.
    pub fn parse(blob: &[u8], md: &Metadata<'_>) -> ClrResult<Self> {
        let mut reader = SigReader::new(blob, md);
        let kind = reader.byte()?;
        if kind != 0x06 {
            return Err(ClrError::type_error(format!(
                "expected a FIELD (0x06) blob, got {kind:#04x}"
            )));
        }
        Ok(Self {
            field_type: reader.ty()?,
        })
    }
}

/// A cursor over one signature blob that resolves `TypeDefOrRef` inline.
struct SigReader<'a, 'm> {
    blob: &'a [u8],
    pos: usize,
    md: &'m Metadata<'m>,
}

impl<'a, 'm> SigReader<'a, 'm> {
    const fn new(blob: &'a [u8], md: &'m Metadata<'m>) -> Self {
        Self { blob, pos: 0, md }
    }

    fn byte(&mut self) -> ClrResult<u8> {
        let byte = *self
            .blob
            .get(self.pos)
            .ok_or_else(|| ClrError::type_error("signature blob is truncated"))?;
        self.pos += 1;
        Ok(byte)
    }

    fn compressed(&mut self) -> ClrResult<u32> {
        let (value, consumed) = compressed_uint(self.blob, self.pos)?;
        self.pos += consumed;
        Ok(value)
    }

    /// Read a type, skipping custom modifiers and a vararg `SENTINEL`.
    fn ty(&mut self) -> ClrResult<ClrType> {
        loop {
            let kind = self.byte()?;
            match kind {
                element_type::CMOD_REQD | element_type::CMOD_OPT => {
                    let _modifier = self.compressed()?;
                }
                element_type::SENTINEL => {}
                element_type::VOID => return Ok(ClrType::Void),
                element_type::BOOLEAN => return Ok(ClrType::Boolean),
                element_type::CHAR => return Ok(ClrType::Char),
                element_type::I1 => return Ok(ClrType::I1),
                element_type::U1 => return Ok(ClrType::U1),
                element_type::I2 => return Ok(ClrType::I2),
                element_type::U2 => return Ok(ClrType::U2),
                element_type::I4 => return Ok(ClrType::I4),
                element_type::U4 => return Ok(ClrType::U4),
                element_type::I8 => return Ok(ClrType::I8),
                element_type::U8 => return Ok(ClrType::U8),
                element_type::R4 => return Ok(ClrType::R4),
                element_type::R8 => return Ok(ClrType::R8),
                element_type::STRING => return Ok(ClrType::String),
                element_type::OBJECT => return Ok(ClrType::Object),
                element_type::NATIVE_INT => return Ok(ClrType::NativeInt),
                element_type::NATIVE_UINT => return Ok(ClrType::NativeUInt),
                element_type::TYPEDBYREF => return Ok(ClrType::TypedRef),
                element_type::PTR => return Ok(ClrType::Ptr(Box::new(self.ty()?))),
                element_type::BYREF => return Ok(ClrType::ByRef(Box::new(self.ty()?))),
                element_type::SZARRAY => return Ok(ClrType::SzArray(Box::new(self.ty()?))),
                element_type::VAR => return Ok(ClrType::Var(self.compressed()?)),
                element_type::MVAR => return Ok(ClrType::MVar(self.compressed()?)),
                element_type::CLASS | element_type::VALUETYPE => {
                    let name = self.md.type_def_or_ref_name(self.compressed()?)?;
                    return Ok(kind_to_type(kind, name));
                }
                element_type::GENERICINST => {
                    let base = self.ty()?;
                    let count = usize::try_from(self.compressed()?)
                        .map_err(|_| ClrError::type_error("generic argument count overflow"))?;
                    let mut args = Vec::with_capacity(count);
                    for _ in 0..count {
                        args.push(self.ty()?);
                    }
                    return Ok(ClrType::GenericInst {
                        base: Box::new(base),
                        args,
                    });
                }
                element_type::ARRAY => {
                    let element = self.ty()?;
                    let rank = self.compressed()?;
                    // `NumSizes` sizes then `NumLoBounds` signed lower bounds.
                    let sizes = self.compressed()?;
                    for _ in 0..sizes {
                        let _size = self.compressed()?;
                    }
                    let bounds = self.compressed()?;
                    for _ in 0..bounds {
                        let _lower_bound = self.compressed_int()?;
                    }
                    return Ok(ClrType::Array {
                        element: Box::new(element),
                        rank,
                    });
                }
                element_type::FNPTR => {
                    let tail = self
                        .blob
                        .get(self.pos..)
                        .ok_or_else(|| ClrError::type_error("fnptr signature is truncated"))?;
                    let signature = MethodSignature::parse(tail, self.md)?;
                    return Ok(ClrType::FnPtr(Box::new(signature)));
                }
                other => {
                    return Err(ClrError::type_error(format!(
                        "unknown signature element type {other:#04x}"
                    )));
                }
            }
        }
    }

    fn compressed_int(&mut self) -> ClrResult<i32> {
        let (value, consumed) = crate::metadata::compressed_int(self.blob, self.pos)?;
        self.pos += consumed;
        Ok(value)
    }
}

/// Map an element type byte and a resolved name onto a [`ClrType`].
fn kind_to_type(kind: u8, name: String) -> ClrType {
    if kind == element_type::VALUETYPE {
        ClrType::ValueType(name)
    } else {
        ClrType::Class(name)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::testing::{ImageBuilder, Ref, metadata_of};

    /// A metadata root with one `TypeRef` (`System.Object` at row 1).
    fn metadata_image() -> Vec<u8> {
        let mut builder = ImageBuilder::new();
        let md = &mut builder.metadata;
        md.module("types.exe");
        let mscorlib = md.assembly_ref("mscorlib");
        md.type_ref(Ref::AssemblyRef(mscorlib), "System", "Object");
        builder.build()
    }

    #[test]
    fn decodes_method_signatures() {
        let image = metadata_image();
        let metadata = metadata_of(&image);

        // `static void M(string)`: convention, count, return, params.
        let signature =
            MethodSignature::parse(&[0x00, 0x01, 0x01, 0x0E], &metadata).expect("parse");
        assert!(!signature.has_this);
        assert_eq!(signature.ret, ClrType::Void);
        assert_eq!(signature.params, [ClrType::String]);
        assert_eq!(signature.param_count(), 1);
        assert_eq!(signature.generic_param_count, 0);

        // `instance void .ctor(string)`: HASTHIS.
        let ctor = MethodSignature::parse(&[0x20, 0x01, 0x01, 0x0E], &metadata).expect("parse");
        assert!(ctor.has_this);
        assert_eq!(ctor.ret, ClrType::Void);

        // `static class System.Object M()`: the class token is `(1 << 2) | 1`.
        let object = MethodSignature::parse(&[0x00, 0x00, 0x12, 0x05], &metadata).expect("parse");
        assert_eq!(object.ret, ClrType::Class("System.Object".to_owned()));

        // `static int32[] M(int32&, int32*)`.
        let complex =
            MethodSignature::parse(&[0x00, 0x02, 0x1D, 0x08, 0x10, 0x08, 0x0F, 0x08], &metadata)
                .expect("parse");
        assert_eq!(complex.ret, ClrType::SzArray(Box::new(ClrType::I4)));
        assert_eq!(
            complex.params,
            [
                ClrType::ByRef(Box::new(ClrType::I4)),
                ClrType::Ptr(Box::new(ClrType::I4))
            ]
        );

        assert!(
            MethodSignature::parse(&[0x00, 0x01, 0x01], &metadata).is_err(),
            "a truncated parameter list must fail"
        );
        assert!(
            MethodSignature::parse(&[0x00, 0x00, 0x7F], &metadata).is_err(),
            "an unknown element type must fail"
        );
    }

    #[test]
    fn decodes_local_and_field_signatures() {
        let image = metadata_image();
        let metadata = metadata_of(&image);

        let locals = LocalVarSig::parse(&[0x07, 0x02, 0x08, 0x0E], &metadata).expect("parse");
        assert_eq!(locals.locals, [ClrType::I4, ClrType::String]);
        assert!(
            LocalVarSig::parse(&[0x06, 0x08], &metadata).is_err(),
            "a field signature is not a local signature"
        );

        let field = FieldSignature::parse(&[0x06, 0x0C], &metadata).expect("parse");
        assert_eq!(field.field_type, ClrType::R4);
    }

    #[test]
    fn names_types_the_way_the_clr_does() {
        assert_eq!(ClrType::I4.name(), "System.Int32");
        assert_eq!(ClrType::String.name(), "System.String");
        assert_eq!(ClrType::Class("A.B".to_owned()).name(), "A.B");
        assert_eq!(
            ClrType::SzArray(Box::new(ClrType::I4)).name(),
            "System.Int32[]"
        );
        assert_eq!(
            ClrType::Array {
                element: Box::new(ClrType::I4),
                rank: 2
            }
            .name(),
            "System.Int32[,]"
        );
        assert_eq!(
            ClrType::ByRef(Box::new(ClrType::I4)).name(),
            "System.Int32&"
        );
        assert_eq!(ClrType::Var(0).name(), "!0");
        assert_eq!(ClrType::MVar(1).name(), "!!1");
        assert_eq!(
            ClrType::GenericInst {
                base: Box::new(ClrType::Class("List".to_owned())),
                args: vec![ClrType::I4, ClrType::String],
            }
            .name(),
            "List<System.Int32,System.String>"
        );
    }

    #[test]
    fn classifies_types() {
        assert!(ClrType::I4.is_integer());
        assert!(ClrType::R8.is_float());
        assert!(!ClrType::String.is_integer());
        assert!(ClrType::String.is_reference_type());
        assert!(!ClrType::String.is_value_type());
        assert!(ClrType::I4.is_value_type());
        assert!(ClrType::SzArray(Box::new(ClrType::I4)).is_reference_type());
        assert!(
            ClrType::GenericInst {
                base: Box::new(ClrType::Class("List".to_owned())),
                args: vec![ClrType::I4],
            }
            .is_reference_type()
        );
    }

    #[test]
    fn defaults_and_conversions() {
        assert_eq!(
            ClrValue::default_of(&ClrType::Boolean),
            ClrValue::Bool(false)
        );
        assert_eq!(ClrValue::default_of(&ClrType::Char), ClrValue::Char('\0'));
        assert_eq!(ClrValue::default_of(&ClrType::I4), ClrValue::I4(0));
        assert_eq!(ClrValue::default_of(&ClrType::I8), ClrValue::I8(0));
        assert_eq!(ClrValue::default_of(&ClrType::R8), ClrValue::R8(0.0));
        assert_eq!(ClrValue::default_of(&ClrType::String), ClrValue::Null);

        assert_eq!(ClrValue::I4(3).as_i8(), Some(3));
        assert_eq!(ClrValue::Char('A').as_i4(), Some(65));
        assert_eq!(ClrValue::R4(1.5).as_f64(), Some(1.5));
        assert_eq!(ClrValue::I4(1).as_bool(), Some(true));
        assert_eq!(ClrValue::Bool(false).as_bool(), Some(false));
        assert!(ClrValue::Null.is_null());
        assert!(ClrValue::Null.is_reference());
        assert!(!ClrValue::I4(0).is_reference());
        assert!(ClrValue::I4(0).to_i8().is_ok());
        assert!(ClrValue::R8(1.0).to_i8().is_err());
        assert_eq!(ClrValue::I8(5).type_name(), "int64");
    }
}
