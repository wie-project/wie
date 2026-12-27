//! The ECMA-335 table schema (II.22) and its column-width rules (II.24.2.6).
//!
//! One schema arms list drives everything that must agree about a table's
//! layout: the reader's row-size computation, the `#~` tables-stream walk, and
//! the synthetic-image writer in the test fixture. A second hand-written copy
//! is how a reader ends up disagreeing with the writer about where a column
//! starts.

use crate::metadata::{TABLE_COUNT, table};

#[derive(Clone, Copy)]
pub(crate) enum Col {
    U8,
    U16,
    U32,
    Str,
    Guid,
    Blob,
    Table(u8),
    Coded(&'static [u8], u8),
}

/// `TypeDefOrRef` coded index tags: `TypeDef`, `TypeRef`, `TypeSpec`.
pub(crate) const CI_TYPE_DEF_OR_REF: &[u8] = &[table::TYPE_DEF, table::TYPE_REF, table::TYPE_SPEC];
/// `HasConstant` tags: `Field`, `Param`, `Property`.
pub(crate) const CI_HAS_CONSTANT: &[u8] = &[table::FIELD, table::PARAM, 0x17];
/// `HasCustomAttribute` tags (II.22.9), 22 entries.
pub(crate) const CI_HAS_CUSTOM_ATTRIBUTE: &[u8] = &[
    table::METHOD_DEF,
    table::FIELD,
    table::TYPE_REF,
    table::TYPE_DEF,
    table::PARAM,
    table::INTERFACE_IMPL,
    table::MEMBER_REF,
    table::MODULE,
    0x0E, // DeclSecurity
    0x17, // Property
    0x14, // Event
    table::STAND_ALONE_SIG,
    table::MODULE_REF,
    table::TYPE_SPEC,
    table::ASSEMBLY,
    table::ASSEMBLY_REF,
    0x26, // File
    0x27, // ExportedType
    0x28, // ManifestResource
    table::GENERIC_PARAM,
    0x2C, // GenericParamConstraint
    table::METHOD_SPEC,
];
/// `HasFieldMarshal` tags: `Field`, `Param`.
pub(crate) const CI_HAS_FIELD_MARSHAL: &[u8] = &[table::FIELD, table::PARAM];
/// `HasDeclSecurity` tags: `TypeDef`, `MethodDef`, `Assembly`.
pub(crate) const CI_HAS_DECL_SECURITY: &[u8] =
    &[table::TYPE_DEF, table::METHOD_DEF, table::ASSEMBLY];
/// `MemberRefParent` tags: `TypeDef`, `TypeRef`, `ModuleRef`, `MethodDef`, `TypeSpec`.
pub(crate) const CI_MEMBER_REF_PARENT: &[u8] = &[
    table::TYPE_DEF,
    table::TYPE_REF,
    table::MODULE_REF,
    table::METHOD_DEF,
    table::TYPE_SPEC,
];
/// `HasSemantics` tags: `Event`, `Property`.
pub(crate) const CI_HAS_SEMANTICS: &[u8] = &[0x14, 0x17];
/// `MethodDefOrRef` tags: `MethodDef`, `MemberRef`.
pub(crate) const CI_METHOD_DEF_OR_REF: &[u8] = &[table::METHOD_DEF, table::MEMBER_REF];
/// `MemberForwarded` tags: `Field`, `MethodDef`.
pub(crate) const CI_MEMBER_FORWARDED: &[u8] = &[table::FIELD, table::METHOD_DEF];
/// `Implementation` tags: `File`, `AssemblyRef`, `ExportedType`.
pub(crate) const CI_IMPLEMENTATION: &[u8] = &[0x26, table::ASSEMBLY_REF, 0x27];
/// `CustomAttributeType` tags (II.22.9): unused, unused, `MethodDef`, `MemberRef`.
pub(crate) const CI_CUSTOM_ATTRIBUTE_TYPE: &[u8] =
    &[0xFF, 0xFF, table::METHOD_DEF, table::MEMBER_REF];
/// `ResolutionScope` tags: `Module`, `ModuleRef`, `AssemblyRef`, `TypeRef`.
pub(crate) const CI_RESOLUTION_SCOPE: &[u8] = &[
    table::MODULE,
    table::MODULE_REF,
    table::ASSEMBLY_REF,
    table::TYPE_REF,
];
/// `TypeOrMethodDef` tags: `TypeDef`, `MethodDef`.
pub(crate) const CI_TYPE_OR_METHOD_DEF: &[u8] = &[table::TYPE_DEF, table::METHOD_DEF];

/// The column layout of one table (II.22), in declaration order.
pub(crate) fn schema(table_id: u8) -> Option<&'static [Col]> {
    Some(match table_id {
        table::MODULE => &[Col::U16, Col::Str, Col::Guid, Col::Guid, Col::Guid],
        table::TYPE_REF => &[Col::Coded(CI_RESOLUTION_SCOPE, 2), Col::Str, Col::Str],
        table::TYPE_DEF => &[
            Col::U32,
            Col::Str,
            Col::Str,
            Col::Coded(CI_TYPE_DEF_OR_REF, 2),
            Col::Table(table::FIELD),
            Col::Table(table::METHOD_DEF),
        ],
        0x03 => &[Col::Table(table::FIELD)], // FieldPtr
        table::FIELD => &[Col::U16, Col::Str, Col::Blob],
        0x05 => &[Col::Table(table::METHOD_DEF)], // MethodPtr
        table::METHOD_DEF => &[
            Col::U32,
            Col::U16,
            Col::U16,
            Col::Str,
            Col::Blob,
            Col::Table(table::PARAM),
        ],
        0x07 => &[Col::Table(table::PARAM)], // ParamPtr
        table::PARAM => &[Col::U16, Col::U16, Col::Str],
        table::INTERFACE_IMPL => &[
            Col::Table(table::TYPE_DEF),
            Col::Coded(CI_TYPE_DEF_OR_REF, 2),
        ],
        table::MEMBER_REF => &[Col::Coded(CI_MEMBER_REF_PARENT, 3), Col::Str, Col::Blob],
        table::CONSTANT => &[Col::U8, Col::U8, Col::Coded(CI_HAS_CONSTANT, 2), Col::Blob],
        table::CUSTOM_ATTRIBUTE => &[
            Col::Coded(CI_HAS_CUSTOM_ATTRIBUTE, 5),
            Col::Coded(CI_CUSTOM_ATTRIBUTE_TYPE, 3),
            Col::Blob,
        ],
        0x0D => &[Col::Coded(CI_HAS_FIELD_MARSHAL, 1), Col::Blob], // FieldMarshal
        0x0E => &[Col::U16, Col::Coded(CI_HAS_DECL_SECURITY, 2), Col::Blob], // DeclSecurity
        0x0F => &[Col::U16, Col::U32, Col::Table(table::TYPE_DEF)], // ClassLayout
        0x10 => &[Col::U32, Col::Table(table::FIELD)],             // FieldLayout
        table::STAND_ALONE_SIG => &[Col::Blob],
        0x12 => &[Col::Table(table::TYPE_DEF), Col::Table(0x14)], // EventMap
        0x13 => &[Col::Table(0x14)],                              // EventPtr
        0x14 => &[Col::U16, Col::Str, Col::Coded(CI_TYPE_DEF_OR_REF, 2)], // Event
        0x15 => &[Col::Table(table::TYPE_DEF), Col::Table(0x17)], // PropertyMap
        0x16 => &[Col::Table(0x17)],                              // PropertyPtr
        0x17 => &[Col::U16, Col::Str, Col::Blob],                 // Property
        0x18 => &[
            Col::U16,
            Col::Table(table::METHOD_DEF),
            Col::Coded(CI_HAS_SEMANTICS, 1),
        ], // MethodSemantics
        0x19 => &[
            Col::Table(table::TYPE_DEF),
            Col::Coded(CI_METHOD_DEF_OR_REF, 1),
            Col::Coded(CI_METHOD_DEF_OR_REF, 1),
        ], // MethodImpl
        table::MODULE_REF => &[Col::Str],
        table::TYPE_SPEC => &[Col::Blob],
        table::IMPL_MAP => &[
            Col::U16,
            Col::Coded(CI_MEMBER_FORWARDED, 1),
            Col::Str,
            Col::Table(table::MODULE_REF),
        ],
        0x1D => &[Col::U32, Col::Table(table::FIELD)], // FieldRVA
        0x1E => &[Col::U32, Col::U32],                 // EncLog
        0x1F => &[Col::U32],                           // EncMap
        table::ASSEMBLY => &[
            Col::U32,
            Col::U16,
            Col::U16,
            Col::U16,
            Col::U16,
            Col::U32,
            Col::Blob,
            Col::Str,
            Col::Str,
        ],
        0x21 => &[Col::U32],                     // AssemblyProcessor
        0x22 => &[Col::U32, Col::U32, Col::U32], // AssemblyOS
        table::ASSEMBLY_REF => &[
            Col::U16,
            Col::U16,
            Col::U16,
            Col::U16,
            Col::U32,
            Col::Blob,
            Col::Str,
            Col::Str,
            Col::Blob,
        ],
        0x24 => &[Col::U32, Col::Table(table::ASSEMBLY_REF)], // AssemblyRefProcessor
        0x25 => &[
            Col::U32,
            Col::U32,
            Col::U32,
            Col::Table(table::ASSEMBLY_REF),
        ], // AssemblyRefOS
        0x26 => &[Col::U32, Col::Str, Col::Blob],             // File
        0x27 => &[
            Col::U32,
            Col::U32,
            Col::Str,
            Col::Str,
            Col::Coded(CI_IMPLEMENTATION, 2),
        ], // ExportedType
        0x28 => &[
            Col::U32,
            Col::U32,
            Col::Str,
            Col::Coded(CI_IMPLEMENTATION, 2),
        ], // ManifestResource
        0x29 => &[Col::Table(table::TYPE_DEF), Col::Table(table::TYPE_DEF)], // NestedClass
        table::GENERIC_PARAM => &[
            Col::U16,
            Col::U16,
            Col::Coded(CI_TYPE_OR_METHOD_DEF, 1),
            Col::Str,
        ],
        table::METHOD_SPEC => &[Col::Coded(CI_METHOD_DEF_OR_REF, 1), Col::Blob],
        0x2C => &[
            Col::Table(table::GENERIC_PARAM),
            Col::Coded(CI_TYPE_DEF_OR_REF, 2),
        ], // GenericParamConstraint
        _ => return None,
    })
}

pub(crate) fn column_width(column: Col, rows: &[u32; TABLE_COUNT], heap_sizes: u8) -> usize {
    fn table_rows(rows: &[u32; TABLE_COUNT], table_id: u8) -> u32 {
        rows.get(usize::from(table_id)).copied().unwrap_or(0)
    }
    match column {
        Col::U8 => 1,
        Col::U16 => 2,
        Col::U32 => 4,
        Col::Str => {
            if heap_sizes & 0x01 != 0 {
                4
            } else {
                2
            }
        }
        Col::Guid => {
            if heap_sizes & 0x02 != 0 {
                4
            } else {
                2
            }
        }
        Col::Blob => {
            if heap_sizes & 0x04 != 0 {
                4
            } else {
                2
            }
        }
        Col::Table(table_id) => {
            if table_rows(rows, table_id) >= 0x1_0000 {
                4
            } else {
                2
            }
        }
        Col::Coded(tags, tag_bits) => {
            let largest = tags
                .iter()
                .map(|table_id| table_rows(rows, *table_id))
                .max()
                .unwrap_or(0);
            let limit = 1_u32 << (16 - tag_bits);
            if largest >= limit { 4 } else { 2 }
        }
    }
}

/// Per-column byte widths for a table, assuming every index and heap offset
/// fits in two bytes.
///
/// The metadata reader computes widths from the actual row counts and heap
/// sizes; the synthetic-image writer in [`crate::testing`] needs the same layout
/// for small tables, and sharing the schema is what keeps the two in step.
#[cfg(test)]
pub(crate) fn small_column_widths(table_id: u8) -> Option<Vec<usize>> {
    let columns = schema(table_id)?;
    Some(
        columns
            .iter()
            .map(|column| match column {
                Col::U8 => 1,
                Col::U16 => 2,
                Col::U32 => 4,
                Col::Str | Col::Guid | Col::Blob | Col::Table(_) | Col::Coded(_, _) => 2,
            })
            .collect(),
    )
}
