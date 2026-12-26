//! Synthetic managed images for the CLR hosting tests.
//!
//! A real `.NET` assembly needs a C# toolchain; the tests need a *valid* one.
//! This module writes exactly the bytes [`wie_clr`]'s reader is specified to
//! accept — an `IMAGE_COR20_HEADER`, a `BSJB` metadata root with the three
//! streams an entry point reads, and CIL method bodies at RVAs the metadata
//! points at — so a test drives the same path a real assembly does, from
//! `wie-pe`'s PE parse down to the VM's instruction loop.
//!
//! It is a trimmed copy of `wie-clr`'s own `testing` module (which is
//! `#[cfg(test)]` inside that crate and so unreachable here): no fields, no
//! member references, no exception clauses — only the three tables an entry
//! point needs (`Module`, `TypeDef`, `MethodDef`) and the two signatures a
//! `Main` can have.
//!
//! Only test builds compile this (`#[cfg(test)]` in `super`).

/// `.text` RVA of the synthetic images.
const TEXT_RVA: u32 = 0x1000;
/// File offset of `.text`'s raw data.
const TEXT_FILE_OFFSET: usize = 0x200;
/// Size of an `IMAGE_COR20_HEADER`.
const COR20_SIZE: usize = 72;
/// Offset of the CLR header inside `.text`.
const COR20_OFFSET: usize = 0;
/// Offset of the metadata root inside `.text`.
const METADATA_OFFSET: usize = COR20_OFFSET + COR20_SIZE;

/// `MethodDef` table id (ECMA-335 II.22).
const METHOD_DEF: u8 = 0x06;

/// `ModuleRef` table id.
const MODULE_REF: u8 = 0x1A;

/// Column widths of the four tables the builder emits, with `HeapSizes = 0` and
/// every table index two bytes (the "small" encoding).
const MODULE_COLUMNS: &[usize] = &[2, 2, 2, 2, 2];
const TYPE_DEF_COLUMNS: &[usize] = &[4, 2, 2, 2, 2, 2];
const METHOD_DEF_COLUMNS: &[usize] = &[4, 2, 2, 2, 2, 2];
const MODULE_REF_COLUMNS: &[usize] = &[2];

/// One table's rows plus the column widths to serialize them with.
type TableRows<'a> = (u8, &'a Vec<Vec<u32>>, &'a [usize]);

/// A metadata root under construction.
struct Meta {
    strings: Vec<u8>,
    blobs: Vec<u8>,
    /// Heap index → the body it runs, for `MethodDef` rows.
    bodies: Vec<Option<usize>>,
    module_rows: Vec<Vec<u32>>,
    type_def_rows: Vec<Vec<u32>>,
    method_def_rows: Vec<Vec<u32>>,
    module_ref_rows: Vec<Vec<u32>>,
}

impl Meta {
    fn new() -> Self {
        Self {
            strings: vec![0],
            blobs: vec![0],
            bodies: Vec::new(),
            module_rows: Vec::new(),
            type_def_rows: Vec::new(),
            method_def_rows: Vec::new(),
            module_ref_rows: Vec::new(),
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

    fn module(&mut self, name: &str) {
        let name = self.string(name);
        self.module_rows.push(vec![0, name, 0, 0, 0]);
    }

    /// One `TypeDef`, namespace-less (`full_name` is then just the name).
    fn type_def(&mut self, name: &str, method_list: u32) {
        let name = self.string(name);
        // Flags: `TypeAttributes.NotPublic`; Extends: the null coded index.
        self.type_def_rows.push(vec![0, name, 0, 0, 0, method_list]);
    }

    /// One `MethodDef`; `body` is a [`Image`] body index.
    fn method_def(&mut self, body: Option<usize>, name: &str, signature: &[u8], param_list: u32) {
        let name = self.string(name);
        let signature = self.blob(signature);
        // Rva is filled in from `bodies` at serialization time; flags 0x0016 is
        // `Public | Static | HideBySig`, the shape `invoke` expects.
        self.method_def_rows
            .push(vec![0, 0, 0x0016, name, signature, param_list]);
        self.bodies.push(body);
    }

    /// Serialize the metadata root with `MethodDef` RVAs taken from `rvas`.
    fn to_bytes(&self, rvas: &[u32]) -> Vec<u8> {
        let tables = self.tables_stream(rvas);
        let streams: [(&str, &[u8]); 3] = [
            ("#~", &tables),
            ("#Strings", &self.strings),
            ("#Blob", &self.blobs),
        ];

        let version = b"v4.0.30319\0";
        let version_len = version.len().next_multiple_of(4);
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
        out.extend_from_slice(
            &u32::try_from(version_len)
                .expect("version length")
                .to_le_bytes(),
        );
        out.extend_from_slice(version);
        while out.len() < 16 + version_len {
            out.push(0);
        }
        out.extend_from_slice(&0_u16.to_le_bytes()); // Flags
        out.extend_from_slice(
            &u16::try_from(streams.len())
                .expect("stream count")
                .to_le_bytes(),
        );

        for ((name, data), offset) in streams.iter().zip(offsets.iter()) {
            out.extend_from_slice(&u32::try_from(*offset).expect("stream offset").to_le_bytes());
            out.extend_from_slice(
                &u32::try_from(data.len())
                    .expect("stream size")
                    .to_le_bytes(),
            );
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
    fn tables_stream(&self, rvas: &[u32]) -> Vec<u8> {
        let tables: [TableRows<'_>; 4] = [
            (0x00, &self.module_rows, MODULE_COLUMNS),
            (0x02, &self.type_def_rows, TYPE_DEF_COLUMNS),
            (METHOD_DEF, &self.method_def_rows, METHOD_DEF_COLUMNS),
            (MODULE_REF, &self.module_ref_rows, MODULE_REF_COLUMNS),
        ];

        let mut valid = 0_u64;
        for (id, rows, _) in tables {
            if !rows.is_empty() {
                valid |= 1_u64 << id;
            }
        }

        let mut out = Vec::new();
        out.extend_from_slice(&0_u32.to_le_bytes()); // Reserved
        out.push(2); // MajorVersion
        out.push(0); // MinorVersion
        out.push(0); // HeapSizes: every heap index is two bytes
        out.push(1); // Reserved
        out.extend_from_slice(&valid.to_le_bytes());
        out.extend_from_slice(&0_u64.to_le_bytes()); // Sorted: no table needs it
        for (id, rows, _) in tables {
            if valid & (1_u64 << id) != 0 {
                out.extend_from_slice(&u32::try_from(rows.len()).expect("row count").to_le_bytes());
            }
        }

        for (id, rows, widths) in tables {
            for (row_index, row) in rows.iter().enumerate() {
                assert_eq!(row.len(), widths.len(), "column count for table {id:#04x}");
                for (column, value) in row.iter().enumerate() {
                    let value = if id == METHOD_DEF && column == 0 {
                        match self.bodies.get(row_index).copied().flatten() {
                            Some(body) => rvas.get(body).copied().unwrap_or(0),
                            None => *value,
                        }
                    } else {
                        *value
                    };
                    out.extend_from_slice(&value.to_le_bytes()[..widths[column]]);
                }
            }
        }
        out
    }
}

/// A whole assembly image under construction.
struct Image {
    metadata: Meta,
    bodies: Vec<Vec<u8>>,
}

impl Image {
    fn new(name: &str) -> Self {
        let mut metadata = Meta::new();
        metadata.module(name);
        Self {
            metadata,
            bodies: Vec::new(),
        }
    }

    fn add_body(&mut self, body: Vec<u8>) -> usize {
        self.bodies.push(body);
        self.bodies.len() - 1
    }

    /// The body every entry point here uses: load `value`, return it.
    fn constant_body(&mut self, value: i8) -> usize {
        // `ldc.i4.s value; ret`
        self.add_body(tiny_body(&[
            0x1F,
            u8::from_ne_bytes(value.to_ne_bytes()),
            0x2A,
        ]))
    }

    /// A `void` body: `ret`.
    fn empty_body(&mut self) -> usize {
        self.add_body(tiny_body(&[0x2A]))
    }

    /// Assemble the PE image, entry point token `0x06000001`.
    fn build(&self) -> Vec<u8> {
        let measuring = self.metadata.to_bytes(&[]);
        let code_base = METADATA_OFFSET + measuring.len().next_multiple_of(4);
        let mut rvas = Vec::with_capacity(self.bodies.len());
        let mut cursor = code_base;
        for body in &self.bodies {
            rvas.push(TEXT_RVA + u32::try_from(cursor).expect("body RVA"));
            cursor += body.len().next_multiple_of(4);
        }
        let metadata = self.metadata.to_bytes(&rvas);
        assert_eq!(
            metadata.len(),
            measuring.len(),
            "RVA values must not change metadata size"
        );

        let text_len = METADATA_OFFSET
            + metadata.len().next_multiple_of(4)
            + self
                .bodies
                .iter()
                .map(|body| body.len().next_multiple_of(4))
                .sum::<usize>();
        let mut text = vec![0_u8; text_len];
        write_cor20(
            &mut text,
            u32::try_from(metadata.len()).expect("metadata size"),
        );
        text[METADATA_OFFSET..METADATA_OFFSET + metadata.len()].copy_from_slice(&metadata);
        let mut offset = METADATA_OFFSET + metadata.len().next_multiple_of(4);
        for body in &self.bodies {
            text[offset..offset + body.len()].copy_from_slice(body);
            offset += body.len().next_multiple_of(4);
        }
        wrap_pe(&text)
    }
}

/// `static void M()`.
fn sig_void_static() -> Vec<u8> {
    vec![0x00, 0x00, 0x01]
}

/// `static int32 M()`.
fn sig_i4_static() -> Vec<u8> {
    vec![0x00, 0x00, 0x08]
}

/// `static int32 M(string)`.
fn sig_i4_string_static() -> Vec<u8> {
    vec![0x00, 0x01, 0x08, 0x0E]
}

/// `static void Main(string[])`.
fn sig_void_string_array_static() -> Vec<u8> {
    vec![0x00, 0x01, 0x01, 0x1D, 0x0E]
}

/// A tiny method body: one-byte header, no locals, max stack 8.
fn tiny_body(code: &[u8]) -> Vec<u8> {
    assert!(code.len() < 64, "tiny bodies hold at most 63 bytes");
    let mut body = vec![u8::try_from((code.len() << 2) | 0x02).expect("tiny header")];
    body.extend_from_slice(code);
    body
}

/// Write an `IMAGE_COR20_HEADER` (ECMA-335 II.25.3.3) into `text`.
fn write_cor20(text: &mut [u8], metadata_size: u32) {
    let base = COR20_OFFSET;
    let metadata_rva = TEXT_RVA + u32::try_from(METADATA_OFFSET).expect("metadata RVA");
    text[base..base + 4].copy_from_slice(&u32::try_from(COR20_SIZE).expect("cb").to_le_bytes());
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
///
/// PE32+ rather than PE32 because `wie_pe`'s section mapper accepts PE64 images
/// only (`ensure_pe64`), which is also the shape every guest COM surface here
/// uses.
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
    // Data Directory #14 (CLR runtime header) is at optional-header 112 + 14*8.
    put_u32(&mut image, opt + 112 + 14 * 8, TEXT_RVA);
    put_u32(
        &mut image,
        opt + 112 + 14 * 8 + 4,
        u32::try_from(COR20_SIZE).expect("cor20 size"),
    );

    let section = opt + 0xF0;
    image[section..section + 5].copy_from_slice(b".text");
    put_u32(&mut image, section + 8, 0x3000); // VirtualSize
    put_u32(&mut image, section + 12, TEXT_RVA); // VirtualAddress
    put_u32(
        &mut image,
        section + 16,
        u32::try_from(raw_size).expect("raw size"),
    );
    put_u32(&mut image, section + 20, 0x200); // PointerToRawData
    image[TEXT_FILE_OFFSET..TEXT_FILE_OFFSET + text.len()].copy_from_slice(text);
    image
}

/// An assembly whose `Entry::Run(string)` returns 42.
pub(crate) fn library_assembly() -> Vec<u8> {
    let mut image = Image::new("Test.dll");
    let body = image.constant_body(42);
    image
        .metadata
        .method_def(Some(body), "Run", &sig_i4_string_static(), 1);
    image.metadata.type_def("Entry", 1);
    image.build()
}

/// An assembly that names two libraries it calls.
pub(crate) fn assembly_calling(libraries: [&str; 2]) -> Vec<u8> {
    let mut image = Image::new("Test.dll");
    for library in libraries {
        let name = image.metadata.string(library);
        image.metadata.module_ref_rows.push(vec![name]);
    }
    image.build()
}

/// An executable whose `Main()` returns 7.
pub(crate) fn exe_with_main_returning_7() -> Vec<u8> {
    let mut image = Image::new("Main.exe");
    let body = image.constant_body(7);
    image
        .metadata
        .method_def(Some(body), "Main", &sig_i4_static(), 1);
    image.metadata.type_def("<Module>", 1);
    image.build()
}

/// An executable whose `Main(string[])` returns nothing.
pub(crate) fn exe_with_string_array_main() -> Vec<u8> {
    let mut image = Image::new("Args.exe");
    let body = image.empty_body();
    image
        .metadata
        .method_def(Some(body), "Main", &sig_void_string_array_static(), 1);
    image.metadata.type_def("<Module>", 1);
    image.build()
}

/// An executable whose `Main()` takes no arguments.
pub(crate) fn native_image() -> Vec<u8> {
    // A PE32+ image with no CLR directory: what an unmanaged exe looks like to
    // the loader, and the shape `_CorExeMain` must refuse.
    let mut image = wrap_pe(&[0_u8; 0x100]);
    put_u32(&mut image, 0x98 + 112 + 14 * 8, 0);
    image
}

/// An executable whose `Main(int)` — a one-parameter entry point that is *not*
/// a `string[]`, and so not one this host can start.
pub(crate) fn exe_with_unsupported_main() -> Vec<u8> {
    let mut image = Image::new("Odd.exe");
    let body = image.empty_body();
    // `static void Main(int32)`: one parameter, so an argument-count check alone
    // would wrongly accept it.
    image
        .metadata
        .method_def(Some(body), "Main", &[0x00, 0x01, 0x01, 0x08], 1);
    image.metadata.type_def("<Module>", 1);
    image.build()
}

pub(crate) fn exe_with_bare_main() -> Vec<u8> {
    let mut image = Image::new("Bare.exe");
    let body = image.empty_body();
    image
        .metadata
        .method_def(Some(body), "Main", &sig_void_static(), 1);
    image.metadata.type_def("<Module>", 1);
    image.build()
}
