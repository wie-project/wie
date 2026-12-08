//! Resource lookup by `(type, name, language)` — the directory walk behind
//! `FindResourceA/W` / `LoadResource`.
//!
//! The sibling modules *materialize* templates at load time. This one answers
//! "where are the bytes of resource `(type, name)`?" for a caller that hands
//! them straight back to the guest, so a hit is an image RVA plus a size, never
//! a parsed template and never a copy: `LockResource` returns
//! `image_base + data_rva`, a pointer into the mapped image.
//!
//! # Input
//!
//! [`ResourceSection::from_headers`] locates the one section that holds the
//! resource tree from the first bytes of a mapped image (DOS header, NT
//! headers, section table), so a host that keeps the image mapped — WIE's
//! loader does — reads that section and hands it to [`find`] without
//! re-parsing the PE file. Every directory offset is relative to the root
//! directory, and every data leaf names an image RVA, which is why the walker
//! needs the section's RVA as well as its bytes.
//!
//! # Language selection
//!
//! A template id that exists in several locales lists one LANGID per language.
//! [`find`] walks the same chain as `user32::lang::resolve_block` (exact
//! LANGID, then the neutral form of it, then en-US 0x0409, then the first
//! block in directory order), with `LANG_NEUTRAL` slotted in after the neutral
//! form — the order Microsoft Learn documents for `FindResource` on a
//! multilingual image.

use super::common::{
    MAX_STRING_WORDS, RESOURCE_ENTRY_HIGH_BIT, RESOURCE_ENTRY_OFFSET_MASK, pe_resource_directory,
    pe32p_optional_header_offset, read_u16_at, read_u32_at, units_of, utf16_to_string,
};

/// LANGID of English (United States) — the chain's language fallback.
const LANGID_EN_US: u16 = 0x0409;

/// `LANG_NEUTRAL` — a resource that carries no language.
const LANGID_NEUTRAL: u16 = 0;

/// Byte size of the fixed `IMAGE_RESOURCE_DIRECTORY` header.
const DIR_HEADER_SIZE: usize = 16;

/// Stride of one `IMAGE_RESOURCE_DIRECTORY_ENTRY` (`Name` + `OffsetToData`).
const DIR_ENTRY_SIZE: usize = 8;

/// `IMAGE_RESOURCE_DIRECTORY::NumberOfNamedEntries` — field offset.
const DIR_NAMED_ENTRIES_OFF: usize = 12;

/// `IMAGE_RESOURCE_DIRECTORY::NumberOfIdEntries` — field offset.
const DIR_ID_ENTRIES_OFF: usize = 14;

/// `IMAGE_RESOURCE_DIRECTORY_ENTRY::OffsetToData` — field offset.
const ENTRY_DATA_OFF: usize = 4;

/// `IMAGE_RESOURCE_DATA_ENTRY::Size` — field offset.
const DATA_ENTRY_SIZE_OFF: usize = 4;

/// `IMAGE_RESOURCE_DATA_ENTRY::Codepage` — field offset.
const DATA_ENTRY_CODEPAGE_OFF: usize = 8;

/// `IMAGE_RESOURCE_DIR_STRING_U`: one WORD of UTF-16 length before the chars.
const DIR_STRING_PREFIX: usize = 2;

/// `IMAGE_SIZEOF_COFF_HEADER` + the `PE\0\0` signature: bytes between the DOS
/// header and the optional header.
const PE_SECTION_TABLE_PREFIX: usize = 24;

/// `IMAGE_FILE_HEADER::NumberOfSections` — offset from the `PE\0\0` signature.
const COFF_SECTION_COUNT_OFF: usize = 6;

/// `IMAGE_FILE_HEADER::SizeOfOptionalHeader` — offset from the signature.
const COFF_OPTIONAL_SIZE_OFF: usize = 20;

/// Stride of one `IMAGE_SECTION_HEADER` (40 bytes).
const SECTION_ENTRY_SIZE: usize = 40;

/// `IMAGE_SECTION_HEADER::VirtualSize` — offset within the entry.
const SECTION_VIRTUAL_SIZE_OFF: usize = 8;

/// `IMAGE_SECTION_HEADER::VirtualAddress` — offset within the entry.
const SECTION_VIRTUAL_ADDRESS_OFF: usize = 12;

/// `IMAGE_SECTION_HEADER::SizeOfRawData` — offset within the entry.
const SECTION_RAW_SIZE_OFF: usize = 16;

/// Upper bound on the section bytes a caller is asked to read.
///
/// `SizeOfRawData` is a guest-controlled DWORD, so without a bound a malformed
/// image could ask a host for a 4 GiB staging buffer. No realistic resource
/// section approaches this (`shell32.dll`'s is ~1 MiB).
const MAX_RESOURCE_SECTION: u32 = 32 * 1024 * 1024;

/// A resource name: a numeric id (`MAKEINTRESOURCE`) or a named resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceKey<'a> {
    /// Numeric id, as `FindResource` receives it from `MAKEINTRESOURCE`.
    Id(u16),
    /// Named resource, compared ASCII case-insensitively (`FindResource`
    /// compares names case-insensitively; WIE's templates use ASCII names).
    Name(&'a str),
}

/// Why a lookup found nothing — the three cases are distinct Win32 errors
/// (`ERROR_RESOURCE_TYPE_NOT_FOUND`, `ERROR_RESOURCE_NAME_NOT_FOUND`,
/// `ERROR_RESOURCE_DATA_NOT_FOUND`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceMissing {
    /// The image has no resource directory of the requested type.
    Type,
    /// The type exists but has no entry for the requested name.
    Name,
    /// The entry exists but its `IMAGE_RESOURCE_DATA_ENTRY` is unreadable.
    Data,
}

/// Where a resource's payload lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceLocation {
    /// Image RVA of the payload: `LockResource` returns `image_base + rva`.
    pub data_rva: u32,
    /// Payload size in bytes (`SizeofResource`).
    pub size: u32,
    /// Code page declared by the data entry (0 = not language-specific).
    pub codepage: u32,
    /// LANGID of the block the language chain selected.
    pub langid: u16,
}

/// The section that holds an image's resource directory.
///
/// The caller reads `raw_size` bytes at `rva` from the mapped image and passes
/// them with this value to [`find`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceSection {
    /// Image RVA of the section's first byte.
    pub rva: u32,
    /// Section bytes to read (clamped to [`MAX_RESOURCE_SECTION`]).
    pub raw_size: u32,
    /// Image RVA of the root `IMAGE_RESOURCE_DIRECTORY`.
    pub root_rva: u32,
}

impl ResourceSection {
    /// Locate the resource section from the first bytes of a mapped image.
    ///
    /// `image_headers` starts at the image base and must cover the DOS header,
    /// the NT headers and the section table — the first `SizeOfHeaders` bytes,
    /// which the PE format page-aligns. `None` when the image declares no
    /// resource directory or the headers do not reach the section table.
    #[must_use]
    pub fn from_headers(image_headers: &[u8]) -> Option<Self> {
        let root_rva = pe_resource_directory(image_headers)?;
        if root_rva == 0 {
            return None;
        }
        let opt_off = pe32p_optional_header_offset(image_headers)?;
        let pe_off = opt_off.checked_sub(PE_SECTION_TABLE_PREFIX)?;
        let section_count = usize::from(read_u16_at(
            image_headers,
            pe_off.checked_add(COFF_SECTION_COUNT_OFF)?,
        )?);
        let opt_size = usize::from(read_u16_at(
            image_headers,
            pe_off.checked_add(COFF_OPTIONAL_SIZE_OFF)?,
        )?);
        let table_off = opt_off.checked_add(opt_size)?;
        for index in 0..section_count {
            let entry = table_off.checked_add(index.checked_mul(SECTION_ENTRY_SIZE)?)?;
            let va = read_u32_at(
                image_headers,
                entry.checked_add(SECTION_VIRTUAL_ADDRESS_OFF)?,
            )?;
            let raw_size = read_u32_at(image_headers, entry.checked_add(SECTION_RAW_SIZE_OFF)?)?;
            let virtual_size =
                read_u32_at(image_headers, entry.checked_add(SECTION_VIRTUAL_SIZE_OFF)?)?;
            // A section's RVA span is its virtual size, but the loader only
            // guarantees the raw bytes; the larger of the two bounds the tree
            // for both a file-backed and an image-backed input.
            let span = virtual_size.max(raw_size);
            if root_rva >= va && root_rva < va.checked_add(span)? {
                return Some(Self {
                    rva: va,
                    raw_size: raw_size.min(MAX_RESOURCE_SECTION),
                    root_rva,
                });
            }
        }
        None
    }
}

/// Walk the resource tree in `rsrc` for `(type_key, name_key)`.
///
/// `rsrc` is the section `section` describes (`section.raw_size` bytes read at
/// `section.rva`), and `ui_language` is the LANGID of the language chain
/// (see the module docs).
///
/// # Errors
///
/// [`ResourceMissing`] names which level of the walk failed, so the caller can
/// report the matching Win32 error.
pub fn find(
    rsrc: &[u8],
    section: &ResourceSection,
    type_key: ResourceKey<'_>,
    name_key: ResourceKey<'_>,
    ui_language: u32,
) -> Result<ResourceLocation, ResourceMissing> {
    let root_off = usize::try_from(
        section
            .root_rva
            .checked_sub(section.rva)
            .ok_or(ResourceMissing::Type)?,
    )
    .map_err(|_| ResourceMissing::Type)?;
    Walker {
        bytes: rsrc,
        root_off,
    }
    .lookup(type_key, name_key, ui_language)
}

/// The resource directory tree of one section, in directory-relative offsets.
struct Walker<'a> {
    /// Section bytes (index 0 is `ResourceSection::rva`).
    bytes: &'a [u8],
    /// Index of the root directory inside `bytes`.
    root_off: usize,
}

impl<'a> Walker<'a> {
    /// Resolve a directory entry field: its offset is relative to the root
    /// directory, not to the section start.
    fn target(&self, field: u32) -> Option<usize> {
        let rel = usize::try_from(field & RESOURCE_ENTRY_OFFSET_MASK).ok()?;
        self.root_off.checked_add(rel)
    }

    /// Entry count of the directory at `dir_off`.
    ///
    /// The count comes from the directory header and is never trusted on its
    /// own: [`Self::entry`] bounds every read, so a garbage count yields a
    /// short directory, not a whole-section scan.
    fn entry_count(&self, dir_off: usize) -> Option<usize> {
        let named = read_u16_at(self.bytes, dir_off.checked_add(DIR_NAMED_ENTRIES_OFF)?)?;
        let by_id = read_u16_at(self.bytes, dir_off.checked_add(DIR_ID_ENTRIES_OFF)?)?;
        usize::from(named).checked_add(usize::from(by_id))
    }

    /// The `(Name, OffsetToData)` pair of entry `index`, named entries first.
    fn entry(&self, dir_off: usize, index: usize) -> Option<(u32, u32)> {
        let entry_off = dir_off
            .checked_add(DIR_HEADER_SIZE)?
            .checked_add(index.checked_mul(DIR_ENTRY_SIZE)?)?;
        Some((
            read_u32_at(self.bytes, entry_off)?,
            read_u32_at(self.bytes, entry_off.checked_add(ENTRY_DATA_OFF)?)?,
        ))
    }

    /// Locate the directory entry naming `key`; yields its `OffsetToData`.
    fn find_entry(&self, dir_off: usize, key: ResourceKey<'_>) -> Option<u32> {
        let count = self.entry_count(dir_off)?;
        for index in 0..count {
            let Some((name, data)) = self.entry(dir_off, index) else {
                break;
            };
            if self.matches(name, key) {
                return Some(data);
            }
        }
        None
    }

    /// Whether an entry's `Name` field names `key`.
    fn matches(&self, name_field: u32, key: ResourceKey<'_>) -> bool {
        match key {
            ResourceKey::Id(id) => {
                name_field & RESOURCE_ENTRY_HIGH_BIT == 0 && name_field & 0xFFFF == u32::from(id)
            }
            ResourceKey::Name(want) => self
                .directory_string(name_field)
                .is_some_and(|name| name.eq_ignore_ascii_case(want)),
        }
    }

    /// The `IMAGE_RESOURCE_DIR_STRING_U` an entry's `Name` field points at.
    ///
    /// `None` for a numeric name (no high bit) and for a string whose length
    /// exceeds [`MAX_STRING_WORDS`] — the same cap the template parsers apply,
    /// so a hostile length cannot force a large allocation here either.
    fn directory_string(&self, name_field: u32) -> Option<String> {
        if name_field & RESOURCE_ENTRY_HIGH_BIT == 0 {
            return None;
        }
        let off = self.target(name_field)?;
        let unit_count = usize::from(read_u16_at(self.bytes, off)?);
        if unit_count > MAX_STRING_WORDS {
            return None;
        }
        let start = off.checked_add(DIR_STRING_PREFIX)?;
        let body = self
            .bytes
            .get(start..start.checked_add(unit_count.checked_mul(2)?)?)?;
        Some(utf16_to_string(units_of(body)))
    }

    /// The three-level walk: type → name → language → data entry.
    fn lookup(
        &self,
        type_key: ResourceKey<'_>,
        name_key: ResourceKey<'_>,
        ui_language: u32,
    ) -> Result<ResourceLocation, ResourceMissing> {
        let type_entry = self
            .find_entry(self.root_off, type_key)
            .ok_or(ResourceMissing::Type)?;
        // The type level must point at the name level's directory; an entry
        // that names a data entry directly has no name level at all.
        let type_dir = (type_entry & RESOURCE_ENTRY_HIGH_BIT != 0)
            .then(|| self.target(type_entry))
            .flatten()
            .ok_or(ResourceMissing::Type)?;

        let name_entry = self
            .find_entry(type_dir, name_key)
            .ok_or(ResourceMissing::Name)?;
        let (langid, leaf_off) = self
            .language_leaf(name_entry, ui_language)
            .ok_or(ResourceMissing::Data)?;

        let data_off = self.target(leaf_off).ok_or(ResourceMissing::Data)?;
        let data_rva = read_u32_at(self.bytes, data_off).ok_or(ResourceMissing::Data)?;
        let size = read_u32_at(
            self.bytes,
            data_off
                .checked_add(DATA_ENTRY_SIZE_OFF)
                .ok_or(ResourceMissing::Data)?,
        )
        .ok_or(ResourceMissing::Data)?;
        let codepage = read_u32_at(
            self.bytes,
            data_off
                .checked_add(DATA_ENTRY_CODEPAGE_OFF)
                .ok_or(ResourceMissing::Data)?,
        )
        .ok_or(ResourceMissing::Data)?;

        Ok(ResourceLocation {
            data_rva,
            size,
            codepage,
            langid,
        })
    }

    /// The language block of a name-level entry, chosen by the fallback chain.
    ///
    /// A single-language resource names its data entry directly (no language
    /// directory): that leaf is `LANG_NEUTRAL`.
    fn language_leaf(&self, entry: u32, ui_language: u32) -> Option<(u16, u32)> {
        if entry & RESOURCE_ENTRY_HIGH_BIT == 0 {
            return Some((LANGID_NEUTRAL, entry));
        }
        let dir_off = self.target(entry)?;
        let exact = u16::try_from(ui_language & 0xFFFF).ok();
        let primary = u16::try_from(ui_language & 0xFF).ok();

        let mut first: Option<(u16, u32)> = None;
        let mut neutral_form: Option<(u16, u32)> = None;
        let mut neutral: Option<(u16, u32)> = None;
        let mut en_us: Option<(u16, u32)> = None;

        let count = self.entry_count(dir_off)?;
        for index in 0..count {
            let Some((key, leaf)) = self.entry(dir_off, index) else {
                break;
            };
            // A named language key is not a LANGID; it can only be reached by
            // the first-block fallback.
            if key & RESOURCE_ENTRY_HIGH_BIT != 0 {
                continue;
            }
            let Ok(langid) = u16::try_from(key & 0xFFFF) else {
                continue;
            };
            if Some(langid) == exact {
                return Some((langid, leaf));
            }
            if first.is_none() {
                first = Some((langid, leaf));
            }
            if neutral_form.is_none() && Some(langid) == primary {
                neutral_form = Some((langid, leaf));
            }
            if neutral.is_none() && langid == LANGID_NEUTRAL {
                neutral = Some((langid, leaf));
            }
            if en_us.is_none() && langid == LANGID_EN_US {
                en_us = Some((langid, leaf));
            }
        }
        neutral_form.or(neutral).or(en_us).or(first)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::resources::common::test_util::{put_u16, put_u32};

    /// RVA the synthetic section claims. The walker only does relative
    /// arithmetic, so any value exercises the rebasing.
    const SECTION_RVA: u32 = 0x1000;
    /// Offset of the synthetic root directory (nonzero, so the walker's
    /// rebasing is exercised rather than assumed).
    const ROOT_OFF: u32 = 0x10;
    /// Where the synthetic data entries start.
    const DATA_OFF: u32 = 0x100;
    /// Where the synthetic resource name string lives.
    const NAME_STRING_OFF: usize = 0x200;

    fn pad_to(buf: &mut Vec<u8>, off: usize) {
        while buf.len() < off {
            buf.push(0);
        }
        assert_eq!(buf.len(), off, "synthetic layout overran its offsets");
    }

    /// Emit an `IMAGE_RESOURCE_DIRECTORY` with `entries` (`(Name, OffsetToData)`).
    fn push_dir(buf: &mut Vec<u8>, named: u16, entries: &[(u32, u32)]) {
        put_u32(buf, 0); // characteristics
        put_u32(buf, 0); // timestamp
        put_u16(buf, 0); // major version
        put_u16(buf, 0); // minor version
        put_u16(buf, named);
        put_u16(
            buf,
            u16::try_from(entries.len() - usize::from(named)).expect("id entry count"),
        );
        for (name, data) in entries {
            put_u32(buf, *name);
            put_u32(buf, *data);
        }
    }

    /// Directory offset of `off` relative to the root directory, with the
    /// "target is a directory" bit set.
    fn subdir(off: u32) -> u32 {
        RESOURCE_ENTRY_HIGH_BIT | (off - ROOT_OFF)
    }

    /// A section holding one `RT_DIALOG` (type 5) template reachable by `name`
    /// (a numeric id, or [`RESOURCE_ENTRY_HIGH_BIT`] for the named "OPEN"
    /// resource) with one language block per `langs` entry.
    fn section_with(name: u32, langs: &[u16]) -> (Vec<u8>, ResourceSection) {
        let name_entry = if name & RESOURCE_ENTRY_HIGH_BIT == 0 {
            name
        } else {
            RESOURCE_ENTRY_HIGH_BIT | (NAME_STRING_OFF as u32 - ROOT_OFF)
        };
        let mut buf: Vec<u8> = Vec::new();

        // Root directory: one type entry (RT_DIALOG) → type directory @0x30.
        pad_to(&mut buf, ROOT_OFF as usize);
        push_dir(
            &mut buf,
            0,
            &[(u32::from(super::super::common::RT_DIALOG), subdir(0x30))],
        );
        // Type directory: the template name → language directory @0x50.
        pad_to(&mut buf, 0x30);
        push_dir(
            &mut buf,
            u16::from(name & RESOURCE_ENTRY_HIGH_BIT != 0),
            &[(name_entry, subdir(0x50))],
        );
        // Language directory: one data entry per LANGID.
        pad_to(&mut buf, 0x50);
        let lang_entries: Vec<(u32, u32)> = langs
            .iter()
            .enumerate()
            .map(|(index, lang)| {
                let data_off = DATA_OFF + u32::try_from(index).expect("index") * 16;
                (u32::from(*lang), data_off - ROOT_OFF)
            })
            .collect();
        push_dir(&mut buf, 0, &lang_entries);
        // Data entries: payload RVA + size, deliberately larger than the
        // section buffer (the walker reports the RVA, it never reads it).
        for index in 0..langs.len() {
            pad_to(&mut buf, DATA_OFF as usize + index * 16);
            put_u32(
                &mut buf,
                SECTION_RVA + 0x1800 + u32::try_from(index * 16).expect("rva"),
            );
            put_u32(&mut buf, 4); // size
            put_u32(&mut buf, 0); // codepage
            put_u32(&mut buf, 0); // reserved
        }

        // The resource name string sits past every directory and data entry.
        if name & RESOURCE_ENTRY_HIGH_BIT != 0 {
            pad_to(&mut buf, NAME_STRING_OFF);
            put_u16(&mut buf, 4);
            for unit in "OPEN".encode_utf16() {
                put_u16(&mut buf, unit);
            }
        }
        let raw_size = u32::try_from(buf.len()).expect("size fits");
        let section = ResourceSection {
            rva: SECTION_RVA,
            raw_size,
            root_rva: SECTION_RVA + ROOT_OFF,
        };
        (buf, section)
    }

    /// Payload RVA of the language block at `index` of the two-language
    /// fixture below.
    fn payload_rva(index: u32) -> u32 {
        SECTION_RVA + 0x1800 + index * 16
    }

    /// Named "OPEN" resource with a German block first and an en-US block
    /// second — directory order matters to the fallback chain.
    fn two_language_named() -> (Vec<u8>, ResourceSection) {
        section_with(RESOURCE_ENTRY_HIGH_BIT, &[0x0007, 0x0409])
    }

    #[test]
    fn finds_a_template_by_numeric_id() {
        let (buf, section) = section_with(0x0100, &[0x0409]);
        let location = find(
            &buf,
            &section,
            ResourceKey::Id(5),
            ResourceKey::Id(0x0100),
            0x0409,
        )
        .expect("numeric id is found");
        assert_eq!(location.size, 4);
        assert_eq!(location.codepage, 0);
        assert_eq!(location.langid, 0x0409);
        assert_eq!(location.data_rva, payload_rva(0));
    }

    #[test]
    fn finds_a_named_template_case_insensitively() {
        // The resource is named "OPEN"; FindResource compares names
        // case-insensitively, so a lowercase lookup must hit.
        let (buf, section) = two_language_named();
        let location = find(
            &buf,
            &section,
            ResourceKey::Id(5),
            ResourceKey::Name("open"),
            0x0409,
        )
        .expect("named resource is found");
        assert_eq!(location.size, 4);
    }

    #[test]
    fn language_chain_picks_exact_then_neutral_then_first() {
        let (buf, section) = two_language_named();
        let hit = |ui_language: u32| {
            find(
                &buf,
                &section,
                ResourceKey::Id(5),
                ResourceKey::Name("OPEN"),
                ui_language,
            )
            .expect("language block")
        };
        // Exact LANGID: the en-US block, even though German comes first.
        assert_eq!(hit(0x0409).langid, 0x0409);
        assert_eq!(hit(0x0409).data_rva, payload_rva(1));
        // No block for the exact locale, but the neutral form of the primary
        // language (German 0x0007) is present.
        assert_eq!(hit(0x0407).langid, 0x0007);
        assert_eq!(hit(0x0407).data_rva, payload_rva(0));
        // A locale with no block of its own still prefers en-US over the
        // first block in directory order.
        assert_eq!(hit(0x0416).langid, 0x0409);
        // Without an en-US block, the first block wins.
        let (buf, section) = section_with(RESOURCE_ENTRY_HIGH_BIT, &[0x0007, 0x040c]);
        assert_eq!(
            find(
                &buf,
                &section,
                ResourceKey::Id(5),
                ResourceKey::Name("OPEN"),
                0x0416
            )
            .expect("first block")
            .langid,
            0x0007
        );
    }

    #[test]
    fn missing_name_and_missing_type_are_distinct() {
        let (buf, section) = section_with(0x0100, &[0x0409]);
        assert_eq!(
            find(
                &buf,
                &section,
                ResourceKey::Id(5),
                ResourceKey::Id(0x0101),
                0x0409
            ),
            Err(ResourceMissing::Name)
        );
        assert_eq!(
            find(
                &buf,
                &section,
                ResourceKey::Id(16),
                ResourceKey::Id(0x0100),
                0x0409
            ),
            Err(ResourceMissing::Type)
        );
    }

    #[test]
    fn empty_or_truncated_section_finds_nothing() {
        let section = ResourceSection {
            rva: SECTION_RVA,
            raw_size: 0,
            root_rva: SECTION_RVA,
        };
        assert_eq!(
            find(
                &[],
                &section,
                ResourceKey::Id(5),
                ResourceKey::Id(1),
                0x0409
            ),
            Err(ResourceMissing::Type)
        );
        // A root directory header whose first entry is cut off.
        let (buf, _) = section_with(0x0100, &[0x0409]);
        let truncated = buf.get(..ROOT_OFF as usize + 16).expect("prefix");
        let section = ResourceSection {
            rva: SECTION_RVA,
            raw_size: u32::try_from(truncated.len()).expect("len"),
            root_rva: SECTION_RVA + ROOT_OFF,
        };
        assert_eq!(
            find(
                truncated,
                &section,
                ResourceKey::Id(5),
                ResourceKey::Id(0x0100),
                0x0409
            ),
            Err(ResourceMissing::Type)
        );
    }

    #[test]
    fn root_rva_before_section_is_a_type_miss() {
        let (buf, section) = section_with(0x0100, &[0x0409]);
        let broken = ResourceSection {
            root_rva: SECTION_RVA - 1,
            ..section
        };
        assert_eq!(
            find(
                &buf,
                &broken,
                ResourceKey::Id(5),
                ResourceKey::Id(0x0100),
                0x0409
            ),
            Err(ResourceMissing::Type)
        );
    }
}
