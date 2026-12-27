//! Typed ECMA-335 table rows and the lookups built on them.
//!
//! [`Metadata`] reads a column at a computed offset; this module names those
//! columns and the relationships between rows (`TypeDef` → its `MethodDef` rows,
//! `ImplMap` → its `MethodDef`, `Field` → its owner).

use crate::error::{ClrError, ClrResult};
use crate::metadata::{CodedToken, Metadata, table};
use crate::schema::{
    CI_CUSTOM_ATTRIBUTE_TYPE, CI_HAS_CONSTANT, CI_HAS_CUSTOM_ATTRIBUTE, CI_MEMBER_FORWARDED,
    CI_MEMBER_REF_PARENT, CI_METHOD_DEF_OR_REF, CI_RESOLUTION_SCOPE, CI_TYPE_DEF_OR_REF,
    CI_TYPE_OR_METHOD_DEF,
};

/// The `Module` table row (II.22.30).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleRow {
    /// `Generation` (always 0).
    pub generation: u16,
    /// Module name (the file name).
    pub name: String,
    /// `Mvid`: the module version id.
    pub mvid: [u8; 16],
}

/// The `TypeRef` table row (II.22.38).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeRefRow {
    /// Where the type lives: `Module`, `ModuleRef`, `AssemblyRef`, or an
    /// enclosing `TypeRef`.
    pub resolution_scope: CodedToken,
    /// Simple type name.
    pub name: String,
    /// Namespace (empty for nested types).
    pub namespace: String,
}

impl TypeRefRow {
    /// `Namespace.Name`, or just `Name` when the namespace is empty.
    #[must_use]
    pub fn full_name(&self) -> String {
        join_namespace(&self.namespace, &self.name)
    }
}

/// The `TypeDef` table row (II.22.37).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeDefRow {
    /// `TypeAttributes` bitmask.
    pub flags: u32,
    /// Simple type name (`<Module>` for the pseudo-type in row 1).
    pub name: String,
    /// Namespace.
    pub namespace: String,
    /// Base type (`TypeDefOrRef` coded index; null for `Object`/interfaces).
    pub extends: CodedToken,
    /// First `Field` row owned by this type.
    pub field_list: u32,
    /// First `MethodDef` row owned by this type.
    pub method_list: u32,
}

impl TypeDefRow {
    /// `Namespace.Name`, or just `Name` when the namespace is empty.
    #[must_use]
    pub fn full_name(&self) -> String {
        join_namespace(&self.namespace, &self.name)
    }
}

/// The `Field` table row (II.22.15).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldRow<'a> {
    /// `FieldAttributes` bitmask.
    pub flags: u16,
    /// Field name.
    pub name: String,
    /// Field signature blob (`FIELD` + type).
    pub signature: &'a [u8],
}

/// The `MethodDef` table row (II.22.26).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodDefRow<'a> {
    /// RVA of the method body, or 0 for abstract/P/Invoke methods.
    pub rva: u32,
    /// `MethodImplAttributes` bitmask (managed vs. native vs. runtime).
    pub impl_flags: u16,
    /// `MethodAttributes` bitmask (static, virtual, accessibility).
    pub flags: u16,
    /// Method name.
    pub name: String,
    /// Method signature blob (calling convention + return + parameters).
    pub signature: &'a [u8],
    /// First `Param` row owned by this method.
    pub param_list: u32,
}

impl MethodDefRow<'_> {
    /// Whether the method is `static` (`MethodAttributes.Static`).
    #[must_use]
    pub fn is_static(&self) -> bool {
        self.flags & 0x0010 != 0
    }

    /// Whether the method is `virtual` (`MethodAttributes.Virtual`).
    #[must_use]
    pub fn is_virtual(&self) -> bool {
        self.flags & 0x0040 != 0
    }

    /// Whether the method is `abstract` (`MethodAttributes.Abstract`).
    #[must_use]
    pub fn is_abstract(&self) -> bool {
        self.flags & 0x0400 != 0
    }

    /// Whether the method body is managed IL (`MethodImplAttributes.CodeTypeMask`
    /// is `IL`).
    #[must_use]
    pub fn is_il(&self) -> bool {
        self.impl_flags & 0x0003 == 0
    }

    /// Whether the method is forwarded to native code (`PInvokeImpl`).
    #[must_use]
    pub fn is_pinvoke(&self) -> bool {
        self.impl_flags & 0x2000 != 0
    }
}

/// The `Param` table row (II.22.33).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamRow {
    /// `ParamAttributes` bitmask.
    pub flags: u16,
    /// One-based parameter sequence (0 is the return value).
    pub sequence: u16,
    /// Parameter name (may be empty).
    pub name: String,
}

/// The `InterfaceImpl` table row (II.22.23).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceImplRow {
    /// The implementing `TypeDef` row.
    pub class: u32,
    /// The implemented interface (`TypeDefOrRef`).
    pub interface: CodedToken,
}

/// The `MemberRef` table row (II.22.25).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberRefRow<'a> {
    /// `MemberRefParent`: the type, module, or method the member belongs to.
    pub class: CodedToken,
    /// Member name.
    pub name: String,
    /// Signature blob.
    pub signature: &'a [u8],
}

/// The element type of a `Constant` value (II.22.9, II.23.1.16).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstantKind {
    /// `ELEMENT_TYPE_BOOLEAN` (0x02).
    Boolean,
    /// `ELEMENT_TYPE_CHAR` (0x03).
    Char,
    /// `ELEMENT_TYPE_I1` (0x04).
    I1,
    /// `ELEMENT_TYPE_U1` (0x05).
    U1,
    /// `ELEMENT_TYPE_I2` (0x06).
    I2,
    /// `ELEMENT_TYPE_U2` (0x07).
    U2,
    /// `ELEMENT_TYPE_I4` (0x08).
    I4,
    /// `ELEMENT_TYPE_U4` (0x09).
    U4,
    /// `ELEMENT_TYPE_I8` (0x0A).
    I8,
    /// `ELEMENT_TYPE_U8` (0x0B).
    U8,
    /// `ELEMENT_TYPE_R4` (0x0C).
    R4,
    /// `ELEMENT_TYPE_R8` (0x0D).
    R8,
    /// `ELEMENT_TYPE_STRING` (0x0E).
    String,
    /// `ELEMENT_TYPE_CLASS` (0x12) — a null reference constant.
    Class,
}

impl ConstantKind {
    /// Decode the `Constant.Type` column.
    #[must_use]
    pub const fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            0x02 => Self::Boolean,
            0x03 => Self::Char,
            0x04 => Self::I1,
            0x05 => Self::U1,
            0x06 => Self::I2,
            0x07 => Self::U2,
            0x08 => Self::I4,
            0x09 => Self::U4,
            0x0A => Self::I8,
            0x0B => Self::U8,
            0x0C => Self::R4,
            0x0D => Self::R8,
            0x0E => Self::String,
            0x12 => Self::Class,
            _ => return None,
        })
    }

    /// The width in bytes of the constant's `#Blob` value.
    #[must_use]
    pub const fn value_size(self) -> usize {
        match self {
            Self::Boolean | Self::I1 | Self::U1 => 1,
            Self::Char | Self::I2 | Self::U2 => 2,
            Self::I4 | Self::U4 | Self::R4 => 4,
            Self::I8 | Self::U8 | Self::R8 => 8,
            // A string constant is UTF-16 data; a class constant is a null.
            Self::String | Self::Class => 0,
        }
    }
}

/// The `Constant` table row (II.22.9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstantRow<'a> {
    /// The constant's element type.
    pub kind: ConstantKind,
    /// `HasConstant` parent: a `Field`, `Param`, or `Property`.
    pub parent: CodedToken,
    /// The raw value bytes.
    pub value: &'a [u8],
}

/// The `CustomAttribute` table row (II.22.10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomAttributeRow<'a> {
    /// `HasCustomAttribute` parent.
    pub parent: CodedToken,
    /// The attribute's constructor (`MethodDef` or `MemberRef`).
    pub attribute_type: CodedToken,
    /// The encoded attribute blob (II.23.3).
    pub value: &'a [u8],
}

/// The `StandAloneSig` table row (II.22.36).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandAloneSigRow<'a> {
    /// A method, field, local-variable, or generic-instantiation signature.
    pub signature: &'a [u8],
}

/// The `Assembly` table row (II.22.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssemblyRow<'a> {
    /// Hash algorithm id (typically 0x8004, SHA-1).
    pub hash_algorithm: u32,
    /// Major version.
    pub major: u16,
    /// Minor version.
    pub minor: u16,
    /// Build number.
    pub build: u16,
    /// Revision.
    pub revision: u16,
    /// `AssemblyFlags` bitmask.
    pub flags: u32,
    /// Public key blob (empty for an unsigned assembly).
    pub public_key: &'a [u8],
    /// Assembly name.
    pub name: String,
    /// Culture (`""` for the invariant culture).
    pub culture: String,
}

/// The `AssemblyRef` table row (II.22.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssemblyRefRow<'a> {
    /// Major version.
    pub major: u16,
    /// Minor version.
    pub minor: u16,
    /// Build number.
    pub build: u16,
    /// Revision.
    pub revision: u16,
    /// `AssemblyFlags` bitmask.
    pub flags: u32,
    /// Public key or token blob.
    pub public_key_or_token: &'a [u8],
    /// Referenced assembly name.
    pub name: String,
    /// Culture.
    pub culture: String,
    /// Hash value of the referenced assembly.
    pub hash_value: &'a [u8],
}

/// The `GenericParam` table row (II.22.20).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenericParamRow {
    /// Zero-based generic parameter number.
    pub number: u16,
    /// `GenericParameterAttributes` bitmask.
    pub flags: u16,
    /// `TypeOrMethodDef` owner.
    pub owner: CodedToken,
    /// Parameter name.
    pub name: String,
}

/// The `MethodSpec` table row (II.22.29).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodSpecRow<'a> {
    /// `MethodDefOrRef` being instantiated.
    pub method: CodedToken,
    /// `GENERICINST` instantiation signature.
    pub instantiation: &'a [u8],
}

/// The `ImplMap` table row (II.22.22) — a P/Invoke mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImplMapRow {
    /// `PInvokeAttributes` bitmask (calling convention, charset).
    pub mapping_flags: u16,
    /// `MemberForwarded`: the `MethodDef` (or `Field`) being forwarded.
    pub member_forwarded: CodedToken,
    /// The unmanaged entry point name.
    pub import_name: String,
    /// `ModuleRef` row naming the target DLL.
    pub import_scope: u32,
}

impl ImplMapRow {
    /// Whether the target uses the stdcall calling convention.
    #[must_use]
    pub fn is_stdcall(&self) -> bool {
        self.mapping_flags & 0x0700 == 0x0200
    }

    /// Whether the import name is an ordinal rather than a string.
    #[must_use]
    pub fn import_by_ordinal(&self) -> bool {
        self.mapping_flags & 0x0001 != 0
    }
}

/// The `ModuleRef` table row (II.22.31).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleRefRow {
    /// The referenced module (DLL) name.
    pub name: String,
}

/// Join a namespace and a simple name the way the CLR prints type names.
fn join_namespace(namespace: &str, name: &str) -> String {
    if namespace.is_empty() {
        name.to_owned()
    } else {
        format!("{namespace}.{name}")
    }
}

impl<'a> Metadata<'a> {
    /// Read a `#Strings` column.
    fn string_column(&self, table_id: u8, row: u32, column: usize) -> ClrResult<String> {
        let index = self.column(table_id, row, column)?;
        Ok(self.string(index)?.to_owned())
    }

    /// Read a `#Blob` column.
    fn blob_column(&self, table_id: u8, row: u32, column: usize) -> ClrResult<&'a [u8]> {
        let index = self.column(table_id, row, column)?;
        self.blob(index)
    }

    /// Read a `TypeDefOrRef` coded column.
    fn type_def_or_ref_column(
        &self,
        table_id: u8,
        row: u32,
        column: usize,
    ) -> ClrResult<CodedToken> {
        let raw = self.column(table_id, row, column)?;
        CodedToken::from_raw(raw, CI_TYPE_DEF_OR_REF, 2)
    }

    /// Read a `ResolutionScope` coded column.
    fn resolution_scope_column(
        &self,
        table_id: u8,
        row: u32,
        column: usize,
    ) -> ClrResult<CodedToken> {
        let raw = self.column(table_id, row, column)?;
        CodedToken::from_raw(raw, CI_RESOLUTION_SCOPE, 2)
    }

    /// The module's `Module` row, if the table is present.
    pub fn module(&self) -> ClrResult<Option<ModuleRow>> {
        if self.row_count(table::MODULE) == 0 {
            return Ok(None);
        }
        Ok(Some(ModuleRow {
            generation: u16::try_from(self.column(table::MODULE, 1, 0)?)
                .map_err(|_| ClrError::metadata("Module.Generation does not fit u16"))?,
            name: self.string_column(table::MODULE, 1, 1)?,
            mvid: self.guid(self.column(table::MODULE, 1, 2)?)?,
        }))
    }

    /// One `TypeRef` row (one-based).
    pub fn type_ref(&self, row: u32) -> ClrResult<TypeRefRow> {
        Ok(TypeRefRow {
            resolution_scope: self.resolution_scope_column(table::TYPE_REF, row, 0)?,
            name: self.string_column(table::TYPE_REF, row, 1)?,
            namespace: self.string_column(table::TYPE_REF, row, 2)?,
        })
    }

    /// One `TypeDef` row (one-based).
    pub fn type_def(&self, row: u32) -> ClrResult<TypeDefRow> {
        Ok(TypeDefRow {
            flags: self.column(table::TYPE_DEF, row, 0)?,
            name: self.string_column(table::TYPE_DEF, row, 1)?,
            namespace: self.string_column(table::TYPE_DEF, row, 2)?,
            extends: self.type_def_or_ref_column(table::TYPE_DEF, row, 3)?,
            field_list: self.column(table::TYPE_DEF, row, 4)?,
            method_list: self.column(table::TYPE_DEF, row, 5)?,
        })
    }

    /// One `Field` row (one-based).
    pub fn field(&self, row: u32) -> ClrResult<FieldRow<'a>> {
        Ok(FieldRow {
            flags: u16::try_from(self.column(table::FIELD, row, 0)?)
                .map_err(|_| ClrError::metadata("Field.Flags does not fit u16"))?,
            name: self.string_column(table::FIELD, row, 1)?,
            signature: self.blob_column(table::FIELD, row, 2)?,
        })
    }

    /// One `MethodDef` row (one-based).
    pub fn method_def(&self, row: u32) -> ClrResult<MethodDefRow<'a>> {
        Ok(MethodDefRow {
            rva: self.column(table::METHOD_DEF, row, 0)?,
            impl_flags: u16::try_from(self.column(table::METHOD_DEF, row, 1)?)
                .map_err(|_| ClrError::metadata("MethodDef.ImplFlags does not fit u16"))?,
            flags: u16::try_from(self.column(table::METHOD_DEF, row, 2)?)
                .map_err(|_| ClrError::metadata("MethodDef.Flags does not fit u16"))?,
            name: self.string_column(table::METHOD_DEF, row, 3)?,
            signature: self.blob_column(table::METHOD_DEF, row, 4)?,
            param_list: self.column(table::METHOD_DEF, row, 5)?,
        })
    }

    /// One `Param` row (one-based).
    pub fn param(&self, row: u32) -> ClrResult<ParamRow> {
        Ok(ParamRow {
            flags: u16::try_from(self.column(table::PARAM, row, 0)?)
                .map_err(|_| ClrError::metadata("Param.Flags does not fit u16"))?,
            sequence: u16::try_from(self.column(table::PARAM, row, 1)?)
                .map_err(|_| ClrError::metadata("Param.Sequence does not fit u16"))?,
            name: self.string_column(table::PARAM, row, 2)?,
        })
    }

    /// One `InterfaceImpl` row (one-based).
    pub fn interface_impl(&self, row: u32) -> ClrResult<InterfaceImplRow> {
        Ok(InterfaceImplRow {
            class: self.column(table::INTERFACE_IMPL, row, 0)?,
            interface: self.type_def_or_ref_column(table::INTERFACE_IMPL, row, 1)?,
        })
    }

    /// One `MemberRef` row (one-based).
    pub fn member_ref(&self, row: u32) -> ClrResult<MemberRefRow<'a>> {
        let raw = self.column(table::MEMBER_REF, row, 0)?;
        Ok(MemberRefRow {
            class: CodedToken::from_raw(raw, CI_MEMBER_REF_PARENT, 3)?,
            name: self.string_column(table::MEMBER_REF, row, 1)?,
            signature: self.blob_column(table::MEMBER_REF, row, 2)?,
        })
    }

    /// One `Constant` row (one-based).
    pub fn constant(&self, row: u32) -> ClrResult<ConstantRow<'a>> {
        let raw_kind = self.column(table::CONSTANT, row, 0)?;
        let kind = u8::try_from(raw_kind)
            .ok()
            .and_then(ConstantKind::from_u8)
            .ok_or_else(|| ClrError::metadata(format!("unknown Constant type {raw_kind:#04x}")))?;
        let parent =
            CodedToken::from_raw(self.column(table::CONSTANT, row, 2)?, CI_HAS_CONSTANT, 2)?;
        Ok(ConstantRow {
            kind,
            parent,
            value: self.blob_column(table::CONSTANT, row, 3)?,
        })
    }

    /// One `CustomAttribute` row (one-based).
    pub fn custom_attribute(&self, row: u32) -> ClrResult<CustomAttributeRow<'a>> {
        let parent = CodedToken::from_raw(
            self.column(table::CUSTOM_ATTRIBUTE, row, 0)?,
            CI_HAS_CUSTOM_ATTRIBUTE,
            5,
        )?;
        let attribute_type = CodedToken::from_raw(
            self.column(table::CUSTOM_ATTRIBUTE, row, 1)?,
            CI_CUSTOM_ATTRIBUTE_TYPE,
            3,
        )?;
        Ok(CustomAttributeRow {
            parent,
            attribute_type,
            value: self.blob_column(table::CUSTOM_ATTRIBUTE, row, 2)?,
        })
    }

    /// One `StandAloneSig` row (one-based).
    pub fn stand_alone_sig(&self, row: u32) -> ClrResult<StandAloneSigRow<'a>> {
        Ok(StandAloneSigRow {
            signature: self.blob_column(table::STAND_ALONE_SIG, row, 0)?,
        })
    }

    /// The `Assembly` row, if the image declares one.
    pub fn assembly(&self) -> ClrResult<Option<AssemblyRow<'a>>> {
        if self.row_count(table::ASSEMBLY) == 0 {
            return Ok(None);
        }
        const ROW: u32 = 1;
        Ok(Some(AssemblyRow {
            hash_algorithm: self.column(table::ASSEMBLY, ROW, 0)?,
            major: u16::try_from(self.column(table::ASSEMBLY, ROW, 1)?)
                .map_err(|_| ClrError::metadata("Assembly.MajorVersion does not fit u16"))?,
            minor: u16::try_from(self.column(table::ASSEMBLY, ROW, 2)?)
                .map_err(|_| ClrError::metadata("Assembly.MinorVersion does not fit u16"))?,
            build: u16::try_from(self.column(table::ASSEMBLY, ROW, 3)?)
                .map_err(|_| ClrError::metadata("Assembly.BuildNumber does not fit u16"))?,
            revision: u16::try_from(self.column(table::ASSEMBLY, ROW, 4)?)
                .map_err(|_| ClrError::metadata("Assembly.RevisionNumber does not fit u16"))?,
            flags: self.column(table::ASSEMBLY, ROW, 5)?,
            public_key: self.blob_column(table::ASSEMBLY, ROW, 6)?,
            name: self.string_column(table::ASSEMBLY, ROW, 7)?,
            culture: self.string_column(table::ASSEMBLY, ROW, 8)?,
        }))
    }

    /// One `AssemblyRef` row (one-based).
    pub fn assembly_ref(&self, row: u32) -> ClrResult<AssemblyRefRow<'a>> {
        Ok(AssemblyRefRow {
            major: u16::try_from(self.column(table::ASSEMBLY_REF, row, 0)?)
                .map_err(|_| ClrError::metadata("AssemblyRef.MajorVersion does not fit u16"))?,
            minor: u16::try_from(self.column(table::ASSEMBLY_REF, row, 1)?)
                .map_err(|_| ClrError::metadata("AssemblyRef.MinorVersion does not fit u16"))?,
            build: u16::try_from(self.column(table::ASSEMBLY_REF, row, 2)?)
                .map_err(|_| ClrError::metadata("AssemblyRef.BuildNumber does not fit u16"))?,
            revision: u16::try_from(self.column(table::ASSEMBLY_REF, row, 3)?)
                .map_err(|_| ClrError::metadata("AssemblyRef.RevisionNumber does not fit u16"))?,
            flags: self.column(table::ASSEMBLY_REF, row, 4)?,
            public_key_or_token: self.blob_column(table::ASSEMBLY_REF, row, 5)?,
            name: self.string_column(table::ASSEMBLY_REF, row, 6)?,
            culture: self.string_column(table::ASSEMBLY_REF, row, 7)?,
            hash_value: self.blob_column(table::ASSEMBLY_REF, row, 8)?,
        })
    }

    /// One `GenericParam` row (one-based).
    pub fn generic_param(&self, row: u32) -> ClrResult<GenericParamRow> {
        let raw = self.column(table::GENERIC_PARAM, row, 2)?;
        Ok(GenericParamRow {
            number: u16::try_from(self.column(table::GENERIC_PARAM, row, 0)?)
                .map_err(|_| ClrError::metadata("GenericParam.Number does not fit u16"))?,
            flags: u16::try_from(self.column(table::GENERIC_PARAM, row, 1)?)
                .map_err(|_| ClrError::metadata("GenericParam.Flags does not fit u16"))?,
            owner: CodedToken::from_raw(raw, CI_TYPE_OR_METHOD_DEF, 1)?,
            name: self.string_column(table::GENERIC_PARAM, row, 3)?,
        })
    }

    /// One `MethodSpec` row (one-based).
    pub fn method_spec(&self, row: u32) -> ClrResult<MethodSpecRow<'a>> {
        let raw = self.column(table::METHOD_SPEC, row, 0)?;
        Ok(MethodSpecRow {
            method: CodedToken::from_raw(raw, CI_METHOD_DEF_OR_REF, 1)?,
            instantiation: self.blob_column(table::METHOD_SPEC, row, 1)?,
        })
    }

    /// One `ImplMap` row (one-based).
    pub fn impl_map(&self, row: u32) -> ClrResult<ImplMapRow> {
        let raw = self.column(table::IMPL_MAP, row, 1)?;
        Ok(ImplMapRow {
            mapping_flags: u16::try_from(self.column(table::IMPL_MAP, row, 0)?)
                .map_err(|_| ClrError::metadata("ImplMap.MappingFlags does not fit u16"))?,
            member_forwarded: CodedToken::from_raw(raw, CI_MEMBER_FORWARDED, 1)?,
            import_name: self.string_column(table::IMPL_MAP, row, 2)?,
            import_scope: self.column(table::IMPL_MAP, row, 3)?,
        })
    }

    /// One `ModuleRef` row (one-based).
    pub fn module_ref(&self, row: u32) -> ClrResult<ModuleRefRow> {
        Ok(ModuleRefRow {
            name: self.string_column(table::MODULE_REF, row, 0)?,
        })
    }

    /// The P/Invoke mapping declared for `MethodDef` `method_row`, if any.
    pub fn impl_map_for_method(&self, method_row: u32) -> ClrResult<Option<ImplMapRow>> {
        let rows = self.row_count(table::IMPL_MAP);
        for row in 1..=rows {
            let mapping = self.impl_map(row)?;
            if mapping
                .member_forwarded
                .matches(table::METHOD_DEF, method_row)
            {
                return Ok(Some(mapping));
            }
        }
        Ok(None)
    }

    /// The `[start, end)` `MethodDef` row range owned by `type_def`.
    pub fn method_range(&self, type_def: u32) -> ClrResult<(u32, u32)> {
        let start = self.type_def(type_def)?.method_list.max(1);
        let end = if type_def < self.row_count(table::TYPE_DEF) {
            self.type_def(type_def + 1)?.method_list.max(1)
        } else {
            self.row_count(table::METHOD_DEF) + 1
        };
        Ok((start, end.max(start)))
    }

    /// The `[start, end)` `Field` row range owned by `type_def`.
    pub fn field_range(&self, type_def: u32) -> ClrResult<(u32, u32)> {
        let start = self.type_def(type_def)?.field_list.max(1);
        let end = if type_def < self.row_count(table::TYPE_DEF) {
            self.type_def(type_def + 1)?.field_list.max(1)
        } else {
            self.row_count(table::FIELD) + 1
        };
        Ok((start, end.max(start)))
    }

    /// The `TypeDef` row whose `Field` range contains `field_row`, and the
    /// field's zero-based slot inside an instance of it.
    pub fn field_owner(&self, field_row: u32) -> ClrResult<Option<(u32, u32)>> {
        let rows = self.row_count(table::TYPE_DEF);
        for type_def in 1..=rows {
            let (start, end) = self.field_range(type_def)?;
            if field_row >= start && field_row < end {
                return Ok(Some((type_def, field_row - start)));
            }
        }
        Ok(None)
    }

    /// The simple name of the type `type_def_row` extends, if any.
    pub fn extends_name(&self, type_def_row: u32) -> ClrResult<Option<String>> {
        let extends = self.type_def(type_def_row)?.extends;
        if extends.is_null() {
            return Ok(None);
        }
        Ok(Some(self.type_name_of(extends)?))
    }

    /// Find a `TypeDef` by full name (`System.Object`).
    pub fn find_type_def(&self, full_name: &str) -> ClrResult<Option<u32>> {
        let rows = self.row_count(table::TYPE_DEF);
        for row in 1..=rows {
            if self.type_def(row)?.full_name() == full_name {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    /// Find a `MethodDef` by name inside a `TypeDef`.
    pub fn find_method(&self, type_def_row: u32, name: &str) -> ClrResult<Option<u32>> {
        let (start, end) = self.method_range(type_def_row)?;
        for row in start..end {
            if self.method_def(row)?.name == name {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    /// The full name of the type named by a `TypeDefOrRef` coded token.
    pub fn type_name_of(&self, token: CodedToken) -> ClrResult<String> {
        match token.table {
            table::TYPE_DEF => Ok(self.type_def(token.row)?.full_name()),
            table::TYPE_REF => Ok(self.type_ref(token.row)?.full_name()),
            table::TYPE_SPEC => Err(ClrError::unsupported(format!(
                "TypeSpec row {} has no simple name",
                token.row
            ))),
            other => Err(ClrError::metadata(format!(
                "token {other:#04x}:{} is not a TypeDefOrRef",
                token.row
            ))),
        }
    }

    /// The full name of the type named by an inline `TypeDefOrRef` coded index.
    pub fn type_def_or_ref_name(&self, raw: u32) -> ClrResult<String> {
        self.type_name_of(CodedToken::type_def_or_ref(raw)?)
    }

    /// The name of the DLL a module reference names, by `ModuleRef` row.
    pub fn module_ref_name(&self, row: u32) -> ClrResult<String> {
        Ok(self.module_ref(row)?.name)
    }
}
