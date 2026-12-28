//! `IDWriteFontSet`, what builds one, and the references it hands out.
//!
//! The Windows 10 way to pick a font, which gpui uses for all of its text: ask
//! a collection for its set, the set for the faces that match, and one of those
//! for its font face. An application's own fonts come in as bytes through an
//! `IDWriteInMemoryFontFileLoader` and an `IDWriteFontSetBuilder1`.

use std::sync::Arc;

use anyhow::Result;

use super::custom_font::intern;
use super::font_file::{FONT_FILE_SLOTS, FileSource, FontFileRecord, faces_of};
use super::{
    COLLECTION_SLOTS, CollectionRecord, CustomFace, DEFAULT_FAMILY, DWRITE_LOCALITY_LOCAL,
    E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, FONT_FACE_SLOTS, FaceAxes, FontFaceRecord,
    ObjectRecord, S_OK, best_system_axes, canonical_family, finish_object, font_db, forge,
    handle_iunknown, read_u32_arg, read_utf16_arg, system_faces, system_family_list,
};
use crate::fake_va::HostComIface;
use crate::guest_memory::{read_bytes, write_u64};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// `IID_IDWriteFontSet` = `{53585141-D9F8-4095-8321-D73CF6BD116B}`.
pub(super) const IID_IDWRITE_FONT_SET: [u8; 16] = [
    0x41, 0x51, 0x58, 0x53, 0xF8, 0xD9, 0x95, 0x40, 0x83, 0x21, 0xD7, 0x3C, 0xF6, 0xBD, 0x11, 0x6B,
];
/// `IID_IDWriteFontSetBuilder` = `{2F642AFE-9C68-4F40-B8BE-457401AFCB3D}`.
pub(super) const IID_IDWRITE_FONT_SET_BUILDER: [u8; 16] = [
    0xFE, 0x2A, 0x64, 0x2F, 0x68, 0x9C, 0x40, 0x4F, 0xB8, 0xBE, 0x45, 0x74, 0x01, 0xAF, 0xCB, 0x3D,
];
/// `IID_IDWriteFontSetBuilder1` = `{3FF7715F-3CDC-4DC6-9B72-EC5621DCCAFD}`.
pub(super) const IID_IDWRITE_FONT_SET_BUILDER1: [u8; 16] = [
    0x5F, 0x71, 0xF7, 0x3F, 0xDC, 0x3C, 0xC6, 0x4D, 0x9B, 0x72, 0xEC, 0x56, 0x21, 0xDC, 0xCA, 0xFD,
];
/// `IID_IDWriteFontFaceReference` = `{5E7FA7CA-DDE3-424C-89F0-9FCD6FED58CD}`.
pub(super) const IID_IDWRITE_FONT_FACE_REFERENCE: [u8; 16] = [
    0xCA, 0xA7, 0x7F, 0x5E, 0xE3, 0xDD, 0x4C, 0x42, 0x89, 0xF0, 0x9F, 0xCD, 0x6F, 0xED, 0x58, 0xCD,
];
/// `IID_IDWriteInMemoryFontFileLoader` =
/// `{DC102F47-A12D-4B1C-822D-9E117E33043F}`.
pub(super) const IID_IDWRITE_IN_MEMORY_FONT_FILE_LOADER: [u8; 16] = [
    0x47, 0x2F, 0x10, 0xDC, 0x2D, 0xA1, 0x1C, 0x4B, 0x82, 0x2D, 0x9E, 0x11, 0x7E, 0x33, 0x04, 0x3F,
];

const FONT_SET_SLOTS: usize = 13;
/// `IDWriteFontSetBuilder` + `IDWriteFontSetBuilder1::AddFontFile`.
const FONT_SET_BUILDER_SLOTS: usize = 8;
const FACE_REFERENCE_SLOTS: usize = 17;
pub(super) const IN_MEMORY_LOADER_SLOTS: usize = 6;

/// Largest font a guest may hand over, as for its own loaders' streams.
const MAX_FONT_SIZE: u32 = 256 << 20;

/// The faces of one `IDWriteFontSet`.
#[derive(Debug, Clone)]
pub(super) enum FontSetRecord {
    /// Every installed face, listed only when a guest walks the set.
    System,
    Faces(Arc<[FontFaceRecord]>),
}

impl FontSetRecord {
    fn faces(&self) -> Arc<[FontFaceRecord]> {
        match self {
            Self::System => system_family_list()
                .iter()
                .flat_map(|family| system_faces(family))
                .collect(),
            Self::Faces(faces) => Arc::clone(faces),
        }
    }

    /// `GetMatchingFonts(family, ...)`: the family's faces, closest first. A
    /// family the set lacks gives an empty set, not an error.
    fn matching(&self, family: &str, axes: FaceAxes) -> Vec<FontFaceRecord> {
        let mut faces = match self {
            Self::System => match canonical_family(font_db(), family) {
                Some(family) => system_faces(family),
                None => system_face(family, axes).into_iter().collect(),
            },
            Self::Faces(faces) => faces
                .iter()
                .filter(|face| face.family.eq_ignore_ascii_case(family))
                .cloned()
                .collect(),
        };
        faces.sort_by_key(|face| face.axes.distance(axes));
        faces
    }
}

/// The installed face that `family` + axes selects, under its own name and
/// axes; `None` for an unknown family. Windows always has `Segoe UI`, so that
/// name is answered with the host's sans-serif at the axes asked for.
pub(super) fn system_face(family: &str, axes: FaceAxes) -> Option<FontFaceRecord> {
    let (family, axes) = match canonical_family(font_db(), family) {
        Some(family) => (family, best_system_axes(family, axes)),
        None if family.eq_ignore_ascii_case(DEFAULT_FAMILY) => (DEFAULT_FAMILY, axes),
        None => return None,
    };
    Some(FontFaceRecord {
        family: family.to_owned(),
        axes,
        custom: None,
    })
}

/// The session's one `IDWriteFontFace` for `record`, with a reference for the
/// caller; 0 when the guest heap is exhausted.
pub(super) fn shared_face(ctx: &mut HandlerContext<'_>, record: &FontFaceRecord) -> Result<u64> {
    let same_file = |a: &Option<CustomFace>, b: &Option<CustomFace>| match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(&a.file, &b.file) && a.index == b.index,
        (None, None) => true,
        _ => false,
    };
    let known = ctx.state.dwrite().shared_faces.iter().find(|(face, _)| {
        face.axes == record.axes
            && face.family == record.family
            && same_file(&face.custom, &record.custom)
    });
    let object = match known {
        Some((_, object)) => *object,
        None => {
            let object = forge(
                ctx,
                HostComIface::DWriteFontFace,
                FONT_FACE_SLOTS,
                ObjectRecord::Face(record.clone()),
            )?;
            if object == 0 {
                return Ok(0);
            }
            // The creation reference stays with the table.
            ctx.state
                .dwrite()
                .shared_faces
                .push((record.clone(), object));
            object
        }
    };
    ctx.state.dwrite().add_ref(object);
    Ok(object)
}

/// Forge a font set and store it through the out-pointer at `out_index`.
pub(super) fn finish_font_set(
    ctx: &mut HandlerContext<'_>,
    out_index: usize,
    set: FontSetRecord,
) -> Result<WinApiHandlerResult> {
    finish_object(
        ctx,
        out_index,
        HostComIface::DWriteFontSet,
        FONT_SET_SLOTS,
        ObjectRecord::FontSet(set),
    )
}

/// `IDWriteFontCollection1::GetFontSet(ppFontSet)`.
pub(super) fn collection_get_font_set(
    ctx: &mut HandlerContext<'_>,
    this: u64,
) -> Result<WinApiHandlerResult> {
    let set = match ctx.state.dwrite().collection(this) {
        Some(record) if record.families.is_none() => FontSetRecord::System,
        Some(record) => FontSetRecord::Faces(Arc::clone(&record.custom)),
        None => return ctx.finish(E_INVALIDARG),
    };
    finish_font_set(ctx, 1, set)
}

/// `IDWriteFactory3/5::CreateFontSetBuilder(ppBuilder)`.
pub(super) fn factory_create_builder(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_object(
        ctx,
        1,
        HostComIface::DWriteFontSetBuilder,
        FONT_SET_BUILDER_SLOTS,
        ObjectRecord::FontSetBuilder(Vec::new()),
    )
}

/// `CreateFontCollectionFromFontSet(fontSet, ppCollection)`, and the later
/// overload with a family model before the out-pointer.
pub(super) fn factory_create_collection(
    ctx: &mut HandlerContext<'_>,
    out_index: usize,
) -> Result<WinApiHandlerResult> {
    let set = arg(&mut *ctx.engine, 1)?;
    let collection = match ctx.state.dwrite().record(set) {
        Some(ObjectRecord::FontSet(FontSetRecord::System)) => CollectionRecord::default(),
        Some(ObjectRecord::FontSet(FontSetRecord::Faces(faces))) => {
            CollectionRecord::of(faces.to_vec())
        }
        _ => return ctx.finish(E_INVALIDARG),
    };
    finish_object(
        ctx,
        out_index,
        HostComIface::DWriteFontCollection,
        COLLECTION_SLOTS,
        ObjectRecord::Collection(collection),
    )
}

/// `IDWriteFontSet`.
pub(super) fn dispatch_font_set(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    let Some(ObjectRecord::FontSet(set)) = ctx.state.dwrite().record(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let set = set.clone();
    match slot {
        // 3: GetFontCount()
        3 => ctx.finish(u64::try_from(set.faces().len()).unwrap_or(0)),
        // 4: GetFontFaceReference(index, ppReference)
        4 => {
            let index = usize::try_from(read_u32_arg(ctx, 1)?).unwrap_or(usize::MAX);
            let Some(face) = set.faces().get(index).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            finish_object(
                ctx,
                2,
                HostComIface::DWriteFontFaceReference,
                FACE_REFERENCE_SLOTS,
                ObjectRecord::FaceReference(face),
            )
        }
        // 11: GetMatchingFonts(family, weight, stretch, style, ppFontSet)
        11 => {
            let family = arg(&mut *ctx.engine, 1)?;
            if family == 0 {
                return ctx.finish(E_INVALIDARG);
            }
            let family = read_utf16_arg(ctx, family, u32::MAX)?;
            let axes = FaceAxes {
                weight: read_u32_arg(ctx, 2)?,
                stretch: read_u32_arg(ctx, 3)?,
                style: read_u32_arg(ctx, 4)?,
            };
            let faces = set.matching(&family, axes);
            finish_font_set(ctx, 5, FontSetRecord::Faces(faces.into()))
        }
        // 5..=10: FindFontFaceReference / FindFontFace / GetPropertyValues /
        // GetPropertyOccurrenceCount; 12: GetMatchingFonts(properties, ...).
        _ => {
            tracing::warn!(slot, "IDWriteFontSet method not implemented");
            ctx.finish(E_NOTIMPL)
        }
    }
}

/// `IDWriteFontSetBuilder1`.
pub(super) fn dispatch_font_set_builder(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    let source = arg(&mut *ctx.engine, 1)?;
    let dwrite = ctx.state.dwrite();
    let added: Vec<FontFaceRecord> = match (slot, dwrite.record(source)) {
        // 3, 4: AddFontFaceReference(reference[, properties, count]) — the
        // properties only override what the font itself is named.
        (3 | 4, Some(ObjectRecord::FaceReference(face))) => vec![face.clone()],
        // 5: AddFontSet(fontSet)
        (5, Some(ObjectRecord::FontSet(set))) => set.faces().to_vec(),
        // 7: AddFontFile(fontFile)
        (7, Some(ObjectRecord::FontFile(file))) => faces_of(&file.source),
        // 6: CreateFontSet(ppFontSet) — a copy: the builder stays usable.
        (6, _) => {
            let Some(ObjectRecord::FontSetBuilder(faces)) = dwrite.record(this) else {
                return ctx.finish(E_INVALIDARG);
            };
            let set = FontSetRecord::Faces(faces.as_slice().into());
            return finish_font_set(ctx, 1, set);
        }
        _ => return ctx.finish(E_INVALIDARG),
    };
    if added.is_empty() {
        return ctx.finish(super::font_file::DWRITE_E_FILEFORMAT);
    }
    match dwrite.objects.get_mut(&this).map(|live| &mut live.record) {
        Some(ObjectRecord::FontSetBuilder(faces)) => {
            faces.extend(added);
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_INVALIDARG),
    }
}

/// `CreateFontFaceReference(file, index, simulations, …, ppReference)`, its
/// out-pointer at `out_index`.
///
/// shortcut: a variable font's axis values are ignored, honour them when a guest
/// needs an instance the file does not name.
pub(super) fn factory_create_face_reference(
    ctx: &mut HandlerContext<'_>,
    out_index: usize,
) -> Result<WinApiHandlerResult> {
    let file = arg(&mut *ctx.engine, 1)?;
    let index = read_u32_arg(ctx, 2)?;
    match super::font_file::face_in_file(ctx, file, index) {
        Ok(face) => finish_object(
            ctx,
            out_index,
            HostComIface::DWriteFontFaceReference,
            FACE_REFERENCE_SLOTS,
            ObjectRecord::FaceReference(face),
        ),
        Err(code) => {
            let out = arg(&mut *ctx.engine, out_index)?;
            if out != 0 {
                write_u64(&mut *ctx.engine, out, 0)?;
            }
            ctx.finish(code)
        }
    }
}

/// `IDWriteFontFaceReference`.
pub(super) fn dispatch_face_reference(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    let Some(ObjectRecord::FaceReference(face)) = ctx.state.dwrite().record(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let face = face.clone();
    match slot {
        // 3: CreateFontFace(ppFace)
        // 4: CreateFontFaceWithSimulations(simulations, ppFace)
        3 | 4 => {
            let out = arg(&mut *ctx.engine, if slot == 3 { 1 } else { 2 })?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let object = shared_face(ctx, &face)?;
            write_u64(&mut *ctx.engine, out, object)?;
            ctx.finish(if object == 0 { E_OUTOFMEMORY } else { S_OK })
        }
        // 5: Equals(reference)
        5 => {
            let other = arg(&mut *ctx.engine, 1)?;
            let equal = matches!(
                ctx.state.dwrite().record(other),
                Some(ObjectRecord::FaceReference(other)) if face.same(other)
            );
            ctx.finish(u64::from(equal))
        }
        // 6: GetFontFaceIndex()
        6 => ctx.finish(u64::from(face.index())),
        // 7: GetSimulations()
        7 => ctx.finish(0),
        // 8: GetFontFile(ppFile)
        8 => {
            let out = arg(&mut *ctx.engine, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let object = super::font_file::file_of_face(ctx, &face)?;
            write_u64(&mut *ctx.engine, out, object)?;
            ctx.finish(if object == 0 { E_OUTOFMEMORY } else { S_OK })
        }
        // 9, 10: GetLocalFileSize() / GetFileSize() — 0 is "unknown".
        9 | 10 => ctx.finish(0),
        // 12: GetLocality()
        12 => ctx.finish(u64::from(DWRITE_LOCALITY_LOCAL)),
        // 13..=16: Enqueue*DownloadRequest(...) — everything is here already.
        13..=16 => ctx.finish(S_OK),
        // 11: GetFileTime(time)
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IDWriteInMemoryFontFileLoader`.
pub(super) fn dispatch_in_memory_loader(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    match slot {
        // 4: CreateInMemoryFontFileReference(factory, data, size, owner, ppFile)
        //
        // The bytes are copied, so the owner need not be kept alive.
        4 => {
            let address = arg(&mut *ctx.engine, 2)?;
            let size = read_u32_arg(ctx, 3)?;
            let out = arg(&mut *ctx.engine, 5)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, out, 0)?;
            if address == 0 || size == 0 || size > MAX_FONT_SIZE {
                return ctx.finish(E_INVALIDARG);
            }
            let mut data = vec![0_u8; usize::try_from(size).unwrap_or(0)];
            read_bytes(&mut *ctx.engine, address, &mut data)?;
            let Some(file) = intern(ctx, data)? else {
                return ctx.finish(E_OUTOFMEMORY);
            };
            if let Some(live) = ctx.state.dwrite().objects.get_mut(&this)
                && let ObjectRecord::InMemoryLoader { files } = &mut live.record
            {
                *files = files.saturating_add(1);
            }
            finish_object(
                ctx,
                5,
                HostComIface::DWriteFontFile,
                FONT_FILE_SLOTS,
                ObjectRecord::FontFile(FontFileRecord {
                    key: file.key_address(),
                    source: FileSource::Custom(file),
                }),
            )
        }
        // 5: GetFileCount()
        5 => {
            let files = match ctx.state.dwrite().record(this) {
                Some(ObjectRecord::InMemoryLoader { files }) => *files,
                _ => 0,
            };
            ctx.finish(u64::from(files))
        }
        // `IUnknown` and 3: CreateStreamFromKey — a key names its file itself.
        _ => super::font_file::dispatch_font_file_loader(ctx, slot),
    }
}
