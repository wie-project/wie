//! The ECMA-335 CLI metadata root (Partition II, chapters 23 and 24).
//!
//! A managed image points here from its `IMAGE_COR20_HEADER` (`wie_pe::ClrHeader`).
//! The root starts with the `BSJB` signature, names its version string, and then
//! describes five streams: the tables (`#~` or `#-`) and the `#Strings`, `#US`,
//! `#Blob`, `#GUID` heaps.
//!
//! Every table's row layout is computed from the schema in II.22 plus the row
//! counts, so a column read is one bounds-checked slice access at a computed
//! offset — no per-table bespoke reader, and no way for two tables to disagree
//! about whether an index is two or four bytes.

use crate::error::{ClrError, ClrResult};
use crate::schema::{CI_TYPE_DEF_OR_REF, column_width, schema};

/// `"BSJB"` read little-endian: the metadata root signature.
pub const METADATA_SIGNATURE: u32 = 0x424A_5342;

/// One past the highest table id ECMA-335 defines (0x2C).
pub(crate) const TABLE_COUNT: usize = 64;

/// Metadata table ids (ECMA-335 II.22).
pub mod table {
    /// `Module` (0x00).
    pub const MODULE: u8 = 0x00;
    /// `TypeRef` (0x01).
    pub const TYPE_REF: u8 = 0x01;
    /// `TypeDef` (0x02).
    pub const TYPE_DEF: u8 = 0x02;
    /// `Field` (0x04).
    pub const FIELD: u8 = 0x04;
    /// `MethodDef` (0x06).
    pub const METHOD_DEF: u8 = 0x06;
    /// `Param` (0x08).
    pub const PARAM: u8 = 0x08;
    /// `InterfaceImpl` (0x09).
    pub const INTERFACE_IMPL: u8 = 0x09;
    /// `MemberRef` (0x0A).
    pub const MEMBER_REF: u8 = 0x0A;
    /// `Constant` (0x0B).
    pub const CONSTANT: u8 = 0x0B;
    /// `CustomAttribute` (0x0C).
    pub const CUSTOM_ATTRIBUTE: u8 = 0x0C;
    /// `StandAloneSig` (0x11).
    pub const STAND_ALONE_SIG: u8 = 0x11;
    /// `ModuleRef` (0x1A).
    pub const MODULE_REF: u8 = 0x1A;
    /// `TypeSpec` (0x1B).
    pub const TYPE_SPEC: u8 = 0x1B;
    /// `ClassLayout` (0x0F).
    pub const CLASS_LAYOUT: u8 = 0x0F;
    /// `FieldLayout` (0x10).
    pub const FIELD_LAYOUT: u8 = 0x10;
    /// `EventMap` (0x12).
    pub const EVENT_MAP: u8 = 0x12;
    /// `Event` (0x14).
    pub const EVENT: u8 = 0x14;
    /// `PropertyMap` (0x15).
    pub const PROPERTY_MAP: u8 = 0x15;
    /// `Property` (0x17).
    pub const PROPERTY: u8 = 0x17;
    /// `MethodSemantics` (0x18).
    pub const METHOD_SEMANTICS: u8 = 0x18;
    /// `MethodImpl` (0x19).
    pub const METHOD_IMPL: u8 = 0x19;
    /// `FieldRVA` (0x1D).
    pub const FIELD_RVA: u8 = 0x1D;
    /// `NestedClass` (0x29).
    pub const NESTED_CLASS: u8 = 0x29;
    /// `GenericParamConstraint` (0x2C).
    pub const GENERIC_PARAM_CONSTRAINT: u8 = 0x2C;
    /// `ImplMap` (0x1C).
    pub const IMPL_MAP: u8 = 0x1C;
    /// `Assembly` (0x20).
    pub const ASSEMBLY: u8 = 0x20;
    /// `AssemblyRef` (0x23).
    pub const ASSEMBLY_REF: u8 = 0x23;
    /// `GenericParam` (0x2A).
    pub const GENERIC_PARAM: u8 = 0x2A;
    /// `MethodSpec` (0x2B).
    pub const METHOD_SPEC: u8 = 0x2B;
}

/// One coded index's tag bits, per ECMA-335 II.24.2.6.
/// A decoded coded index (II.24.2.6): which table, which one-based row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CodedToken {
    /// The ECMA-335 table id of the target.
    pub table: u8,
    /// The one-based row index in that table (`0` = a null token).
    pub row: u32,
}

impl CodedToken {
    /// A null coded index (all tags zero, row zero).
    pub const NULL: Self = Self { table: 0, row: 0 };

    /// Decode a raw coded index value against its tag table.
    pub fn from_raw(raw: u32, tags: &[u8], tag_bits: u32) -> ClrResult<Self> {
        if raw == 0 {
            return Ok(Self::NULL);
        }
        let mask = (1_u32 << tag_bits) - 1;
        let tag = usize::try_from(raw & mask)
            .map_err(|_| ClrError::metadata("coded index tag does not fit usize"))?;
        let table_id = *tags
            .get(tag)
            .ok_or_else(|| ClrError::metadata(format!("coded index tag {tag} out of range")))?;
        if table_id == 0xFF {
            return Err(ClrError::metadata(format!(
                "coded index tag {tag} is not used by this index"
            )));
        }
        Ok(Self {
            table: table_id,
            row: raw >> tag_bits,
        })
    }

    /// Decode a `TypeDefOrRef` coded index, the encoding signatures use inline.
    pub fn type_def_or_ref(raw: u32) -> ClrResult<Self> {
        Self::from_raw(raw, CI_TYPE_DEF_OR_REF, 2)
    }

    /// Whether this token names `table` row `row`.
    #[must_use]
    pub fn matches(&self, table: u8, row: u32) -> bool {
        self.table == table && self.row == row
    }

    /// Whether this is the null token.
    #[must_use]
    pub fn is_null(&self) -> bool {
        self.row == 0
    }
}

/// One metadata stream header (II.24.2.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamHeader {
    /// Stream name (`#~`, `#Strings`, ...).
    pub name: String,
    /// Offset from the start of the metadata root.
    pub offset: usize,
    /// Size in bytes.
    pub size: usize,
}

/// A table's computed row layout.
#[derive(Debug, Clone)]
struct TableLayout {
    rows: u32,
    row_size: usize,
    /// Offset of the table's first row within the metadata root.
    start: usize,
    /// `(byte offset within the row, column width)` per column.
    columns: Vec<(usize, usize)>,
}

/// The CLI metadata root of one module.
#[derive(Debug, Clone)]
pub struct Metadata<'a> {
    data: &'a [u8],
    version: String,
    streams: Vec<StreamHeader>,
    strings: Option<(usize, usize)>,
    us: Option<(usize, usize)>,
    blobs: Option<(usize, usize)>,
    guids: Option<(usize, usize)>,
    layouts: Vec<Option<TableLayout>>,
    /// Absolute offset of the first table row.
    rows_offset: usize,
}

impl<'a> Metadata<'a> {
    /// Parse the metadata root at the start of `data`.
    pub fn parse(data: &'a [u8]) -> ClrResult<Self> {
        let mut cursor = Cursor::new(data);

        let signature = cursor.u32()?;
        if signature != METADATA_SIGNATURE {
            return Err(ClrError::metadata(format!(
                "bad metadata signature {signature:#010x}, expected BSJB"
            )));
        }
        let major = cursor.u16()?;
        let minor = cursor.u16()?;
        let _reserved = cursor.u32()?;
        let version_length = usize::try_from(cursor.u32()?)
            .map_err(|_| ClrError::metadata("version length does not fit usize"))?;
        let version_bytes = cursor.take(version_length)?;
        let version = String::from_utf8_lossy(version_bytes)
            .trim_end_matches('\0')
            .to_owned();

        let _flags = cursor.u16()?;
        let stream_count = cursor.u16()?;

        let mut streams = Vec::with_capacity(usize::from(stream_count));
        for _ in 0..stream_count {
            let offset = usize::try_from(cursor.u32()?)
                .map_err(|_| ClrError::metadata("stream offset does not fit usize"))?;
            let size = usize::try_from(cursor.u32()?)
                .map_err(|_| ClrError::metadata("stream size does not fit usize"))?;
            // Stream names are NUL-terminated and padded to a 4-byte boundary
            // measured from the metadata root.
            let name = cursor.c_string()?;
            cursor.align(4);
            streams.push(StreamHeader {
                name: name.to_owned(),
                offset,
                size,
            });
        }

        let mut metadata = Self {
            data,
            version,
            streams,
            strings: None,
            us: None,
            blobs: None,
            guids: None,
            layouts: vec![None; TABLE_COUNT],
            rows_offset: 0,
        };

        for stream in metadata.streams.clone() {
            let region = (stream.offset, stream.size);
            match stream.name.as_str() {
                "#~" | "#-" => metadata.parse_tables(region)?,
                "#Strings" => metadata.strings = Some(region),
                "#US" => metadata.us = Some(region),
                "#Blob" => metadata.blobs = Some(region),
                "#GUID" => metadata.guids = Some(region),
                _ => {}
            }
        }

        tracing::trace!(
            version = %metadata.version,
            major,
            minor,
            streams = metadata.streams.len(),
            "parsed CLI metadata root"
        );
        Ok(metadata)
    }

    /// The metadata version string (`v4.0.30319` for the .NET Framework CLR).
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// The stream headers declared by the root.
    #[must_use]
    pub fn streams(&self) -> &[StreamHeader] {
        &self.streams
    }

    /// Whether a tables stream was found.
    #[must_use]
    pub fn has_tables(&self) -> bool {
        self.layouts.iter().any(Option::is_some)
    }

    /// The row count of a table (0 when the table is absent).
    #[must_use]
    pub fn row_count(&self, table_id: u8) -> u32 {
        self.layouts
            .get(usize::from(table_id))
            .and_then(Option::as_ref)
            .map_or(0, |layout| layout.rows)
    }

    /// Read one `#Strings` entry.
    pub fn string(&self, index: u32) -> ClrResult<&'a str> {
        let (offset, size) = self
            .strings
            .ok_or_else(|| ClrError::metadata("metadata has no #Strings stream"))?;
        let index = usize::try_from(index)
            .map_err(|_| ClrError::metadata("#Strings index does not fit usize"))?;
        if index >= size {
            return Err(ClrError::metadata(format!(
                "#Strings index {index} is outside a {size}-byte heap"
            )));
        }
        let tail = self
            .data
            .get(offset + index..offset + size)
            .ok_or_else(|| ClrError::metadata("#Strings heap is outside the image"))?;
        let end = tail
            .iter()
            .position(|byte| *byte == 0)
            .ok_or_else(|| ClrError::metadata("#Strings entry is not NUL-terminated"))?;
        let bytes = tail
            .get(..end)
            .ok_or_else(|| ClrError::metadata("#Strings entry is truncated"))?;
        std::str::from_utf8(bytes)
            .map_err(|_| ClrError::metadata("#Strings entry is not valid UTF-8"))
    }

    /// Read one `#US` user string as UTF-16 code units.
    ///
    /// `#US` entries are a compressed byte length followed by UTF-16LE data and
    /// a terminal flag byte (II.24.2.4); the flag byte is not part of the value.
    pub fn user_string(&self, index: u32) -> ClrResult<Vec<u16>> {
        let (offset, size) = self
            .us
            .ok_or_else(|| ClrError::metadata("metadata has no #US stream"))?;
        let index = usize::try_from(index)
            .map_err(|_| ClrError::metadata("#US index does not fit usize"))?;
        if index >= size {
            return Err(ClrError::metadata(format!(
                "#US index {index} is outside a {size}-byte heap"
            )));
        }
        let heap = self
            .data
            .get(offset..offset + size)
            .ok_or_else(|| ClrError::metadata("#US heap is outside the image"))?;
        let heap = heap
            .get(index..)
            .ok_or_else(|| ClrError::metadata("#US entry is outside the heap"))?;
        let (length, consumed) = compressed_uint(heap, 0)?;
        let length = usize::try_from(length)
            .map_err(|_| ClrError::metadata("#US entry length does not fit usize"))?;
        let body = heap
            .get(consumed..)
            .and_then(|rest| rest.get(..length))
            .ok_or_else(|| ClrError::metadata("#US entry runs past the heap"))?;
        // The last byte is the "contains special characters" flag, not data.
        let data_len = body.len().saturating_sub(1);
        let units = body
            .get(..data_len)
            .ok_or_else(|| ClrError::metadata("#US entry has no flag byte"))?;
        let (pairs, _trailing) = units.as_chunks::<2>();
        Ok(pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect())
    }

    /// Read one `#Blob` entry.
    pub fn blob(&self, index: u32) -> ClrResult<&'a [u8]> {
        if index == 0 {
            return Ok(&[]);
        }
        let (offset, size) = self
            .blobs
            .ok_or_else(|| ClrError::metadata("metadata has no #Blob stream"))?;
        let index = usize::try_from(index)
            .map_err(|_| ClrError::metadata("#Blob index does not fit usize"))?;
        if index >= size {
            return Err(ClrError::metadata(format!(
                "#Blob index {index} is outside a {size}-byte heap"
            )));
        }
        let heap = self
            .data
            .get(offset..offset + size)
            .ok_or_else(|| ClrError::metadata("#Blob heap is outside the image"))?;
        let entry = heap
            .get(index..)
            .ok_or_else(|| ClrError::metadata("#Blob entry is outside the heap"))?;
        let (length, consumed) = compressed_uint(entry, 0)?;
        let length = usize::try_from(length)
            .map_err(|_| ClrError::metadata("#Blob entry length does not fit usize"))?;
        entry
            .get(consumed..)
            .and_then(|rest| rest.get(..length))
            .ok_or_else(|| ClrError::metadata("#Blob entry runs past the heap"))
    }

    /// Read one `#GUID` entry (the heap is 1-based).
    pub fn guid(&self, index: u32) -> ClrResult<[u8; 16]> {
        if index == 0 {
            return Ok([0; 16]);
        }
        let (offset, size) = self
            .guids
            .ok_or_else(|| ClrError::metadata("metadata has no #GUID stream"))?;
        let index = usize::try_from(index - 1)
            .map_err(|_| ClrError::metadata("#GUID index does not fit usize"))?;
        let start = index
            .checked_mul(16)
            .ok_or_else(|| ClrError::metadata("#GUID offset overflow"))?;
        if start + 16 > size {
            return Err(ClrError::metadata(format!(
                "#GUID index {} is outside a {size}-byte heap",
                index + 1
            )));
        }
        let bytes = self
            .data
            .get(offset + start..offset + start + 16)
            .ok_or_else(|| ClrError::metadata("#GUID heap is outside the image"))?;
        let mut guid = [0_u8; 16];
        guid.copy_from_slice(bytes);
        Ok(guid)
    }

    /// Read one table column as an unsigned value (narrow columns widen).
    pub fn column(&self, table_id: u8, row: u32, column: usize) -> ClrResult<u32> {
        let layout = self.layout(table_id)?;
        if row == 0 || row > layout.rows {
            return Err(ClrError::metadata(format!(
                "row {row} is outside table {table_id:#04x} ({} rows)",
                layout.rows
            )));
        }
        let (column_offset, width) = *layout.columns.get(column).ok_or_else(|| {
            ClrError::metadata(format!(
                "column {column} is outside table {table_id:#04x} ({} columns)",
                layout.columns.len()
            ))
        })?;
        let row_index = usize::try_from(row - 1)
            .map_err(|_| ClrError::metadata("row index does not fit usize"))?;
        let start = layout
            .start
            .checked_add(row_index.saturating_mul(layout.row_size))
            .and_then(|base| base.checked_add(column_offset))
            .ok_or_else(|| ClrError::metadata("table column offset overflow"))?;
        let bytes = self
            .data
            .get(start..start + width)
            .ok_or_else(|| ClrError::metadata("table column read is outside the image"))?;
        let mut value = 0_u32;
        for (shift, byte) in bytes.iter().enumerate() {
            value |= u32::from(*byte) << (8 * shift);
        }
        Ok(value)
    }

    /// Look up a table's layout, or fail when the table is absent.
    fn layout(&self, table_id: u8) -> ClrResult<&TableLayout> {
        self.layouts
            .get(usize::from(table_id))
            .and_then(Option::as_ref)
            .ok_or_else(|| ClrError::metadata(format!("table {table_id:#04x} is not present")))
    }

    /// Parse the tables stream at `(offset, size)`.
    fn parse_tables(&mut self, region: (usize, usize)) -> ClrResult<()> {
        let (offset, size) = region;
        let end = offset
            .checked_add(size)
            .ok_or_else(|| ClrError::metadata("tables stream range overflow"))?;
        let stream = self
            .data
            .get(offset..end)
            .ok_or_else(|| ClrError::metadata("tables stream is outside the image"))?;

        let mut cursor = Cursor::new(stream);
        let _reserved = cursor.u32()?;
        let major = cursor.u8()?;
        let _minor = cursor.u8()?;
        let heap_sizes = cursor.u8()?;
        let _reserved2 = cursor.u8()?;
        if major < 2 {
            return Err(ClrError::metadata(format!(
                "tables stream major version {major} is not supported"
            )));
        }
        let valid = cursor.u64()?;
        let _sorted = cursor.u64()?;

        let mut rows = [0_u32; crate::metadata::TABLE_COUNT];
        for (table_id, slot) in rows.iter_mut().enumerate() {
            let bit = 1_u64 << table_id;
            if valid & bit != 0 {
                *slot = cursor.u32()?;
            }
        }

        // Row sizes depend on every table's row count, so the layout pass runs
        // only after all counts are known.
        let mut layouts: Vec<Option<TableLayout>> = vec![None; TABLE_COUNT];
        for table_id in 0..TABLE_COUNT {
            if rows[table_id] == 0 {
                continue;
            }
            let table_id_u8 = u8::try_from(table_id)
                .map_err(|_| ClrError::metadata("table id does not fit u8"))?;
            let columns = schema(table_id_u8).ok_or_else(|| {
                ClrError::metadata(format!(
                    "table {table_id:#04x} has {} rows but no known schema",
                    rows[table_id]
                ))
            })?;
            let mut column_layout = Vec::with_capacity(columns.len());
            let mut row_size = 0_usize;
            for column in columns {
                let width = column_width(*column, &rows, heap_sizes);
                column_layout.push((row_size, width));
                row_size += width;
            }
            layouts[table_id] = Some(TableLayout {
                rows: rows[table_id],
                row_size,
                start: 0,
                columns: column_layout,
            });
        }

        // `cursor.remaining()` counts the bytes still unread, so the consumed
        // header length — the offset of the first row — is `size - remaining`.
        self.rows_offset = offset + (size - cursor.remaining());

        // Tables sit back to back in ascending id order (II.24.2.6), so one
        // cumulative cursor places every table's first row.
        let mut row_cursor = self.rows_offset;
        for layout in layouts.iter_mut().flatten() {
            layout.start = row_cursor;
            row_cursor = row_cursor.saturating_add(
                usize::try_from(layout.rows)
                    .unwrap_or(0)
                    .saturating_mul(layout.row_size),
            );
        }
        self.layouts = layouts;
        Ok(())
    }
}

/// The width in bytes of one column (II.24.2.6).
/// `data`.
pub fn compressed_uint(data: &[u8], pos: usize) -> ClrResult<(u32, usize)> {
    let first = *data
        .get(pos)
        .ok_or_else(|| ClrError::metadata("compressed integer is truncated"))?;
    if first & 0x80 == 0 {
        return Ok((u32::from(first), 1));
    }
    if first & 0xC0 == 0x80 {
        let second = *data
            .get(pos + 1)
            .ok_or_else(|| ClrError::metadata("compressed integer is truncated"))?;
        let value = (u32::from(first & 0x3F) << 8) | u32::from(second);
        return Ok((value, 2));
    }
    if first & 0xE0 == 0xC0 {
        let bytes = data
            .get(pos + 1..pos + 4)
            .ok_or_else(|| ClrError::metadata("compressed integer is truncated"))?;
        let mut value = u32::from(first & 0x1F);
        for byte in bytes {
            value = (value << 8) | u32::from(*byte);
        }
        return Ok((value, 4));
    }
    Err(ClrError::metadata(format!(
        "invalid compressed integer lead byte {first:#04x}"
    )))
}

/// Decode an ECMA-335 compressed signed integer (II.23.2).
pub fn compressed_int(data: &[u8], pos: usize) -> ClrResult<(i32, usize)> {
    let (raw, consumed) = compressed_uint(data, pos)?;
    // Rotate the sign bit down from bit (8 * consumed - 1).
    let bits = 8 * u32::try_from(consumed).unwrap_or(1) - 1;
    let sign = 1_u32 << (bits - 1);
    let value = if raw & sign != 0 {
        i64::from(raw) - (1_i64 << bits)
    } else {
        i64::from(raw)
    };
    let value = i32::try_from(value)
        .map_err(|_| ClrError::metadata("compressed integer does not fit i32"))?;
    Ok((value, consumed))
}

/// A bounds-checked little-endian reader over a byte range.
struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn take(&mut self, len: usize) -> ClrResult<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| ClrError::metadata("cursor range overflow"))?;
        let slice = self
            .data
            .get(self.pos..end)
            .ok_or_else(|| ClrError::metadata("metadata read runs past the end"))?;
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> ClrResult<u8> {
        let bytes = self.take(1)?;
        bytes
            .first()
            .copied()
            .ok_or_else(|| ClrError::metadata("u8 read returned no byte"))
    }

    fn u16(&mut self) -> ClrResult<u16> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> ClrResult<u32> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self) -> ClrResult<u64> {
        let bytes = self.take(8)?;
        let mut raw = [0_u8; 8];
        raw.copy_from_slice(bytes);
        Ok(u64::from_le_bytes(raw))
    }

    fn c_string(&mut self) -> ClrResult<&'a str> {
        let tail = self
            .data
            .get(self.pos..)
            .ok_or_else(|| ClrError::metadata("stream name is outside the image"))?;
        let end = tail
            .iter()
            .position(|byte| *byte == 0)
            .ok_or_else(|| ClrError::metadata("stream name is not NUL-terminated"))?;
        let name = tail
            .get(..end)
            .ok_or_else(|| ClrError::metadata("stream name is truncated"))?;
        self.pos += end + 1;
        std::str::from_utf8(name).map_err(|_| ClrError::metadata("stream name is not UTF-8"))
    }

    fn align(&mut self, boundary: usize) {
        if boundary == 0 {
            return;
        }
        let remainder = self.pos % boundary;
        if remainder != 0 {
            self.pos += boundary - remainder;
        }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::schema::{CI_CUSTOM_ATTRIBUTE_TYPE, Col};
    use crate::testing::{
        ImageBuilder, Ref, metadata_of, sig_field_i4, sig_i4_i4_i4_static, sig_i4_static,
        sig_void_string_static, tiny_body,
    };

    /// An assembly with a module, an assembly ref, three `TypeRef`s, a `TypeDef`
    /// with one field and two methods (one IL, one P/Invoke), a `ModuleRef`, an
    /// `ImplMap`, and a `MemberRef`.
    fn sample_image() -> Vec<u8> {
        let mut builder = ImageBuilder::new();
        let body = builder.add_body(tiny_body(&[0x17, 0x2A])); // ldc.i4.1; ret
        let md = &mut builder.metadata;
        md.module("test.exe");
        md.assembly("test");
        let mscorlib = md.assembly_ref("mscorlib");
        let object = md.type_ref(Ref::AssemblyRef(mscorlib), "System", "Object");
        let console = md.type_ref(Ref::AssemblyRef(mscorlib), "System", "Console");
        md.type_ref(Ref::AssemblyRef(mscorlib), "System", "Exception");
        md.type_def(0, "", "<Module>", Ref::Null, 1, 1);
        md.type_def(0x0001_0001, "Test", "Program", Ref::TypeRef(object), 1, 1);
        md.field(0x0001, "counter", &sig_field_i4());
        md.method_def(Some(body), 0, 0x0016, "Add", &sig_i4_i4_i4_static(), 1);
        md.method_def(None, 0x2000, 0x0016, "GetTickCount", &sig_i4_static(), 1);
        let dll = md.module_ref("kernel32.dll");
        md.impl_map(0x0200, Ref::MethodDef(2), "GetTickCount", dll);
        md.member_ref(
            Ref::TypeRef(console),
            "WriteLine",
            &sig_void_string_static(),
        );
        builder.build()
    }

    #[test]
    fn parses_the_root_and_streams() {
        let image = sample_image();
        let metadata = metadata_of(&image);

        assert_eq!(metadata.version(), "v4.0.30319");
        assert_eq!(metadata.streams().len(), 4);
        assert!(metadata.has_tables());
        let names: Vec<&str> = metadata
            .streams()
            .iter()
            .map(|stream| stream.name.as_str())
            .collect();
        assert_eq!(names, ["#~", "#Strings", "#US", "#Blob"]);
    }

    #[test]
    fn reads_tables_in_order() {
        let image = sample_image();
        let metadata = metadata_of(&image);

        assert_eq!(metadata.row_count(table::MODULE), 1);
        assert_eq!(metadata.row_count(table::ASSEMBLY), 1);
        assert_eq!(metadata.row_count(table::ASSEMBLY_REF), 1);
        assert_eq!(metadata.row_count(table::TYPE_REF), 3);
        assert_eq!(metadata.row_count(table::TYPE_DEF), 2);
        assert_eq!(metadata.row_count(table::FIELD), 1);
        assert_eq!(metadata.row_count(table::METHOD_DEF), 2);
        assert_eq!(metadata.row_count(table::MEMBER_REF), 1);
        assert_eq!(metadata.row_count(table::MODULE_REF), 1);
        assert_eq!(metadata.row_count(table::IMPL_MAP), 1);
        assert_eq!(metadata.row_count(0x2B), 0, "absent table has no rows");
    }

    #[test]
    fn decodes_typed_rows() {
        let image = sample_image();
        let metadata = metadata_of(&image);

        assert_eq!(
            metadata.module().expect("module").expect("row").name,
            "test.exe"
        );
        assert_eq!(
            metadata.assembly().expect("assembly").expect("row").name,
            "test"
        );
        assert_eq!(
            metadata.assembly_ref(1).expect("assembly ref").name,
            "mscorlib"
        );

        let program = metadata.type_def(2).expect("type def");
        assert_eq!(program.full_name(), "Test.Program");
        assert_eq!(program.extends.table, table::TYPE_REF);
        assert_eq!(program.extends.row, 1);

        let object = metadata.type_ref(1).expect("type ref");
        assert_eq!(object.full_name(), "System.Object");
        assert_eq!(object.resolution_scope.table, table::ASSEMBLY_REF);
        assert_eq!(
            metadata.type_ref(2).expect("type ref").full_name(),
            "System.Console"
        );

        let field = metadata.field(1).expect("field");
        assert_eq!(field.name, "counter");
        assert_eq!(field.signature, &[0x06, 0x08]);

        let add = metadata.method_def(1).expect("method");
        assert_eq!(add.name, "Add");
        assert!(add.rva != 0, "IL method has a body RVA");
        assert!(add.is_static());
        assert!(!add.is_pinvoke());

        let pinvoke = metadata.method_def(2).expect("method");
        assert_eq!(pinvoke.rva, 0);
        assert!(pinvoke.is_pinvoke());
    }

    #[test]
    fn resolves_cross_table_references() {
        let image = sample_image();
        let metadata = metadata_of(&image);

        assert_eq!(
            metadata.find_type_def("Test.Program").expect("lookup"),
            Some(2)
        );
        assert_eq!(
            metadata.find_type_def("Nope.Missing").expect("lookup"),
            None
        );
        assert_eq!(metadata.find_method(2, "Add").expect("lookup"), Some(1));
        assert_eq!(metadata.find_method(2, "Nope").expect("lookup"), None);

        // `<Module>` owns nothing; `Program` owns every field and method.
        assert_eq!(metadata.method_range(1).expect("range"), (1, 1));
        assert_eq!(metadata.method_range(2).expect("range"), (1, 3));
        assert_eq!(metadata.field_range(2).expect("range"), (1, 2));
        assert_eq!(metadata.field_owner(1).expect("owner"), Some((2, 0)));
        assert_eq!(
            metadata.extends_name(2).expect("extends"),
            Some("System.Object".to_owned())
        );
    }

    #[test]
    fn resolves_pinvoke_mappings() {
        let image = sample_image();
        let metadata = metadata_of(&image);

        let mapping = metadata
            .impl_map_for_method(2)
            .expect("lookup")
            .expect("GetTickCount is mapped");
        assert_eq!(mapping.import_name, "GetTickCount");
        assert!(mapping.is_stdcall());
        assert!(!mapping.import_by_ordinal());
        assert_eq!(
            metadata.module_ref_name(mapping.import_scope).expect("dll"),
            "kernel32.dll"
        );
        assert!(
            metadata.impl_map_for_method(1).expect("lookup").is_none(),
            "a plain IL method has no ImplMap"
        );
    }

    #[test]
    fn decodes_coded_indices_and_type_names() {
        let image = sample_image();
        let metadata = metadata_of(&image);

        // TypeRef row 1 is `System.Object`; the signature encoding is (row << 2) | 1.
        let raw = (1_u32 << 2) | 1;
        assert_eq!(
            metadata.type_def_or_ref_name(raw).expect("name"),
            "System.Object"
        );
        let token = CodedToken::type_def_or_ref(raw).expect("token");
        assert!(token.matches(table::TYPE_REF, 1));
        assert_eq!(
            CodedToken::type_def_or_ref(0).expect("null token"),
            CodedToken::NULL
        );

        // Tag 3 does not exist in a 2-bit `TypeDefOrRef` index.
        assert!(CodedToken::from_raw(3, CI_TYPE_DEF_OR_REF, 2).is_err());
        // `CustomAttributeType` reserves tags 0 and 1.
        assert!(CodedToken::from_raw(0b1000, CI_CUSTOM_ATTRIBUTE_TYPE, 3).is_err());
        assert!(CodedToken::from_raw(0b1010, CI_CUSTOM_ATTRIBUTE_TYPE, 3).is_ok());
    }

    #[test]
    fn reads_user_strings() {
        let mut builder = ImageBuilder::new();
        let token = builder.metadata.user_string("hello");
        let metadata = builder.metadata;
        let bytes = metadata.to_bytes(&[], &[]);
        let parsed = Metadata::parse(&bytes).expect("metadata parses");

        let offset = token & 0x00FF_FFFF;
        let units = parsed.user_string(offset).expect("user string");
        assert_eq!(String::from_utf16_lossy(&units), "hello");
        assert!(parsed.user_string(0xFFFF).is_err());
    }

    #[test]
    fn decodes_compressed_integers() {
        assert_eq!(compressed_uint(&[0x03], 0).expect("1 byte"), (3, 1));
        assert_eq!(compressed_uint(&[0x7F], 0).expect("1 byte max"), (0x7F, 1));
        assert_eq!(
            compressed_uint(&[0xAE, 0x01], 0).expect("2 bytes"),
            (0x2E01, 2)
        );
        assert_eq!(
            compressed_uint(&[0xC0, 0x00, 0x40, 0x00], 0).expect("4 bytes"),
            (0x4000, 4)
        );
        assert!(compressed_uint(&[], 0).is_err());
        assert!(
            compressed_uint(&[0x80], 0).is_err(),
            "truncated 2-byte form"
        );
        assert!(compressed_uint(&[0xE0], 0).is_err(), "invalid lead byte");

        // Signed values rotate the sign bit down from the top of the encoding.
        // One signed byte carries -64..=63; the sign lives in bit 6.
        assert_eq!(compressed_int(&[0x3F], 0).expect("positive"), (63, 1));
        assert_eq!(compressed_int(&[0x40], 0).expect("negative"), (-64, 1));
        assert_eq!(compressed_int(&[0x03], 0).expect("positive"), (3, 1));
        assert_eq!(compressed_int(&[0x7E], 0).expect("negative"), (-2, 1));
    }

    #[test]
    fn column_widths_follow_row_counts() {
        let mut rows = [0_u32; crate::metadata::TABLE_COUNT];
        rows[usize::from(table::TYPE_REF)] = 0xFFFF;
        // A 2-byte table index while the target has 65535 rows...
        assert_eq!(column_width(Col::Table(table::TYPE_REF), &rows, 0), 2);
        // ...and 4 bytes once it reaches 65536.
        rows[usize::from(table::TYPE_REF)] = 0x1_0000;
        assert_eq!(column_width(Col::Table(table::TYPE_REF), &rows, 0), 4);

        // A 2-bit coded index has 14 usable bits, so 16383 rows is the last that
        // still fits two bytes (max index 16383 << 2 | tag < 2^16).
        rows[usize::from(table::TYPE_REF)] = 0x3FFF;
        assert_eq!(column_width(Col::Coded(CI_TYPE_DEF_OR_REF, 2), &rows, 0), 2);
        rows[usize::from(table::TYPE_REF)] = 0x4000;
        assert_eq!(column_width(Col::Coded(CI_TYPE_DEF_OR_REF, 2), &rows, 0), 4);

        // `#Strings`/`#Blob` follow the HeapSizes bits.
        assert_eq!(column_width(Col::Str, &rows, 0), 2);
        assert_eq!(column_width(Col::Str, &rows, 0x01), 4);
        assert_eq!(column_width(Col::Blob, &rows, 0x04), 4);
        assert_eq!(column_width(Col::Guid, &rows, 0x02), 4);
    }

    #[test]
    fn rejects_malformed_roots() {
        assert!(Metadata::parse(&[]).is_err(), "empty metadata");
        assert!(Metadata::parse(&[0_u8; 4]).is_err(), "truncated root");
        assert!(Metadata::parse(&[0xAA; 64]).is_err(), "wrong signature");
    }

    #[test]
    fn rejects_out_of_range_reads() {
        let image = sample_image();
        let metadata = metadata_of(&image);

        assert!(metadata.type_def(99).is_err(), "row past the table");
        assert!(metadata.type_def(0).is_err(), "rows are one-based");
        assert!(
            metadata.string(0xFFFF).is_err(),
            "#Strings index past the heap"
        );
        assert!(metadata.blob(0xFFFF).is_err(), "#Blob index past the heap");
        assert!(!metadata.method_def(1).expect("method").signature.is_empty());
    }
}
