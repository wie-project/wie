//! Fonts the guest supplies the bytes of, through its own
//! `IDWriteFontFileLoader`.
//!
//! Skia builds every typeface a Chromium renderer draws with this way: system
//! fonts arrive from the browser process as shared memory and web fonts from
//! the network, and both are opened as a one-font `CreateCustomFontCollection`
//! whose enumerator calls `CreateCustomFontFileReference`. The loaders are guest
//! code, so a stream is read once, whole, when its reference is created; from
//! then on the font is host data and no later call has to re-enter the guest.

use std::sync::{Arc, OnceLock, Weak};

use ab_glyph::{FontArc, FontVec};
use anyhow::Result;

use super::font_file::{FONT_FILE_SLOTS, FileSource, FontFileRecord, KEY_SIZE, alloc};
use super::{
    COLLECTION_SLOTS, CollectionRecord, CustomFace, DWriteState, E_FAIL, E_INVALIDARG,
    E_OUTOFMEMORY, E_POINTER, FaceAxes, FontFaceRecord, ObjectRecord, S_OK, forge,
};
use crate::fake_va::HostComIface;
use crate::guest_call::{self, Arg, CallFrame, Check, Outcome, Step, Verdict};
use crate::guest_memory::{read_bytes, read_u64, write_u32, write_u64};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// Set in a reference key that names a [`CustomFile`]; the rest are indices
/// into the system database.
pub(super) const CUSTOM_KEY: u32 = 0x8000_0000;

/// Largest font file read out of a guest stream.
const MAX_FILE_SIZE: u64 = 256 << 20;

/// `IDWriteFontFileLoader::CreateStreamFromKey`.
const CREATE_STREAM_FROM_KEY: u64 = 3;
/// `IDWriteFontFileStream` methods.
const READ_FILE_FRAGMENT: u64 = 3;
const RELEASE_FILE_FRAGMENT: u64 = 4;
const GET_FILE_SIZE: u64 = 5;
/// `IUnknown::Release`.
const RELEASE: u64 = 2;

/// `IDWriteFontCollectionLoader::CreateEnumeratorFromKey`.
const CREATE_ENUMERATOR_FROM_KEY: u64 = 3;
/// `IDWriteFontFileEnumerator` methods.
const MOVE_NEXT: u64 = 3;
const GET_CURRENT_FONT_FILE: u64 = 4;

/// Scratch layout of the file sequence. The scratch block starts right above
/// the callee's shadow space, so its first word is the callee's fifth argument:
/// `ReadFileFragment` and `CreateEnumeratorFromKey` take one.
const FIFTH_ARGUMENT: u64 = 0x00;
const LOADER: u64 = 0x08;
const STREAM: u64 = 0x10;
const SIZE: u64 = 0x18;
const FRAGMENT: u64 = 0x20;
const CONTEXT: u64 = 0x28;

/// Scratch layout of the collection sequence, whose loader is at [`LOADER`].
const ENUMERATOR: u64 = 0x10;
const HAS_FILE: u64 = 0x18;
const FILE: u64 = 0x20;
/// Script indices the enumeration loop jumps to.
const LOOP_STEP: usize = 2;
const LOOP_END_STEP: usize = 6;

/// One font file whose bytes came from the guest.
#[derive(Debug)]
pub(super) struct CustomFile {
    /// The value its reference key holds.
    key: u32,
    /// Guest address of the reference key, which lives as long as the session:
    /// a guest may keep the pointer past the file object.
    key_address: u64,
    data: Arc<Vec<u8>>,
    /// One entry per face in the file, loaded on first use.
    faces: Vec<OnceLock<Option<LoadedFace>>>,
}

/// One usable face of a [`CustomFile`].
#[derive(Debug)]
pub(super) struct LoadedFace {
    pub(super) font: FontArc,
    /// Empty when the name table has none, as web fonts often do.
    pub(super) family: String,
    pub(super) post_script_name: String,
    pub(super) axes: FaceAxes,
}

impl CustomFile {
    pub(super) fn data(&self) -> &[u8] {
        &self.data
    }

    /// Every usable face of the file.
    fn records(file: &Arc<Self>) -> Vec<FontFaceRecord> {
        (0..u32::try_from(file.faces.len()).unwrap_or(0))
            .filter_map(|index| {
                let face = file.face(index)?;
                Some(FontFaceRecord {
                    family: face.family.clone(),
                    axes: face.axes,
                    custom: Some(CustomFace {
                        file: Arc::clone(file),
                        index,
                    }),
                })
            })
            .collect()
    }

    pub(super) fn key_address(&self) -> u64 {
        self.key_address
    }

    /// The face at `index`, `None` when the file has no such face or its tables
    /// do not parse.
    pub(super) fn face(&self, index: u32) -> Option<&LoadedFace> {
        self.faces
            .get(usize::try_from(index).ok()?)?
            .get_or_init(|| self.load(index))
            .as_ref()
    }

    fn load(&self, index: u32) -> Option<LoadedFace> {
        let font = FontVec::try_from_vec_and_index(self.data.to_vec(), index).ok()?;
        let mut database = fontdb::Database::new();
        let source: Arc<Vec<u8>> = Arc::clone(&self.data);
        database.load_font_source(fontdb::Source::Binary(source));
        let info = database.faces().find(|face| face.index == index);
        Some(LoadedFace {
            font: FontArc::from(font),
            family: info
                .and_then(|info| info.families.first())
                .map(|(family, _)| family.clone())
                .unwrap_or_default(),
            post_script_name: info
                .map(|info| info.post_script_name.clone())
                .unwrap_or_default(),
            axes: info.map(FaceAxes::of).unwrap_or_default(),
        })
    }
}

/// How many faces a font file holds; 0 when it is no OpenType file.
fn face_count(data: &[u8]) -> usize {
    match super::font_file::collection_faces(data) {
        // Every face costs at least its 12-byte offset table, which bounds a
        // count the file merely claims.
        Some(count) => usize::try_from(count).map_or(0, |count| count.min(data.len() / 12)),
        None => usize::from(
            [&b"\0\x01\0\0"[..], b"OTTO", b"true"]
                .iter()
                .any(|magic| data.starts_with(magic)),
        ),
    }
}

impl DWriteState {
    /// The live custom file behind a reference key.
    pub(super) fn custom_file(&self, key: u32) -> Option<Arc<CustomFile>> {
        self.custom_files.get(&key)?.upgrade()
    }

    /// The live custom file with exactly these bytes: a page that names one
    /// font in many rules opens it once per rule.
    fn custom_file_with(&self, data: &[u8]) -> Option<Arc<CustomFile>> {
        self.custom_files
            .values()
            .filter_map(Weak::upgrade)
            .find(|file| file.data() == data)
    }
}

/// `IDWriteFactory::CreateCustomFontFileReference(key, keySize, loader, ppFile)`.
pub(super) fn factory_create_custom_file(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let frame = match guest_call::in_flight(ctx)? {
        Some(frame) => frame,
        None => {
            let key = arg(&mut *ctx.engine, 1)?;
            let key_size = u64::from(super::read_u32_arg(ctx, 2)?);
            let loader = arg(&mut *ctx.engine, 3)?;
            let out = arg(&mut *ctx.engine, 4)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, out, 0)?;
            if loader == 0 {
                return ctx.finish(E_INVALIDARG);
            }
            let frame = guest_call::open(ctx, [key, key_size, out, 0])?;
            for (offset, value) in [
                (FIFTH_ARGUMENT, frame.scratch + CONTEXT),
                (LOADER, loader),
                (STREAM, 0),
                (SIZE, 0),
                (FRAGMENT, 0),
                (CONTEXT, 0),
            ] {
                write_u64(&mut *ctx.engine, frame.scratch + offset, value)?;
            }
            frame
        }
    };
    let [key, key_size, out, _] = frame.seeds;
    let on_stream = |slot, args: [Arg; 3]| Step::Call {
        object: STREAM,
        slot,
        args: [Arg::Scratch(STREAM), args[0], args[1], args[2]],
        // A failure leaves the zeroed out-parameter for `take_fragment` to see,
        // and the stream still has to be released.
        check: Check::Ignore,
    };
    let none = Arg::Value(0);
    let script = [
        Step::Call {
            object: LOADER,
            slot: CREATE_STREAM_FROM_KEY,
            args: [
                Arg::Scratch(LOADER),
                Arg::Value(key),
                Arg::Value(key_size),
                Arg::Value(frame.scratch + STREAM),
            ],
            check: Check::Hresult,
        },
        Step::Host(check_stream),
        on_stream(
            GET_FILE_SIZE,
            [Arg::Value(frame.scratch + SIZE), none, none],
        ),
        on_stream(
            READ_FILE_FRAGMENT,
            [
                Arg::Value(frame.scratch + FRAGMENT),
                none,
                Arg::Scratch(SIZE),
            ],
        ),
        Step::Host(take_fragment),
        on_stream(RELEASE_FILE_FRAGMENT, [Arg::Scratch(CONTEXT), none, none]),
        on_stream(RELEASE, [none, none, none]),
    ];
    let failed = match guest_call::drive(ctx, &script)? {
        Outcome::Pending(result) => return Ok(result),
        Outcome::Done { failed } => failed,
    };
    let data = ctx.state.dwrite().incoming_font.remove(&frame.scratch);
    if let Some(code) = failed {
        return ctx.finish(code);
    }
    let Some(data) = data else {
        return ctx.finish(E_FAIL);
    };
    let Some(file) = intern(ctx, data)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    let object = forge(
        ctx,
        HostComIface::DWriteFontFile,
        FONT_FILE_SLOTS,
        ObjectRecord::FontFile(FontFileRecord {
            key: file.key_address(),
            source: FileSource::Custom(file),
        }),
    )?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// A loader that reports success without the stream or enumerator it was asked
/// for leaves nothing to call.
fn check_stream(
    engine: &mut dyn wie_cpu::CpuEngine,
    _state: &mut crate::WinApiState,
    frame: &CallFrame,
) -> Result<Verdict> {
    const { assert!(STREAM == ENUMERATOR) };
    Ok(match read_u64(engine, frame.scratch + STREAM)? {
        0 => Verdict::Stop(E_FAIL),
        _ => Verdict::Continue,
    })
}

/// Copy the fragment out while the guest still holds it.
fn take_fragment(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    frame: &CallFrame,
) -> Result<Verdict> {
    let size = read_u64(engine, frame.scratch + SIZE)?;
    let fragment = read_u64(engine, frame.scratch + FRAGMENT)?;
    if fragment != 0 && size != 0 && size <= MAX_FILE_SIZE {
        let mut data = vec![0_u8; usize::try_from(size).unwrap_or(0)];
        // An unreadable fragment is the guest's bad font, not a failed session.
        if read_bytes(engine, fragment, &mut data).is_ok() {
            state.dwrite().incoming_font.insert(frame.scratch, data);
        }
    }
    Ok(Verdict::Continue)
}

/// The [`CustomFile`] for `data`; `None` when the guest heap is exhausted.
fn intern(ctx: &mut HandlerContext<'_>, data: Vec<u8>) -> Result<Option<Arc<CustomFile>>> {
    if let Some(file) = ctx.state.dwrite().custom_file_with(&data) {
        return Ok(Some(file));
    }
    let key_address = alloc(ctx, u64::from(KEY_SIZE));
    if key_address == 0 {
        return Ok(None);
    }
    let dwrite = ctx.state.dwrite();
    dwrite
        .custom_files
        .retain(|_, file| file.strong_count() > 0);
    dwrite.next_custom_file = dwrite.next_custom_file.wrapping_add(1);
    let key = CUSTOM_KEY | dwrite.next_custom_file;
    let file = Arc::new(CustomFile {
        key,
        key_address,
        faces: (0..face_count(&data)).map(|_| OnceLock::new()).collect(),
        data: Arc::new(data),
    });
    dwrite.custom_files.insert(key, Arc::downgrade(&file));
    write_u32(&mut *ctx.engine, key_address, file.key)?;
    Ok(Some(file))
}

/// `IDWriteFactory::CreateCustomFontCollection(loader, key, keySize,
/// ppCollection)`: every face of every file the guest's enumerator lists.
pub(super) fn factory_create_custom_collection(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let frame = match guest_call::in_flight(ctx)? {
        Some(frame) => frame,
        None => {
            let factory = ctx.engine.read_rcx()?;
            let loader = arg(&mut *ctx.engine, 1)?;
            let key = arg(&mut *ctx.engine, 2)?;
            let key_size = u64::from(super::read_u32_arg(ctx, 3)?);
            let out = arg(&mut *ctx.engine, 4)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, out, 0)?;
            if loader == 0 {
                return ctx.finish(E_INVALIDARG);
            }
            let frame = guest_call::open(ctx, [factory, key, key_size, out])?;
            for (offset, value) in [
                (FIFTH_ARGUMENT, frame.scratch + ENUMERATOR),
                (LOADER, loader),
                (ENUMERATOR, 0),
                (HAS_FILE, 0),
                (FILE, 0),
            ] {
                write_u64(&mut *ctx.engine, frame.scratch + offset, value)?;
            }
            frame
        }
    };
    let [factory, key, key_size, out] = frame.seeds;
    let on_enumerator = |slot, argument| Step::Call {
        object: ENUMERATOR,
        slot,
        args: [
            Arg::Scratch(ENUMERATOR),
            Arg::Value(argument),
            Arg::Value(0),
            Arg::Value(0),
        ],
        // A failure leaves the zeroed out-parameter, which ends the loop.
        check: Check::Ignore,
    };
    let script = [
        Step::Call {
            object: LOADER,
            slot: CREATE_ENUMERATOR_FROM_KEY,
            args: [
                Arg::Scratch(LOADER),
                Arg::Value(factory),
                Arg::Value(key),
                Arg::Value(key_size),
            ],
            check: Check::Hresult,
        },
        Step::Host(check_stream),
        on_enumerator(MOVE_NEXT, frame.scratch + HAS_FILE),
        Step::Host(check_current),
        on_enumerator(GET_CURRENT_FONT_FILE, frame.scratch + FILE),
        Step::Host(take_file),
        on_enumerator(RELEASE, 0),
    ];
    let failed = match guest_call::drive(ctx, &script)? {
        Outcome::Pending(result) => return Ok(result),
        Outcome::Done { failed } => failed,
    };
    let custom = ctx
        .state
        .dwrite()
        .incoming_faces
        .remove(&frame.scratch)
        .unwrap_or_default();
    if let Some(code) = failed {
        return ctx.finish(code);
    }
    let mut families: Vec<String> = custom.iter().map(|face| face.family.clone()).collect();
    families.sort();
    families.dedup();
    let object = forge(
        ctx,
        HostComIface::DWriteFontCollection,
        COLLECTION_SLOTS,
        ObjectRecord::Collection(CollectionRecord {
            families: Some(families),
            custom,
        }),
    )?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// `MoveNext` answered: leave the loop when it is past the last file.
fn check_current(
    engine: &mut dyn wie_cpu::CpuEngine,
    _state: &mut crate::WinApiState,
    frame: &CallFrame,
) -> Result<Verdict> {
    // A `BOOL`: the upper half of the scratch word is never written.
    let has_file = read_u64(engine, frame.scratch + HAS_FILE)? != 0;
    write_u64(engine, frame.scratch + HAS_FILE, 0)?;
    write_u64(engine, frame.scratch + FILE, 0)?;
    Ok(if has_file {
        Verdict::Continue
    } else {
        Verdict::Jump(LOOP_END_STEP)
    })
}

/// Collect the current file's faces and drop the reference it came with.
fn take_file(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    frame: &CallFrame,
) -> Result<Verdict> {
    let object = read_u64(engine, frame.scratch + FILE)?;
    let dwrite = state.dwrite();
    let file = match dwrite.record(object) {
        Some(ObjectRecord::FontFile(FontFileRecord {
            source: FileSource::Custom(file),
            ..
        })) => Some(Arc::clone(file)),
        _ => None,
    };
    if let Some(file) = file {
        dwrite
            .incoming_faces
            .entry(frame.scratch)
            .or_default()
            .extend(CustomFile::records(&file));
    }
    dwrite.release(object);
    Ok(Verdict::Jump(LOOP_STEP))
}
