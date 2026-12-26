//! `IMAGE_COR20_HEADER` (PE Data Directory #14) — a managed image's CLR entry.
//!
//! A .NET assembly is an ordinary PE file whose Data Directory #14 points at an
//! [`IMAGE_COR20_HEADER`](https://learn.microsoft.com/en-us/windows/win32/debug/pe-format#the-clr-runtime-header-image-cor20-header)
//! (ECMA-335 II.25.3.3). The header names the ECMA-335 metadata root, the
//! managed entry point token, and the CLI flags that say whether the image
//! carries IL only or native entry code. `goblin` exposes directory #14 as
//! [`goblin::pe::data_directories::DataDirectories::get_clr_runtime_header`] but
//! does not parse the header body — it sits at an RVA, so reading it needs the
//! file bytes.
//!
//! [`PeImage`] pairs a parsed [`PE`] with the bytes it came from so
//! [`PeImage::clr_header`] and [`PeImage::is_il_only`] can answer without the
//! caller threading `bytes` through by hand. The free functions
//! ([`clr_header_from_parsed`], [`clr_header_from_bytes`]) are the same parse
//! for callers that already have both pieces.

use anyhow::{Context, Result};

use crate::{PE, read_u16, read_u32, rva_to_file_offset};

/// `IMAGE_COR20_HEADER` size in bytes (ECMA-335 II.25.3.3): eleven documented
/// fields followed by four reserved data directories.
pub const CLR_HEADER_SIZE: usize = 72;

/// Offset of `Flags` inside `IMAGE_COR20_HEADER`.
const FLAGS_OFFSET: usize = 16;

/// The `IMAGE_COR20_HEADER` of a managed (CLR) PE image.
///
/// Byte offsets follow ECMA-335 II.25.3.3:
/// `cb`, `MajorRuntimeVersion`, `MinorRuntimeVersion`, `MetaData` (RVA+size),
/// `Flags`, `EntryPointToken`, `Resources` (RVA+size),
/// `StrongNameSignature` (RVA+size).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClrHeader {
    /// `cb`: size of the header in bytes (72 for every conforming image).
    pub cb: u32,
    /// `MajorRuntimeVersion` (2 for the .NET Framework CLR).
    pub major_runtime_version: u16,
    /// `MinorRuntimeVersion`.
    pub minor_runtime_version: u16,
    /// RVA of the ECMA-335 metadata root (the `BSJB` signature).
    pub metadata_rva: u32,
    /// Size of the metadata root in bytes.
    pub metadata_size: u32,
    /// `Flags`: `COMIMAGE_FLAGS_*` bits.
    pub flags: u32,
    /// `EntryPointToken` — a token when [`Self::has_native_entrypoint`] is
    /// false, otherwise a native entry RVA.
    pub entry_point_token: u32,
    /// RVA of the managed resources blob (0 when the image has none).
    pub resources_rva: u32,
    /// Size of the managed resources blob.
    pub resources_size: u32,
    /// RVA of the strong-name signature (0 for unsigned images).
    pub strong_name_rva: u32,
    /// Size of the strong-name signature.
    pub strong_name_size: u32,
}

impl ClrHeader {
    /// `COMIMAGE_FLAGS_ILONLY` — the image contains managed code only.
    pub const FLAG_IL_ONLY: u32 = 0x0000_0001;
    /// `COMIMAGE_FLAGS_32BITREQUIRED`.
    pub const FLAG_32BIT_REQUIRED: u32 = 0x0000_0002;
    /// `COMIMAGE_FLAGS_IL_LIBRARY`.
    pub const FLAG_IL_LIBRARY: u32 = 0x0000_0004;
    /// `COMIMAGE_FLAGS_STRONGNAMESIGNED`.
    pub const FLAG_STRONG_NAME_SIGNED: u32 = 0x0000_0008;
    /// `COMIMAGE_FLAGS_NATIVE_ENTRYPOINT` — `EntryPointToken` is an RVA into
    /// native code, not a `MethodDef` token.
    pub const FLAG_NATIVE_ENTRYPOINT: u32 = 0x0000_0010;
    /// `COMIMAGE_FLAGS_TRACKDEBUGDATA`.
    pub const FLAG_TRACK_DEBUG_DATA: u32 = 0x0001_0000;

    /// Whether `COMIMAGE_FLAGS_ILONLY` is set (no native entry point).
    #[must_use]
    pub const fn is_il_only(&self) -> bool {
        self.flags & Self::FLAG_IL_ONLY != 0
    }

    /// Whether `COMIMAGE_FLAGS_NATIVE_ENTRYPOINT` is set.
    #[must_use]
    pub const fn has_native_entrypoint(&self) -> bool {
        self.flags & Self::FLAG_NATIVE_ENTRYPOINT != 0
    }

    /// Whether [`Self::entry_point_token`] is a metadata token (a `MethodDef`,
    /// `File`, or `ExportedType` token) rather than a native RVA.
    #[must_use]
    pub const fn entry_point_is_token(&self) -> bool {
        !self.has_native_entrypoint()
    }

    /// `(rva, size)` of the CLI metadata root, or `None` when the image carries
    /// no metadata directory.
    #[must_use]
    pub const fn metadata_range(&self) -> Option<(u32, u32)> {
        if self.metadata_rva == 0 || self.metadata_size == 0 {
            None
        } else {
            Some((self.metadata_rva, self.metadata_size))
        }
    }
}

/// A parsed PE image together with the bytes it was parsed from.
///
/// [`goblin::pe::PE`] borrows the input bytes but does not retain them, and the
/// CLR header lives at an RVA rather than in the parse tree. Holding both lets
/// [`Self::clr_header`] read directory #14 without re-parsing or asking the
/// caller for the bytes.
#[derive(Debug)]
pub struct PeImage<'a> {
    pe: PE<'a>,
    bytes: &'a [u8],
}

impl<'a> PeImage<'a> {
    /// Parse PE bytes once and keep both the parse and the bytes.
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        let pe = PE::parse(bytes).context("failed to parse PE image")?;
        Ok(Self { pe, bytes })
    }

    /// The `goblin` parse of this image.
    #[must_use]
    pub fn pe(&self) -> &PE<'a> {
        &self.pe
    }

    /// The bytes this image was parsed from.
    #[must_use]
    pub fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// The `IMAGE_COR20_HEADER` when Data Directory #14 is present and well
    /// formed, `None` for a native-only image.
    #[must_use]
    pub fn clr_header(&self) -> Option<ClrHeader> {
        clr_header_from_parsed(&self.pe, self.bytes).ok().flatten()
    }

    /// Whether this image declares managed-only code (`COMIMAGE_FLAGS_ILONLY`).
    #[must_use]
    pub fn is_il_only(&self) -> bool {
        self.clr_header().is_some_and(|header| header.is_il_only())
    }
}

/// Read the CLR header of an already-parsed PE.
///
/// `Ok(None)` means the image has no Data Directory #14 (a native PE); an `Err`
/// means the directory is present but the header or its RVA is malformed.
pub fn clr_header_from_parsed(pe: &PE<'_>, bytes: &[u8]) -> Result<Option<ClrHeader>> {
    let Some(directory) = pe
        .header
        .optional_header
        .as_ref()
        .and_then(|optional| optional.data_directories.get_clr_runtime_header())
        .copied()
    else {
        return Ok(None);
    };

    if directory.virtual_address == 0 {
        return Ok(None);
    }

    let offset = rva_to_file_offset(pe, directory.virtual_address).with_context(|| {
        format!(
            "failed to map CLR header RVA {:#010x}",
            directory.virtual_address
        )
    })?;

    let header = read_clr_header(bytes, offset).context("failed to read IMAGE_COR20_HEADER")?;
    if header.cb < u32::try_from(CLR_HEADER_SIZE).context("header size does not fit u32")? {
        anyhow::bail!(
            "IMAGE_COR20_HEADER cb is {} bytes, at least {CLR_HEADER_SIZE} required",
            header.cb
        );
    }

    Ok(Some(header))
}

/// Read the CLR header of a PE held in memory.
pub fn clr_header_from_bytes(bytes: &[u8]) -> Result<Option<ClrHeader>> {
    let pe = PE::parse(bytes).context("failed to parse PE image")?;
    clr_header_from_parsed(&pe, bytes)
}

/// Whether a PE held in memory declares managed-only code.
pub fn is_il_only_bytes(bytes: &[u8]) -> Result<bool> {
    Ok(clr_header_from_bytes(bytes)?.is_some_and(|header| header.is_il_only()))
}

/// A PE32 assembly for any processor as the 64-bit image Windows loads it as.
///
/// Its code is all IL, so only the header is 32-bit: the optional header grows
/// to the PE32+ form, and loses its entry point and imports, which start a 32-bit
/// .NET Framework. The machine stays i386: .NET tells such an image by it.
/// `None` for any other image.
#[must_use]
pub fn assembly_as_pe64(bytes: &[u8]) -> Option<Vec<u8>> {
    /// `IMAGE_DOS_HEADER::e_lfanew`.
    const HEADER_OFFSET_AT: usize = 0x3C;
    /// From the PE signature to the optional header.
    const OPTIONAL_AT: usize = 4 + 20;
    /// Where the optional header's size is, from the PE signature.
    const OPTIONAL_SIZE_AT: usize = 4 + 16;
    const PE32_MAGIC: u16 = 0x10B;
    const PE64_MAGIC: u16 = 0x20B;
    const SECTION_HEADER_SIZE: usize = 40;
    /// What the header grows by: `BaseOfData` goes, and `ImageBase` and the four
    /// stack and heap sizes become 8 bytes wide.
    const GROWTH: usize = 16;
    const DIRECTORIES_AT: usize = 112;
    const IMPORT: usize = 1;
    const IMPORT_ADDRESSES: usize = 12;

    // Every DLL load asks, and all but these end here.
    let signature = usize::try_from(read_u32(bytes, HEADER_OFFSET_AT).ok()?).ok()?;
    let optional = signature.checked_add(OPTIONAL_AT)?;
    if read_u16(bytes, optional).ok()? != PE32_MAGIC {
        return None;
    }
    let pe = PE::parse(bytes).ok()?;
    let clr = clr_header_from_parsed(&pe, bytes).ok()??;
    if !clr.is_il_only() || clr.flags & ClrHeader::FLAG_32BIT_REQUIRED != 0 {
        return None;
    }
    let old_size = usize::from(pe.header.coff_header.size_of_optional_header);
    let sections = optional.checked_add(old_size)?;
    let sections_end = sections.checked_add(pe.sections.len().checked_mul(SECTION_HEADER_SIZE)?)?;
    // The file's own padding has to take the growth.
    if bytes.get(sections_end..sections_end.checked_add(GROWTH)?)? != [0; GROWTH] {
        return None;
    }

    let old = bytes.get(optional..sections)?;
    let mut new = Vec::with_capacity(old_size.checked_add(GROWTH)?);
    new.extend_from_slice(&PE64_MAGIC.to_le_bytes());
    new.extend_from_slice(old.get(2..16)?);
    new.extend_from_slice(&[0; 4]); // AddressOfEntryPoint
    new.extend_from_slice(old.get(20..24)?);
    new.extend_from_slice(old.get(28..32)?); // ImageBase
    new.extend_from_slice(&[0; 4]);
    new.extend_from_slice(old.get(32..72)?);
    for size in old.get(72..88)?.chunks(4) {
        new.extend_from_slice(size);
        new.extend_from_slice(&[0; 4]);
    }
    new.extend_from_slice(old.get(88..)?);
    for directory in [IMPORT, IMPORT_ADDRESSES] {
        let at = DIRECTORIES_AT.checked_add(directory.checked_mul(8)?)?;
        new.get_mut(at..at.checked_add(8)?)?.fill(0);
    }

    let mut image = bytes.to_vec();
    let grown = u16::try_from(new.len()).ok()?;
    new.extend_from_slice(bytes.get(sections..sections_end)?);
    image
        .get_mut(optional..optional.checked_add(new.len())?)?
        .copy_from_slice(&new);
    let size_field = signature.checked_add(OPTIONAL_SIZE_AT)?;
    image
        .get_mut(size_field..size_field.checked_add(2)?)?
        .copy_from_slice(&grown.to_le_bytes());
    Some(image)
}

/// Decode an `IMAGE_COR20_HEADER` at a raw file `offset`.
fn read_clr_header(bytes: &[u8], offset: usize) -> Result<ClrHeader> {
    // Field order and offsets: ECMA-335 II.25.3.3. `crate::read_u16/read_u32`
    // bound-check every read and their `PeMapError` converts into `anyhow`, so
    // no separate length check is needed — the trailing reserved directories
    // (offsets 40..72) are never read.
    let header = ClrHeader {
        cb: read_u32(bytes, offset)?,
        major_runtime_version: read_u16(bytes, offset + 4)?,
        minor_runtime_version: read_u16(bytes, offset + 6)?,
        metadata_rva: read_u32(bytes, offset + 8)?,
        metadata_size: read_u32(bytes, offset + 12)?,
        flags: read_u32(bytes, offset + FLAGS_OFFSET)?,
        entry_point_token: read_u32(bytes, offset + 20)?,
        resources_rva: read_u32(bytes, offset + 24)?,
        resources_size: read_u32(bytes, offset + 28)?,
        strong_name_rva: read_u32(bytes, offset + 32)?,
        strong_name_size: read_u32(bytes, offset + 36)?,
    };
    Ok(header)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    /// File offset of the single `.text` section's raw data.
    const SECTION_FILE_OFFSET: usize = 0x200;
    /// `.text` RVA.
    const SECTION_RVA: u32 = 0x1000;

    fn put_u16(buf: &mut [u8], offset: usize, value: u16) {
        buf[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u32(buf: &mut [u8], offset: usize, value: u32) {
        buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    /// A minimal PE32+ image whose `.text` holds `section`, with Data Directory
    /// #14 set to `clr_directory` when given.
    fn synthetic_pe(section: &[u8], clr_directory: Option<(u32, u32)>) -> Vec<u8> {
        assert!(
            section.len() <= 0x200,
            "test section must fit one raw block"
        );
        let mut buf = vec![0_u8; SECTION_FILE_OFFSET + 0x200];
        buf[..2].copy_from_slice(b"MZ");
        put_u32(&mut buf, 0x3C, 0x80); // e_lfanew

        // goblin rejects a PE pointer at or before the DOS header end (0x40).
        buf[0x80..0x84].copy_from_slice(b"PE\0\0");
        // COFF header at 0x84.
        put_u16(&mut buf, 0x84, 0x8664); // Machine: AMD64
        put_u16(&mut buf, 0x86, 1); // NumberOfSections
        put_u16(&mut buf, 0x94, 0xF0); // SizeOfOptionalHeader (PE32+)

        // Optional header at 0x98.
        let opt = 0x98;
        put_u16(&mut buf, opt, 0x20B); // Magic: PE32+
        put_u32(&mut buf, opt + 16, SECTION_RVA); // AddressOfEntryPoint
        buf[opt + 24..opt + 32].copy_from_slice(&0x0000_0001_4000_0000_u64.to_le_bytes());
        put_u32(&mut buf, opt + 32, 0x1000); // SectionAlignment
        put_u32(&mut buf, opt + 36, 0x200); // FileAlignment
        put_u32(&mut buf, opt + 56, 0x2000); // SizeOfImage
        put_u32(&mut buf, opt + 60, 0x200); // SizeOfHeaders
        put_u32(&mut buf, opt + 108, 16); // NumberOfRvaAndSizes
        if let Some((rva, size)) = clr_directory {
            // Data directory 14 sits at optional-header offset 112 + 14 * 8.
            put_u32(&mut buf, opt + 112 + 14 * 8, rva);
            put_u32(&mut buf, opt + 112 + 14 * 8 + 4, size);
        }

        // Section header at 0x98 + 0xF0.
        let sec = 0x98 + 0xF0;
        buf[sec..sec + 5].copy_from_slice(b".text");
        put_u32(&mut buf, sec + 8, 0x1000); // VirtualSize
        put_u32(&mut buf, sec + 12, SECTION_RVA); // VirtualAddress
        put_u32(&mut buf, sec + 16, 0x200); // SizeOfRawData
        put_u32(&mut buf, sec + 20, 0x200); // PointerToRawData
        buf[SECTION_FILE_OFFSET..SECTION_FILE_OFFSET + section.len()].copy_from_slice(section);
        buf
    }

    /// A `.text` body carrying an `IMAGE_COR20_HEADER` at RVA 0x1000.
    fn cor20_section(header: &ClrHeader) -> Vec<u8> {
        let mut section = vec![0_u8; 0x100];
        put_u32(&mut section, 0, header.cb);
        put_u16(&mut section, 4, header.major_runtime_version);
        put_u16(&mut section, 6, header.minor_runtime_version);
        put_u32(&mut section, 8, header.metadata_rva);
        put_u32(&mut section, 12, header.metadata_size);
        put_u32(&mut section, FLAGS_OFFSET, header.flags);
        put_u32(&mut section, 20, header.entry_point_token);
        put_u32(&mut section, 24, header.resources_rva);
        put_u32(&mut section, 28, header.resources_size);
        put_u32(&mut section, 32, header.strong_name_rva);
        put_u32(&mut section, 36, header.strong_name_size);
        section
    }

    fn sample_header(flags: u32) -> ClrHeader {
        ClrHeader {
            cb: 72,
            major_runtime_version: 2,
            minor_runtime_version: 5,
            metadata_rva: 0x1048,
            metadata_size: 0x100,
            flags,
            entry_point_token: 0x0600_0001,
            resources_rva: 0,
            resources_size: 0,
            strong_name_rva: 0,
            strong_name_size: 0,
        }
    }

    #[test]
    fn parses_image_cor20_header() {
        let expected = sample_header(ClrHeader::FLAG_IL_ONLY);
        let bytes = synthetic_pe(&cor20_section(&expected), Some((SECTION_RVA, 72)));

        let header = clr_header_from_bytes(&bytes)
            .expect("parse")
            .expect("directory 14 present");
        assert_eq!(header, expected);
        assert_eq!(header.metadata_range(), Some((0x1048, 0x100)));
        assert!(header.is_il_only());
        assert!(header.entry_point_is_token());
    }

    #[test]
    fn il_only_follows_ilonly_flag() {
        let il_only = synthetic_pe(
            &cor20_section(&sample_header(ClrHeader::FLAG_IL_ONLY)),
            Some((SECTION_RVA, 72)),
        );
        assert!(is_il_only_bytes(&il_only).expect("parse"));

        let native = synthetic_pe(
            &cor20_section(&sample_header(ClrHeader::FLAG_NATIVE_ENTRYPOINT)),
            Some((SECTION_RVA, 72)),
        );
        assert!(!is_il_only_bytes(&native).expect("parse"));

        let header = clr_header_from_bytes(&native)
            .expect("parse")
            .expect("directory 14 present");
        assert!(header.has_native_entrypoint());
        assert!(!header.entry_point_is_token());
    }

    #[test]
    fn native_image_has_no_clr_header() {
        let bytes = synthetic_pe(&vec![0_u8; 0x100], None);
        assert_eq!(clr_header_from_bytes(&bytes).expect("parse"), None);
        assert!(!is_il_only_bytes(&bytes).expect("parse"));

        let image = PeImage::parse(&bytes).expect("parse");
        assert!(image.clr_header().is_none());
        assert!(!image.is_il_only());
    }

    #[test]
    fn pe_image_exposes_header_through_bytes() {
        let expected = sample_header(ClrHeader::FLAG_IL_ONLY);
        let bytes = synthetic_pe(&cor20_section(&expected), Some((SECTION_RVA, 72)));
        let image = PeImage::parse(&bytes).expect("parse");

        assert_eq!(image.clr_header(), Some(expected));
        assert!(image.is_il_only());
        assert_eq!(image.bytes().len(), bytes.len());
        assert_eq!(image.pe().sections.len(), 1);
    }

    #[test]
    fn rejects_short_header_size() {
        let mut header = sample_header(ClrHeader::FLAG_IL_ONLY);
        header.cb = 64;
        let bytes = synthetic_pe(&cor20_section(&header), Some((SECTION_RVA, 72)));

        let error = clr_header_from_bytes(&bytes).expect_err("cb < 72 must be rejected");
        assert!(
            error.to_string().contains("IMAGE_COR20_HEADER"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn rejects_header_rva_outside_sections() {
        // Directory 14 pointing at an RVA no section covers: malformed, not absent.
        let bytes = synthetic_pe(&cor20_section(&sample_header(0)), Some((0x9000, 72)));
        assert!(clr_header_from_bytes(&bytes).is_err());

        // A zeroed directory is absence, not an error.
        let absent = synthetic_pe(&cor20_section(&sample_header(0)), None);
        assert_eq!(clr_header_from_bytes(&absent).expect("parse"), None);
    }
}
