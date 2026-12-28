//! `IDWriteFontFile`, its local loader and its byte stream.
//!
//! A caller that wants a face's raw bytes — Skia's `openStream`, which is how
//! Chromium ships a font to its renderer processes — walks
//! `IDWriteFontFace::GetFiles` → `IDWriteFontFile::GetLoader` +
//! `GetReferenceKey` → `IDWriteFontFileLoader::CreateStreamFromKey` →
//! `IDWriteFontFileStream::ReadFileFragment`. One loader serves every file: the
//! reference key is a face's index in the system database, or names a
//! [`CustomFile`] the guest supplied.

use std::sync::Arc;

use anyhow::Result;

use super::custom_font::{CUSTOM_KEY, CustomFile};
use super::{
    E_FAIL, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, FONT_FACE_SLOTS, FontFaceRecord,
    ObjectRecord, S_OK, face_type, finish_object, font_db, forge, handle_iunknown, read_u32_arg,
    resolve_face,
};
use crate::fake_va::HostComIface;
use crate::guest_memory::{read_u32, read_u64, write_bytes, write_u32, write_u64};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// `IID_IDWriteFontFile` = `{739D886A-CEF5-47DC-8769-1A8B41BEBBB0}`.
pub(super) const IID_IDWRITE_FONT_FILE: [u8; 16] = [
    0x6A, 0x88, 0x9D, 0x73, 0xF5, 0xCE, 0xDC, 0x47, 0x87, 0x69, 0x1A, 0x8B, 0x41, 0xBE, 0xBB, 0xB0,
];
/// `IID_IDWriteFontFileLoader` = `{727CAD4E-D6AF-4C9E-8A08-D695B11CAA49}`.
///
/// `IDWriteLocalFontFileLoader` is deliberately not answered: its whole point
/// is a guest file path, and the host's font files have none. Its methods are
/// there and fail all the same: Godot calls them without asking first.
pub(super) const IID_IDWRITE_FONT_FILE_LOADER: [u8; 16] = [
    0x4E, 0xAD, 0x7C, 0x72, 0xAF, 0xD6, 0x9E, 0x4C, 0x8A, 0x08, 0xD6, 0x95, 0xB1, 0x1C, 0xAA, 0x49,
];
/// `IID_IDWriteFontFileStream` = `{6D4865FE-0AB8-4D91-8F62-5DD6BE34A3E0}`.
pub(super) const IID_IDWRITE_FONT_FILE_STREAM: [u8; 16] = [
    0xFE, 0x65, 0x48, 0x6D, 0xB8, 0x0A, 0x91, 0x4D, 0x8F, 0x62, 0x5D, 0xD6, 0xBE, 0x34, 0xA3, 0xE0,
];

pub(super) const FONT_FILE_SLOTS: usize = 6;
const FONT_FILE_LOADER_SLOTS: usize = 7;
const FONT_FILE_STREAM_SLOTS: usize = 7;

/// Size of the reference key, a little-endian `u32`.
pub(super) const KEY_SIZE: u32 = 4;

/// `DWRITE_FONT_FILE_TYPE`.
const FILE_TYPE_CFF: u32 = 1;
const FILE_TYPE_TRUETYPE: u32 = 2;
const FILE_TYPE_OPENTYPE_COLLECTION: u32 = 3;
/// `DWRITE_FONT_FILE_TYPE_UNKNOWN` and `DWRITE_FONT_FACE_TYPE_UNKNOWN`.
const FILE_TYPE_UNKNOWN: u32 = 0;
const FACE_TYPE_UNKNOWN: u32 = 6;

/// Where a font file's bytes are.
#[derive(Debug, Clone)]
pub(super) enum FileSource {
    /// The file of this face, by its index in `font_db().faces()`, which never
    /// changes: the database is read-only after its one scan.
    System(u32),
    /// Bytes the guest supplied.
    Custom(Arc<CustomFile>),
}

/// One `IDWriteFontFile`.
#[derive(Debug, Clone)]
pub(super) struct FontFileRecord {
    pub(super) source: FileSource,
    /// Guest address of the reference key.
    pub(super) key: u64,
}

fn face_at(index: u32) -> Option<&'static fontdb::FaceInfo> {
    font_db().faces().nth(usize::try_from(index).ok()?)
}

fn face_position(id: fontdb::ID) -> Option<u32> {
    let position = font_db().faces().position(|face| face.id == id)?;
    u32::try_from(position).ok()
}

/// Every usable face of a font file.
pub(super) fn faces_of(source: &FileSource) -> Vec<FontFaceRecord> {
    match source {
        FileSource::Custom(file) => CustomFile::records(file),
        FileSource::System(face) => face_at(*face)
            .and_then(|face| {
                Some(FontFaceRecord {
                    family: face.families.first()?.0.clone(),
                    axes: super::FaceAxes::of(face),
                    custom: None,
                })
            })
            .into_iter()
            .collect(),
    }
}

/// Run `read` over the bytes of the font file.
fn with_file<T>(source: &FileSource, read: impl FnOnce(&[u8]) -> T) -> Option<T> {
    match source {
        FileSource::System(face) => {
            font_db().with_face_data(face_at(*face)?.id, |data, _index| read(data))
        }
        FileSource::Custom(file) => Some(read(file.data())),
    }
}

/// `numFonts` of a TrueType collection, `None` for a single-font file.
pub(super) fn collection_faces(data: &[u8]) -> Option<u32> {
    if !data.starts_with(b"ttcf") {
        return None;
    }
    let count = data.get(8..12)?;
    Some(u32::from_be_bytes(count.try_into().ok()?))
}

pub(super) fn alloc(ctx: &mut HandlerContext<'_>, size: u64) -> u64 {
    ctx.heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .alloc_coherent(ctx.engine, size)
}

/// The process's `IDWriteFontFile` for `face`, forged on first use.
///
/// `DWriteState` keeps the creation reference, so the object and its key stay
/// valid for as long as a guest can still hold the key pointer.
fn file_object(ctx: &mut HandlerContext<'_>, face: u32) -> Result<u64> {
    if let Some(object) = ctx.state.dwrite().font_files.get(&face).copied() {
        return Ok(object);
    }
    let key = alloc(ctx, u64::from(KEY_SIZE));
    if key == 0 {
        return Ok(0);
    }
    write_u32(&mut *ctx.engine, key, face)?;
    let object = forge(
        ctx,
        HostComIface::DWriteFontFile,
        FONT_FILE_SLOTS,
        ObjectRecord::FontFile(FontFileRecord {
            source: FileSource::System(face),
            key,
        }),
    )?;
    if object != 0 {
        ctx.state.dwrite().font_files.insert(face, object);
    }
    Ok(object)
}

/// `IDWriteFontFace::GetFiles(numberOfFiles, fontFiles)`.
///
/// A NULL `fontFiles` is the count query; otherwise `numberOfFiles` is the
/// caller's capacity on entry.
pub(super) fn face_get_files(
    ctx: &mut HandlerContext<'_>,
    record: &FontFaceRecord,
) -> Result<WinApiHandlerResult> {
    let count_ptr = arg(&mut *ctx.engine, 1)?;
    let files = arg(&mut *ctx.engine, 2)?;
    if count_ptr == 0 {
        return ctx.finish(E_POINTER);
    }
    if files != 0 {
        if read_u32(&mut *ctx.engine, count_ptr)? == 0 {
            return ctx.finish(super::E_NOT_SUFFICIENT_BUFFER);
        }
        let object = if let Some(custom) = &record.custom {
            forge(
                ctx,
                HostComIface::DWriteFontFile,
                FONT_FILE_SLOTS,
                ObjectRecord::FontFile(FontFileRecord {
                    key: custom.file.key_address(),
                    source: FileSource::Custom(Arc::clone(&custom.file)),
                }),
            )?
        } else {
            let Some(face) = resolve_face(&record.family, record.axes).and_then(face_position)
            else {
                return ctx.finish(E_FAIL);
            };
            let object = file_object(ctx, face)?;
            ctx.state.dwrite().add_ref(object);
            object
        };
        if object == 0 {
            return ctx.finish(E_OUTOFMEMORY);
        }
        write_u64(&mut *ctx.engine, files, object)?;
    }
    write_u32(&mut *ctx.engine, count_ptr, 1)?;
    ctx.finish(S_OK)
}

/// `IDWriteFactory::CreateFontFace(type, count, files, index, simulations,
/// ppFace)` over a file this module handed out.
pub(super) fn factory_create_font_face(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let count = read_u32_arg(ctx, 2)?;
    let files = arg(&mut *ctx.engine, 3)?;
    let index = read_u32_arg(ctx, 4)?;
    let out = arg(&mut *ctx.engine, 6)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, 0)?;
    if count == 0 || files == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let file = read_u64(&mut *ctx.engine, files)?;
    let Some(ObjectRecord::FontFile(record)) = ctx.state.dwrite().record(file) else {
        return ctx.finish(E_NOTIMPL);
    };
    let system_face = match record.source.clone() {
        FileSource::System(face) => face,
        FileSource::Custom(file) => {
            let Some(face) = file.face(index) else {
                return ctx.finish(DWRITE_E_FILEFORMAT);
            };
            let record = FontFaceRecord {
                family: face.family.clone(),
                axes: face.axes,
                custom: Some(super::CustomFace { file, index }),
            };
            return finish_object(
                ctx,
                6,
                HostComIface::DWriteFontFace,
                FONT_FACE_SLOTS,
                ObjectRecord::Face(record),
            );
        }
    };
    let Some(source) = face_at(system_face) else {
        return ctx.finish(E_FAIL);
    };
    let sibling = font_db().faces().find(|face| {
        face.index == index && source_path(&face.source) == source_path(&source.source)
    });
    let Some((face, (family, _))) = sibling.and_then(|face| Some((face, face.families.first()?)))
    else {
        return ctx.finish(E_INVALIDARG);
    };
    finish_object(
        ctx,
        6,
        HostComIface::DWriteFontFace,
        FONT_FACE_SLOTS,
        ObjectRecord::Face(FontFaceRecord {
            family: family.clone(),
            axes: super::FaceAxes::of(face),
            custom: None,
        }),
    )
}

fn source_path(source: &fontdb::Source) -> Option<&std::path::Path> {
    match source {
        fontdb::Source::File(path) | fontdb::Source::SharedFile(path, _) => Some(path),
        fontdb::Source::Binary(_) => None,
    }
}

/// `DWRITE_E_FILEFORMAT` — the file's contents are not a usable font.
pub(super) const DWRITE_E_FILEFORMAT: u64 = 0x8898_5000;

/// `IDWriteFontFile`.
pub(super) fn dispatch_font_file(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    let Some(ObjectRecord::FontFile(file)) = ctx.state.dwrite().record(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let file = file.clone();
    match slot {
        // 3: GetReferenceKey(key, keySize)
        3 => {
            let key_out = arg(&mut *ctx.engine, 1)?;
            let size_out = arg(&mut *ctx.engine, 2)?;
            if key_out == 0 || size_out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, key_out, file.key)?;
            write_u32(&mut *ctx.engine, size_out, KEY_SIZE)?;
            ctx.finish(S_OK)
        }
        // 4: GetLoader(ppLoader)
        4 => {
            let out = arg(&mut *ctx.engine, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let mut loader = ctx.state.dwrite().font_file_loader;
            if loader == 0 {
                loader = forge(
                    ctx,
                    HostComIface::DWriteFontFileLoader,
                    FONT_FILE_LOADER_SLOTS,
                    ObjectRecord::FontFileLoader,
                )?;
                ctx.state.dwrite().font_file_loader = loader;
            }
            write_u64(&mut *ctx.engine, out, loader)?;
            if loader == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.dwrite().add_ref(loader);
            ctx.finish(S_OK)
        }
        // 5: Analyze(isSupported, fileType, faceType, numberOfFaces)
        5 => {
            let outs = [
                arg(&mut *ctx.engine, 1)?,
                arg(&mut *ctx.engine, 2)?,
                arg(&mut *ctx.engine, 3)?,
                arg(&mut *ctx.engine, 4)?,
            ];
            // `faceType` alone is optional.
            if outs[0] == 0 || outs[1] == 0 || outs[3] == 0 {
                return ctx.finish(E_POINTER);
            }
            let kind = match &file.source {
                FileSource::System(face) => face_at(*face).map(|info| face_type(info.id)),
                FileSource::Custom(file) => file.face(0).map(|_| super::outline_type(file.data())),
            };
            let faces = with_file(&file.source, collection_faces).flatten();
            let answers = match (kind, faces) {
                // Unsupported is an answer, not an error.
                (None, _) => [0, FILE_TYPE_UNKNOWN, FACE_TYPE_UNKNOWN, 0],
                (Some(kind), Some(faces)) => [1, FILE_TYPE_OPENTYPE_COLLECTION, kind, faces],
                (Some(kind), None) if kind == super::FONT_FACE_CFF => [1, FILE_TYPE_CFF, kind, 1],
                (Some(kind), None) => [1, FILE_TYPE_TRUETYPE, kind, 1],
            };
            for (out, value) in outs.into_iter().zip(answers) {
                if out != 0 {
                    write_u32(&mut *ctx.engine, out, value)?;
                }
            }
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IDWriteFontFileLoader`.
pub(super) fn dispatch_font_file_loader(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    if slot != 3 {
        return ctx.finish(E_NOTIMPL);
    }
    // 3: CreateStreamFromKey(key, keySize, ppStream)
    let key = arg(&mut *ctx.engine, 1)?;
    if key == 0 || read_u32_arg(ctx, 2)? != KEY_SIZE {
        return ctx.finish(E_INVALIDARG);
    }
    let key = read_u32(&mut *ctx.engine, key)?;
    let source = if key & CUSTOM_KEY == 0 {
        face_at(key).map(|_| FileSource::System(key))
    } else {
        ctx.state.dwrite().custom_file(key).map(FileSource::Custom)
    };
    let Some(source) = source else {
        return ctx.finish(E_INVALIDARG);
    };
    finish_object(
        ctx,
        3,
        HostComIface::DWriteFontFileStream,
        FONT_FILE_STREAM_SLOTS,
        ObjectRecord::FontFileStream(source),
    )
}

/// `IDWriteFontFileStream`.
pub(super) fn dispatch_font_file_stream(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    let Some(ObjectRecord::FontFileStream(source)) = ctx.state.dwrite().record(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let source = source.clone();
    match slot {
        // 3: ReadFileFragment(fragmentStart, fileOffset, fragmentSize, fragmentContext)
        3 => {
            let start_out = arg(&mut *ctx.engine, 1)?;
            let offset = arg(&mut *ctx.engine, 2)?;
            let size = arg(&mut *ctx.engine, 3)?;
            let context_out = arg(&mut *ctx.engine, 4)?;
            if start_out == 0 || context_out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, start_out, 0)?;
            write_u64(&mut *ctx.engine, context_out, 0)?;
            let fragment = with_file(&source, |data| {
                let from = usize::try_from(offset).ok()?;
                let to = from.checked_add(usize::try_from(size).ok()?)?;
                data.get(from..to).map(<[u8]>::to_vec)
            })
            .flatten();
            // A read past the end of the file is the caller's error, never a
            // short read.
            let Some(fragment) = fragment else {
                return ctx.finish(E_FAIL);
            };
            let block = alloc(ctx, size.max(1));
            if block == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_bytes(&mut *ctx.engine, block, &fragment)?;
            write_u64(&mut *ctx.engine, start_out, block)?;
            // The context is the allocation `ReleaseFileFragment` frees.
            write_u64(&mut *ctx.engine, context_out, block)?;
            ctx.finish(S_OK)
        }
        // 4: ReleaseFileFragment(fragmentContext) — void.
        4 => {
            let block = arg(&mut *ctx.engine, 1)?;
            if block != 0 {
                ctx.heap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .free_coherent(ctx.engine, block);
            }
            ctx.finish(S_OK)
        }
        // 5: GetFileSize(fileSize)
        5 => {
            let out = arg(&mut *ctx.engine, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(size) = with_file(&source, <[u8]>::len) else {
                return ctx.finish(E_FAIL);
            };
            write_u64(&mut *ctx.engine, out, u64::try_from(size).unwrap_or(0))?;
            ctx.finish(S_OK)
        }
        // 6: GetLastWriteTime(lastWriteTime) — the VFS's fixed file clock.
        6 => {
            let out = arg(&mut *ctx.engine, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(
                &mut *ctx.engine,
                out,
                crate::kernel32::FIXED_SYSTEM_FILETIME,
            )?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}
