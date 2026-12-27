//! Synthetic images for the unit tests.
//!
//! Building a real .NET assembly needs a C# toolchain; the tests need a *valid*
//! one, not a realistic one. This module writes the exact bytes the reader is
//! specified to accept: an `IMAGE_COR20_HEADER`, a `BSJB` metadata root with the
//! four streams the runtime reads, and CIL method bodies at RVAs the metadata
//! points at.
//!
//! Only test builds compile this (`#[cfg(test)]` in `lib.rs`), so it uses plain
//! `Vec`/unchecked indexing where that makes the builder shorter to read.

use crate::metadata::{Metadata, table};
use crate::opcodes::Opcode;
use crate::schema::small_column_widths;

/// `IMAGE_COR20_HEADER` size, and the offset of the CLR header in `.text`.
const COR20_SIZE: usize = 72;
/// Offset of the COR20 header inside `.text` (RVA 0x1000).
const COR20_OFFSET: usize = 0;
/// Offset of the metadata root inside `.text`.
const METADATA_OFFSET: usize = COR20_OFFSET + COR20_SIZE;
/// `.text` RVA.
const TEXT_RVA: u32 = 0x1000;
/// File offset of `.text`'s raw data.
const TEXT_FILE_OFFSET: usize = 0x200;

/// A coded-index reference in the builder's terms.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone, Copy)]
pub(crate) enum Ref {
    /// A `TypeDef` row (`TypeDefOrRef` tag 0).
    TypeDef(u32),
    /// A `TypeRef` row (`TypeDefOrRef` tag 1, `MemberRefParent` tag 1).
    TypeRef(u32),
    /// A `MethodDef` row (`MemberForwarded` tag 1, `MemberRefParent` tag 3).
    MethodDef(u32),
    /// A `MemberRef` row (`MethodDefOrRef` tag 1, `MemberRefParent` tag 4 via
    /// `Ref::TypeSpec`).
    MemberRef(u32),
    /// A `TypeSpec` row (`MemberRefParent` tag 4).
    TypeSpec(u32),
    /// An `AssemblyRef` row (`ResolutionScope` tag 2).
    AssemblyRef(u32),
    /// The null coded index.
    Null,
}

impl Ref {
    /// Encode for a `TypeDefOrRef` column (2 tag bits).
    fn type_def_or_ref(self) -> u32 {
        match self {
            Self::TypeDef(row) => row << 2,
            Self::TypeRef(row) => (row << 2) | 1,
            Self::TypeSpec(row) => (row << 2) | 2,
            Self::MethodDef(_) | Self::MemberRef(_) | Self::AssemblyRef(_) | Self::Null => 0,
        }
    }

    /// Encode for a `MemberRefParent` column (3 tag bits).
    fn member_ref_parent(self) -> u32 {
        match self {
            Self::TypeDef(row) => row << 3,
            Self::TypeRef(row) => (row << 3) | 1,
            Self::MethodDef(row) => (row << 3) | 3,
            Self::TypeSpec(row) => (row << 3) | 4,
            Self::MemberRef(_) | Self::AssemblyRef(_) | Self::Null => 0,
        }
    }

    /// Encode for a `ResolutionScope` column (2 tag bits).
    fn resolution_scope(self) -> u32 {
        match self {
            Self::AssemblyRef(row) => (row << 2) | 2,
            Self::TypeRef(row) => (row << 2) | 3,
            Self::TypeDef(_)
            | Self::MethodDef(_)
            | Self::MemberRef(_)
            | Self::TypeSpec(_)
            | Self::Null => 0,
        }
    }

    /// Encode for a `MemberForwarded` column (1 tag bit).
    fn member_forwarded(self) -> u32 {
        match self {
            Self::TypeDef(_) | Self::Null => 0,
            Self::MethodDef(row) => (row << 1) | 1,
            Self::TypeRef(_)
            | Self::MemberRef(_)
            | Self::TypeSpec(_)
            | Self::AssemblyRef(_) => 0,
        }
    }

    /// Encode for a `MethodDefOrRef` column (1 tag bit).
    fn method_def_or_ref(self) -> u32 {
        match self {
            Self::MethodDef(row) => row << 1,
            Self::MemberRef(row) => (row << 1) | 1,
            _ => 0,
        }
    }

    /// Encode for a `TypeOrMethodDef` column (1 tag bit).
    fn type_or_method_def(self) -> u32 {
        match self {
            Self::TypeDef(row) => row << 1,
            Self::MethodDef(row) => (row << 1) | 1,
            _ => 0,
        }
    }
}

/// A metadata root under construction.
pub(crate) struct MetadataBuilder {
    strings: Vec<u8>,
    user_strings: Vec<u8>,
    blobs: Vec<u8>,
    rows: Vec<Vec<Vec<u32>>>,
    /// For each `MethodDef` row, which method body its RVA refers to.
    body_of_method: Vec<Option<usize>>,
    /// For each `FieldRVA` row, which data blob its RVA refers to.
    data_of_field_rva: Vec<Option<usize>>,
}

impl MetadataBuilder {
    pub(crate) fn new() -> Self {
        Self {
            strings: vec![0],
            user_strings: vec![0],
            blobs: vec![0],
            rows: vec![Vec::new(); 64],
            body_of_method: Vec::new(),
            data_of_field_rva: Vec::new(),
        }
    }

    fn string(&mut self, value: &str) -> u32 {
        let index = u32::try_from(self.strings.len()).expect("string heap fits u32");
        self.strings.extend_from_slice(value.as_bytes());
        self.strings.push(0);
        index
    }

    fn blob(&mut self, value: &[u8]) -> u32 {
        let index = u32::try_from(self.blobs.len()).expect("blob heap fits u32");
        assert!(value.len() < 0x80, "test blobs stay in one length byte");
        self.blobs
            .push(u8::try_from(value.len()).expect("blob length fits u8"));
        self.blobs.extend_from_slice(value);
        index
    }

    /// Intern a `#US` user string; returns the token the `ldstr` instruction uses.
    pub(crate) fn user_string(&mut self, value: &str) -> u32 {
        let offset = u32::try_from(self.user_strings.len()).expect("#US heap fits u32");
        let units: Vec<u16> = value.encode_utf16().collect();
        let byte_len = units.len() * 2 + 1;
        assert!(byte_len < 0x80, "test user strings stay in one length byte");
        self.user_strings
            .push(u8::try_from(byte_len).expect("length fits u8"));
        for unit in units {
            self.user_strings.extend_from_slice(&unit.to_le_bytes());
        }
        self.user_strings.push(0);
        0x7000_0000 | offset
    }

    fn push_row(&mut self, table_id: u8, values: &[u32]) -> u32 {
        let table = &mut self.rows[usize::from(table_id)];
        table.push(values.to_vec());
        u32::try_from(table.len()).expect("row count fits u32")
    }

    pub(crate) fn module(&mut self, name: &str) -> u32 {
        let name = self.string(name);
        self.push_row(table::MODULE, &[0, name, 0, 0, 0])
    }

    pub(crate) fn assembly(&mut self, name: &str) -> u32 {
        let name = self.string(name);
        let culture = self.string("");
        self.push_row(table::ASSEMBLY, &[0x8004, 1, 0, 0, 0, 0, 0, name, culture])
    }

    pub(crate) fn assembly_ref(&mut self, name: &str) -> u32 {
        let name = self.string(name);
        let culture = self.string("");
        self.push_row(table::ASSEMBLY_REF, &[4, 0, 0, 0, 0, 0, name, culture, 0])
    }

    pub(crate) fn module_ref(&mut self, name: &str) -> u32 {
        let name = self.string(name);
        self.push_row(table::MODULE_REF, &[name])
    }

    pub(crate) fn type_ref(&mut self, scope: Ref, namespace: &str, name: &str) -> u32 {
        let namespace = self.string(namespace);
        let name = self.string(name);
        let scope = scope.resolution_scope();
        self.push_row(table::TYPE_REF, &[scope, name, namespace])
    }

    pub(crate) fn type_def(
        &mut self,
        flags: u32,
        namespace: &str,
        name: &str,
        extends: Ref,
        field_list: u32,
        method_list: u32,
    ) -> u32 {
        let namespace = self.string(namespace);
        let name = self.string(name);
        self.push_row(
            table::TYPE_DEF,
            &[
                flags,
                name,
                namespace,
                extends.type_def_or_ref(),
                field_list,
                method_list,
            ],
        )
    }

    pub(crate) fn field(&mut self, flags: u32, name: &str, signature: &[u8]) -> u32 {
        let name = self.string(name);
        let signature = self.blob(signature);
        self.push_row(table::FIELD, &[flags, name, signature])
    }

    /// Add a `MethodDef`; `body` is the index returned by [`ImageBuilder::add_body`].
    pub(crate) fn method_def(
        &mut self,
        body: Option<usize>,
        impl_flags: u32,
        flags: u32,
        name: &str,
        signature: &[u8],
        param_list: u32,
    ) -> u32 {
        let name = self.string(name);
        let signature = self.blob(signature);
        let row = self.push_row(
            table::METHOD_DEF,
            &[0, impl_flags, flags, name, signature, param_list],
        );
        self.body_of_method.push(body);
        row
    }

    pub(crate) fn member_ref(&mut self, class: Ref, name: &str, signature: &[u8]) -> u32 {
        let class = class.member_ref_parent();
        let name = self.string(name);
        let signature = self.blob(signature);
        self.push_row(table::MEMBER_REF, &[class, name, signature])
    }

    pub(crate) fn stand_alone_sig(&mut self, signature: &[u8]) -> u32 {
        let signature = self.blob(signature);
        self.push_row(table::STAND_ALONE_SIG, &[signature])
    }

    pub(crate) fn impl_map(
        &mut self,
        flags: u32,
        forwarded: Ref,
        import_name: &str,
        import_scope: u32,
    ) -> u32 {
        let forwarded = forwarded.member_forwarded();
        let import_name = self.string(import_name);
        self.push_row(
            table::IMPL_MAP,
            &[flags, forwarded, import_name, import_scope],
        )
    }

    /// Add an `InterfaceImpl` row: `class` implements `interface`.
    ///
    /// `class` is a plain `TypeDef` index (not a coded one), which is what the
    /// `Class` column is.
    pub(crate) fn interface_impl(&mut self, class: u32, interface: Ref) -> u32 {
        self.push_row(table::INTERFACE_IMPL, &[class, interface.type_def_or_ref()])
    }

    /// Add a `MethodImpl` row: `body` overrides `declaration` on `class`.
    pub(crate) fn method_impl(&mut self, class: u32, body: Ref, declaration: Ref) -> u32 {
        self.push_row(
            table::METHOD_IMPL,
            &[
                class,
                body.method_def_or_ref(),
                declaration.method_def_or_ref(),
            ],
        )
    }

    /// Add a `GenericParam` row for a type or method.
    pub(crate) fn generic_param(
        &mut self,
        owner: Ref,
        number: u32,
        flags: u32,
        name: &str,
    ) -> u32 {
        let name = self.string(name);
        self.push_row(
            table::GENERIC_PARAM,
            &[number, flags, owner.type_or_method_def(), name],
        )
    }

    /// Add a `MethodSpec` row, instantiating `method` with `instantiation`
    /// (an `INSTANTIATION` blob: `0x15 count Type*`).
    pub(crate) fn method_spec(&mut self, method: Ref, instantiation: &[u8]) -> u32 {
        let instantiation = self.blob(instantiation);
        self.push_row(
            table::METHOD_SPEC,
            &[method.method_def_or_ref(), instantiation],
        )
    }

    /// Add a `TypeSpec` row; `signature` is one encoded type.
    pub(crate) fn type_spec(&mut self, signature: &[u8]) -> u32 {
        let signature = self.blob(signature);
        self.push_row(table::TYPE_SPEC, &[signature])
    }

    /// Add a `FieldRVA` row pointing `field` at data blob `data`
    /// (the index returned by [`ImageBuilder::add_data`]).
    pub(crate) fn field_rva(&mut self, field: u32, data: usize) -> u32 {
        let row = self.push_row(table::FIELD_RVA, &[0, field]);
        self.data_of_field_rva.push(Some(data));
        row
    }

    /// Serialize the metadata root, with each `MethodDef` body RVA taken from
    /// `rvas` and each `FieldRVA` from `data_rvas` (`0` while the layout is
    /// still being measured).
    pub(crate) fn to_bytes(&self, rvas: &[u32], data_rvas: &[u32]) -> Vec<u8> {
        let tables = self.tables_stream(rvas, data_rvas);
        let streams: [(&str, &[u8]); 4] = [
            ("#~", &tables),
            ("#Strings", &self.strings),
            ("#US", &self.user_strings),
            ("#Blob", &self.blobs),
        ];

        let version = b"v4.0.30319\0";
        let version_len = version.len().next_multiple_of(4);
        // 16 bytes of root header, the padded version string, then flags+count.
        let header_end = 16 + version_len + 4;
        let mut headers_len = 0;
        for (name, _) in streams {
            headers_len += 8 + (name.len() + 1).next_multiple_of(4);
        }

        let mut offsets = Vec::new();
        let mut cursor = header_end + headers_len;
        for (_, data) in streams {
            offsets.push(cursor);
            cursor += data.len().next_multiple_of(4);
        }

        let mut out = Vec::with_capacity(cursor);
        out.extend_from_slice(&0x424A_5342_u32.to_le_bytes()); // "BSJB"
        out.extend_from_slice(&1_u16.to_le_bytes()); // MajorVersion
        out.extend_from_slice(&1_u16.to_le_bytes()); // MinorVersion
        out.extend_from_slice(&0_u32.to_le_bytes()); // Reserved
        out.extend_from_slice(&(u32::try_from(version_len).unwrap()).to_le_bytes());
        out.extend_from_slice(version);
        while out.len() < 16 + version_len {
            out.push(0);
        }
        out.extend_from_slice(&0_u16.to_le_bytes()); // Flags
        out.extend_from_slice(&u16::try_from(streams.len()).unwrap().to_le_bytes());

        for ((name, data), offset) in streams.iter().zip(offsets.iter()) {
            out.extend_from_slice(&u32::try_from(*offset).unwrap().to_le_bytes());
            out.extend_from_slice(&u32::try_from(data.len()).unwrap().to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.push(0);
            while out.len() % 4 != 0 {
                out.push(0);
            }
        }

        for ((_, data), offset) in streams.iter().zip(offsets.iter()) {
            debug_assert_eq!(out.len(), *offset);
            out.extend_from_slice(data);
            while out.len() % 4 != 0 {
                out.push(0);
            }
        }
        out
    }

    /// Serialize the `#~` tables stream.
    fn tables_stream(&self, rvas: &[u32], data_rvas: &[u32]) -> Vec<u8> {
        let mut valid = 0_u64;
        let mut sorted = 0_u64;
        for (table_id, rows) in self.rows.iter().enumerate() {
            if rows.is_empty() {
                continue;
            }
            valid |= 1_u64 << table_id;
            if table_id == 0x0B {
                // Constant is the one table the spec requires to be sorted.
                sorted |= 1_u64 << table_id;
            }
        }

        let mut out = Vec::new();
        out.extend_from_slice(&0_u32.to_le_bytes()); // Reserved
        out.push(2); // MajorVersion
        out.push(0); // MinorVersion
        out.push(0); // HeapSizes: every index is two bytes
        out.push(1); // Reserved
        out.extend_from_slice(&valid.to_le_bytes());
        out.extend_from_slice(&sorted.to_le_bytes());
        for (table_id, rows) in self.rows.iter().enumerate() {
            if valid & (1_u64 << table_id) != 0 {
                out.extend_from_slice(&u32::try_from(rows.len()).unwrap().to_le_bytes());
            }
        }

        for (table_id, rows) in self.rows.iter().enumerate() {
            if rows.is_empty() {
                continue;
            }
            let table_id_u8 = u8::try_from(table_id).unwrap();
            let widths = small_column_widths(table_id_u8).expect("known table schema");
            for (row_index, row) in rows.iter().enumerate() {
                assert_eq!(
                    row.len(),
                    widths.len(),
                    "column count for table {table_id:#04x}"
                );
                for (column, value) in row.iter().enumerate() {
                    let value = if table_id_u8 == table::METHOD_DEF && column == 0 {
                        match self.body_of_method.get(row_index).copied().flatten() {
                            Some(body) => rvas.get(body).copied().unwrap_or(0),
                            None => *value,
                        }
                    } else if table_id_u8 == table::FIELD_RVA && column == 0 {
                        match self.data_of_field_rva.get(row_index).copied().flatten() {
                            Some(data) => data_rvas.get(data).copied().unwrap_or(0),
                            None => *value,
                        }
                    } else {
                        *value
                    };
                    let width = widths[column];
                    out.extend_from_slice(&value.to_le_bytes()[..width]);
                }
            }
        }
        out
    }
}

/// A whole assembly image under construction.
pub(crate) struct ImageBuilder {
    pub(crate) metadata: MetadataBuilder,
    bodies: Vec<Vec<u8>>,
    data: Vec<Vec<u8>>,
}

impl ImageBuilder {
    pub(crate) fn new() -> Self {
        Self {
            metadata: MetadataBuilder::new(),
            bodies: Vec::new(),
            data: Vec::new(),
        }
    }

    /// Queue a method body; returns its index for [`MetadataBuilder::method_def`].
    pub(crate) fn add_body(&mut self, body: Vec<u8>) -> usize {
        self.bodies.push(body);
        self.bodies.len() - 1
    }

    /// Queue a data blob (`FieldRVA` seed bytes); returns its index for
    /// [`MetadataBuilder::field_rva`].
    pub(crate) fn add_data(&mut self, data: Vec<u8>) -> usize {
        self.data.push(data);
        self.data.len() - 1
    }

    /// Assemble the PE image.
    ///
    /// Two passes: the first measures the metadata (whose size depends on the
    /// heap contents, not on the RVA values), the second writes the real RVAs.
    pub(crate) fn build(&self) -> Vec<u8> {
        let measuring = self.metadata.to_bytes(&[], &[]);
        let data_base = METADATA_OFFSET + measuring.len().next_multiple_of(4);
        let mut data_rvas = Vec::with_capacity(self.data.len());
        let mut cursor = data_base;
        for blob in &self.data {
            data_rvas.push(TEXT_RVA + u32::try_from(cursor).unwrap());
            cursor += blob.len().next_multiple_of(4);
        }
        let mut rvas = Vec::with_capacity(self.bodies.len());
        for body in &self.bodies {
            rvas.push(TEXT_RVA + u32::try_from(cursor).unwrap());
            cursor += body.len().next_multiple_of(4);
        }
        let metadata = self.metadata.to_bytes(&rvas, &data_rvas);
        assert_eq!(
            metadata.len(),
            measuring.len(),
            "RVA values must not change metadata size"
        );

        let mut text = vec![0_u8; text_len(&metadata, &self.data, &self.bodies)];
        write_cor20(&mut text, u32::try_from(metadata.len()).unwrap());
        text[METADATA_OFFSET..METADATA_OFFSET + metadata.len()].copy_from_slice(&metadata);
        let mut offset = metadata.len().next_multiple_of(4) + METADATA_OFFSET;
        for blob in &self.data {
            text[offset..offset + blob.len()].copy_from_slice(blob);
            offset += blob.len().next_multiple_of(4);
        }
        for body in &self.bodies {
            text[offset..offset + body.len()].copy_from_slice(body);
            offset += body.len().next_multiple_of(4);
        }
        wrap_pe(&text)
    }
}

/// The size of the `.text` contents: COR header, metadata, then method bodies.
fn text_len(metadata: &[u8], data: &[Vec<u8>], bodies: &[Vec<u8>]) -> usize {
    METADATA_OFFSET
        + metadata.len().next_multiple_of(4)
        + data
            .iter()
            .map(|blob| blob.len().next_multiple_of(4))
            .sum::<usize>()
        + bodies
            .iter()
            .map(|body| body.len().next_multiple_of(4))
            .sum::<usize>()
}

/// Write an `IMAGE_COR20_HEADER` (ECMA-335 II.25.3.3) into `text`.
fn write_cor20(text: &mut [u8], metadata_size: u32) {
    let base = COR20_OFFSET;
    let metadata_rva = TEXT_RVA + u32::try_from(METADATA_OFFSET).unwrap();
    text[base..base + 4].copy_from_slice(&u32::try_from(COR20_SIZE).unwrap().to_le_bytes());
    text[base + 4..base + 6].copy_from_slice(&2_u16.to_le_bytes()); // MajorRuntimeVersion
    text[base + 6..base + 8].copy_from_slice(&5_u16.to_le_bytes()); // MinorRuntimeVersion
    text[base + 8..base + 12].copy_from_slice(&metadata_rva.to_le_bytes());
    text[base + 12..base + 16].copy_from_slice(&metadata_size.to_le_bytes());
    text[base + 16..base + 20].copy_from_slice(&1_u32.to_le_bytes()); // COMIMAGE_FLAGS_ILONLY
    text[base + 20..base + 24].copy_from_slice(&0x0600_0001_u32.to_le_bytes()); // EntryPointToken
}

fn put_u16(buf: &mut [u8], offset: usize, value: u16) {
    buf[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

/// Wrap `.text` contents in a minimal PE32+ image with Data Directory #14 set.
fn wrap_pe(text: &[u8]) -> Vec<u8> {
    let raw_size = text.len().next_multiple_of(0x200);
    let mut image = vec![0_u8; TEXT_FILE_OFFSET + raw_size];
    image[..2].copy_from_slice(b"MZ");
    put_u32(&mut image, 0x3C, 0x80); // e_lfanew (goblin rejects <= 0x40)

    image[0x80..0x84].copy_from_slice(b"PE\0\0");
    put_u16(&mut image, 0x84, 0x8664); // Machine: AMD64
    put_u16(&mut image, 0x86, 1); // NumberOfSections
    put_u16(&mut image, 0x94, 0xF0); // SizeOfOptionalHeader (PE32+)

    let opt = 0x98;
    put_u16(&mut image, opt, 0x20B); // Magic: PE32+
    put_u32(&mut image, opt + 16, TEXT_RVA); // AddressOfEntryPoint
    image[opt + 24..opt + 32].copy_from_slice(&0x0000_0001_4000_0000_u64.to_le_bytes());
    put_u32(&mut image, opt + 32, 0x1000); // SectionAlignment
    put_u32(&mut image, opt + 36, 0x200); // FileAlignment
    put_u32(&mut image, opt + 56, 0x4000); // SizeOfImage
    put_u32(&mut image, opt + 60, 0x200); // SizeOfHeaders
    put_u32(&mut image, opt + 108, 16); // NumberOfRvaAndSizes
    // Data Directory #14 (CLR runtime header) lives at optional-header offset 112 + 14*8.
    put_u32(&mut image, opt + 112 + 14 * 8, TEXT_RVA);
    put_u32(
        &mut image,
        opt + 112 + 14 * 8 + 4,
        u32::try_from(COR20_SIZE).unwrap(),
    );

    let section = opt + 0xF0;
    image[section..section + 5].copy_from_slice(b".text");
    put_u32(&mut image, section + 8, 0x3000); // VirtualSize
    put_u32(&mut image, section + 12, TEXT_RVA); // VirtualAddress
    put_u32(&mut image, section + 16, u32::try_from(raw_size).unwrap()); // SizeOfRawData
    put_u32(&mut image, section + 20, 0x200); // PointerToRawData
    image[TEXT_FILE_OFFSET..TEXT_FILE_OFFSET + text.len()].copy_from_slice(text);
    image
}

/// The file offset of an RVA in a synthetic image.
pub(crate) fn file_offset(image: &[u8], rva: u32) -> usize {
    let plan = wie_pe::pe_map_plan_from_bytes(image).expect("synthetic image maps");
    for section in &plan.sections {
        let delta = rva.wrapping_sub(section.va);
        if delta < section.virtual_size.max(section.size_of_raw_data) {
            return usize::try_from(section.pointer_to_raw_data + delta).expect("offset fits");
        }
    }
    panic!("RVA {rva:#x} is in no section");
}

/// Parse the metadata root out of a synthetic image, the way the VM does.
pub(crate) fn metadata_of(image: &[u8]) -> Metadata<'_> {
    let pe = wie_pe::PeImage::parse(image).expect("synthetic image parses");
    let header = pe.clr_header().expect("synthetic image has a CLR header");
    let (rva, size) = header.metadata_range().expect("metadata directory is set");
    let offset = file_offset(image, rva);
    let end = offset + usize::try_from(size).expect("size fits");
    Metadata::parse(&image[offset..end]).expect("metadata parses")
}

/// A tiny method body: one-byte header, no locals, max stack 8.
pub(crate) fn tiny_body(code: &[u8]) -> Vec<u8> {
    assert!(code.len() < 64, "tiny bodies hold at most 63 bytes");
    let mut body = vec![u8::try_from((code.len() << 2) | 0x02).unwrap()];
    body.extend_from_slice(code);
    body
}

/// One exception clause for [`fat_body`], in the ECMA-335 small format.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Clause {
    /// `COR_ILEXCEPTION_CLAUSE_*` flags (`0` = typed catch, `2` = finally).
    pub flags: u16,
    pub try_offset: u32,
    pub try_length: u32,
    pub handler_offset: u32,
    pub handler_length: u32,
    /// The class token for a catch, the filter offset for a filter.
    pub extra: u32,
}

/// A fat method body with optional locals and exception clauses.
pub(crate) fn fat_body(
    code: &[u8],
    max_stack: u16,
    locals_token: u32,
    clauses: &[Clause],
) -> Vec<u8> {
    let flags: u16 = 0x03 | 0x10; // FatFormat | InitLocals
    let flags = if clauses.is_empty() {
        flags
    } else {
        flags | 0x08
    };
    let header_dwords: u16 = 3; // 12 bytes
    let mut body = Vec::new();
    body.extend_from_slice(&((header_dwords << 12) | flags).to_le_bytes());
    body.extend_from_slice(&max_stack.to_le_bytes());
    body.extend_from_slice(&u32::try_from(code.len()).unwrap().to_le_bytes());
    body.extend_from_slice(&locals_token.to_le_bytes());
    body.extend_from_slice(code);

    if !clauses.is_empty() {
        while body.len() % 4 != 0 {
            body.push(0);
        }
        let data_size = 4 + clauses.len() * 12;
        body.push(0x01); // EHTable, small format, no more sections
        body.push(u8::try_from(data_size).unwrap());
        body.push(0);
        body.push(0);
        for clause in clauses {
            body.extend_from_slice(&clause.flags.to_le_bytes());
            body.extend_from_slice(&u16::try_from(clause.try_offset).unwrap().to_le_bytes());
            body.push(u8::try_from(clause.try_length).unwrap());
            body.extend_from_slice(&u16::try_from(clause.handler_offset).unwrap().to_le_bytes());
            body.push(u8::try_from(clause.handler_length).unwrap());
            body.extend_from_slice(&clause.extra.to_le_bytes());
        }
    }
    body
}

/// A CIL assembler for tests.
#[derive(Debug, Default, Clone)]
pub(crate) struct Code {
    pub(crate) bytes: Vec<u8>,
}

impl Code {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn op(&mut self, opcode: Opcode) -> &mut Self {
        match opcode.single_byte() {
            Some(byte) => self.bytes.push(byte),
            None => {
                self.bytes.push(0xFE);
                self.bytes.push(opcode.prefix_byte().unwrap_or(0));
            }
        }
        self
    }

    pub(crate) fn i1(&mut self, value: i8) -> &mut Self {
        self.bytes.push(value as u8);
        self
    }

    pub(crate) fn i4(&mut self, value: i32) -> &mut Self {
        self.bytes.extend_from_slice(&value.to_le_bytes());
        self
    }

    /// Emit a 4-byte metadata token operand.
    pub(crate) fn token(&mut self, token: u32) -> &mut Self {
        self.bytes.extend_from_slice(&token.to_le_bytes());
        self
    }

    /// Emit `ldc.i4` in the shortest form.
    pub(crate) fn ldc_i4(&mut self, value: i32) -> &mut Self {
        match value {
            -1 => {
                self.op(Opcode::LDC_I4_M1);
            }
            0..=8 => {
                self.op(Opcode(Opcode::LDC_I4_0.0 + opcode_offset(value)));
            }
            -128..=127 => {
                self.op(Opcode::LDC_I4_S);
                self.i1(value as i8);
            }
            other => {
                self.op(Opcode::LDC_I4);
                self.i4(other);
            }
        }
        self
    }

    /// Emit a short branch with a displacement relative to the branch's end.
    pub(crate) fn br_s(&mut self, opcode: Opcode, delta: i8) -> &mut Self {
        self.op(opcode).i1(delta)
    }

    pub(crate) fn finish(&self) -> Vec<u8> {
        self.bytes.clone()
    }
}

fn opcode_offset(value: i32) -> u16 {
    u16::try_from(value).unwrap_or(0)
}

/// `static void M()`.
pub(crate) fn sig_void_static() -> Vec<u8> {
    vec![0x00, 0x00, 0x01]
}

/// `static int32 M()`.
pub(crate) fn sig_i4_static() -> Vec<u8> {
    vec![0x00, 0x00, 0x08]
}

/// `static int32 M(int32)`.
pub(crate) fn sig_i4_i4_static() -> Vec<u8> {
    vec![0x00, 0x01, 0x08, 0x08]
}

/// `static int32 M(int32, int32)`.
pub(crate) fn sig_i4_i4_i4_static() -> Vec<u8> {
    vec![0x00, 0x02, 0x08, 0x08, 0x08]
}

/// `static void M(string)`.
pub(crate) fn sig_void_string_static() -> Vec<u8> {
    vec![0x00, 0x01, 0x01, 0x0E]
}

/// A field signature for an `int32` field (`FIELD` + `I4`).
pub(crate) fn sig_field_i4() -> Vec<u8> {
    vec![0x06, 0x08]
}

/// A local-variable signature holding `count` `int32` locals.
pub(crate) fn sig_locals_i4(count: u8) -> Vec<u8> {
    let mut blob = vec![0x07, count];
    blob.extend(std::iter::repeat_n(0x08, usize::from(count)));
    blob
}
