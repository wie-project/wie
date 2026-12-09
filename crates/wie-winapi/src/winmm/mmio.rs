//! `mmio*` — the RIFF file I/O the MCI codecs parse their media through.
//!
//! Wine 11's `mciavi32.dll` imports exactly six of these (`mmioOpenW`,
//! `mmioClose`, `mmioRead`, `mmioSeek`, `mmioDescend`, `mmioAscend`) and parses
//! an AVI the way every RIFF consumer does: `MMIO_FINDRIFF` down into the form,
//! `MMIO_FINDCHUNK` for each child, `mmioRead` the child's data, `mmioAscend`
//! out of it. The chunk walk is therefore the part that has to be faithful, and
//! it is the part implemented here.
//!
//! The buffering half of the contract — the `MMIOINFO` buffer
//! (`pchBuffer`/`pchNext`/`pchEndRead`/`pchEndWrite`, `mmioGetInfo`,
//! `mmioSetInfo`, `mmioAdvance`) — is deliberately not modelled: every call
//! reads and seeks the host stream directly, which is the "unbuffered" mode the
//! same API offers (`MMIOINFO::pchBuffer == NULL`). A guest that inspects those
//! fields sees NULL, and nothing in the import set does.
//!
//! Bytes come from the guest VFS: the guest `C:\…` name is resolved against the
//! current directory and then the bottle exactly as `CreateFileW` does, so a
//! guest can never name a raw host path here.

use anyhow::{Context, Result};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use wie_cpu::CpuEngine;

use crate::state::WinApiState;
use crate::{HandlerContext, WinApiHandlerResult};

/// First `HMMIO` handed out (0 = unseeded). Nonzero, and disjoint from the
/// timer (`0x5500_0001`) and wave-out (`0x5500_0101`) handle ranges below it.
pub(crate) const MMIO_HANDLE_BASE: u64 = 0x5500_1001;

/// `MMSYSERR_NOERROR` — `mmioClose`/`mmioDescend`/`mmioAscend` success.
const MMSYSERR_NOERROR: u64 = 0;

/// `MMIO_RWMODE` — the access-mode bits of `fdwOpen`.
const MMIO_RWMODE: u32 = 0x0000_0003;
/// `MMIO_WRITE` — open for writing.
pub(crate) const MMIO_WRITE: u32 = 0x0000_0001;
/// `MMIO_READWRITE` — open for both.
const MMIO_READWRITE: u32 = 0x0000_0002;
/// `MMIO_CREATE` — create the file if it does not exist (and truncate it).
pub(crate) const MMIO_CREATE: u32 = 0x0000_1000;
/// `MMIO_PARSE` — return the full path in the caller's buffer, open nothing.
pub(crate) const MMIO_PARSE: u32 = 0x0000_0100;
/// `MMIO_DELETE` — delete the file, open nothing.
const MMIO_DELETE: u32 = 0x0000_0200;
/// `MMIO_EXIST` — report whether the file exists, open nothing.
pub(crate) const MMIO_EXIST: u32 = 0x0000_4000;
/// `MMIO_FINDCHUNK` — search for a child chunk with `MMCKINFO::ckid`.
pub(crate) const MMIO_FINDCHUNK: u32 = 0x0000_0010;
/// `MMIO_FINDRIFF` — search for a `RIFF` chunk with `MMCKINFO::fccType`.
pub(crate) const MMIO_FINDRIFF: u32 = 0x0000_0020;
/// `MMIO_FINDLIST` — search for a `LIST` chunk with `MMCKINFO::fccType`.
pub(crate) const MMIO_FINDLIST: u32 = 0x0000_0040;

/// `mmioFOURCC('R','I','F','F')` — the chunk id of a RIFF form.
pub(crate) const FOURCC_RIFF: u32 = 0x4646_4952;
/// `mmioFOURCC('L','I','S','T')` — the chunk id of a RIFF list.
const FOURCC_LIST: u32 = 0x5453_494C;

/// `MMIOERR_FILENOTFOUND` — the named file exists nowhere the bottle reaches.
const MMIOERR_FILENOTFOUND: u64 = 257;
/// `MMIOERR_CANNOTOPEN` — the guest named something WIE cannot open (an
/// `MMIO_FHOPEN` handle, a file the host refuses).
const MMIOERR_CANNOTOPEN: u64 = 259;
/// `MMIOERR_CANNOTSEEK` — the seek target is not a legal file position.
const MMIOERR_CANNOTSEEK: u64 = 263;
/// `MMIOERR_CHUNKNOTFOUND` — the search walked off the file (or the parent
/// chunk) without finding the requested chunk.
const MMIOERR_CHUNKNOTFOUND: u64 = 265;
/// `MMIOERR_INVALIDFILE` — the `HMMIO` names no open file.
const MMIOERR_INVALIDFILE: u64 = 272;

/// `MAX_PATH` — the longest `mmioOpenW` file name (`MMIO_PARSE` writes back
/// into the caller's buffer, which Windows sizes at `MAX_PATH`).
const MAX_MMIO_PATH: usize = 260;

/// Bytes moved per guest `mem_write` in `mmioRead`, so one read never
/// materialises a guest-sized allocation.
const MMIO_READ_CHUNK: usize = 64 * 1024;

/// `SEEK_SET` — the origin `mmioSeek` defaults to.
const SEEK_SET: i32 = 0;
/// `SEEK_CUR` — relative to the current position.
const SEEK_CUR: i32 = 1;
/// `SEEK_END` — relative to the end of the file.
const SEEK_END: i32 = 2;

// `MMIOINFO` field offsets on x86-64 (mmiscapi.h): `dwFlags`, `fccIOProc`,
// `pIOProc`, `wErrorRet`, `htask`, `cchBuffer`, `pchBuffer`, `pchNext`,
// `pchEndRead`, `pchEndWrite`, `lBufOffset`, `lDiskOffset`, `adwInfo[3]`,
// `dwReserved1`, `dwReserved2`, `hmmio` — 112 bytes with the pointer-alignment
// pads.
const MMIOINFO_DWFLAGS: u64 = 0;
const MMIOINFO_WERRORRET: u64 = 16;
const MMIOINFO_CCHBUFFER: u64 = 32;
const MMIOINFO_PCHBUFFER: u64 = 40;
const MMIOINFO_PCHNEXT: u64 = 48;
const MMIOINFO_PCHENDREAD: u64 = 56;
const MMIOINFO_PCHENDWRITE: u64 = 64;
const MMIOINFO_LBUFOFFSET: u64 = 72;
const MMIOINFO_LDISKOFFSET: u64 = 76;
const MMIOINFO_HMMIO: u64 = 104;

/// Guest `MMCKINFO`: four `FOURCC`/`DWORD` pairs and the flags word, 20 bytes
/// with no padding on x86-64.
#[derive(Debug, Clone, Copy, Default)]
struct MmckInfo {
    ckid: u32,
    cksize: u32,
    fcc_type: u32,
    data_offset: u32,
    flags: u32,
}

impl MmckInfo {
    /// Offset of `dwDataOffset` in the guest structure.
    const DATA_OFFSET: u64 = 12;
    /// `sizeof(MMCKINFO)` on x86-64.
    const SIZE: usize = 20;

    /// Read the structure at `va`.
    fn read(engine: &mut dyn CpuEngine, va: u64) -> Result<Self> {
        let mut bytes = [0_u8; Self::SIZE];
        engine
            .mem_read(va, &mut bytes)
            .with_context(|| format!("failed to read MMCKINFO at {va:#x}"))?;
        let word = |offset: usize| {
            let mut word = [0_u8; 4];
            if let Some(slot) = bytes.get(offset..offset.saturating_add(4)) {
                word.copy_from_slice(slot);
            }
            u32::from_le_bytes(word)
        };
        Ok(Self {
            ckid: word(0),
            cksize: word(4),
            fcc_type: word(8),
            data_offset: word(12),
            flags: word(16),
        })
    }

    /// The structure's bytes, for writing back once `mmioDescend` filled it.
    fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut bytes = [0_u8; Self::SIZE];
        for (offset, value) in [
            (0_u64, self.ckid),
            (4, self.cksize),
            (8, self.fcc_type),
            (Self::DATA_OFFSET, self.data_offset),
            (16, self.flags),
        ] {
            let start = usize::try_from(offset).unwrap_or(0);
            if let Some(slot) = bytes.get_mut(start..start.saturating_add(4)) {
                slot.copy_from_slice(&value.to_le_bytes());
            }
        }
        bytes
    }
}

/// A RIFF chunk header as read from the open file.
#[derive(Debug, Clone, Copy)]
struct ChunkHeader {
    id: u32,
    /// The data portion's length, excluding the 8-byte header and any pad byte.
    size: u32,
    /// The form (`RIFF`) or list (`LIST`) type, `0` for any other chunk id.
    form_type: u32,
}

impl ChunkHeader {
    /// The file offset just past this chunk, pad byte included — where a walk
    /// looks for the next chunk header.
    fn end_of(&self, header_at: u64) -> u64 {
        header_at
            .saturating_add(8)
            .saturating_add(u64::from(self.size))
            .saturating_add(u64::from(self.size & 1))
    }

    /// The offset of the data portion: `MMCKINFO::dwDataOffset`, and the
    /// position `mmioDescend` leaves for a plain chunk.
    fn data_offset_of(&self, header_at: u64) -> u64 {
        header_at.saturating_add(8)
    }

    /// Whether this header is the chunk `mmioDescend` was asked to find.
    fn matches(&self, request: &MmckInfo, flags: u32) -> bool {
        if flags & MMIO_FINDRIFF != 0 {
            self.id == FOURCC_RIFF && self.form_type == request.fcc_type
        } else if flags & MMIO_FINDLIST != 0 {
            self.id == FOURCC_LIST && self.form_type == request.fcc_type
        } else {
            self.id == request.ckid
        }
    }
}

/// One open `mmio` file: the state behind an `HMMIO`.
#[derive(Debug)]
pub(crate) struct MmioFile {
    /// The guest-visible handle.
    handle: u64,
    /// The backing host stream, `None` for a memory file.
    stream: Option<File>,
    /// The backing bytes of a memory file (`mmioOpenW(NULL, …)`).
    memory: Vec<u8>,
    /// The current byte offset, which is the guest's logical file position.
    offset: u64,
}

impl MmioFile {
    /// Whether this is a memory file rather than a host file.
    const fn is_memory(&self) -> bool {
        self.stream.is_none()
    }

    /// The current file length in bytes.
    fn len(&self) -> u64 {
        if self.is_memory() {
            return u64::try_from(self.memory.len()).unwrap_or(0);
        }
        self.stream
            .as_ref()
            .and_then(|stream| stream.metadata().ok())
            .map_or(0, |metadata| metadata.len())
    }

    /// Read up to `buffer.len()` bytes at `offset`. Returns the byte count, or
    /// `None` when reading fails (`mmioRead`'s `-1`).
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> Option<usize> {
        if self.is_memory() {
            let start = usize::try_from(offset).ok()?;
            let available = self.memory.len().saturating_sub(start);
            let count = available.min(buffer.len());
            if count == 0 {
                return Some(0);
            }
            let source = self.memory.get(start..start.saturating_add(count))?;
            buffer.get_mut(..count)?.copy_from_slice(source);
            return Some(count);
        }
        let stream = self.stream.as_mut()?;
        stream.seek(SeekFrom::Start(offset)).ok()?;
        stream.read(buffer).ok()
    }

    /// Read the chunk header at `offset`, or `None` when it does not fit in the
    /// file.
    fn read_header(&mut self, offset: u64) -> Option<ChunkHeader> {
        let mut header = [0_u8; 8];
        if self.read_at(offset, &mut header)? < header.len() {
            return None;
        }
        let id = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        let form_type = if id == FOURCC_RIFF || id == FOURCC_LIST {
            let mut form = [0_u8; 4];
            if self.read_at(offset.saturating_add(8), &mut form)? < form.len() {
                return None;
            }
            u32::from_le_bytes(form)
        } else {
            0
        };
        Some(ChunkHeader {
            id,
            size,
            form_type,
        })
    }

    /// Point the logical position at `offset`. Seeking past the end is legal
    /// (Windows allows it and the next read comes back short).
    fn seek_to(&mut self, offset: u64) {
        self.offset = offset;
    }
}

impl super::WinmmState {
    /// The open `mmio` file for `handle`.
    fn mmio_file_mut(&mut self, handle: u64) -> Option<&mut MmioFile> {
        self.mmio_files
            .iter_mut()
            .find(|file| file.handle == handle)
    }

    /// Register a freshly opened file and return its handle.
    fn insert_mmio_file(&mut self, mut file: MmioFile) -> u64 {
        if self.next_mmio_handle == 0 {
            self.next_mmio_handle = MMIO_HANDLE_BASE;
        }
        let handle = self.next_mmio_handle;
        self.next_mmio_handle = self.next_mmio_handle.saturating_add(1);
        file.handle = handle;
        self.mmio_files.push(file);
        handle
    }

    /// Drop the file behind `handle`, reporting whether it was open.
    fn remove_mmio_file(&mut self, handle: u64) -> bool {
        let before = self.mmio_files.len();
        self.mmio_files.retain(|file| file.handle != handle);
        self.mmio_files.len() != before
    }

    /// How many `mmio` files are open (test/verification accessor).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn open_mmio_count(&self) -> usize {
        self.mmio_files.len()
    }
}

/// Handles `WINMM.dll!mmioOpenW`.
///
/// Signature: `HMMIO mmioOpenW(LPWSTR szFileName, LPMMIOINFO pmmioinfo,
/// DWORD fdwOpen)`.
///
/// * `MMIO_PARSE` — resolves the name and writes the full guest path back into
///   the caller's `MAX_PATH` buffer, returning the non-NULL query answer (1).
/// * `MMIO_EXIST` — reports existence the same way, opening nothing.
/// * `MMIO_DELETE` — deletes the file and returns NULL, the documented success
///   answer for a delete.
/// * Otherwise opens the file through the bottle. A NULL `szFileName` opens a
///   memory file, which is how `MMIOINFO`-backed RIFF parsing works.
///
/// `MMIO_FHOPEN` (open from an already-open guest `HANDLE`) is not supported and
/// reports `MMIOERR_CANNOTOPEN`: nothing in the import set uses it, and a guest
/// handle would have to be resolved through `FileIoState` rather than the path
/// VFS this handler is built on.
pub(crate) fn handle_mmio_open_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let return_value = {
        let engine = &mut *ctx.engine;
        let file_va = engine
            .read_rcx()
            .context("failed to read RCX for mmioOpenW")?;
        let info_va = engine
            .read_rdx()
            .context("failed to read RDX for mmioOpenW")?;
        let flags_raw = engine
            .read_r8()
            .context("failed to read R8 for mmioOpenW")?;
        open_file(
            engine,
            &mut *ctx.state,
            file_va,
            info_va,
            u32::try_from(flags_raw & u64::from(u32::MAX)).unwrap_or(0),
        )?
    };
    ctx.finish(return_value)
}

/// The `mmioOpenW` body: `file_va == 0` is a memory file, everything else goes
/// through the guest VFS.
fn open_file(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    file_va: u64,
    info_va: u64,
    flags: u32,
) -> Result<u64> {
    if flags & (MMIO_PARSE | MMIO_EXIST) != 0 {
        if file_va == 0 {
            return Ok(0);
        }
        let name = crate::kernel32::read_wide_string_from_cpu(engine, file_va, MAX_MMIO_PATH)?;
        let cwd = state.file_io.cwd_utf8();
        let full_path = crate::vfs::resolve_full_windows_path(&cwd, &name);
        if flags & MMIO_EXIST != 0 {
            let exists = crate::vfs::guest_path_to_host(state.volumes(), &full_path)
                .is_some_and(|map| crate::vfs::host_file_len(&map.host).is_ok());
            return Ok(u64::from(exists));
        }
        // MMIO_PARSE leaves the caller holding the full path.
        crate::guest_string::write_utf16_c_string(engine, file_va, MAX_MMIO_PATH, &full_path)
            .context("failed to write the MMIO_PARSE path back")?;
        return Ok(1);
    }

    if file_va == 0 {
        // Memory file: no path, so no host file either. The guest's own
        // pchBuffer is not adopted — see the module docs.
        let handle = state.winmm().insert_mmio_file(MmioFile {
            handle: 0,
            stream: None,
            memory: Vec::new(),
            offset: 0,
        });
        fill_mmioinfo(engine, info_va, flags, handle)?;
        return Ok(handle);
    }

    let name = crate::kernel32::read_wide_string_from_cpu(engine, file_va, MAX_MMIO_PATH)?;
    let cwd = state.file_io.cwd_utf8();
    let full_path = crate::vfs::resolve_full_windows_path(&cwd, &name);
    let Some(map) = crate::vfs::guest_path_to_host(state.volumes(), &full_path) else {
        // An unmapped drive, or a `..` escape: Windows reports the file as
        // absent because the path is not one it can reach.
        set_mmio_error(engine, info_va, MMIOERR_FILENOTFOUND)?;
        return Ok(0);
    };

    if flags & MMIO_DELETE != 0 {
        if crate::vfs::remove_file_host(&map.host).is_err() {
            set_mmio_error(engine, info_va, MMIOERR_FILENOTFOUND)?;
        }
        return Ok(0);
    }

    let exists = crate::vfs::host_file_len(&map.host).is_ok();
    if !exists {
        if flags & MMIO_CREATE == 0 {
            set_mmio_error(engine, info_va, MMIOERR_FILENOTFOUND)?;
            return Ok(0);
        }
        if crate::vfs::create_host_file(&map.host).is_err() {
            set_mmio_error(engine, info_va, MMIOERR_FILENOTFOUND)?;
            return Ok(0);
        }
    }

    let Some(stream) = open_host_stream(&map.host, flags) else {
        set_mmio_error(engine, info_va, MMIOERR_CANNOTOPEN)?;
        return Ok(0);
    };
    let handle = state.winmm().insert_mmio_file(MmioFile {
        handle: 0,
        stream: Some(stream),
        memory: Vec::new(),
        offset: 0,
    });
    fill_mmioinfo(engine, info_va, flags, handle)?;
    Ok(handle)
}

/// Open the host stream with the access the file's `MMIO_RWMODE` asks for. A
/// read-only open uses `File::open`, so a guest can parse a file the bottle
/// holds without write permission.
fn open_host_stream(host: &Path, flags: u32) -> Option<File> {
    use std::fs::OpenOptions;
    match flags & MMIO_RWMODE {
        MMIO_WRITE => OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(flags & MMIO_CREATE != 0)
            .open(host)
            .ok(),
        MMIO_READWRITE => OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(flags & MMIO_CREATE != 0)
            .open(host)
            .ok(),
        _ => File::open(host).ok(),
    }
}

/// Write the documented output half of a guest `MMIOINFO` for a successful
/// open.
///
/// Only the fields Windows writes are touched: `dwFlags`, `wErrorRet`,
/// `lBufOffset`, `lDiskOffset` and `hmmio`, plus the buffer quartet, which
/// stays NULL because this implementation is unbuffered. `fccIOProc`, `adwInfo`
/// and the caller's own `pchBuffer`/`cchBuffer` are left exactly as the guest
/// set them.
fn fill_mmioinfo(engine: &mut dyn CpuEngine, info_va: u64, flags: u32, handle: u64) -> Result<()> {
    if info_va == 0 {
        return Ok(());
    }
    for (offset, value) in [
        (MMIOINFO_DWFLAGS, flags),
        (MMIOINFO_WERRORRET, 0),
        (MMIOINFO_LBUFOFFSET, 0),
        (MMIOINFO_LDISKOFFSET, 0),
    ] {
        engine
            .mem_write(info_va.saturating_add(offset), &value.to_le_bytes())
            .with_context(|| format!("failed to write MMIOINFO field at {offset:#04x}"))?;
    }
    for offset in [
        MMIOINFO_PCHBUFFER,
        MMIOINFO_PCHNEXT,
        MMIOINFO_PCHENDREAD,
        MMIOINFO_PCHENDWRITE,
    ] {
        engine
            .mem_write(info_va.saturating_add(offset), &0_u64.to_le_bytes())
            .with_context(|| format!("failed to clear MMIOINFO field at {offset:#04x}"))?;
    }
    engine
        .mem_write(
            info_va.saturating_add(MMIOINFO_CCHBUFFER),
            &0_i32.to_le_bytes(),
        )
        .context("failed to clear MMIOINFO.cchBuffer")?;
    engine
        .mem_write(
            info_va.saturating_add(MMIOINFO_HMMIO),
            &handle.to_le_bytes(),
        )
        .context("failed to write MMIOINFO.hmmio")?;
    Ok(())
}

/// Record a failure in the caller's `MMIOINFO::wErrorRet` and clear its handle.
fn set_mmio_error(engine: &mut dyn CpuEngine, info_va: u64, error: u64) -> Result<()> {
    if info_va == 0 {
        return Ok(());
    }
    let error = u32::try_from(error & u64::from(u32::MAX)).unwrap_or(0);
    engine
        .mem_write(
            info_va.saturating_add(MMIOINFO_WERRORRET),
            &error.to_le_bytes(),
        )
        .context("failed to write MMIOINFO.wErrorRet")?;
    engine
        .mem_write(info_va.saturating_add(MMIOINFO_HMMIO), &0_u64.to_le_bytes())
        .context("failed to clear MMIOINFO.hmmio")?;
    Ok(())
}

/// Handles `WINMM.dll!mmioClose`.
///
/// Signature: `MMRESULT mmioClose(HMMIO hmmio, UINT fuClose)`. `fuClose` is
/// reserved and must be zero; Windows ignores it and so does this. A handle that
/// names no open file reports `MMIOERR_INVALIDFILE`.
pub(crate) fn handle_mmio_close(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let return_value = {
        let engine = &mut *ctx.engine;
        let handle = engine
            .read_rcx()
            .context("failed to read RCX for mmioClose")?;
        let _flags = engine
            .read_rdx()
            .context("failed to read RDX for mmioClose")?;
        if ctx.state.winmm().remove_mmio_file(handle) {
            MMSYSERR_NOERROR
        } else {
            MMIOERR_INVALIDFILE
        }
    };
    ctx.finish(return_value)
}

/// Handles `WINMM.dll!mmioRead`.
///
/// Signature: `LONG mmioRead(HMMIO hmmio, HPSTR pch, LONG cch)`. Reads from the
/// current position into the guest buffer and advances it; a short read means
/// end of file. Returns `-1` for an unknown handle or a failed host read, which
/// is the documented `LONG` error answer.
pub(crate) fn handle_mmio_read(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let return_value = {
        let engine = &mut *ctx.engine;
        let handle = engine
            .read_rcx()
            .context("failed to read RCX for mmioRead")?;
        let buffer_va = engine
            .read_rdx()
            .context("failed to read RDX for mmioRead")?;
        let count = engine.read_r8().context("failed to read R8 for mmioRead")?;
        read_into_guest(
            engine,
            &mut *ctx.state,
            handle,
            buffer_va,
            u32::try_from(count & u64::from(u32::MAX)).unwrap_or(0),
        )?
    };
    ctx.finish(return_value)
}

/// The `mmioRead` body: a `LONG` count, so the signed 32-bit range is the cap.
fn read_into_guest(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    handle: u64,
    buffer_va: u64,
    count: u32,
) -> Result<u64> {
    let count = usize::try_from(count).unwrap_or(0);
    let Some(file) = state.winmm().mmio_file_mut(handle) else {
        return Ok(u64::MAX);
    };
    if count == 0 || buffer_va == 0 {
        return Ok(0);
    }

    let mut chunk = vec![0_u8; count.min(MMIO_READ_CHUNK)];
    let mut total = 0_usize;
    while total < count {
        let want = (count - total).min(chunk.len());
        let at = file.offset;
        let Some(got) = file.read_at(at, &mut chunk[..want]) else {
            return Ok(u64::MAX);
        };
        if got == 0 {
            break;
        }
        engine
            .mem_write(
                buffer_va.saturating_add(u64::try_from(total).unwrap_or(0)),
                &chunk[..got],
            )
            .context("failed to write the mmioRead bytes")?;
        file.seek_to(at.saturating_add(u64::try_from(got).unwrap_or(0)));
        total = total.saturating_add(got);
        if got < want {
            break;
        }
    }
    Ok(u64::try_from(total).unwrap_or(0))
}

/// Handles `WINMM.dll!mmioSeek`.
///
/// Signature: `LONG mmioSeek(HMMIO hmmio, LONG lOffset, int iOrigin)` with the
/// `SEEK_SET`/`SEEK_CUR`/`SEEK_END` origins. Returns the new offset from the
/// start of the file, or `-1` when the handle is unknown or the target lands
/// before the start of the file.
pub(crate) fn handle_mmio_seek(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let return_value = {
        let engine = &mut *ctx.engine;
        let handle = engine
            .read_rcx()
            .context("failed to read RCX for mmioSeek")?;
        let offset_raw = engine
            .read_rdx()
            .context("failed to read RDX for mmioSeek")?;
        let origin_raw = engine.read_r8().context("failed to read R8 for mmioSeek")?;
        // Both arguments are 32-bit; the low halves are the signed values.
        let offset_low = u32::try_from(offset_raw & u64::from(u32::MAX)).unwrap_or(0);
        let offset = i64::from(i32::from_le_bytes(offset_low.to_le_bytes()));
        let origin = i32::try_from(origin_raw & u64::from(u32::MAX)).unwrap_or(SEEK_SET);

        seek(&mut *ctx.state, handle, offset, origin)
    };
    ctx.finish(return_value)
}

/// The `mmioSeek` body.
fn seek(state: &mut WinApiState, handle: u64, offset: i64, origin: i32) -> u64 {
    let Some(file) = state.winmm().mmio_file_mut(handle) else {
        return u64::MAX;
    };
    let base = match origin {
        SEEK_CUR => file.offset,
        SEEK_END => file.len(),
        _ => 0,
    };
    let Some(target) = seek_target(base, offset) else {
        return u64::MAX;
    };
    file.seek_to(target);
    let long = i32::try_from(target).unwrap_or(-1);
    u64::from(u32::from_ne_bytes(long.to_le_bytes()))
}

/// `base + offset` as a file position, `None` when it lands before the start of
/// the file.
fn seek_target(base: u64, offset: i64) -> Option<u64> {
    if offset >= 0 {
        return base.checked_add(u64::try_from(offset).ok()?);
    }
    base.checked_sub(offset.unsigned_abs())
}

/// Handles `WINMM.dll!mmioDescend`.
///
/// Signature: `MMRESULT mmioDescend(HMMIO hmmio, LPMMCKINFO pmmcki,
/// const MMCKINFO *pmmckiParent, UINT fuDescend)`.
///
/// With `MMIO_FINDCHUNK`/`MMIO_FINDRIFF`/`MMIO_FINDLIST` the walk starts at the
/// current position and steps chunk by chunk — an 8-byte header plus the data
/// rounded up to an even length — until the requested chunk matches, bounded by
/// the parent chunk's data end or the file end. With no flags it descends into
/// the chunk that begins at the current position. On success the position ends
/// at the chunk's data, or just past the form type for a `RIFF`/`LIST` chunk
/// (12 bytes in), which is what every RIFF consumer relies on.
pub(crate) fn handle_mmio_descend(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let return_value = {
        let engine = &mut *ctx.engine;
        let handle = engine
            .read_rcx()
            .context("failed to read RCX for mmioDescend")?;
        let info_va = engine
            .read_rdx()
            .context("failed to read RDX for mmioDescend")?;
        let parent_va = engine
            .read_r8()
            .context("failed to read R8 for mmioDescend")?;
        let flags_raw = engine
            .read_r9()
            .context("failed to read R9 for mmioDescend")?;
        descend(
            engine,
            &mut *ctx.state,
            handle,
            info_va,
            parent_va,
            u32::try_from(flags_raw & u64::from(u32::MAX)).unwrap_or(0),
        )?
    };
    ctx.finish(return_value)
}

/// The `mmioDescend` body.
fn descend(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    handle: u64,
    info_va: u64,
    parent_va: u64,
    flags: u32,
) -> Result<u64> {
    if info_va == 0 {
        return Ok(MMIOERR_INVALIDFILE);
    }
    let request = MmckInfo::read(engine, info_va)?;
    let parent = if parent_va == 0 {
        None
    } else {
        Some(MmckInfo::read(engine, parent_va)?)
    };
    let Some(file) = state.winmm().mmio_file_mut(handle) else {
        return Ok(MMIOERR_INVALIDFILE);
    };

    let file_len = file.len();
    let search_end = parent.map_or(file_len, |parent| {
        u64::from(parent.data_offset)
            .saturating_add(u64::from(parent.cksize))
            .min(file_len)
    });
    let searching = flags & (MMIO_FINDCHUNK | MMIO_FINDRIFF | MMIO_FINDLIST) != 0;

    let found = if searching {
        let mut position = file.offset;
        loop {
            if position.saturating_add(8) > search_end {
                break None;
            }
            let Some(header) = file.read_header(position) else {
                break None;
            };
            if header.matches(&request, flags) {
                break Some((position, header));
            }
            let next = header.end_of(position);
            if next <= position {
                // A malformed chunk that does not advance the walk.
                break None;
            }
            position = next;
        }
    } else {
        file.read_header(file.offset)
            .map(|header| (file.offset, header))
    };

    let Some((header_at, header)) = found else {
        return Ok(MMIOERR_CHUNKNOTFOUND);
    };

    // A RIFF/LIST descent lands past the form type; every other chunk on its
    // data.
    let data_at = match header.id {
        FOURCC_RIFF | FOURCC_LIST => header.data_offset_of(header_at).saturating_add(4),
        _ => header.data_offset_of(header_at),
    };
    file.seek_to(data_at);
    let filled = MmckInfo {
        ckid: header.id,
        cksize: header.size,
        fcc_type: header.form_type,
        data_offset: u32::try_from(header.data_offset_of(header_at)).unwrap_or(0),
        flags: 0,
    };
    engine
        .mem_write(info_va, &filled.to_bytes())
        .with_context(|| format!("failed to write MMCKINFO at {info_va:#x}"))?;
    Ok(MMSYSERR_NOERROR)
}

/// Handles `WINMM.dll!mmioAscend`.
///
/// Signature: `MMRESULT mmioAscend(HMMIO hmmio, LPMMCKINFO pmmcki,
/// UINT fuAscend)`. Seeks just past the chunk's data, pad byte included.
/// `fuAscend` is reserved and must be zero, and the `MMIO_DIRTY` write-back path
/// is not modelled because no export in the import set writes a chunk —
/// `mmioWrite`/`mmioCreateChunk` are not implemented.
pub(crate) fn handle_mmio_ascend(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let return_value = {
        let engine = &mut *ctx.engine;
        let handle = engine
            .read_rcx()
            .context("failed to read RCX for mmioAscend")?;
        let info_va = engine
            .read_rdx()
            .context("failed to read RDX for mmioAscend")?;
        let _flags = engine
            .read_r8()
            .context("failed to read R8 for mmioAscend")?;
        ascend(engine, &mut *ctx.state, handle, info_va)?
    };
    ctx.finish(return_value)
}

/// The `mmioAscend` body.
fn ascend(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    handle: u64,
    info_va: u64,
) -> Result<u64> {
    if info_va == 0 {
        return Ok(MMIOERR_INVALIDFILE);
    }
    let chunk = MmckInfo::read(engine, info_va)?;
    let Some(file) = state.winmm().mmio_file_mut(handle) else {
        return Ok(MMIOERR_INVALIDFILE);
    };
    let position = u64::from(chunk.data_offset)
        .saturating_add(u64::from(chunk.cksize))
        .saturating_add(u64::from(chunk.cksize & 1));
    if i32::try_from(position).is_err() {
        return Ok(MMIOERR_CANNOTSEEK);
    }
    file.seek_to(position);
    Ok(MMSYSERR_NOERROR)
}
