//! Shared resource-tree walk and low-level byte readers.
//!
//! The `.rsrc` section stores resources as a three-level
//! `IMAGE_RESOURCE_DIRECTORY` tree (type → template id → language) with
//! `IMAGE_RESOURCE_DATA_ENTRY` leaves. This module locates the root directory,
//! descends the tree, and hands each data leaf to a per-type template parser
//! (`super::dialog`, `super::menu`, `super::string`, `super::accel`). The
//! type-id constants and the `read_*` helpers are shared by every parser.

use crate::PeSectionMap;

/// Type id of `RT_DIALOG` resources in the resource directory (`winuser.h`:
/// `MAKEINTRESOURCE(5)`; 16 is `RT_VERSION`).
pub(crate) const RT_DIALOG: u16 = 5;

/// Type id of `RT_MENU` resources in the resource directory
/// (`MAKEINTRESOURCE(4)`). `RT_MENUEX` (11) is the extended variant and is
/// not parsed.
pub(crate) const RT_MENU: u16 = 4;

/// Type id of `RT_STRING` resources in the resource directory
/// (`MAKEINTRESOURCE(6)`).
pub(crate) const RT_STRING: u16 = 6;

/// Type id of `RT_ACCELERATOR` resources in the resource directory
/// (`MAKEINTRESOURCE(9)`).
pub(crate) const RT_ACCELERATOR: u16 = 9;

/// Type id of `RT_VERSION` resources in the resource directory
/// (`MAKEINTRESOURCE(16)`; the version resource is the `VS_VERSION_INFO`
/// tree — see `super::version`).
pub(crate) const RT_VERSION: u16 = 16;

/// `IMAGE_SCN_CNT_INITIALIZED_DATA` (used to spot a resource-like section).
const IMAGE_SCN_CNT_INITIALIZED_DATA: u32 = 0x0000_0040;

/// High bit of a resource directory entry's `Name` / `OffsetToData` field.
///
/// On `Name` it is `IMAGE_RESOURCE_NAME_IS_STRING` (the name is a string);
/// on `OffsetToData` it is `IMAGE_RESOURCE_DATA_IS_DIRECTORY` (the target is
/// a subdirectory). Both constants are `0x80000000` in the PE spec.
pub(crate) const RESOURCE_ENTRY_HIGH_BIT: u32 = 0x8000_0000;

/// Mask stripping the high bit from an `OffsetToData` field, leaving the
/// offset relative to the resource root directory.
pub(crate) const RESOURCE_ENTRY_OFFSET_MASK: u32 = 0x7FFF_FFFF;

/// `IMAGE_NT_OPTIONAL_HDR64_MAGIC` — PE32+ optional-header magic.
const IMAGE_NT_OPTIONAL_HDR64_MAGIC: u16 = 0x20B;

/// DOS header `e_lfanew` field offset (points at the `PE\0\0` signature).
const E_LFANEW_OFFSET: usize = 0x3C;

/// The `PE\0\0` signature DWORD at `e_lfanew` (`IMAGE_NT_SIGNATURE`).
const PE_SIGNATURE: &[u8] = b"PE\0\0";

/// Byte size of the `PE\0\0` signature (one DWORD).
const PE_SIGNATURE_SIZE: usize = 4;

/// `IMAGE_SIZEOF_FILE_HEADER` — COFF file-header size (optional header follows).
const IMAGE_SIZEOF_FILE_HEADER: usize = 20;

/// PE32+ optional header: offset of `NumberOfRvaAndSizes` (4 bytes before
/// the data-directory table).
const PE32P_OPT_NUM_RVA_AND_SIZES_OFF: usize = 108;

/// PE32+ optional header: offset of the data-directory table.
const PE32P_OPT_DATA_DIRECTORY_OFF: usize = 112;

/// `IMAGE_DIRECTORY_ENTRY_RESOURCE` — index of the resource data directory.
const IMAGE_DIRECTORY_ENTRY_RESOURCE: u32 = 2;

/// Size of one `IMAGE_DATA_DIRECTORY` entry (8 bytes: `VirtualAddress` +
/// `Size`).
const IMAGE_DATA_DIRECTORY_SIZE: usize = 8;

/// `IMAGE_RESOURCE_DIRECTORY::NumberOfNamedEntries` — field offset.
const RESOURCE_DIR_NAMED_ENTRIES_OFF: usize = 12;

/// `IMAGE_RESOURCE_DIRECTORY::NumberOfIdEntries` — field offset.
const RESOURCE_DIR_ID_ENTRIES_OFF: usize = 14;

/// Byte size of the fixed `IMAGE_RESOURCE_DIRECTORY` header (16 bytes); the
/// directory entries follow immediately.
const RESOURCE_DIR_HEADER_SIZE: usize = 16;

/// Stride of one `IMAGE_RESOURCE_DIRECTORY_ENTRY` (8 bytes: `Name` +
/// `OffsetToData`).
const RESOURCE_DIR_ENTRY_SIZE: usize = 8;

/// `IMAGE_RESOURCE_DATA_ENTRY::Size` — field offset (4 bytes past the data
/// RVA).
const RESOURCE_DATA_ENTRY_SIZE_OFF: usize = 4;

/// Marker word for ordinal template fields (dialog menus/classes/titles and
/// item classes): a `0xFFFF` word means the next WORD is an ordinal.
pub(crate) const ORDINAL_MARKER: u16 = 0xFFFF;

/// Safety cap: dialog/menu/string-table strings arrive as length-prefixed
/// bytes from a possibly hostile PE, and a corrupt prefix or a missing NUL
/// terminator must not force unbounded parse-time allocation. 4096 UTF-16
/// words (8 KiB) bounds the scan while sitting far above any realistic field
/// string.
pub(crate) const MAX_STRING_WORDS: usize = 4096;

/// Resource name of a directory entry: an id, or a named (string) resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResourceName {
    /// Numeric resource id (name level of `RT_DIALOG` templates).
    Id(u16),
    /// Named resource (high bit set in the entry's `Name` field).
    Named,
}

/// Directory contents of an `IMAGE_RESOURCE_DIRECTORY`.
struct ResourceDir {
    /// `(Name, OffsetToData)` pairs, named entries first.
    entries: Vec<(u32, u32)>,
}

/// A located resource tree: image, section map, root directory position, and
/// the extent every directory entry must lie inside.
///
/// One value per image, so a caller that wants several resource types
/// ([`Self::parse_type`] called repeatedly, or [`parse_resource_bundle`]) resolves the
/// optional header and the section table once instead of once per type.
pub(crate) struct ResourceTree<'a, 's> {
    image: &'a [u8],
    sections: &'s [PeSectionMap],
    root_rva: u32,
    root_off: usize,
    /// File offset one past the section that holds the resource tree.
    ///
    /// Arms the walk against a directory header whose entry count is garbage:
    /// entries are read only while they fit inside the section that holds the
    /// root directory (`image.len()` when the root is not inside any section),
    /// so a corrupt count cannot make one directory read scan the whole image.
    extent_end: usize,
}

impl<'a, 's> ResourceTree<'a, 's> {
    /// Locate the resource tree of `image`.
    ///
    /// `None` when the image carries no resource directory at all.
    pub(crate) fn new(image: &'a [u8], sections: &'s [PeSectionMap]) -> Option<Self> {
        let root_rva = resource_root_rva(image, sections)?;
        let root_off = rva_to_file(image, sections, root_rva)?;
        let extent_end = section_file_end(sections, root_rva).unwrap_or(image.len());
        Some(Self {
            image,
            sections,
            root_rva,
            root_off,
            extent_end,
        })
    }

    /// Resolve a directory entry to a file offset.
    ///
    /// Entry offsets are relative to the root resource directory (PE spec), so
    /// they are rebased onto the root RVA and re-mapped through the section
    /// map.
    fn entry_target(&self, entry_off: u32) -> Option<usize> {
        let rel = entry_off & RESOURCE_ENTRY_OFFSET_MASK;
        let rva = self.root_rva.checked_add(rel)?;
        rva_to_file(self.image, self.sections, rva)
    }

    /// Parse every resource of `type_id`, applying `parse_template` to each
    /// data leaf.
    ///
    /// Missing or malformed resource data yields an empty `Vec`; this never
    /// fails the caller.
    pub(crate) fn parse_type<T>(
        &self,
        type_id: u16,
        parse_template: fn(u16, u16, &[u8]) -> Option<T>,
    ) -> Vec<T> {
        let mut out = Vec::new();
        self.walk_leaves(type_id, |template_id, lang, bytes| {
            if let Some(template) = parse_template(template_id, lang, bytes) {
                out.push(template);
            }
        });
        out
    }

    /// Hand every data leaf of `type_id` to `visit`, without materialising the
    /// templates.
    ///
    /// The leaf slice borrows the image, so a caller that can decide from it
    /// (an icon id, say) never copies the payload.
    pub(crate) fn walk_leaves<F>(&self, type_id: u16, mut visit: F)
    where
        F: FnMut(u16, u16, &'a [u8]),
    {
        let Some(root) = self.read_dir(self.root_off) else {
            return;
        };
        for (type_name, type_off) in root.entries {
            if !matches!(
                self.resource_name(type_name),
                Some(ResourceName::Id(id)) if id == type_id
            ) {
                continue;
            }
            // The type level must point at a subdirectory (the template-id level).
            if (type_off & RESOURCE_ENTRY_HIGH_BIT) == 0 {
                continue;
            }
            let Some(type_dir_off) = self.entry_target(type_off) else {
                continue;
            };
            let Some(type_dir) = self.read_dir(type_dir_off) else {
                continue;
            };
            for (id_name, id_off) in type_dir.entries {
                let template_id = match self.resource_name(id_name) {
                    Some(ResourceName::Id(id)) => id,
                    // A named template has no id addressable by id-lookup APIs.
                    _ => 0,
                };
                self.collect_language_leaves(template_id, id_off, &mut visit);
            }
        }
    }

    /// Collect the templates of a template-id level entry.
    ///
    /// The entry either points directly at an `IMAGE_RESOURCE_DATA_ENTRY`
    /// (single language) or at a language subdirectory whose leaves are data
    /// entries. The language-level directory entry's **key** is the LANGID
    /// (e.g. `0x0007` German, `0x0409` en-US); it becomes the template's
    /// `lang` field.
    fn collect_language_leaves<F>(&self, template_id: u16, entry_off: u32, visit: &mut F)
    where
        F: FnMut(u16, u16, &'a [u8]),
    {
        if (entry_off & RESOURCE_ENTRY_HIGH_BIT) != 0 {
            let Some(dir_off) = self.entry_target(entry_off) else {
                return;
            };
            let Some(dir) = self.read_dir(dir_off) else {
                return;
            };
            for (lang_name, leaf_off) in dir.entries {
                // A named key has no numeric language id; treat it as unknown.
                let lang = match self.resource_name(lang_name) {
                    Some(ResourceName::Id(id)) => id,
                    _ => 0,
                };
                self.push_leaf(template_id, lang, leaf_off, visit);
            }
        } else {
            // No language directory: a single data entry with unknown language.
            self.push_leaf(template_id, 0, entry_off, visit);
        }
    }

    /// Read one `IMAGE_RESOURCE_DATA_ENTRY` leaf and hand its bytes to `visit`.
    fn push_leaf<F>(&self, template_id: u16, lang: u16, leaf_off: u32, visit: &mut F)
    where
        F: FnMut(u16, u16, &'a [u8]),
    {
        let Some((data_rva, data_size)) = self.read_data_entry(leaf_off) else {
            return;
        };
        let Some(tpl_off) = rva_to_file(self.image, self.sections, data_rva) else {
            return;
        };
        let Some(len) = usize::try_from(data_size).ok() else {
            return;
        };
        let Some(end) = tpl_off.checked_add(len) else {
            return;
        };
        let Some(tpl_bytes) = self.image.get(tpl_off..end) else {
            return;
        };
        visit(template_id, lang, tpl_bytes);
    }

    /// Read the `(data RVA, size)` pair of an `IMAGE_RESOURCE_DATA_ENTRY`.
    fn read_data_entry(&self, entry_off: u32) -> Option<(u32, u32)> {
        let off = self.entry_target(entry_off)?;
        let data_rva = read_u32_at(self.image, off)?;
        let size = read_u32_at(self.image, off.checked_add(RESOURCE_DATA_ENTRY_SIZE_OFF)?)?;
        Some((data_rva, size))
    }

    /// Read an `IMAGE_RESOURCE_DIRECTORY` at file offset `off`.
    ///
    /// The entry count comes from the directory header, so it is bounded by
    /// what can physically fit between `off` and the end of the section that
    /// holds the resource tree — a garbage count yields a short read, never a
    /// whole-image scan.
    fn read_dir(&self, off: usize) -> Option<ResourceDir> {
        // Fixed 16-byte header: Characteristics, TimeDateStamp, MajorVersion,
        // MinorVersion, NumberOfNamedEntries, NumberOfIdEntries.
        let named = read_u16_at(self.image, off.checked_add(RESOURCE_DIR_NAMED_ENTRIES_OFF)?)?;
        let by_id = read_u16_at(self.image, off.checked_add(RESOURCE_DIR_ID_ENTRIES_OFF)?)?;
        let total = usize::from(named).checked_add(usize::from(by_id))?;
        let base = off.checked_add(RESOURCE_DIR_HEADER_SIZE)?;
        let room = self
            .extent_end
            .checked_sub(base)?
            .checked_div(RESOURCE_DIR_ENTRY_SIZE)?;
        let count = total.min(room);
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let entry_off = base.checked_add(i.checked_mul(RESOURCE_DIR_ENTRY_SIZE)?)?;
            entries.push((
                read_u32_at(self.image, entry_off)?,
                read_u32_at(self.image, entry_off.checked_add(4)?)?,
            ));
        }
        Some(ResourceDir { entries })
    }

    /// Classify a directory entry's `Name` field. Named resources carry a
    /// `IMAGE_RESOURCE_DIR_STRING_U` (WORD length + UTF-16 chars) whose offset
    /// is relative to the root directory.
    fn resource_name(&self, name: u32) -> Option<ResourceName> {
        if (name & RESOURCE_ENTRY_HIGH_BIT) != 0 {
            // Bounds-check the name string without building it (only ids matter).
            let off = self.entry_target(name)?;
            let unit_count = read_u16_at(self.image, off)?;
            off.checked_add(2)?
                .checked_add(usize::from(unit_count).checked_mul(2)?)?;
            Some(ResourceName::Named)
        } else {
            Some(ResourceName::Id(u16::try_from(name & 0xFFFF).ok()?))
        }
    }
}

/// Parse every resource of `type_id` in `image`, applying `parse_template` to
/// each data leaf.
///
/// `sections` is the section map (see [`crate::PeMapPlan::sections`]).
/// Missing or malformed resource data yields an empty `Vec`; this function
/// never fails the caller.
pub(crate) fn parse_resource_type<T>(
    image: &[u8],
    sections: &[PeSectionMap],
    type_id: u16,
    parse_template: fn(u16, u16, &[u8]) -> Option<T>,
) -> Vec<T> {
    match ResourceTree::new(image, sections) {
        Some(tree) => tree.parse_type(type_id, parse_template),
        None => Vec::new(),
    }
}

/// The id and the bytes of every resource of `type_id`, in directory order. A
/// named one has the id 0.
#[must_use]
pub fn resource_payloads<'a>(
    image: &'a [u8],
    sections: &[PeSectionMap],
    type_id: u16,
) -> Vec<(u16, &'a [u8])> {
    let mut found = Vec::new();
    if let Some(tree) = ResourceTree::new(image, sections) {
        tree.walk_leaves(type_id, |id, _, bytes| found.push((id, bytes)));
    }
    found
}

/// The template tables the module loader caches, read in one descent.
///
/// The main module hands all four to `WinApiState` at session start; four
/// separate [`parse_resource_type`] calls would each re-resolve the optional
/// header, the section table, and the root directory.
pub struct ResourceBundle {
    /// `RT_DIALOG` templates.
    pub dialogs: Vec<super::dialog::DialogTemplate>,
    /// `RT_MENU` templates.
    pub menus: Vec<super::menu::MenuTemplate>,
    /// `RT_STRING` blocks.
    pub strings: Vec<super::string::StringBlock>,
    /// `RT_ACCELERATOR` tables.
    pub accelerators: Vec<super::accel::AccelTemplate>,
}

/// Read every cached template table of `image` in one descent.
///
/// `sections` is the section map (see [`crate::PeMapPlan::sections`]). An image
/// with no resource directory yields four empty tables.
#[must_use]
pub fn parse_resource_bundle(image: &[u8], sections: &[PeSectionMap]) -> ResourceBundle {
    let Some(tree) = ResourceTree::new(image, sections) else {
        return ResourceBundle {
            dialogs: Vec::new(),
            menus: Vec::new(),
            strings: Vec::new(),
            accelerators: Vec::new(),
        };
    };
    ResourceBundle {
        dialogs: tree.parse_type(RT_DIALOG, super::dialog::parse_dialog_template),
        menus: tree.parse_type(RT_MENU, super::menu::parse_menu_template),
        strings: tree.parse_type(RT_STRING, super::string::parse_string_block),
        accelerators: tree.parse_type(RT_ACCELERATOR, super::accel::parse_accel_table),
    }
}

/// Locate the root resource directory RVA.
///
/// The optional-header data directory is authoritative (PE spec) — including
/// when it says *zero*, which means the image has no resources. The
/// section-name heuristics are only consulted when the optional header carries
/// no resource directory entry at all (a truncated `NumberOfRvaAndSizes`), so a
/// normal resource-less image is not walked through a guessed section: that
/// guess lands mid-data, and the directory header read there declares an arbi-
/// trary entry count that once cost a full-image scan per resource type.
fn resource_root_rva(image: &[u8], sections: &[PeSectionMap]) -> Option<u32> {
    match pe_resource_directory(image) {
        Some(root_rva) => (root_rva != 0).then_some(root_rva),
        None => resource_section_rva(sections),
    }
}

/// File offset of the PE32+ optional header in `image`.
///
/// Verified through all three of the DOS header's `e_lfanew`, the `PE\0\0`
/// signature and the optional-header magic, which is what every reader of the
/// optional header or the section table below needs first.
pub(crate) fn pe32p_optional_header_offset(image: &[u8]) -> Option<usize> {
    // `e_lfanew` is the offset *of* the signature, not four bytes before it.
    let pe_off = usize::try_from(read_u32_at(image, E_LFANEW_OFFSET)?).ok()?;
    let sig_end = pe_off.checked_add(PE_SIGNATURE_SIZE)?;
    if image.get(pe_off..sig_end) != Some(PE_SIGNATURE) {
        return None;
    }
    // The optional header starts after the signature and the COFF header.
    let opt_off = pe_off
        .checked_add(PE_SIGNATURE_SIZE)?
        .checked_add(IMAGE_SIZEOF_FILE_HEADER)?;
    // PE32+ only; PE32 (0x10B) is rejected by WIE and has different offsets.
    (read_u16_at(image, opt_off)? == IMAGE_NT_OPTIONAL_HDR64_MAGIC).then_some(opt_off)
}

/// Read `IMAGE_DIRECTORY_ENTRY_RESOURCE` (directory index 2) from the
/// optional header of the PE in `image`.
///
/// `Some(0)` is a well-formed image that declares no resources; `None` means
/// the header itself could not be read that far.
pub(crate) fn pe_resource_directory(image: &[u8]) -> Option<u32> {
    let opt_off = pe32p_optional_header_offset(image)?;
    // NumberOfRvaAndSizes sits 4 bytes before the directory table; the
    // resource directory is index 2 (16 bytes into the table).
    let num_dirs = read_u32_at(image, opt_off.checked_add(PE32P_OPT_NUM_RVA_AND_SIZES_OFF)?)?;
    if num_dirs <= IMAGE_DIRECTORY_ENTRY_RESOURCE {
        return None;
    }
    let dirs_off = opt_off.checked_add(PE32P_OPT_DATA_DIRECTORY_OFF)?;
    let dir_entry_off = dirs_off.checked_add(
        usize::try_from(IMAGE_DIRECTORY_ENTRY_RESOURCE)
            .ok()?
            .checked_mul(IMAGE_DATA_DIRECTORY_SIZE)?,
    )?;
    read_u32_at(image, dir_entry_off)
}

/// File offset one past the section that maps `rva`, if any.
///
/// Bounds the resource walk: directory entries are read only while they lie
/// inside the section that holds the tree.
fn section_file_end(sections: &[PeSectionMap], rva: u32) -> Option<usize> {
    sections.iter().find_map(|sec| {
        let raw = crate::map_rva_in_section(
            u64::from(rva),
            sec.va,
            sec.virtual_size,
            sec.size_of_raw_data,
            sec.pointer_to_raw_data,
        )?;
        usize::try_from(raw).ok()?;
        usize::try_from(u64::from(sec.pointer_to_raw_data) + u64::from(sec.size_of_raw_data)).ok()
    })
}

/// Fallback root RVA: the `.rsrc` section, or an initialized+read (no-write)
/// section when no such name exists.
fn resource_section_rva(sections: &[PeSectionMap]) -> Option<u32> {
    for sec in sections {
        if sec.name.trim().eq_ignore_ascii_case(".rsrc") {
            return Some(sec.va);
        }
    }
    // Fallback profile of a `.rsrc`-like section: initialized data + read,
    // no write bit.
    const INIT_READ: u32 =
        IMAGE_SCN_CNT_INITIALIZED_DATA | crate::SectionCharacteristics::READ.bits();
    for sec in sections {
        let matches = sec.characteristics & INIT_READ == INIT_READ
            && sec.characteristics & crate::SectionCharacteristics::WRITE.bits() == 0;
        if matches {
            return Some(sec.va);
        }
    }
    None
}

/// Convert an RVA to a file offset via the section map.
///
/// Delegates the per-section extent mapping to [`crate::map_rva_in_section`]
/// (the same `max(virtual_size, raw_size)` logic as the loader's section-table
/// walk) and adds the image-bounds check the resource walker needs, since it
/// reads directly out of the file bytes.
fn rva_to_file(image: &[u8], sections: &[PeSectionMap], rva: u32) -> Option<usize> {
    let raw = sections.iter().find_map(|sec| {
        crate::map_rva_in_section(
            u64::from(rva),
            sec.va,
            sec.virtual_size,
            sec.size_of_raw_data,
            sec.pointer_to_raw_data,
        )
    })?;
    let off = usize::try_from(raw).ok()?;
    (off < image.len()).then_some(off)
}

/// Read `N` raw bytes at `pos` (bounds-checked), like [`crate::read_array`]
/// but returning `None` on any out-of-range read.
fn read_array_at<const N: usize>(bytes: &[u8], pos: usize) -> Option<[u8; N]> {
    crate::read_array::<N>(bytes, pos).ok()
}

pub(crate) fn read_u16_at(bytes: &[u8], pos: usize) -> Option<u16> {
    let raw = read_array_at::<2>(bytes, pos)?;
    Some(u16::from_le_bytes(raw))
}

pub(crate) fn read_u32_at(bytes: &[u8], pos: usize) -> Option<u32> {
    let raw = read_array_at::<4>(bytes, pos)?;
    Some(u32::from_le_bytes(raw))
}

pub(crate) fn read_i16_at(bytes: &[u8], pos: usize) -> Option<i16> {
    let raw = read_array_at::<2>(bytes, pos)?;
    Some(i16::from_le_bytes(raw))
}

/// Read a NUL-terminated UTF-16 string at `pos`.
///
/// `seed` supplies the first code unit when the caller already peeked it
/// (field starts are probed for the `0xFFFF` ordinal marker first). A `0`
/// seed is the empty field: a single NUL word, nothing more.
///
/// Two passes over the code units (measure, then decode straight into a
/// `String`) instead of pushing them into a scratch `Vec<u16>` first: every
/// dialog title, class, menu entry and string-table slot goes through here, and
/// the scratch vector made this the single most expensive operation in
/// template parsing — one allocation per string became two.
pub(crate) fn read_utf16_string(
    bytes: &[u8],
    pos: usize,
    seed: Option<u16>,
) -> Option<(String, usize)> {
    if seed == Some(0) {
        return Some((String::new(), pos.checked_add(2)?));
    }
    let body_start = if seed.is_some() {
        pos.checked_add(2)?
    } else {
        pos
    };
    let body = bytes.get(body_start..)?;
    let units = utf16_terminated_len(body)?;
    if usize::from(seed.is_some()).checked_add(units)? > MAX_STRING_WORDS {
        return None;
    }
    let body = body.get(..units.checked_mul(2)?)?;
    let value = utf16_to_string(seed.into_iter().chain(units_of(body)));
    let next = body_start
        .checked_add(units.checked_mul(2)?)?
        .checked_add(2)?;
    Some((value, next))
}

/// Count the code units before the NUL terminator in `body`.
///
/// `None` when the terminator is past the end of `body` (the condition that
/// made the old per-unit `read_u16_at` fail) or when the run exceeds
/// [`MAX_STRING_WORDS`] — the cap bounds the scan itself, not just the result.
fn utf16_terminated_len(body: &[u8]) -> Option<usize> {
    let (pairs, _) = body.as_chunks::<2>();
    let mut unit_count = 0usize;
    for pair in pairs {
        if *pair == [0, 0] {
            return Some(unit_count);
        }
        unit_count = unit_count.checked_add(1)?;
        if unit_count > MAX_STRING_WORDS {
            return None;
        }
    }
    None
}

/// Decode UTF-16 code units into a `String`, allocating once.
///
/// `char::decode_utf16` keeps surrogate pairs intact (a dialog title can carry
/// any BMP or astral text); an unpaired surrogate becomes `U+FFFD`, the same
/// replacement `String::from_utf16_lossy` produces.
pub(crate) fn utf16_to_string<I>(units: I) -> String
where
    I: IntoIterator<Item = u16>,
{
    let iter = units.into_iter();
    // Two bytes per unit covers the common case (Latin-1 and CJK are 1-2 and
    // 3); the hint is a lower bound, so a longer decode only grows the buffer.
    let mut out = String::with_capacity(iter.size_hint().0.saturating_mul(2));
    for decoded in char::decode_utf16(iter) {
        out.push(decoded.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    out
}

/// Iterate the little-endian code units of a UTF-16 byte run.
///
/// Chunked with `as_chunks`, so the two-byte read is an indexed pair rather
/// than two bounds-checked slice reads per unit; a trailing odd byte is not a
/// code unit and is ignored.
pub(crate) fn units_of(bytes: &[u8]) -> impl Clone + Iterator<Item = u16> + '_ {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
}

/// Shared test builders used by the per-type parser tests in this module
/// tree: synthetic section maps, little-endian field writers, and a synthetic
/// single-entry resource directory.
#[cfg(test)]
#[allow(clippy::expect_used)]
pub(crate) mod test_util {
    use crate::PeSectionMap;

    /// Section map entry covering `[0x1000, 0x2000)` backed by file
    /// `[0x200, 0x1200)` in the fake image.
    pub(crate) fn fake_rsrc_section() -> PeSectionMap {
        PeSectionMap {
            name: ".rsrc".to_owned(),
            va: 0x1000,
            virtual_size: 0x1000,
            pointer_to_raw_data: 0x200,
            size_of_raw_data: 0x1000,
            // `.rsrc` profile: initialized data + read, no write bit.
            characteristics: super::IMAGE_SCN_CNT_INITIALIZED_DATA
                | crate::SectionCharacteristics::READ.bits(),
            final_protect: crate::PAGE_READWRITE,
        }
    }

    pub(crate) fn put_u16(buf: &mut Vec<u8>, v: u16) {
        buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn put_u32(buf: &mut Vec<u8>, v: u32) {
        buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn put_utf16(buf: &mut Vec<u8>, s: &str) {
        for c in s.encode_utf16() {
            put_u16(buf, c);
        }
        put_u16(buf, 0);
    }

    /// Copy `bytes` into `image` at `start` (bounds-checked).
    pub(crate) fn copy_into(image: &mut [u8], start: usize, bytes: &[u8]) {
        let end = start.checked_add(bytes.len()).expect("range fits");
        image
            .get_mut(start..end)
            .expect("range fits")
            .copy_from_slice(bytes);
    }

    /// Emit an `IMAGE_RESOURCE_DIRECTORY` header with a single id entry.
    pub(crate) fn push_dir_entry(buf: &mut Vec<u8>, id: u32, offset: u32) {
        put_u32(buf, 0); // characteristics
        put_u32(buf, 0); // timestamp
        put_u16(buf, 0); // major version
        put_u16(buf, 0); // minor version
        put_u16(buf, 0); // named entries
        put_u16(buf, 1); // id entries
        put_u32(buf, id);
        put_u32(buf, offset);
    }
}
