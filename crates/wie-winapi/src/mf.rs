//! Handles `MFPLAT.dll`, `MF.dll`, `MFREADWRITE.dll`, `MFPLAY.dll`, `EVR.dll`,
//! `DXVA2.dll`, `WINEDMO.dll` and `WINEGSTREAMER.dll` — the Media Foundation
//! core stack (Tier 4).
//!
//! Pure Rust (zero `unsafe`) implementation of the platform exports plus the
//! nine host COM interfaces a media pipeline is built from: `IMFAttributes`,
//! `IMFMediaType`, `IMFMediaBuffer`, `IMFSample`, `IMFByteStream`,
//! `IMFSourceReader`, `IMFSinkWriter`, `IMFDXGIDeviceManager` and
//! `IMediaObject`.
//!
//! ## What is real, and what is honest
//!
//! The attribute/media-type/sample/buffer model is real: an attribute store
//! keeps typed values under GUID keys and answers every `IMFAttributes` query
//! (`GetItem`, `Compare`, `GetItemByIndex`, …); a buffer's payload IS the
//! coherent guest block `Lock` hands out, so the guest writes where the emulator
//! reads; a sample aggregates buffers and reports their summed length.
//!
//! Two paths move media, and both do it end to end rather than pretending:
//!
//! * `MFCreateSourceReaderFromURL` and `MFCreateSourceReaderFromByteStream`
//!   open a real container and hand out decoded media. Audio goes through
//!   [`source`]: `symphonia` demuxes WAV/ADPCM, MP1/2/3, AAC, FLAC, OGG/Vorbis
//!   and MP4/M4A and decodes to interleaved PCM16, so `ReadSample` returns
//!   samples with real timestamps, `SetCurrentPosition` seeks the demuxer, and
//!   `GetCurrentMediaType` reports what the decoder actually produces. The two
//!   G.711 codecs a WAVE file announces (u-law, A-law) are not in that set and go
//!   through [`law`], AudioToolbox's converter, decoded to the same PCM16.
//!   Video goes through [`iso`] and a decoder: an MP4 visual track's sample table
//!   is parsed for real, its H.264 samples are decoded by the portable Rust
//!   decoder in [`h264`] to NV12, and the reader reports the coded type as native
//!   (`MFVideoFormat_H264`) and the decoded one as current
//!   (`MFVideoFormat_NV12`) — the shape `mfreadwrite` has. A track of any other
//!   codec is handed to `safe_media::video` (VideoToolbox), which decodes HEVC,
//!   MPEG-4 Part 2, MJPEG and ProRes to packed BGRA — reported as
//!   `MFVideoFormat_RGB32` — where macOS has a decoder for it.
//!
//!   A refusal is as precise as the answer gets: a codec WIE knows and has no
//!   decoder for (WMV/VC-1 in an AVI or an MP4, WMA in a WAVE or an ASF
//!   container) reports `MF_E_TOPO_CODEC_NOT_FOUND` with a trace line naming it,
//!   and everything else reports `MF_E_UNSUPPORTED_BYTESTREAM_TYPE`. Either way,
//!   no invented frames.
//! * `IMFSinkWriter` writes a real RIFF/WAVE file: `AddStream` +
//!   `SetInputMediaType` fix the format, `WriteSample` appends the sample bytes
//!   it is handed, and `Finalize` stamps the header. Samples are written in the
//!   *input* format, because WIE converts nothing — a header claiming the target
//!   format would describe samples that are not there.
//!
//! Everything that would need a media pipeline WIE does not have — the media
//! session, the event queue, async results, presentation/stream descriptors,
//! video renderers, the EVR, `DXVA2CreateVideoService` — answers the HRESULT
//! that says so (`E_NOTIMPL`, `MF_E_UNSUPPORTED_SERVICE`) with a nulled
//! out-pointer, rather than handing back an object that cannot work. The one
//! different shape is `MFEnumDeviceSources`, which reports zero capture
//! devices: that is a true answer, not a stub.
//!
//! `IMediaObject` (DMO) is a PCM pass-through sink. It negotiates and validates
//! real `DMO_MEDIA_TYPE`s and accepts input buffers; `ProcessOutput` answers
//! `E_NOTIMPL` because delivering decoded bytes into a caller-supplied
//! `IMediaBuffer` would mean calling `Lock` on a guest object, and a host
//! handler cannot re-enter guest code.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use foldhash::HashMap;

use crate::fake_va::HostComIface;
use crate::guest_memory::{
    read_bytes, read_u32, read_u64, write_bytes, write_u16, write_u32, write_u64,
};
use crate::guest_string::{read_utf16_lossy, utf16_units_to_le, write_utf16_c_string};
use crate::host_com::{IID_IUNKNOWN, alloc_host_com_object, parse_com_slot};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

// The reader's decoding half: demuxing and audio decoding in `source`, the MP4
// visual track's sample table in `iso`, its H.264 bitstream in `h264`, the
// codecs only the platform decodes in `law` (AudioToolbox) and
// `safe_media::video` (VideoToolbox), and the identification of the Windows
// Media codecs WIE has no decoder for in `codecs`.
mod codecs;
mod h264;
mod iso;
#[cfg(target_os = "macos")]
mod law;
mod source;

// ── HRESULTs ────────────────────────────────────────────────────────────────

const S_OK: u64 = 0;
const S_FALSE: u64 = 1;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_OUTOFMEMORY: u64 = 0x8007_000E;
const E_INVALIDARG: u64 = 0x8007_0057;
const CLASS_E_CLASSNOTAVAILABLE: u64 = 0x8004_0111;
/// `HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND)`.
const HRESULT_FILE_NOT_FOUND: u64 = 0x8007_0002;
/// `HRESULT_FROM_WIN32(ERROR_PATH_NOT_FOUND)`.
const HRESULT_PATH_NOT_FOUND: u64 = 0x8007_0003;

/// `MF_E_INVALIDREQUEST`.
const MF_E_INVALIDREQUEST: u64 = 0xC00D_36B2;
/// `MF_E_INVALIDSTREAMNUMBER`.
const MF_E_INVALIDSTREAMNUMBER: u64 = 0xC00D_36B3;
/// `MF_E_INVALIDMEDIATYPE`.
const MF_E_INVALIDMEDIATYPE: u64 = 0xC00D_36B4;
/// `MF_E_NOT_INITIALIZED`.
const MF_E_NOT_INITIALIZED: u64 = 0xC00D_36B6;
/// `MF_E_UNSUPPORTED_REPRESENTATION`.
const MF_E_UNSUPPORTED_REPRESENTATION: u64 = 0xC00D_36B7;
/// `MF_E_NO_MORE_TYPES`.
const MF_E_NO_MORE_TYPES: u64 = 0xC00D_36B9;
/// `MF_E_UNSUPPORTED_SERVICE`.
const MF_E_UNSUPPORTED_SERVICE: u64 = 0xC00D_36BA;
/// `MF_E_UNSUPPORTED_BYTESTREAM_TYPE`.
const MF_E_UNSUPPORTED_BYTESTREAM_TYPE: u64 = 0xC00D_36C4;
/// `MF_E_NO_SAMPLE_TIMESTAMP`.
const MF_E_NO_SAMPLE_TIMESTAMP: u64 = 0xC00D_36C8;
/// `MF_E_NO_SAMPLE_DURATION`.
const MF_E_NO_SAMPLE_DURATION: u64 = 0xC00D_36C9;
/// `MF_E_BAD_STARTUP_VERSION`.
const MF_E_BAD_STARTUP_VERSION: u64 = 0xC00D_36E3;
/// `MF_E_ATTRIBUTENOTFOUND`.
const MF_E_ATTRIBUTENOTFOUND: u64 = 0xC00D_36E6;

/// `DMO_E_INVALIDSTREAMINDEX`.
const DMO_E_INVALIDSTREAMINDEX: u64 = 0x8004_0201;
/// `DMO_E_INVALIDTYPE` — the type is not one this DMO processes.
const DMO_E_INVALIDTYPE: u64 = 0x8004_0202;
/// `DMO_E_TYPE_NOT_SET` — no media type was negotiated for the stream.
const DMO_E_TYPE_NOT_SET: u64 = 0x8004_0203;
/// `DMO_E_NOTACCEPTING` — the DMO still holds the input it was last given.
const DMO_E_NOTACCEPTING: u64 = 0x8004_0204;
/// `DMO_E_NO_MORE_ITEMS` — the type enumeration is exhausted.
const DMO_E_NO_MORE_ITEMS: u64 = 0x8004_0206;

// ── Media Foundation constants ──────────────────────────────────────────────

/// `MF_VERSION` — `MF_SDK_VERSION` 2 in the high word, `MF_API_VERSION` 0x0070
/// in the low one. `MFStartup` rejects anything else, as `mfplat` does.
const MF_VERSION: u32 = 0x0002_0070;

/// `MF_SOURCE_READER_FIRST_AUDIO_STREAM` — the selector naming stream 0.
const STREAM_FIRST_AUDIO: u32 = 0xFFFF_FFFD;
/// `MF_SOURCE_READER_ALL_STREAMS`.
const STREAM_ALL: u32 = 0xFFFF_FFFE;
/// `MF_SOURCE_READER_FIRST_VIDEO_STREAM`.
const STREAM_FIRST_VIDEO: u32 = 0xFFFF_FFFC;

/// `MF_SOURCE_READERF_ENDOFSTREAM` — `ReadSample` reached the end of the data.
const READER_F_ENDOFSTREAM: u32 = 0x0000_0002;

/// `MF_ATTRIBUTES_MATCH_TYPE` values `Compare` accepts.
const MATCH_OURS: u32 = 0;
const MATCH_THEIRS: u32 = 1;
const MATCH_INTERSECTION: u32 = 2;
const MATCH_SMALLER: u32 = 3;

/// `MF_MEDIATYPE_EQUAL_*` bits `IMFMediaType::IsEqual` reports.
const MT_EQUAL_MAJOR_TYPES: u32 = 0x0000_0001;
const MT_EQUAL_FORMAT_TYPES: u32 = 0x0000_0002;
const MT_EQUAL_SUBTYPES: u32 = 0x0000_0004;
const MT_EQUAL_FORMAT_DATA: u32 = 0x0000_0010;

/// `MFBYTESTREAM_IS_*` capability bits.
const BYTESTREAM_READABLE: u32 = 0x0000_0001;
const BYTESTREAM_WRITABLE: u32 = 0x0000_0002;
const BYTESTREAM_SEEKABLE: u32 = 0x0000_0004;

/// `MF_ATTRIBUTE_TYPE` values.
const ATTR_TYPE_UINT32: u32 = 1;
const ATTR_TYPE_UINT64: u32 = 2;
const ATTR_TYPE_DOUBLE: u32 = 3;
const ATTR_TYPE_GUID: u32 = 4;
const ATTR_TYPE_STRING: u32 = 5;
const ATTR_TYPE_BLOB: u32 = 6;
const ATTR_TYPE_IUNKNOWN: u32 = 7;

/// `DMO_INPUT_STREAMF_*` / `DMO_OUTPUT_STREAMF_*` bits this DMO reports.
const DMO_STREAMF_WHOLE_SAMPLES: u32 = 0x0000_0001;
const DMO_STREAMF_FIXED_SAMPLE_SIZE: u32 = 0x0000_0002;

/// `DMO_INPUT_STATUSF_ACCEPT_DATA`.
const DMO_INPUT_STATUSF_ACCEPT_DATA: u32 = 0x0000_0001;

/// `PROPVARIANT` tags WIE reads and writes.
const VT_EMPTY: u16 = 0;
const VT_R8: u16 = 5;
const VT_UI4: u16 = 19;
const VT_I8: u16 = 20;
const VT_UI8: u16 = 21;
const VT_LPWSTR: u16 = 31;
const VT_UNKNOWN: u16 = 13;
const VT_BLOB: u16 = 65;
const VT_CLSID: u16 = 72;

/// `PROPVARIANT`'s size on x64: the `vt` tag plus three reserved words, then
/// the value union.
const PROPVARIANT_SIZE: usize = 24;
/// Where `PROPVARIANT`'s value union starts.
const PROPVARIANT_VALUE: u64 = 8;

// ── IIDs ────────────────────────────────────────────────────────────────────

/// `IID_IMFAttributes` = `{2CD2D921-C447-44A7-A13C-4ADABFC247E3}`.
const IID_IMF_ATTRIBUTES: [u8; 16] = [
    0x21, 0xD9, 0xD2, 0x2C, 0x47, 0xC4, 0xA7, 0x44, 0xA1, 0x3C, 0x4A, 0xDA, 0xBF, 0xC2, 0x47, 0xE3,
];

/// `IID_IMFMediaType` = `{44AE0FA8-EA31-4109-8D2E-4CAE4997C555}`.
const IID_IMF_MEDIA_TYPE: [u8; 16] = [
    0xA8, 0x0F, 0xAE, 0x44, 0x31, 0xEA, 0x09, 0x41, 0x8D, 0x2E, 0x4C, 0xAE, 0x49, 0x97, 0xC5, 0x55,
];

/// `IID_IMF_MEDIA_BUFFER` = `{045FA593-8799-42B8-BC8D-8968C6453507}`.
const IID_IMF_MEDIA_BUFFER: [u8; 16] = [
    0x93, 0xA5, 0x5F, 0x04, 0x99, 0x87, 0xB8, 0x42, 0xBC, 0x8D, 0x89, 0x68, 0xC6, 0x45, 0x35, 0x07,
];

/// `IID_IMFSample` = `{C40A00F2-B93A-4D80-AE8C-5A1C634F58E4}`.
const IID_IMF_SAMPLE: [u8; 16] = [
    0xF2, 0x00, 0x0A, 0xC4, 0x3A, 0xB9, 0x80, 0x4D, 0xAE, 0x8C, 0x5A, 0x1C, 0x63, 0x4F, 0x58, 0xE4,
];

/// `IID_IMFByteStream` = `{AD4C1B00-4BF7-422F-9175-756693D9130D}`.
const IID_IMF_BYTE_STREAM: [u8; 16] = [
    0x00, 0x1B, 0x4C, 0xAD, 0xF7, 0x4B, 0x2F, 0x42, 0x91, 0x75, 0x75, 0x66, 0x93, 0xD9, 0x13, 0x0D,
];

/// `IID_IMFSourceReader` = `{70AE66F2-C809-4E4F-8915-BDCB406B7993}`.
const IID_IMF_SOURCE_READER: [u8; 16] = [
    0xF2, 0x66, 0xAE, 0x70, 0x09, 0xC8, 0x4F, 0x4E, 0x89, 0x15, 0xBD, 0xCB, 0x40, 0x6B, 0x79, 0x93,
];

/// `IID_IMFSinkWriter` = `{3137F1CD-FE5E-4805-A5D8-FB477448CB3D}`.
const IID_IMF_SINK_WRITER: [u8; 16] = [
    0xCD, 0xF1, 0x37, 0x31, 0x5E, 0xFE, 0x05, 0x48, 0xA5, 0xD8, 0xFB, 0x47, 0x74, 0x48, 0xCB, 0x3D,
];

/// `IID_IMFDXGIDeviceManager` = `{EBCB02AD-4E9C-4A70-9F73-4A55A5E6A9E3}`.
const IID_IMF_DXGI_DEVICE_MANAGER: [u8; 16] = [
    0xAD, 0x02, 0xCB, 0xEB, 0x9C, 0x4E, 0x70, 0x4A, 0x9F, 0x73, 0x4A, 0x55, 0xA5, 0xE6, 0xA9, 0xE3,
];

/// `IID_IMediaObject` = `{53C276A9-B917-4AC7-98A1-EB7310AE7382}`.
const IID_IMEDIA_OBJECT: [u8; 16] = [
    0xA9, 0x76, 0xC2, 0x53, 0x17, 0xB9, 0xC7, 0x4A, 0x98, 0xA1, 0xEB, 0x73, 0x10, 0xAE, 0x73, 0x82,
];

// ── Attribute / media-type GUIDs ────────────────────────────────────────────

/// `MF_MT_MAJOR_TYPE` = `{48EBA18E-F8C9-4687-BF11-0A74C9F96A8F}`.
const MF_MT_MAJOR_TYPE: [u8; 16] = [
    0x8E, 0xA1, 0xEB, 0x48, 0xC9, 0xF8, 0x87, 0x46, 0xBF, 0x11, 0x0A, 0x74, 0xC9, 0xF9, 0x6A, 0x8F,
];

/// `MF_MT_SUBTYPE` = `{F7E34C9A-42E8-4714-B74B-CB29D72C35E5}`.
const MF_MT_SUBTYPE: [u8; 16] = [
    0x9A, 0x4C, 0xE3, 0xF7, 0xE8, 0x42, 0x14, 0x47, 0xB7, 0x4B, 0xCB, 0x29, 0xD7, 0x2C, 0x35, 0xE5,
];

/// `MF_MT_AUDIO_NUM_CHANNELS` = `{37E48BF5-645E-4C5B-89DE-ADA9E29B696A}`.
const MF_MT_AUDIO_NUM_CHANNELS: [u8; 16] = [
    0xF5, 0x8B, 0xE4, 0x37, 0x5E, 0x64, 0x5B, 0x4C, 0x89, 0xDE, 0xAD, 0xA9, 0xE2, 0x9B, 0x69, 0x6A,
];

/// `MF_MT_AUDIO_SAMPLES_PER_SECOND` = `{5FAEEAE7-0290-4C31-9E8A-C534F68D9DBA}`.
const MF_MT_AUDIO_SAMPLES_PER_SECOND: [u8; 16] = [
    0xE7, 0xEA, 0xAE, 0x5F, 0x90, 0x02, 0x31, 0x4C, 0x9E, 0x8A, 0xC5, 0x34, 0xF6, 0x8D, 0x9D, 0xBA,
];

/// `MF_MT_AUDIO_BLOCK_ALIGNMENT` = `{322DE230-9EEB-43BD-AB7A-FF412251541D}`.
const MF_MT_AUDIO_BLOCK_ALIGNMENT: [u8; 16] = [
    0x30, 0xE2, 0x2D, 0x32, 0xEB, 0x9E, 0xBD, 0x43, 0xAB, 0x7A, 0xFF, 0x41, 0x22, 0x51, 0x54, 0x1D,
];

/// `MF_MT_AUDIO_AVG_BYTES_PER_SECOND` = `{1AAB75C8-CFEF-451C-AB95-AC034B8E1731}`.
const MF_MT_AUDIO_AVG_BYTES_PER_SECOND: [u8; 16] = [
    0xC8, 0x75, 0xAB, 0x1A, 0xEF, 0xCF, 0x1C, 0x45, 0xAB, 0x95, 0xAC, 0x03, 0x4B, 0x8E, 0x17, 0x31,
];

/// `MF_MT_AUDIO_BITS_PER_SAMPLE` = `{F2DEB57F-40FA-4764-AA33-ED4F2D1FF669}`.
const MF_MT_AUDIO_BITS_PER_SAMPLE: [u8; 16] = [
    0x7F, 0xB5, 0xDE, 0xF2, 0xFA, 0x40, 0x64, 0x47, 0xAA, 0x33, 0xED, 0x4F, 0x2D, 0x1F, 0xF6, 0x69,
];

/// `MF_MT_ALL_SAMPLES_INDEPENDENT` = `{C9173739-5E56-461C-B713-46FB995CB95F}`.
const MF_MT_ALL_SAMPLES_INDEPENDENT: [u8; 16] = [
    0x39, 0x37, 0x17, 0xC9, 0x56, 0x5E, 0x1C, 0x46, 0xB7, 0x13, 0x46, 0xFB, 0x99, 0x5C, 0xB9, 0x5F,
];

/// `MF_MT_FIXED_SIZE_SAMPLES` = `{B8EBEFAF-B718-4E04-B0A9-116775E3321B}`.
const MF_MT_FIXED_SIZE_SAMPLES: [u8; 16] = [
    0xAF, 0xEF, 0xEB, 0xB8, 0x18, 0xB7, 0x04, 0x4E, 0xB0, 0xA9, 0x11, 0x67, 0x75, 0xE3, 0x32, 0x1B,
];

/// `MF_MT_SAMPLE_SIZE` = `{DAD3AB78-1990-408B-BCE2-EBA673DACC10}`.
const MF_MT_SAMPLE_SIZE: [u8; 16] = [
    0x78, 0xAB, 0xD3, 0xDA, 0x90, 0x19, 0x8B, 0x40, 0xBC, 0xE2, 0xEB, 0xA6, 0x73, 0xDA, 0xCC, 0x10,
];

/// `MFMediaType_Audio` = `{73647561-0000-0010-8000-00AA00389B71}`.
const MF_MEDIA_TYPE_AUDIO: [u8; 16] = [
    0x61, 0x75, 0x64, 0x73, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// `MFAudioFormat_PCM` = `{00000001-0000-0010-8000-00AA00389B71}`.
const MF_AUDIO_FORMAT_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// `MFAudioFormat_Float` = `{00000003-0000-0010-8000-00AA00389B71}`.
const MF_AUDIO_FORMAT_FLOAT: [u8; 16] = [
    0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// `FORMAT_WaveFormatEx` = `{05589F81-C356-11CE-BF01-00AA0055595A}` — the
/// `formattype` a DMO sets when its private data is a `WAVEFORMATEX`.
const FORMAT_WAVEFORMATEX: [u8; 16] = [
    0x81, 0x9F, 0x58, 0x05, 0x56, 0xC3, 0xCE, 0x11, 0xBF, 0x01, 0x00, 0xAA, 0x00, 0x55, 0x59, 0x5A,
];

// ── Video attribute / media-type GUIDs ──────────────────────────────────────
//
// These are `mfapi.h`'s values. A guest reads them back through
// `IMFMediaType::GetGUID`, so a wrong byte would answer
// `MF_E_ATTRIBUTENOTFOUND` for a type the reader really did build; only the two
// subtypes the reader produces are named, because it produces no other.

/// `MFMediaType_Video` = `{73646976-0000-0010-8000-00AA00389B71}` (`vids`).
const MF_MEDIA_TYPE_VIDEO: [u8; 16] = [
    0x76, 0x69, 0x64, 0x73, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// `MFVideoFormat_H264` = `{34363248-0000-0010-8000-00AA00389B71}`.
const MF_VIDEO_FORMAT_H264: [u8; 16] = [
    0x48, 0x32, 0x36, 0x34, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// `MFVideoFormat_NV12` = `{3231564E-0000-0010-8000-00AA00389B71}`.
const MF_VIDEO_FORMAT_NV12: [u8; 16] = [
    0x4E, 0x56, 0x31, 0x32, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// `MFVideoFormat_RGB32` = `{00000016-0000-0010-8000-00AA00389B71}` — `0x16` is
/// `D3DFMT_X8R8G8B8`, so this one GUID is a Direct3D format number rather than a
/// fourcc. It is the packed layout VideoToolbox hands back.
const MF_VIDEO_FORMAT_RGB32: [u8; 16] = [
    0x16, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// The `MF_MT_SUBTYPE` GUID a fourcc names: `MFVideoFormat_*` GUIDs carry the
/// codec's fourcc in their first four bytes, so one construction covers every
/// codec, including the ones `mfapi.h` has no constant for (ProRes).
const fn fourcc_guid(fourcc: [u8; 4]) -> [u8; 16] {
    [
        fourcc[0], fourcc[1], fourcc[2], fourcc[3], 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA,
        0x00, 0x38, 0x9B, 0x71,
    ]
}

/// The `MF_MT_SUBTYPE` a coded track is reported as.
///
/// Media Foundation names H.264 with a constant of its own; every other codec is
/// its fourcc, which is how the `MFVideoFormat_*` GUIDs are built anyway.
const fn coded_subtype(sample_entry: [u8; 4]) -> [u8; 16] {
    match &sample_entry {
        b"avc1" | b"avc3" => MF_VIDEO_FORMAT_H264,
        _ => fourcc_guid(mf_fourcc(sample_entry)),
    }
}

/// The fourcc `MFVideoFormat_*` names a sample entry by, where the two differ: a
/// track says `hvc1`, Media Foundation says `HEVC`. A codec with no Media
/// Foundation name of its own keeps its sample-entry fourcc.
const fn mf_fourcc(fourcc: [u8; 4]) -> [u8; 4] {
    match &fourcc {
        b"avc1" | b"avc3" => *b"H264",
        b"hvc1" | b"hev1" => *b"HEVC",
        b"mp4v" => *b"MP4V",
        b"jpeg" | b"mjpa" | b"mjpb" => *b"MJPG",
        _ => fourcc,
    }
}

/// `MF_MT_FRAME_SIZE` = `{1652C33D-D6B2-4012-B834-72030849A37D}` — a `UINT64`
/// packing width in the high half and height in the low one.
const MF_MT_FRAME_SIZE: [u8; 16] = [
    0x3D, 0xC3, 0x52, 0x16, 0xB2, 0xD6, 0x12, 0x40, 0xB8, 0x34, 0x72, 0x03, 0x08, 0x49, 0xA3, 0x7D,
];

/// `MF_MT_FRAME_RATE` = `{C459A2E8-3D2C-4E44-B132-FEE5156C7BB0}` — the numerator
/// in the high half and the denominator in the low one.
const MF_MT_FRAME_RATE: [u8; 16] = [
    0xE8, 0xA2, 0x59, 0xC4, 0x2C, 0x3D, 0x44, 0x4E, 0xB1, 0x32, 0xFE, 0xE5, 0x15, 0x6C, 0x7B, 0xB0,
];

/// `MF_MT_INTERLACE_MODE` = `{E2724BB8-E676-4806-B4B2-A8D6EFB44CCD}`.
const MF_MT_INTERLACE_MODE: [u8; 16] = [
    0xB8, 0x4B, 0x72, 0xE2, 0x76, 0xE6, 0x06, 0x48, 0xB4, 0xB2, 0xA8, 0xD6, 0xEF, 0xB4, 0x4C, 0xCD,
];

/// `MF_MT_DEFAULT_STRIDE` = `{644B4E48-1E02-4516-B0EB-C01CA9D49AC6}`.
const MF_MT_DEFAULT_STRIDE: [u8; 16] = [
    0x48, 0x4E, 0x4B, 0x64, 0x02, 0x1E, 0x16, 0x45, 0xB0, 0xEB, 0xC0, 0x1C, 0xA9, 0xD4, 0x9A, 0xC6,
];

/// `MFVideoInterlace_Progressive`.
const INTERLACE_PROGRESSIVE: u32 = 2;

/// The sample entry fourccs WIE decodes: `avc1` carries its parameter sets in
/// `avcC`, `avc3` carries them in the samples.
const CODEC_AVC1: [u8; 4] = *b"avc1";
const CODEC_AVC3: [u8; 4] = *b"avc3";

// ── Sizes, slots and caps ───────────────────────────────────────────────────

/// Vtable lengths, `IUnknown`'s three slots included.
const ATTRIBUTES_SLOTS: usize = 33;
const MEDIA_TYPE_SLOTS: usize = 38;
const SAMPLE_SLOTS: usize = 47;
const BUFFER_SLOTS: usize = 8;
const BYTESTREAM_SLOTS: usize = 16;
const SOURCE_READER_SLOTS: usize = 13;
const SINK_WRITER_SLOTS: usize = 14;
const DEVICE_MANAGER_SLOTS: usize = 10;

/// Guest path read cap, in UTF-16 units — the 32 Ki window every other W-path
/// reader in this crate uses.
const MAX_PATH_UNITS: usize = 32_768;

/// Cap on media WIE materialises on the host. A media file is read into memory
/// whole (there is no host streaming layer), and one is 64 MiB at most, so a
/// bogus guest length cannot turn into an unbounded host allocation.
const MAX_MEDIA_BYTES: u64 = 64 * 1024 * 1024;

/// Frames per `ReadSample` chunk: 1024 frames is ~23 ms at 44.1 kHz, small
/// enough that a caller wanting low latency is not handed a second of audio.
const READ_SAMPLE_FRAMES: u64 = 1024;

/// Bytes in a RIFF/WAVE header WIE writes: `RIFF`+size+`WAVE`, `fmt `+16, and
/// `data`+size.
const WAV_HEADER_BYTES: usize = 44;

/// `WAVE_FORMAT_PCM`.
const WAVE_FORMAT_PCM: u16 = 1;
/// `WAVE_FORMAT_IEEE_FLOAT`.
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// `WAVE_FORMAT_EXTENSIBLE` — its `SubFormat` GUID names the real encoding.
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// A `fmt ` chunk holds at least the 16-byte `WAVEFORMATEX` prefix.
const WAVEFORMAT_PREFIX_BYTES: usize = 16;
/// The `WAVEFORMATEXTENSIBLE` `SubFormat` field sits here inside the `fmt `
/// payload.
const WAVEFORMAT_SUBFORMAT_OFFSET: usize = 24;
/// A DMO's `WAVEFORMATEX` in guest memory: the 16-byte prefix plus `cbSize`.
const WAVEFORMATEX_BYTES: u64 = 18;

/// `DMO_MEDIA_TYPE` layout on x64: two GUIDs, two `BOOL`s, `ULONG lSampleSize`,
/// `GUID formattype`, `IUnknown *pUnk`, `ULONG cbFormat`, `BYTE *pbFormat`.
const DMO_MEDIA_TYPE_MAJOR: u64 = 0;
const DMO_MEDIA_TYPE_SUBTYPE: u64 = 16;
const DMO_MEDIA_TYPE_FIXED_SIZE: u64 = 32;
const DMO_MEDIA_TYPE_TEMPORAL: u64 = 36;
const DMO_MEDIA_TYPE_SAMPLE_SIZE: u64 = 40;
const DMO_MEDIA_TYPE_FORMATTYPE: u64 = 44;
const DMO_MEDIA_TYPE_UNK: u64 = 64;
const DMO_MEDIA_TYPE_CB_FORMAT: u64 = 72;
const DMO_MEDIA_TYPE_FORMAT: u64 = 80;
const DMO_MEDIA_TYPE_BYTES: usize = 88;

// ── Attribute values ────────────────────────────────────────────────────────

/// One attribute value, keyed by GUID in an [`AttributeStore`].
///
/// `Str` holds the decoded text rather than the guest pointer: an attribute
/// outlives the caller's buffer, and MF's own `SetString` copies too.
#[derive(Debug, Clone, PartialEq)]
enum MfValue {
    U32(u32),
    U64(u64),
    F64(f64),
    Guid([u8; 16]),
    Str(String),
    Blob(Vec<u8>),
    /// A guest `IUnknown *`, held by identity — WIE cannot call its `AddRef`.
    Unknown(u64),
}

impl MfValue {
    /// The `MF_ATTRIBUTE_TYPE` this value reports.
    const fn attribute_type(&self) -> u32 {
        match self {
            Self::U32(_) => ATTR_TYPE_UINT32,
            Self::U64(_) => ATTR_TYPE_UINT64,
            Self::F64(_) => ATTR_TYPE_DOUBLE,
            Self::Guid(_) => ATTR_TYPE_GUID,
            Self::Str(_) => ATTR_TYPE_STRING,
            Self::Blob(_) => ATTR_TYPE_BLOB,
            Self::Unknown(_) => ATTR_TYPE_IUNKNOWN,
        }
    }

    /// The `u32` in a `U32` value.
    const fn as_u32(&self) -> Option<u32> {
        match self {
            Self::U32(value) => Some(*value),
            _ => None,
        }
    }
}

/// An `IMFAttributes` store: GUID key → value, in insertion order.
///
/// A `Vec` rather than a hash map because `GetItemByIndex` is part of the
/// contract: MF guarantees the enumeration order is the store's own and stable
/// between mutations, which an ordered list gives for free. Attribute counts are
/// in the tens, so the linear key lookup is not worth a hash.
#[derive(Debug, Default, Clone)]
struct AttributeStore {
    entries: Vec<([u8; 16], MfValue)>,
}

impl AttributeStore {
    fn get(&self, key: &[u8; 16]) -> Option<&MfValue> {
        self.entries
            .iter()
            .find(|(entry_key, _)| entry_key == key)
            .map(|(_, value)| value)
    }

    /// Store `value` under `key`, keeping the key's original position when it
    /// is already present — a re-`Set` must not reorder the enumeration.
    fn set(&mut self, key: [u8; 16], value: MfValue) {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|(entry_key, _)| *entry_key == key)
        {
            entry.1 = value;
            return;
        }
        self.entries.push((key, value));
    }

    fn remove(&mut self, key: &[u8; 16]) -> Option<MfValue> {
        let index = self
            .entries
            .iter()
            .position(|(entry_key, _)| entry_key == key)?;
        Some(self.entries.remove(index).1)
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn at(&self, index: usize) -> Option<&([u8; 16], MfValue)> {
        self.entries.get(index)
    }

    /// Every key this store and `other` both hold, in this store's order.
    fn shared_keys(&self, other: &Self) -> Vec<[u8; 16]> {
        self.entries
            .iter()
            .filter(|(key, _)| other.get(key).is_some())
            .map(|(key, _)| *key)
            .collect()
    }

    /// How many of `keys` the two stores disagree on.
    fn disagreements(&self, other: &Self, keys: &[[u8; 16]]) -> usize {
        keys.iter()
            .filter(|key| self.get(key) != other.get(key))
            .count()
    }
}

// ── Per-object records ──────────────────────────────────────────────────────

/// One live `IMFMediaBuffer`. The payload is coherent guest memory the guest
/// itself writes into after `Lock`, so `data_va` is the buffer's only copy.
#[derive(Debug, Clone, Copy)]
struct BufferRecord {
    /// Guest VA of the payload, or 0 for a zero-length buffer.
    data_va: u64,
    max_length: u32,
    current_length: u32,
    /// Outstanding `Lock` calls — MF rejects a second `Lock` before `Unlock`.
    locks: u32,
}

/// One live `IMFSample`: timing and its buffer list. Its `IMFAttributes` half
/// lives in [`MfState::stores`], like every other attribute-bearing object.
#[derive(Debug, Clone)]
struct SampleRecord {
    flags: u32,
    /// `None` until `SetSampleTime`, which is what `GetSampleTime` reports as
    /// `MF_E_NO_SAMPLE_TIMESTAMP` before then.
    time: Option<i64>,
    duration: Option<i64>,
    buffers: Vec<u64>,
}

/// One live `IMFByteStream`. The bytes are host-side with a position; a stream
/// with a backing file reads it on open and writes it back on `Close`, which is
/// the one semantic difference from a live OS handle, stated here rather than
/// hidden.
#[derive(Debug, Clone)]
struct ByteStreamRecord {
    data: Vec<u8>,
    position: u64,
    /// The bottle file the stream publishes to on `Close`, if it has one.
    host_path: Option<PathBuf>,
    writable: bool,
}

/// A PCM audio format — the only media format WIE's readers and writers handle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PcmFormat {
    channels: u16,
    sample_rate: u32,
    bits_per_sample: u16,
    block_align: u16,
    avg_bytes_per_second: u32,
    /// IEEE float samples (`WAVE_FORMAT_IEEE_FLOAT`) rather than integer PCM.
    float: bool,
}

impl PcmFormat {
    /// The `wFormatTag` a WAVE header carries for this format.
    const fn wave_tag(self) -> u16 {
        if self.float {
            WAVE_FORMAT_IEEE_FLOAT
        } else {
            WAVE_FORMAT_PCM
        }
    }

    /// The `MF_MT_SUBTYPE` GUID for this format.
    const fn subtype(self) -> [u8; 16] {
        if self.float {
            MF_AUDIO_FORMAT_FLOAT
        } else {
            MF_AUDIO_FORMAT_PCM
        }
    }

    /// Whether the format can be turned into frames at all: a zero sample rate
    /// or block alignment makes every timestamp a division by zero.
    const fn is_usable(self) -> bool {
        self.channels != 0 && self.sample_rate != 0 && self.block_align != 0
    }

    /// `frames` worth of 100 ns units, exactly: the product is taken in 128-bit
    /// so a long file does not wrap the clock.
    fn frames_to_100ns(self, frames: u64) -> i64 {
        if self.sample_rate == 0 {
            return 0;
        }
        let units = u128::from(frames) * 10_000_000_u128;
        let scaled = units / u128::from(self.sample_rate);
        i64::try_from(scaled).unwrap_or(i64::MAX)
    }
}

/// One frame a video stream can hand out.
#[derive(Debug, Clone)]
struct VideoFrame {
    /// Pixel bytes in the stream's [`VideoLayout`], packed at the layout's
    /// stride: `width * height * 3 / 2` for NV12, `width * height * 4` for BGRA.
    bytes: Vec<u8>,
    /// Presentation time in 100 ns units.
    time: i64,
    duration: i64,
}

/// The pixel layout a video stream hands out.
///
/// The decoder decides it, and it is a property of the stream rather than of a
/// frame: a reader's `GetCurrentMediaType` is fixed once it is open, so the
/// layout — and the stride it implies — is checked once, here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VideoLayout {
    /// Planar YUV 4:2:0, `width * height * 3 / 2` bytes, from [`h264`].
    Nv12,
    /// Packed BGRA, `width * height * 4` bytes, from VideoToolbox.
    Rgb32,
}

impl VideoLayout {
    /// Whether the decoder emits frames in presentation order, which is what
    /// makes the reordering buffer unnecessary.
    const fn is_display_ordered(self) -> bool {
        matches!(self, Self::Rgb32)
    }

    /// The `MF_MT_SUBTYPE` a decoded frame of this layout is reported as.
    const fn media_type(self) -> [u8; 16] {
        match self {
            Self::Nv12 => MF_VIDEO_FORMAT_NV12,
            Self::Rgb32 => MF_VIDEO_FORMAT_RGB32,
        }
    }

    /// `MF_MT_DEFAULT_STRIDE` for a picture `width` pixels wide.
    const fn stride(self, width: u32) -> u32 {
        match self {
            Self::Nv12 => width,
            Self::Rgb32 => width.saturating_mul(4),
        }
    }
}

/// How a video stream turns coded samples into pictures.
#[derive(Debug)]
enum VideoDecoder {
    /// The portable Rust H.264 decoder ([`h264`]): NV12, in decode order, so the
    /// stream reorders its own GOPs.
    H264(Box<h264::H264Stream>),
    /// VideoToolbox through [`safe_media::video`], for the codecs macOS ships a
    /// decoder for. It emits packed BGRA in display order.
    #[cfg(target_os = "macos")]
    Platform(Box<PlatformDecoder>),
}

/// A VideoToolbox decoder plus what it takes to rebuild one.
///
/// A decompression session holds reference-frame and reorder state that a seek
/// invalidates, and VideoToolbox has no reset for it: dropping the session and
/// building the next one from the same track parameters is the reset.
#[cfg(target_os = "macos")]
struct PlatformDecoder {
    decoder: safe_media::video::Decoder,
    codec: safe_media::video::Codec,
    width: u32,
    height: u32,
    /// The track's configuration record, reused by the rebuild after a seek.
    extradata: Vec<u8>,
}

#[cfg(target_os = "macos")]
impl std::fmt::Debug for PlatformDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlatformDecoder")
            .field("codec", &self.codec)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

impl VideoDecoder {
    /// The layout this decoder's frames are in.
    const fn layout(&self) -> VideoLayout {
        match self {
            Self::H264(_) => VideoLayout::Nv12,
            #[cfg(target_os = "macos")]
            Self::Platform(_) => VideoLayout::Rgb32,
        }
    }

    /// Whether `coded` opens a new group of pictures.
    ///
    /// A decoder that already emits display order has no group to close, so
    /// nothing reports itself as a keyframe there.
    fn is_keyframe(&self, coded: &[u8]) -> bool {
        match self {
            Self::H264(stream) => stream.is_keyframe(coded),
            #[cfg(target_os = "macos")]
            Self::Platform(_) => false,
        }
    }

    /// Decode one coded sample, or `None` when it holds no complete picture.
    fn decode(&mut self, coded: &[u8], keyframe: bool) -> Option<Vec<u8>> {
        match self {
            Self::H264(stream) => stream.decode(coded, keyframe),
            #[cfg(target_os = "macos")]
            Self::Platform(platform) => {
                // The reader copies these bytes straight into an `IMFSample`, and
                // the frame is already packed at `width * 4` per row.
                let frame = platform.decoder.decode(coded).ok()??;
                Some(frame.pixels)
            }
        }
    }

    /// Drop any buffered picture and start again at the next keyframe.
    fn reset(&mut self) {
        match self {
            Self::H264(stream) => stream.reset(),
            #[cfg(target_os = "macos")]
            Self::Platform(platform) => {
                if let Ok(decoder) = safe_media::video::Decoder::new(
                    platform.codec,
                    platform.width,
                    platform.height,
                    &platform.extradata,
                ) {
                    platform.decoder = decoder;
                }
            }
        }
    }
}

/// One video stream: an MP4 visual track, its sample cursor, and the frames
/// waiting to be handed out.
#[derive(Debug)]
struct VideoStream {
    track: iso::IsoVideoTrack,
    /// The container, shared with the audio half: a sample is addressed by
    /// offset into it.
    bytes: Arc<[u8]>,
    /// The track's coded samples, decoded.
    decoder: VideoDecoder,
    /// What that decoder emits; published as the current media type.
    layout: VideoLayout,
    /// Index of the next sample to feed the decoder.
    next_sample: usize,
    /// Decoded frames not yet in display order.
    gop: Vec<VideoFrame>,
    /// Frames in display order.
    ready: VecDeque<VideoFrame>,
    /// Timestamp the next frame is expected at, in 100 ns units.
    cursor: i64,
    ended: bool,
}

/// Frames buffered before a GOP is closed for reordering. Thirty is one second
/// at 30 fps — the longest a caller waits for its first frame — and at 1080p
/// NV12 it is ~93 MB, which is why the buffer is bounded at all.
const MAX_REORDER_FRAMES: usize = 30;

impl VideoStream {
    /// Timestamp the next frame will carry, in 100 ns units.
    fn next_time(&self) -> i64 {
        self.ready.front().map_or(self.cursor, |frame| frame.time)
    }

    /// Whether the track is played out: nothing buffered, nothing left to
    /// decode. The sample table is the authority, not `ended`, which is only set
    /// once a decode has already come up empty.
    fn is_at_end(&self) -> bool {
        self.ready.is_empty() && self.gop.is_empty() && self.next_sample >= self.track.samples.len()
    }

    /// The next frame, or `None` at the end of the track.
    fn read(&mut self) -> Option<VideoFrame> {
        loop {
            if let Some(frame) = self.ready.pop_front() {
                self.cursor = frame.time.saturating_add(frame.duration);
                return Some(frame);
            }
            if self.ended {
                return None;
            }
            if !self.decode_next() {
                self.ended = true;
                self.close_gop();
            }
        }
    }

    /// Feed one sample to the decoder. `false` when the table is exhausted.
    fn decode_next(&mut self) -> bool {
        loop {
            let Some(sample) = self.track.samples.get(self.next_sample).copied() else {
                return false;
            };
            self.next_sample = self.next_sample.saturating_add(1);
            let start = usize::try_from(sample.offset).unwrap_or(usize::MAX);
            let end = start.saturating_add(usize::try_from(sample.size).unwrap_or(0));
            // The container is borrowed through a local handle so the sample
            // slice does not hold `self` while the GOP is closed below.
            let container = Arc::clone(&self.bytes);
            let Some(coded) = container.get(start..end) else {
                continue;
            };
            let time = self.track.pts_100ns(&sample);
            let duration = self.track.duration_100ns(&sample);
            let keyframe = self.decoder.is_keyframe(coded);
            if keyframe {
                // A keyframe opens a new GOP, so the previous one is complete
                // and can be put into display order.
                self.close_gop();
            }
            let Some(bytes) = self.decoder.decode(coded, keyframe) else {
                // Not a coded picture, or one this decoder rejects: skip it
                // rather than hand the previous frame out twice.
                continue;
            };
            self.gop.push(VideoFrame {
                bytes,
                time,
                duration,
            });
            if self.gop.len() >= MAX_REORDER_FRAMES || self.layout.is_display_ordered() {
                self.close_gop();
            }
            return true;
        }
    }

    /// Move the buffered GOP into `ready`, earliest presentation first.
    ///
    /// A GOP arrives in decode order; sorting by presentation time is what makes
    /// `ReadSample` monotonic for a stream with B-frames.
    fn close_gop(&mut self) {
        if self.gop.is_empty() {
            return;
        }
        self.gop.sort_by_key(|frame| frame.time);
        for frame in self.gop.drain(..) {
            self.ready.push_back(frame);
        }
    }

    /// Seek to `units` of 100 ns.
    fn seek(&mut self, units: i64) -> bool {
        let Some((index, time)) = self.track.seek(units) else {
            return false;
        };
        self.next_sample = index;
        self.gop.clear();
        self.ready.clear();
        self.ended = false;
        self.cursor = time;
        self.decoder.reset();
        true
    }
}

/// One stream of a source reader: what it decodes, and the two `IMFMediaType`s
/// it reports.
///
/// `native` is what the container carries; `current` is what `ReadSample`
/// produces. For audio they describe the same PCM format, because the decoder in
/// the path is the reader's own; for H.264 video they differ, and that difference
/// is exactly what `mfreadwrite` reports.
#[derive(Debug)]
struct StreamRecord {
    media: StreamMedia,
    native: u64,
    current: u64,
    /// Whether `ReadSample` serves this stream.
    selected: bool,
}

#[derive(Debug)]
enum StreamMedia {
    Audio(AudioMedia),
    // Boxed: a decoder plus a sample table is two orders of magnitude larger
    // than a demuxer, and a reader usually has only one of them.
    Video(Box<VideoStream>),
}

/// The audio half of a stream.
///
/// Both variants produce interleaved PCM16 — that is why they can share one
/// media type — but they get there differently: `symphonia` demuxes and decodes a
/// container track, and AudioToolbox decodes the two G.711 codecs a WAVE file
/// announces, which `symphonia` has no decoder for.
#[derive(Debug)]
enum AudioMedia {
    /// A demuxed container track ([`source`]).
    Source(Box<source::AudioStream>),
    /// A u-law or A-law WAVE stream ([`law`]).
    #[cfg(target_os = "macos")]
    Law(Box<law::LawStream>),
}

impl AudioMedia {
    /// The decoded format: interleaved PCM16, in both cases.
    fn format(&self) -> PcmFormat {
        match self {
            Self::Source(stream) => stream.format(),
            #[cfg(target_os = "macos")]
            Self::Law(stream) => stream.format(),
        }
    }

    /// Timestamp the next chunk will carry, in 100 ns units.
    fn next_time(&self) -> i64 {
        match self {
            Self::Source(stream) => stream.next_time(),
            #[cfg(target_os = "macos")]
            Self::Law(stream) => stream.next_time(),
        }
    }

    /// Seek to `units` of 100 ns, reporting whether the stream could.
    fn seek(&mut self, units: i64) -> bool {
        match self {
            Self::Source(stream) => stream.seek(units),
            #[cfg(target_os = "macos")]
            Self::Law(stream) => stream.seek(units),
        }
    }

    /// Decode the next chunk, or `None` at the end of the stream.
    fn read(&mut self, max_frames: u64) -> Option<source::AudioChunk> {
        match self {
            Self::Source(stream) => stream.read(max_frames),
            #[cfg(target_os = "macos")]
            Self::Law(stream) => stream.read(max_frames),
        }
    }
}

/// One live `IMFSourceReader` over a demuxed container.
#[derive(Debug)]
struct ReaderRecord {
    /// Every stream, audio first: a file with both gets stream 0 audio and
    /// stream 1 video.
    streams: Vec<StreamRecord>,
    /// Index of the audio stream, when the container has one.
    audio: Option<usize>,
    /// Index of the video stream, when the container has one.
    video: Option<usize>,
}

/// One live `IMFSinkWriter`.
#[derive(Debug, Clone)]
struct WriterRecord {
    /// The format the written header describes, once a media type has fixed it.
    format: Option<PcmFormat>,
    writing: bool,
    /// The PCM bytes written so far.
    pcm: Vec<u8>,
    /// Guest VA of the `IMFByteStream` sink, when the writer was opened on one.
    sink_stream: u64,
    /// Host path of the output file, when the writer was opened from a URL.
    host_path: Option<PathBuf>,
}

/// One live `IMFDXGIDeviceManager`.
#[derive(Debug, Clone)]
struct DeviceManagerRecord {
    /// The guest `IUnknown *` handed to `ResetDevice`.
    device: u64,
    reset_token: u32,
    /// Guest device handles `OpenDeviceHandle` minted and nobody closed.
    handles: Vec<u64>,
}

/// One live `IMediaObject`.
#[derive(Debug, Clone)]
struct DmoRecord {
    /// The negotiated input format, once `SetInputType` accepted one.
    input_type: Option<PcmFormat>,
    /// The negotiated output format.
    output_type: Option<PcmFormat>,
    /// Guest VA of the `WAVEFORMATEX` the type getters hand out. Reused so
    /// repeated enumeration does not leak a block per call.
    format_va: u64,
    /// Whether `ProcessInput` has taken a buffer and `ProcessOutput` has not.
    holding_input: bool,
}

/// A guest copy handed to the caller for a value MF's contract says it owns
/// (a `VT_LPWSTR` string, a `VT_BLOB` payload).
///
/// One block per `(object, key)`, rewritten in place while it is big enough.
/// This crate has no `CoTaskMemFree` seam for MF to pair a fresh allocation
/// with, so a stable block per attribute is what keeps a reading guest from
/// leaking one host block per call.
#[derive(Debug, Clone, Copy)]
struct Handout {
    va: u64,
    capacity: u64,
}

/// Live Media Foundation objects (`mfplat.dll` … `winegstreamer.dll`).
///
/// One refcount table for every object kind: a guest object is one VA, so a
/// single map answers `AddRef`/`Release` without a per-interface duplicate.
/// The records below hang off the same keys.
#[derive(Debug, Default)]
pub struct MfState {
    refcounts: HashMap<u64, u32>,
    /// `IMFAttributes` and `IMFMediaType` stores, keyed by object VA.
    stores: HashMap<u64, AttributeStore>,
    buffers: HashMap<u64, BufferRecord>,
    samples: HashMap<u64, SampleRecord>,
    byte_streams: HashMap<u64, ByteStreamRecord>,
    readers: HashMap<u64, ReaderRecord>,
    writers: HashMap<u64, WriterRecord>,
    device_managers: HashMap<u64, DeviceManagerRecord>,
    dmos: HashMap<u64, DmoRecord>,
    handouts: HashMap<(u64, [u8; 16]), Handout>,
    /// `MFStartup` reference count; `MFShutdown` unwinds it.
    startup_count: u32,
    /// `MFLockPlatform` reference count.
    lock_count: u32,
    /// The next guest device handle `OpenDeviceHandle` mints.
    next_device_handle: u64,
}

impl MfState {
    fn add_ref(&mut self, object: u64) -> u32 {
        let refcount = self.refcounts.entry(object).or_insert(1);
        *refcount = refcount.saturating_add(1);
        *refcount
    }

    /// One `Release`; 0 means the object is no longer referenced.
    fn release(&mut self, object: u64) -> u32 {
        let Some(refcount) = self.refcounts.get_mut(&object) else {
            return 0;
        };
        *refcount = refcount.saturating_sub(1);
        let left = *refcount;
        if left == 0 {
            self.refcounts.remove(&object);
        }
        left
    }

    /// Whether any object of this group is still referenced — what
    /// `DllCanUnloadNow` reports as `S_FALSE`.
    fn has_live_objects(&self) -> bool {
        !self.refcounts.is_empty()
    }

    /// Drop a reference and, when it was the last one, forget the object.
    fn drop_owned(&mut self, object: u64, freed: &mut Vec<u64>) {
        if self.release(object) == 0 {
            freed.extend(self.forget(object));
        }
    }

    /// Remove every record behind `object`, reporting the guest blocks the
    /// caller has to free.
    ///
    /// A sample owns the buffers it was given and a reader owns the media type
    /// it reports, so both are released here: an object freed behind a guest's
    /// back would leave it holding a dangling vtable.
    fn forget(&mut self, object: u64) -> Vec<u64> {
        let mut freed = Vec::new();
        self.refcounts.remove(&object);
        self.stores.remove(&object);
        self.handouts.retain(|(owner, _), handout| {
            if *owner == object {
                freed.push(handout.va);
                false
            } else {
                true
            }
        });
        if let Some(record) = self.buffers.remove(&object)
            && record.data_va != 0
        {
            freed.push(record.data_va);
        }
        if let Some(record) = self.samples.remove(&object) {
            for buffer in record.buffers {
                self.drop_owned(buffer, &mut freed);
            }
        }
        if let Some(record) = self.byte_streams.remove(&object) {
            flush_byte_stream(&record);
        }
        if let Some(record) = self.readers.remove(&object) {
            for stream in record.streams {
                self.drop_owned(stream.native, &mut freed);
                self.drop_owned(stream.current, &mut freed);
            }
        }
        self.writers.remove(&object);
        self.device_managers.remove(&object);
        if let Some(record) = self.dmos.remove(&object)
            && record.format_va != 0
        {
            freed.push(record.format_va);
        }
        freed
    }

    /// The store behind an `IMFAttributes`/`IMFMediaType` object, created on
    /// first use so both `MFCreate*` paths reduce to one allocation plus this
    /// call.
    fn store_mut(&mut self, object: u64) -> &mut AttributeStore {
        self.stores.entry(object).or_default()
    }

    /// The format an `IMFMediaType` object describes, when it describes PCM.
    fn format_of(&self, media_type: u64) -> Option<PcmFormat> {
        let store = self.stores.get(&media_type)?;
        let major = match store.get(&MF_MT_MAJOR_TYPE)? {
            MfValue::Guid(guid) => *guid,
            _ => return None,
        };
        if major != MF_MEDIA_TYPE_AUDIO {
            return None;
        }
        let subtype = match store.get(&MF_MT_SUBTYPE)? {
            MfValue::Guid(guid) => *guid,
            _ => return None,
        };
        let float = match subtype {
            MF_AUDIO_FORMAT_PCM => false,
            MF_AUDIO_FORMAT_FLOAT => true,
            _ => return None,
        };
        let channels = u16::try_from(store.get(&MF_MT_AUDIO_NUM_CHANNELS)?.as_u32()?).ok()?;
        let sample_rate = store.get(&MF_MT_AUDIO_SAMPLES_PER_SECOND)?.as_u32()?;
        let bits_per_sample =
            u16::try_from(store.get(&MF_MT_AUDIO_BITS_PER_SAMPLE)?.as_u32()?).ok()?;
        let block_align = u16::try_from(store.get(&MF_MT_AUDIO_BLOCK_ALIGNMENT)?.as_u32()?).ok()?;
        let avg_bytes_per_second = store
            .get(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND)
            .and_then(MfValue::as_u32)
            .unwrap_or_else(|| {
                u32::from(channels)
                    .saturating_mul(u32::from(bits_per_sample))
                    .saturating_mul(sample_rate)
                    .saturating_div(8)
            });
        let format = PcmFormat {
            channels,
            sample_rate,
            bits_per_sample,
            block_align,
            avg_bytes_per_second,
            float,
        };
        format.is_usable().then_some(format)
    }

    /// Sum of the sample's buffer lengths, or `None` when the VA is not a
    /// sample this crate allocated.
    fn sample_total_length(&self, sample: u64) -> Option<u32> {
        let record = self.samples.get(&sample)?;
        Some(record.buffers.iter().fold(0u32, |total, buffer| {
            let length = self
                .buffers
                .get(buffer)
                .map_or(0, |record| record.current_length);
            total.saturating_add(length)
        }))
    }
}

crate::soft_dispatch::soft_exports! {
    ("dllcanunloadnow", handle_dll_can_unload_now),
    ("dllgetclassobject", handle_dll_get_class_object),
    ("dxva2createdirect3ddevicemanager9", handle_dxva2_create_device_manager9),
    ("dxva2createvideoservice", handle_dxva2_create_video_service),
    ("mfcreatealignedmemorybuffer", handle_mf_create_aligned_memory_buffer),
    ("mfcreateasyncresult", handle_mf_create_async_result),
    ("mfcreateattributes", handle_mf_create_attributes),
    ("mfcreatebytestreamonfile", handle_mf_create_byte_stream_on_file),
    ("mfcreatedxgidevicemanager", handle_mf_create_dxgi_device_manager),
    ("mfcreateeventqueue", handle_mf_create_event_queue),
    ("mfcreatememorybuffer", handle_mf_create_memory_buffer),
    ("mfcreatemediatype", handle_mf_create_media_type),
    ("mfcreatepresentationdescriptor", handle_mf_create_presentation_descriptor),
    ("mfcreatesample", handle_mf_create_sample),
    ("mfcreatesinkwriterfrombytestream", handle_mf_create_sink_writer_from_byte_stream),
    ("mfcreatesinkwriterfromurl", handle_mf_create_sink_writer_from_url),
    ("mfcreatesourcereaderfrombytestream", handle_mf_create_source_reader_from_byte_stream),
    ("mfcreatesourcereaderfromurl", handle_mf_create_source_reader_from_url),
    ("mfcreatestreamdescriptor", handle_mf_create_stream_descriptor),
    ("mfcreatevideorenderer", handle_mf_create_video_renderer),
    ("mfcreatevideorendereractivate", handle_mf_create_video_renderer_activate),
    ("mfenumdevicesources", handle_mf_enum_device_sources),
    ("mflockplatform", handle_mf_lock_platform),
    ("mfpcreatemediaplayer", handle_mf_pc_create_media_player),
    ("mfshutdown", handle_mf_shutdown),
    ("mfstartup", handle_mf_startup),
    ("mfunlockplatform", handle_mf_unlock_platform),
    ("mfcreatedevicesource", handle_mf_not_implemented::<1>),
    ("mfcreatedxgisurfacebuffer", handle_mf_not_implemented::<4>),
    ("mfcreatemediabufferwrapper", handle_mf_not_implemented::<3>),
    ("mfcreatemediaevent", handle_mf_not_implemented::<4>),
    ("mfcreatepmpmediasession", handle_mf_not_implemented::<2>),
    ("mfcreatesourcereaderfrommediasource", handle_mf_not_implemented::<2>),
    ("mfcreatewaveformatexfrommfmediatype", handle_mf_not_implemented::<1>),
    ("mfframeratetoaveragetimeperframe", handle_mf_frame_rate_to_avg_time),
    ("mfgetservice", handle_mf_not_implemented::<3>),
    ("mfgetsystemtime", handle_mf_get_system_time),
    ("mfinitmediatypefromwaveformatex", handle_mf_unsupported),
    ("mfinvokecallback", handle_mf_unsupported),
    ("mflockdxgidevicemanager", handle_mf_not_implemented::<1>),
    ("mfserializeattributestostream", handle_mf_unsupported),
    ("mftenumex", handle_mft_enum_ex),
    ("mfunlockdxgidevicemanager", handle_mf_unsupported),
    ("mfunwrapmediatype", handle_mf_not_implemented::<1>),
    ("mfcreateaggregatesource", handle_mf_not_implemented::<1>),
    ("mfcreateaudiorenderer", handle_mf_not_implemented::<1>),
    ("mfcreateaudiorendereractivate", handle_mf_not_implemented::<0>),
    ("mfcreatemediasession", handle_mf_not_implemented::<1>),
    ("mfcreatesourceresolver", handle_mf_not_implemented::<0>),
    ("mfcreatetopoloader", handle_mf_not_implemented::<0>),
    ("mfcreatetopology", handle_mf_not_implemented::<0>),
    ("mfcreatetopologynode", handle_mf_not_implemented::<1>),
    ("mfcreatevideosamplefromsurface", handle_mf_not_implemented::<1>),
    ("mfgetstrideforbitmapinfoheader", handle_mf_get_stride_for_bitmap_info_header),
}

/// `HRESULT MFGetStrideForBitmapInfoHeader(DWORD format, DWORD dwWidth, LONG *plStride)`.
fn handle_mf_get_stride_for_bitmap_info_header(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let format = (ctx.engine.read_rcx()? & 0xffff_ffff) as u32;
    let width = (ctx.engine.read_rdx()? & 0xffff_ffff) as u32;
    let stride_out = ctx.engine.read_r8()?;
    if stride_out == 0 {
        return ctx.finish(E_POINTER);
    }
    let stride: i32 = match format {
        // D3DFMT_R8G8B8
        20 => i32::try_from((width.saturating_mul(3).saturating_add(3)) & !3).unwrap_or(0),
        // D3DFMT_R5G6B5, D3DFMT_X1R5G5B5, YUY2, UYVY
        23 | 24 | 0x3259_5559 | 0x5956_5955 => i32::try_from(width.saturating_mul(2)).unwrap_or(0),
        // NV12, YV12, I420, IYUV
        0x3231_564E | 0x3231_5659 | 0x3032_3449 | 0x5655_5949 => i32::try_from(width).unwrap_or(0),
        // 32-bit RGB/ARGB/XRGB and default
        _ => i32::try_from(width.saturating_mul(4)).unwrap_or(0),
    };
    write_u32(ctx.engine, stride_out, stride.cast_unsigned())?;
    ctx.finish(S_OK)
}

/// `HRESULT MFFrameRateToAverageTimePerFrame(UINT32 unNumerator,
/// UINT32 unDenominator, UINT64 *punAverageTimePerFrame)`.
fn handle_mf_frame_rate_to_avg_time(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let num = ctx.engine.read_rcx()? & 0xffff_ffff;
    let den = ctx.engine.read_rdx()? & 0xffff_ffff;
    let out_va = ctx.engine.read_r8()?;
    if num == 0 || out_va == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let avg = 10_000_000_u64.saturating_mul(den) / num;
    write_u64(ctx.engine, out_va, avg)?;
    ctx.finish(S_OK)
}

/// Dispatch a Media Foundation export or COM vtable slot.
pub fn dispatch_mf(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    if let Some((prefix, slot)) = parse_com_slot(name) {
        let res = match prefix {
            "IMFAttributes" => dispatch_attributes(ctx, slot)?,
            "IMFMediaType" => dispatch_media_type(ctx, slot)?,
            "IMFMediaBuffer" => dispatch_media_buffer(ctx, slot)?,
            "IMFSample" => dispatch_sample(ctx, slot)?,
            "IMFByteStream" => dispatch_byte_stream(ctx, slot)?,
            "IMFSourceReader" => dispatch_source_reader(ctx, slot)?,
            "IMFSinkWriter" => dispatch_sink_writer(ctx, slot)?,
            "IMFDXGIDeviceManager" => dispatch_device_manager(ctx, slot)?,
            "IMediaObject" => dispatch_media_object(ctx, slot)?,
            _ => return Ok(None),
        };
        return Ok(Some(res));
    }
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

// ── guest-memory plumbing ───────────────────────────────────────────────────

/// Allocate `size` bytes of guest heap. 0 means the heap is exhausted.
fn alloc_guest(ctx: &mut HandlerContext<'_>, size: u64) -> u64 {
    ctx.heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .alloc_coherent(&mut *ctx.engine, size)
}

/// Free a guest-heap block. Reports whether the block was live.
fn free_guest(ctx: &mut HandlerContext<'_>, address: u64) -> bool {
    ctx.heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .free_coherent(&mut *ctx.engine, address)
}

/// Free every block a released object owned.
fn free_blocks(ctx: &mut HandlerContext<'_>, blocks: Vec<u64>) {
    for block in blocks {
        free_guest(ctx, block);
    }
}

/// Read a 16-byte GUID from guest memory.
fn read_guid(ctx: &mut HandlerContext<'_>, address: u64) -> Result<[u8; 16]> {
    let mut guid = [0u8; 16];
    read_bytes(&mut *ctx.engine, address, &mut guid)
        .with_context(|| format!("failed to read GUID at {address:#x}"))?;
    Ok(guid)
}

/// Read a GUID argument, answering `E_INVALIDARG` for a NULL or unreadable
/// pointer rather than propagating a memory error out of the handler.
fn read_guid_arg(
    ctx: &mut HandlerContext<'_>,
    address: u64,
    api_name: &str,
) -> Result<Result<[u8; 16], u64>> {
    if address == 0 {
        return Ok(Err(E_INVALIDARG));
    }
    match read_guid(ctx, address) {
        Ok(guid) => Ok(Ok(guid)),
        Err(error) => {
            tracing::debug!(%error, api = api_name, "Media Foundation GUID argument is unreadable");
            Ok(Err(E_INVALIDARG))
        }
    }
}

/// A NUL-terminated UTF-16 copy of `text` as little-endian guest bytes.
fn utf16_c_bytes(text: &str) -> Vec<u8> {
    let mut units = text.encode_utf16().collect::<Vec<u16>>();
    units.push(0);
    utf16_units_to_le(&units)
}

/// The guest copy for `(owner, key)`: rewritten in place while the existing
/// block is big enough, and replaced (old block freed) when it is not.
fn handout(ctx: &mut HandlerContext<'_>, owner: u64, key: &[u8; 16], bytes: &[u8]) -> Result<u64> {
    let needed = u64::try_from(bytes.len())
        .context("attribute copy does not fit u64")?
        .max(1);
    let existing = ctx
        .state
        .mf()
        .handouts
        .get(&(owner, *key))
        .copied()
        .filter(|handout| handout.capacity >= needed && handout.va != 0);
    let va = match existing {
        Some(handout) => handout.va,
        None => {
            if let Some(old) = ctx.state.mf().handouts.get(&(owner, *key)).copied() {
                free_guest(ctx, old.va);
            }
            let fresh = alloc_guest(ctx, needed);
            if fresh == 0 {
                return Ok(0);
            }
            ctx.state.mf().handouts.insert(
                (owner, *key),
                Handout {
                    va: fresh,
                    capacity: needed,
                },
            );
            fresh
        }
    };
    if !bytes.is_empty() {
        write_bytes(&mut *ctx.engine, va, bytes)?;
    }
    Ok(va)
}

// ── PROPVARIANT ─────────────────────────────────────────────────────────────

/// Zero a `PROPVARIANT` at `address` and write its tag.
fn write_variant_tag(ctx: &mut HandlerContext<'_>, address: u64, tag: u16) -> Result<()> {
    let zeros = [0u8; PROPVARIANT_SIZE];
    write_bytes(&mut *ctx.engine, address, &zeros)?;
    write_u16(&mut *ctx.engine, address, tag)
}

/// Write `value` as a `PROPVARIANT` at `address`, resolving the guest copy a
/// string or blob needs through [`handout`].
fn write_variant(
    ctx: &mut HandlerContext<'_>,
    owner: u64,
    key: &[u8; 16],
    value: &MfValue,
    address: u64,
) -> Result<()> {
    let payload = address.saturating_add(PROPVARIANT_VALUE);
    match value {
        MfValue::U32(value) => {
            write_variant_tag(ctx, address, VT_UI4)?;
            write_u32(&mut *ctx.engine, payload, *value)?;
        }
        MfValue::U64(value) => {
            write_variant_tag(ctx, address, VT_UI8)?;
            write_u64(&mut *ctx.engine, payload, *value)?;
        }
        MfValue::F64(value) => {
            write_variant_tag(ctx, address, VT_R8)?;
            write_u64(&mut *ctx.engine, payload, value.to_bits())?;
        }
        MfValue::Guid(guid) => {
            write_variant_tag(ctx, address, VT_CLSID)?;
            write_bytes(&mut *ctx.engine, payload, guid)?;
        }
        MfValue::Unknown(object) => {
            write_variant_tag(ctx, address, VT_UNKNOWN)?;
            write_u64(&mut *ctx.engine, payload, *object)?;
        }
        MfValue::Str(text) => {
            let bytes = utf16_c_bytes(text);
            let copy = handout(ctx, owner, key, &bytes)?;
            write_variant_tag(ctx, address, VT_LPWSTR)?;
            write_u64(&mut *ctx.engine, payload, copy)?;
        }
        MfValue::Blob(bytes) => {
            let copy = handout(ctx, owner, key, bytes)?;
            write_variant_tag(ctx, address, VT_BLOB)?;
            write_u32(
                &mut *ctx.engine,
                payload,
                u32::try_from(bytes.len()).unwrap_or(u32::MAX),
            )?;
            write_u64(&mut *ctx.engine, payload.saturating_add(8), copy)?;
        }
    }
    Ok(())
}

/// Read a `REFPROPVARIANT` into an [`MfValue`]; `None` for a tag WIE cannot
/// store, and `Err` for a string or blob whose guest payload is unreadable.
fn read_variant(ctx: &mut HandlerContext<'_>, address: u64) -> Result<Option<MfValue>> {
    let tag = u16::try_from(read_u32(&mut *ctx.engine, address)? & 0xFFFF)
        .context("PROPVARIANT tag does not fit u16")?;
    let payload = address.saturating_add(PROPVARIANT_VALUE);
    let value = match tag {
        VT_EMPTY => None,
        VT_UI4 => Some(MfValue::U32(read_u32(&mut *ctx.engine, payload)?)),
        VT_UI8 => Some(MfValue::U64(read_u64(&mut *ctx.engine, payload)?)),
        // A seek position arrives as `VT_I8`; WIE keeps the 64-bit value, whose
        // bit pattern is the same for the non-negative times a position can be.
        VT_I8 => Some(MfValue::U64(read_u64(&mut *ctx.engine, payload)?)),
        VT_R8 => {
            let raw = read_u64(&mut *ctx.engine, payload)?;
            Some(MfValue::F64(f64::from_bits(raw)))
        }
        VT_CLSID => Some(MfValue::Guid(read_guid(ctx, payload)?)),
        VT_UNKNOWN => Some(MfValue::Unknown(read_u64(&mut *ctx.engine, payload)?)),
        VT_LPWSTR => {
            let text_va = read_u64(&mut *ctx.engine, payload)?;
            if text_va == 0 {
                None
            } else {
                Some(MfValue::Str(read_utf16_lossy(
                    &mut *ctx.engine,
                    text_va,
                    MAX_PATH_UNITS,
                )?))
            }
        }
        VT_BLOB => {
            let size = read_u32(&mut *ctx.engine, payload)?;
            let data_va = read_u64(&mut *ctx.engine, payload.saturating_add(8))?;
            if size == 0 || data_va == 0 || u64::from(size) > MAX_MEDIA_BYTES {
                Some(MfValue::Blob(Vec::new()))
            } else {
                let mut bytes = vec![0u8; usize::try_from(size).context("blob size")?];
                read_bytes(&mut *ctx.engine, data_va, &mut bytes)?;
                Some(MfValue::Blob(bytes))
            }
        }
        _ => None,
    };
    Ok(value)
}

// ── object creation ─────────────────────────────────────────────────────────

/// Mint a fresh host COM object with `slots` vtable entries and one reference.
fn create_object(ctx: &mut HandlerContext<'_>, iface: HostComIface, slots: usize) -> Result<u64> {
    let object = alloc_host_com_object(&mut *ctx.engine, ctx.state, iface, slots)?;
    if object == 0 {
        return Ok(0);
    }
    ctx.state.mf().refcounts.insert(object, 1);
    Ok(object)
}

/// Mint an `IMFAttributes` object carrying an empty store.
fn create_attributes(ctx: &mut HandlerContext<'_>) -> Result<u64> {
    let object = create_object(ctx, HostComIface::MfAttributes, ATTRIBUTES_SLOTS)?;
    if object != 0 {
        ctx.state.mf().store_mut(object);
    }
    Ok(object)
}

/// Mint an `IMFMediaType` object carrying an empty store.
fn create_media_type(ctx: &mut HandlerContext<'_>) -> Result<u64> {
    let object = create_object(ctx, HostComIface::MfMediaType, MEDIA_TYPE_SLOTS)?;
    if object != 0 {
        ctx.state.mf().store_mut(object);
    }
    Ok(object)
}

/// Mint an `IMFSample` with no buffers and no timestamp.
fn create_sample(ctx: &mut HandlerContext<'_>) -> Result<u64> {
    let object = create_object(ctx, HostComIface::MfSample, SAMPLE_SLOTS)?;
    if object == 0 {
        return Ok(0);
    }
    ctx.state.mf().store_mut(object);
    ctx.state.mf().samples.insert(
        object,
        SampleRecord {
            flags: 0,
            time: None,
            duration: None,
            buffers: Vec::new(),
        },
    );
    Ok(object)
}

/// Mint an `IMFMediaBuffer` whose payload is coherent guest memory of
/// `max_length` bytes, holding the first `contents` bytes of it.
///
/// The payload is allocated before the COM block so a heap-exhausted failure
/// leaves nothing behind; the reverse order would strand a vtable nobody can
/// reach.
fn create_buffer(
    ctx: &mut HandlerContext<'_>,
    max_length: u32,
    contents: Option<&[u8]>,
) -> Result<u64> {
    let length = usize::try_from(max_length).context("buffer length does not fit usize")?;
    let data_va = if length == 0 {
        0
    } else {
        let block = alloc_guest(ctx, u64::from(max_length));
        if block == 0 {
            return Ok(0);
        }
        block
    };
    if let Some(bytes) = contents
        && !bytes.is_empty()
    {
        let capped = bytes.get(..bytes.len().min(length)).unwrap_or(bytes);
        write_bytes(&mut *ctx.engine, data_va, capped)?;
    }
    let object = create_object(ctx, HostComIface::MfMediaBuffer, BUFFER_SLOTS)?;
    if object == 0 {
        if data_va != 0 {
            free_guest(ctx, data_va);
        }
        return Ok(0);
    }
    let current = contents.map_or(0, |bytes| {
        u32::try_from(bytes.len().min(length)).unwrap_or(max_length)
    });
    ctx.state.mf().buffers.insert(
        object,
        BufferRecord {
            data_va,
            max_length,
            current_length: current,
            locks: 0,
        },
    );
    Ok(object)
}

/// The bytes a buffer currently holds.
fn buffer_bytes(ctx: &mut HandlerContext<'_>, buffer: u64) -> Result<Option<Vec<u8>>> {
    let Some(record) = ctx.state.mf().buffers.get(&buffer).copied() else {
        return Ok(None);
    };
    let length = usize::try_from(record.current_length).context("buffer length")?;
    if length == 0 {
        return Ok(Some(Vec::new()));
    }
    let mut bytes = vec![0u8; length];
    read_bytes(&mut *ctx.engine, record.data_va, &mut bytes)?;
    Ok(Some(bytes))
}

/// Every byte of a sample, its buffers in order.
fn sample_bytes(ctx: &mut HandlerContext<'_>, sample: u64) -> Result<Option<Vec<u8>>> {
    let Some(record) = ctx.state.mf().samples.get(&sample).cloned() else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    for buffer in record.buffers {
        let Some(part) = buffer_bytes(ctx, buffer)? else {
            continue;
        };
        bytes.extend_from_slice(&part);
    }
    Ok(Some(bytes))
}

// ── WAV containers ──────────────────────────────────────────────────────────

/// Read a little-endian `u32` inside `bytes`, or `None` when out of range.
fn read_le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slot = bytes.get(offset..offset.checked_add(4)?)?;
    let mut raw = [0u8; 4];
    raw.copy_from_slice(slot);
    Some(u32::from_le_bytes(raw))
}

/// Read a little-endian `u16` inside `bytes`.
fn read_le_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let slot = bytes.get(offset..offset.checked_add(2)?)?;
    let mut raw = [0u8; 2];
    raw.copy_from_slice(slot);
    Some(u16::from_le_bytes(raw))
}

/// Decode a `fmt ` chunk payload into the PCM format it describes.
fn parse_wave_format(payload: &[u8]) -> Option<PcmFormat> {
    if payload.len() < WAVEFORMAT_PREFIX_BYTES {
        return None;
    }
    let mut tag = read_le_u16(payload, 0)?;
    if tag == WAVE_FORMAT_EXTENSIBLE {
        // The real encoding is the first two bytes of `SubFormat`.
        let subformat = payload.get(WAVEFORMAT_SUBFORMAT_OFFSET..)?;
        tag = read_le_u16(subformat, 0)?;
    }
    let float = match tag {
        WAVE_FORMAT_PCM => false,
        WAVE_FORMAT_IEEE_FLOAT => true,
        _ => return None,
    };
    let format = PcmFormat {
        channels: read_le_u16(payload, 2)?,
        sample_rate: read_le_u32(payload, 4)?,
        bits_per_sample: read_le_u16(payload, 14)?,
        block_align: read_le_u16(payload, 12)?,
        avg_bytes_per_second: read_le_u32(payload, 8)?,
        float,
    };
    format.is_usable().then_some(format)
}

/// Render a RIFF/WAVE file holding `pcm` in `format`.
fn build_wav(format: PcmFormat, pcm: &[u8]) -> Vec<u8> {
    let data_len = u32::try_from(pcm.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(pcm.len().saturating_add(WAV_HEADER_BYTES));
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&data_len.saturating_add(36).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&format.wave_tag().to_le_bytes());
    out.extend_from_slice(&format.channels.to_le_bytes());
    out.extend_from_slice(&format.sample_rate.to_le_bytes());
    out.extend_from_slice(&format.avg_bytes_per_second.to_le_bytes());
    out.extend_from_slice(&format.block_align.to_le_bytes());
    out.extend_from_slice(&format.bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// Write a byte stream's bytes back to its file, when it has one.
///
/// Best effort by design: `Release` has no way to report an error, and the
/// stream's `Close` already reports the failure to the guest. A write that fails
/// here is logged rather than dropped silently.
fn flush_byte_stream(record: &ByteStreamRecord) {
    let Some(path) = record.host_path.as_ref() else {
        return;
    };
    if !record.writable {
        return;
    }
    let status = write_host_file(path, &record.data);
    if status != S_OK {
        tracing::debug!(path = %path.display(), "Media Foundation byte stream flush failed");
    }
}

// ── guest file access ───────────────────────────────────────────────────────

/// Read a guest file named by an `LPCWSTR` through the session's volume map.
///
/// `Ok(None)` when the name is unreadable, the path is outside every mapped
/// volume, the host file is missing, or it exceeds [`MAX_MEDIA_BYTES`].
fn read_bottle_file(ctx: &mut HandlerContext<'_>, name_va: u64) -> Result<Option<Vec<u8>>> {
    let Some(path) = bottle_path(ctx, name_va)? else {
        return Ok(None);
    };
    let Ok(metadata) = std::fs::metadata(&path) else {
        return Ok(None);
    };
    if !metadata.is_file() || metadata.len() > MAX_MEDIA_BYTES {
        return Ok(None);
    }
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) => {
            tracing::debug!(path = %path.display(), %error, "Media Foundation could not read the file");
            Ok(None)
        }
    }
}

/// Map a guest path argument onto its host path.
fn bottle_path(ctx: &mut HandlerContext<'_>, name_va: u64) -> Result<Option<PathBuf>> {
    if name_va == 0 {
        return Ok(None);
    }
    let guest_path = read_utf16_lossy(&mut *ctx.engine, name_va, MAX_PATH_UNITS)?;
    if guest_path.is_empty() {
        return Ok(None);
    }
    Ok(crate::vfs::guest_path_to_host(ctx.state.volumes(), &guest_path).map(|map| map.host))
}

/// Write `bytes` to a host path, creating the parent directory first.
///
/// Returns the HRESULT the caller reports: the path-not-found mapping the rest
/// of the crate uses for a failed bottle write.
fn write_host_file(path: &Path, bytes: &[u8]) -> u64 {
    let written = path.parent().map_or_else(
        || std::fs::write(path, bytes),
        |parent| std::fs::create_dir_all(parent).and_then(|()| std::fs::write(path, bytes)),
    );
    match written {
        Ok(()) => S_OK,
        Err(error) => {
            tracing::debug!(path = %path.display(), %error, "Media Foundation could not write the file");
            HRESULT_PATH_NOT_FOUND
        }
    }
}

// ── COM plumbing ────────────────────────────────────────────────────────────

/// `QueryInterface` for a host COM object: `IID_IUnknown` and every IID in
/// `interfaces` name the same object, because a derived interface is the base
/// interface the object already implements.
fn query_interface(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    interfaces: &[[u8; 16]],
) -> Result<WinApiHandlerResult> {
    let riid_ptr = ctx.engine.read_rdx()?;
    let ppv = ctx.engine.read_r8()?;
    if ppv == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, ppv, 0)?;
    if riid_ptr != 0 {
        let mut iid = [0u8; 16];
        read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
        if iid == IID_IUNKNOWN || interfaces.contains(&iid) {
            ctx.state.mf().add_ref(this);
            write_u64(&mut *ctx.engine, ppv, this)?;
            return ctx.finish(S_OK);
        }
    }
    ctx.finish(E_NOINTERFACE)
}

/// `AddRef`, the second vtable slot of every interface here.
fn add_ref(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let refcount = ctx.state.mf().add_ref(this);
    ctx.finish(u64::from(refcount))
}

/// `Release`, the third vtable slot: the last reference frees the payloads the
/// object owned.
fn release(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let remaining = ctx.state.mf().release(this);
    if remaining > 0 {
        return ctx.finish(u64::from(remaining));
    }
    let blocks = ctx.state.mf().forget(this);
    free_blocks(ctx, blocks);
    ctx.finish(0)
}

// ── IMFAttributes / IMFMediaType ────────────────────────────────────────────

/// `IMFAttributes` (33 slots).
fn dispatch_attributes(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    match slot {
        0 => query_interface(ctx, this, &[IID_IMF_ATTRIBUTES]),
        1 => add_ref(ctx),
        2 => release(ctx),
        _ => match attributes_slot(ctx, this, slot)? {
            Some(result) => Ok(result),
            None => ctx.finish(E_NOTIMPL),
        },
    }
}

/// `IMFMediaType` (38 slots) — `IMFAttributes` plus the media-type verbs.
fn dispatch_media_type(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    match slot {
        0 => query_interface(ctx, this, &[IID_IMF_ATTRIBUTES, IID_IMF_MEDIA_TYPE]),
        1 => add_ref(ctx),
        2 => release(ctx),
        // 33: GetMajorType(GUID *pguidMajorType)
        33 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let major = ctx
                .state
                .mf()
                .stores
                .get(&this)
                .and_then(|store| store.get(&MF_MT_MAJOR_TYPE))
                .and_then(|value| match value {
                    MfValue::Guid(guid) => Some(*guid),
                    _ => None,
                });
            match major {
                Some(guid) => {
                    write_bytes(&mut *ctx.engine, out, &guid)?;
                    ctx.finish(S_OK)
                }
                None => ctx.finish(MF_E_ATTRIBUTENOTFOUND),
            }
        }
        // 34: IsCompressedFormat(BOOL *pfCompressed) — PCM and IEEE float are
        // the two formats WIE reports as uncompressed, and an unset type has
        // nothing to claim is compressed.
        34 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let known_pcm = ctx.state.mf().format_of(this).is_some();
            let major = ctx
                .state
                .mf()
                .stores
                .get(&this)
                .and_then(|store| store.get(&MF_MT_MAJOR_TYPE))
                .is_some();
            if !major {
                return ctx.finish(MF_E_INVALIDMEDIATYPE);
            }
            write_u32(&mut *ctx.engine, out, u32::from(!known_pcm))?;
            ctx.finish(S_OK)
        }
        // 35: IsEqual(IMFMediaType *pIPMT, DWORD *pdwFlags)
        35 => {
            let other = ctx.engine.read_rdx()?;
            let flags_out = ctx.engine.read_r8()?;
            if flags_out == 0 {
                return ctx.finish(E_POINTER);
            }
            let theirs = ctx.state.mf().stores.get(&other).cloned();
            let Some(theirs) = theirs else {
                return ctx.finish(E_INVALIDARG);
            };
            let ours = ctx
                .state
                .mf()
                .stores
                .get(&this)
                .cloned()
                .unwrap_or_default();
            let (flags, equal) = compare_media_types(&ours, &theirs);
            write_u32(&mut *ctx.engine, flags_out, flags)?;
            ctx.finish(if equal { S_OK } else { S_FALSE })
        }
        // 36/37: GetRepresentation / FreeRepresentation need a type
        // representation WIE has no producer for.
        36 | 37 => ctx.finish(MF_E_UNSUPPORTED_REPRESENTATION),
        _ => match attributes_slot(ctx, this, slot)? {
            Some(result) => Ok(result),
            None => ctx.finish(E_NOTIMPL),
        },
    }
}

/// The `MF_MEDIATYPE_EQUAL_*` bits two media-type stores agree on, and whether
/// the two types are equal.
///
/// The comparison is partwise, the way `IMFMediaType::IsEqual` reports it: the
/// flags say *which* parts matched, so a caller can tell "wrong sample rate"
/// from "wrong subtype".
fn compare_media_types(ours: &AttributeStore, theirs: &AttributeStore) -> (u32, bool) {
    let mut flags = 0u32;
    let major = ours.get(&MF_MT_MAJOR_TYPE);
    if major.is_some() && major == theirs.get(&MF_MT_MAJOR_TYPE) {
        flags |= MT_EQUAL_MAJOR_TYPES;
    }
    let subtype = ours.get(&MF_MT_SUBTYPE);
    if subtype.is_some() && subtype == theirs.get(&MF_MT_SUBTYPE) {
        flags |= MT_EQUAL_SUBTYPES | MT_EQUAL_FORMAT_TYPES;
    }
    // Format data is every other attribute: equal only when the two stores agree
    // on all of them, over the keys they share.
    let format_keys = ours
        .shared_keys(theirs)
        .into_iter()
        .filter(|key| *key != MF_MT_MAJOR_TYPE && *key != MF_MT_SUBTYPE)
        .collect::<Vec<_>>();
    if ours.disagreements(theirs, &format_keys) == 0 {
        flags |= MT_EQUAL_FORMAT_DATA;
    }
    let equal = flags == (MT_EQUAL_MAJOR_TYPES | MT_EQUAL_SUBTYPES | MT_EQUAL_FORMAT_DATA);
    (flags, equal)
}

/// The `IMFAttributes` slot range shared by every interface that inherits it.
///
/// `Ok(None)` when `slot` is outside `3..=32`, which is how a derived interface
/// knows the slot is its own.
fn attributes_slot(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<Option<WinApiHandlerResult>> {
    let result = match slot {
        // 3: GetItem(REFGUID guidKey, PROPVARIANT *pValue)
        3 => {
            let key_va = ctx.engine.read_rdx()?;
            let value_out = ctx.engine.read_r8()?;
            if value_out == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            let Ok(key) = read_guid_arg(ctx, key_va, "GetItem")? else {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            };
            let stored = ctx
                .state
                .mf()
                .stores
                .get(&this)
                .and_then(|store| store.get(&key))
                .cloned();
            let Some(value) = stored else {
                return Ok(Some(ctx.finish(MF_E_ATTRIBUTENOTFOUND)?));
            };
            write_variant(ctx, this, &key, &value, value_out)?;
            ctx.finish(S_OK)?
        }
        // 4: GetItemType(REFGUID guidKey, MF_ATTRIBUTE_TYPE *pType)
        4 => {
            let key_va = ctx.engine.read_rdx()?;
            let type_out = ctx.engine.read_r8()?;
            if type_out == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            let Ok(key) = read_guid_arg(ctx, key_va, "GetItemType")? else {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            };
            let kind = ctx
                .state
                .mf()
                .stores
                .get(&this)
                .and_then(|store| store.get(&key))
                .map(MfValue::attribute_type);
            let Some(kind) = kind else {
                return Ok(Some(ctx.finish(MF_E_ATTRIBUTENOTFOUND)?));
            };
            write_u32(&mut *ctx.engine, type_out, kind)?;
            ctx.finish(S_OK)?
        }
        // 5: CompareItem(REFGUID guidKey, REFPROPVARIANT value, BOOL *pbResult)
        5 => {
            let key_va = ctx.engine.read_rdx()?;
            let value_va = ctx.engine.read_r8()?;
            let result_out = ctx.engine.read_r9()?;
            if result_out == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            let Ok(key) = read_guid_arg(ctx, key_va, "CompareItem")? else {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            };
            let theirs = read_variant(ctx, value_va)?;
            let Some(theirs) = theirs else {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            };
            let ours = ctx
                .state
                .mf()
                .stores
                .get(&this)
                .and_then(|store| store.get(&key))
                .cloned();
            let equal = ours.as_ref() == Some(&theirs);
            write_u32(&mut *ctx.engine, result_out, u32::from(equal))?;
            ctx.finish(S_OK)?
        }
        // 6: Compare(IMFAttributes *pTheirs, MF_ATTRIBUTES_MATCH_TYPE, BOOL *)
        6 => {
            let theirs_va = ctx.engine.read_rdx()?;
            let match_type =
                crate::kernel32::low_u32(ctx.engine.read_r8()?, "IMFAttributes::Compare")?;
            let result_out = ctx.engine.read_r9()?;
            if result_out == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            let theirs = ctx.state.mf().stores.get(&theirs_va).cloned();
            let Some(theirs) = theirs else {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            };
            let ours = ctx
                .state
                .mf()
                .stores
                .get(&this)
                .cloned()
                .unwrap_or_default();
            let Some(keys) = store_comparison_keys(&ours, &theirs, match_type) else {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            };
            let equal = ours.disagreements(&theirs, &keys) == 0;
            write_u32(&mut *ctx.engine, result_out, u32::from(equal))?;
            ctx.finish(S_OK)?
        }
        // 7..=17: the typed getters.
        slot if (7..=17).contains(&slot) => {
            return Ok(Some(typed_getter(ctx, this, slot)?));
        }
        // 18: SetItem(REFGUID guidKey, REFPROPVARIANT value)
        18 => {
            let key_va = ctx.engine.read_rdx()?;
            let value_va = ctx.engine.read_r8()?;
            let Ok(key) = read_guid_arg(ctx, key_va, "SetItem")? else {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            };
            let value = read_variant(ctx, value_va)?;
            let Some(value) = value else {
                // A `VT_EMPTY` value deletes the key, which is what
                // `SetItem` with an empty variant means.
                ctx.state.mf().store_mut(this).remove(&key);
                return Ok(Some(ctx.finish(S_OK)?));
            };
            ctx.state.mf().store_mut(this).set(key, value);
            ctx.finish(S_OK)?
        }
        // 19: DeleteItem(REFGUID guidKey)
        19 => {
            let key_va = ctx.engine.read_rdx()?;
            let Ok(key) = read_guid_arg(ctx, key_va, "DeleteItem")? else {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            };
            ctx.state.mf().store_mut(this).remove(&key);
            ctx.finish(S_OK)?
        }
        // 20: DeleteAllItems()
        20 => {
            ctx.state.mf().store_mut(this).clear();
            ctx.finish(S_OK)?
        }
        // 21..=27: the typed setters.
        slot if (21..=27).contains(&slot) => {
            return Ok(Some(typed_setter(ctx, this, slot)?));
        }
        // 28/29: LockStore / UnlockStore — handlers run one at a time, so there
        // is no second thread to exclude.
        28 | 29 => ctx.finish(S_OK)?,
        // 30: GetCount(UINT32 *pcItems)
        30 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            let count = ctx
                .state
                .mf()
                .stores
                .get(&this)
                .map_or(0, AttributeStore::len);
            write_u32(
                &mut *ctx.engine,
                out,
                u32::try_from(count).unwrap_or(u32::MAX),
            )?;
            ctx.finish(S_OK)?
        }
        // 31: GetItemByIndex(UINT32 unIndex, GUID *pKey, PROPVARIANT *pValue)
        31 => {
            let index = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "GetItemByIndex")?;
            let key_out = ctx.engine.read_r8()?;
            let value_out = ctx.engine.read_r9()?;
            if key_out == 0 || value_out == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            let entry = ctx
                .state
                .mf()
                .stores
                .get(&this)
                .and_then(|store| store.at(usize::try_from(index).unwrap_or(usize::MAX)))
                .cloned();
            let Some((key, value)) = entry else {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            };
            write_bytes(&mut *ctx.engine, key_out, &key)?;
            write_variant(ctx, this, &key, &value, value_out)?;
            ctx.finish(S_OK)?
        }
        // 32: CopyAllItems(IMFAttributes *pDest)
        32 => {
            let dest = ctx.engine.read_rdx()?;
            let source = ctx.state.mf().stores.get(&this).cloned();
            let Some(source) = source else {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            };
            let store = ctx.state.mf().store_mut(dest);
            for (key, value) in source.entries {
                store.set(key, value);
            }
            ctx.finish(S_OK)?
        }
        _ => return Ok(None),
    };
    Ok(Some(result))
}

/// The key set `IMFAttributes::Compare` compares over.
///
/// `None` for a match type WIE does not implement, which is reported as
/// `E_INVALIDARG` rather than silently treated as a default.
fn store_comparison_keys(
    ours: &AttributeStore,
    theirs: &AttributeStore,
    match_type: u32,
) -> Option<Vec<[u8; 16]>> {
    let keys = match match_type {
        MATCH_OURS => ours.entries.iter().map(|(key, _)| *key).collect(),
        MATCH_THEIRS => theirs.entries.iter().map(|(key, _)| *key).collect(),
        MATCH_INTERSECTION => ours.shared_keys(theirs),
        // `MF_ATTRIBUTES_MATCH_SMALLER` compares over the smaller store's keys.
        MATCH_SMALLER => {
            let smaller = if ours.len() <= theirs.len() {
                ours
            } else {
                theirs
            };
            smaller.entries.iter().map(|(key, _)| *key).collect()
        }
        _ => return None,
    };
    Some(keys)
}

/// `IMFAttributes` slots 7..=17: `GetUINT32`, `GetUINT64`, `GetDouble`,
/// `GetGUID`, `GetStringLength`, `GetString`, `GetAllocatedString`,
/// `GetBlobSize`, `GetBlob`, `GetAllocatedBlob`, `GetUnknown`.
fn typed_getter(ctx: &mut HandlerContext<'_>, this: u64, slot: u8) -> Result<WinApiHandlerResult> {
    let key_va = ctx.engine.read_rdx()?;
    let Ok(key) = read_guid_arg(ctx, key_va, "IMFAttributes getter")? else {
        return ctx.finish(E_INVALIDARG);
    };
    let stored = ctx
        .state
        .mf()
        .stores
        .get(&this)
        .and_then(|store| store.get(&key))
        .cloned();
    let Some(stored) = stored else {
        return ctx.finish(MF_E_ATTRIBUTENOTFOUND);
    };
    match slot {
        // GetUINT32(REFGUID, UINT32 *)
        7 => {
            let out = ctx.engine.read_r8()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            match stored {
                MfValue::U32(value) => {
                    write_u32(&mut *ctx.engine, out, value)?;
                    ctx.finish(S_OK)
                }
                _ => ctx.finish(E_INVALIDARG),
            }
        }
        // GetUINT64(REFGUID, UINT64 *)
        8 => {
            let out = ctx.engine.read_r8()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            match stored {
                MfValue::U64(value) => {
                    write_u64(&mut *ctx.engine, out, value)?;
                    ctx.finish(S_OK)
                }
                _ => ctx.finish(E_INVALIDARG),
            }
        }
        // GetDouble(REFGUID, double *)
        9 => {
            let out = ctx.engine.read_r8()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            match stored {
                MfValue::F64(value) => {
                    write_u64(&mut *ctx.engine, out, value.to_bits())?;
                    ctx.finish(S_OK)
                }
                _ => ctx.finish(E_INVALIDARG),
            }
        }
        // GetGUID(REFGUID, GUID *)
        10 => {
            let out = ctx.engine.read_r8()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            match stored {
                MfValue::Guid(guid) => {
                    write_bytes(&mut *ctx.engine, out, &guid)?;
                    ctx.finish(S_OK)
                }
                _ => ctx.finish(E_INVALIDARG),
            }
        }
        // GetStringLength(REFGUID, UINT32 *pcchLength) — excludes the
        // terminator.
        11 => {
            let out = ctx.engine.read_r8()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            match stored {
                MfValue::Str(text) => {
                    write_u32(
                        &mut *ctx.engine,
                        out,
                        u32::try_from(text.encode_utf16().count()).unwrap_or(u32::MAX),
                    )?;
                    ctx.finish(S_OK)
                }
                _ => ctx.finish(E_INVALIDARG),
            }
        }
        // GetString(REFGUID, LPWSTR pwszValue, UINT32 cchBufSize, UINT32 *)
        12 => {
            let buffer = ctx.engine.read_r8()?;
            let capacity = crate::kernel32::low_u32(ctx.engine.read_r9()?, "GetString")?;
            let length_out = arg(&mut *ctx.engine, 4)?;
            if buffer == 0 {
                return ctx.finish(E_POINTER);
            }
            match stored {
                MfValue::Str(text) => {
                    let copied = write_utf16_c_string(
                        &mut *ctx.engine,
                        buffer,
                        usize::try_from(capacity).unwrap_or(usize::MAX),
                        &text,
                    )?;
                    if length_out != 0 {
                        write_u32(
                            &mut *ctx.engine,
                            length_out,
                            u32::try_from(copied).unwrap_or(u32::MAX),
                        )?;
                    }
                    ctx.finish(S_OK)
                }
                _ => ctx.finish(E_INVALIDARG),
            }
        }
        // GetAllocatedString(REFGUID, LPWSTR *ppwszValue, UINT32 *pcchLength)
        13 => {
            let buffer_out = ctx.engine.read_r8()?;
            let length_out = ctx.engine.read_r9()?;
            if buffer_out == 0 || length_out == 0 {
                return ctx.finish(E_POINTER);
            }
            match stored {
                MfValue::Str(text) => {
                    let bytes = utf16_c_bytes(&text);
                    let copy = handout(ctx, this, &key, &bytes)?;
                    if copy == 0 {
                        return ctx.finish(E_OUTOFMEMORY);
                    }
                    write_u64(&mut *ctx.engine, buffer_out, copy)?;
                    write_u32(
                        &mut *ctx.engine,
                        length_out,
                        u32::try_from(text.encode_utf16().count()).unwrap_or(u32::MAX),
                    )?;
                    ctx.finish(S_OK)
                }
                _ => ctx.finish(E_INVALIDARG),
            }
        }
        // GetBlobSize(REFGUID, UINT32 *pcbBlob)
        14 => {
            let out = ctx.engine.read_r8()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            match stored {
                MfValue::Blob(bytes) => {
                    write_u32(
                        &mut *ctx.engine,
                        out,
                        u32::try_from(bytes.len()).unwrap_or(u32::MAX),
                    )?;
                    ctx.finish(S_OK)
                }
                _ => ctx.finish(E_INVALIDARG),
            }
        }
        // GetBlob(REFGUID, UINT8 *pBuf, UINT32 cbBufSize, UINT32 *pcbBlob)
        15 => {
            let buffer = ctx.engine.read_r8()?;
            let capacity = crate::kernel32::low_u32(ctx.engine.read_r9()?, "GetBlob")?;
            let length_out = arg(&mut *ctx.engine, 4)?;
            match stored {
                MfValue::Blob(bytes) => {
                    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > u64::from(capacity) {
                        return ctx.finish(E_INVALIDARG);
                    }
                    if !bytes.is_empty() {
                        if buffer == 0 {
                            return ctx.finish(E_POINTER);
                        }
                        write_bytes(&mut *ctx.engine, buffer, &bytes)?;
                    }
                    if length_out != 0 {
                        write_u32(
                            &mut *ctx.engine,
                            length_out,
                            u32::try_from(bytes.len()).unwrap_or(u32::MAX),
                        )?;
                    }
                    ctx.finish(S_OK)
                }
                _ => ctx.finish(E_INVALIDARG),
            }
        }
        // GetAllocatedBlob(REFGUID, UINT8 **ppBuf, UINT32 *pcbSize)
        16 => {
            let buffer_out = ctx.engine.read_r8()?;
            let size_out = ctx.engine.read_r9()?;
            if buffer_out == 0 || size_out == 0 {
                return ctx.finish(E_POINTER);
            }
            match stored {
                MfValue::Blob(bytes) => {
                    let copy = handout(ctx, this, &key, &bytes)?;
                    if copy == 0 {
                        return ctx.finish(E_OUTOFMEMORY);
                    }
                    write_u64(&mut *ctx.engine, buffer_out, copy)?;
                    write_u32(
                        &mut *ctx.engine,
                        size_out,
                        u32::try_from(bytes.len()).unwrap_or(u32::MAX),
                    )?;
                    ctx.finish(S_OK)
                }
                _ => ctx.finish(E_INVALIDARG),
            }
        }
        // GetUnknown(REFGUID, REFIID riid, LPVOID *ppv)
        _ => {
            let riid_va = ctx.engine.read_r8()?;
            let ppv = ctx.engine.read_r9()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            let object = match stored {
                MfValue::Unknown(object) => object,
                _ => return ctx.finish(E_INVALIDARG),
            };
            if riid_va == 0 {
                write_u64(&mut *ctx.engine, ppv, object)?;
                return ctx.finish(S_OK);
            }
            let mut iid = [0u8; 16];
            read_bytes(&mut *ctx.engine, riid_va, &mut iid)?;
            if iid != IID_IUNKNOWN {
                write_u64(&mut *ctx.engine, ppv, 0)?;
                return ctx.finish(E_NOINTERFACE);
            }
            // WIE holds the guest pointer by identity: `AddRef` on it would be a
            // guest call, which a host handler cannot make.
            write_u64(&mut *ctx.engine, ppv, object)?;
            ctx.finish(S_OK)
        }
    }
}

/// `IMFAttributes` slots 21..=27: `SetUINT32`, `SetUINT64`, `SetDouble`,
/// `SetGUID`, `SetString`, `SetBlob`, `SetUnknown`.
fn typed_setter(ctx: &mut HandlerContext<'_>, this: u64, slot: u8) -> Result<WinApiHandlerResult> {
    let key_va = ctx.engine.read_rdx()?;
    let Ok(key) = read_guid_arg(ctx, key_va, "IMFAttributes setter")? else {
        return ctx.finish(E_INVALIDARG);
    };
    let value_va = ctx.engine.read_r8()?;
    let value = match slot {
        21 => MfValue::U32(crate::kernel32::low_u32(value_va, "SetUINT32")?),
        22 => MfValue::U64(value_va),
        23 => MfValue::F64(f64::from_bits(value_va)),
        24 => match read_guid_arg(ctx, value_va, "SetGUID")? {
            Ok(guid) => MfValue::Guid(guid),
            Err(hr) => return ctx.finish(hr),
        },
        // SetString(REFGUID, LPCWSTR, BOOL fSerialize) — the text is copied, so
        // the caller's buffer may go away afterwards. A NULL string deletes the
        // key, which is what `MFSetAttributeString` with NULL means.
        25 => {
            if value_va == 0 {
                ctx.state.mf().store_mut(this).remove(&key);
                return ctx.finish(S_OK);
            }
            MfValue::Str(read_utf16_lossy(
                &mut *ctx.engine,
                value_va,
                MAX_PATH_UNITS,
            )?)
        }
        // SetBlob(REFGUID, const UINT8 *, UINT32 cbBlob)
        26 => {
            let size = crate::kernel32::low_u32(ctx.engine.read_r9()?, "SetBlob")?;
            if size == 0 || value_va == 0 {
                MfValue::Blob(Vec::new())
            } else if u64::from(size) > MAX_MEDIA_BYTES {
                return ctx.finish(E_INVALIDARG);
            } else {
                let mut bytes = vec![0u8; usize::try_from(size).context("blob size")?];
                read_bytes(&mut *ctx.engine, value_va, &mut bytes)?;
                MfValue::Blob(bytes)
            }
        }
        // SetUnknown(REFGUID, IUnknown *) — stored by identity.
        _ => MfValue::Unknown(value_va),
    };
    ctx.state.mf().store_mut(this).set(key, value);
    ctx.finish(S_OK)
}

// ── IMFMediaBuffer ──────────────────────────────────────────────────────────

/// `IMFMediaBuffer` (8 slots).
fn dispatch_media_buffer(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    match slot {
        0 => query_interface(ctx, this, &[IID_IMF_MEDIA_BUFFER]),
        1 => add_ref(ctx),
        2 => release(ctx),
        // 3: Lock(BYTE **ppbBuffer, DWORD *pcbMaxLength, DWORD *pcbCurrentLength)
        3 => {
            let buffer_out = ctx.engine.read_rdx()?;
            let max_out = ctx.engine.read_r8()?;
            let current_out = ctx.engine.read_r9()?;
            if buffer_out == 0 || max_out == 0 || current_out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(record) = ctx.state.mf().buffers.get(&this).copied() else {
                return ctx.finish(E_INVALIDARG);
            };
            if record.locks > 0 {
                return ctx.finish(MF_E_INVALIDREQUEST);
            }
            if let Some(entry) = ctx.state.mf().buffers.get_mut(&this) {
                entry.locks = 1;
            }
            write_u64(&mut *ctx.engine, buffer_out, record.data_va)?;
            write_u32(&mut *ctx.engine, max_out, record.max_length)?;
            write_u32(&mut *ctx.engine, current_out, record.current_length)?;
            ctx.finish(S_OK)
        }
        // 4: Unlock()
        4 => {
            if let Some(entry) = ctx.state.mf().buffers.get_mut(&this) {
                entry.locks = 0;
            }
            ctx.finish(S_OK)
        }
        // 5: GetCurrentLength(DWORD *pcbCurrentLength)
        5 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(record) = ctx.state.mf().buffers.get(&this).copied() else {
                return ctx.finish(E_INVALIDARG);
            };
            write_u32(&mut *ctx.engine, out, record.current_length)?;
            ctx.finish(S_OK)
        }
        // 6: SetCurrentLength(DWORD cbCurrentLength)
        6 => {
            let length = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SetCurrentLength")?;
            let Some(record) = ctx.state.mf().buffers.get(&this).copied() else {
                return ctx.finish(E_INVALIDARG);
            };
            if length > record.max_length {
                return ctx.finish(E_INVALIDARG);
            }
            if let Some(entry) = ctx.state.mf().buffers.get_mut(&this) {
                entry.current_length = length;
            }
            ctx.finish(S_OK)
        }
        // 7: GetMaxLength(DWORD *pcbMaxLength)
        7 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(record) = ctx.state.mf().buffers.get(&this).copied() else {
                return ctx.finish(E_INVALIDARG);
            };
            write_u32(&mut *ctx.engine, out, record.max_length)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── IMFSample ───────────────────────────────────────────────────────────────

/// `IMFSample` (47 slots) — `IMFAttributes` plus buffer aggregation and timing.
fn dispatch_sample(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    match slot {
        0 => query_interface(ctx, this, &[IID_IMF_ATTRIBUTES, IID_IMF_SAMPLE]),
        1 => add_ref(ctx),
        2 => release(ctx),
        // 33: GetSampleFlags(DWORD *pdwSampleFlags)
        33 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(record) = ctx.state.mf().samples.get(&this).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            write_u32(&mut *ctx.engine, out, record.flags)?;
            ctx.finish(S_OK)
        }
        // 34: SetSampleFlags(DWORD dwSampleFlags)
        34 => {
            let flags = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SetSampleFlags")?;
            let Some(entry) = ctx.state.mf().samples.get_mut(&this) else {
                return ctx.finish(E_INVALIDARG);
            };
            entry.flags = flags;
            ctx.finish(S_OK)
        }
        // 35: GetSampleTime(LONGLONG *phnsSampleTime)
        35 => sample_timestamp(ctx, this, true),
        // 36: SetSampleTime(LONGLONG hnsSampleTime)
        36 => sample_set_timestamp(ctx, this, true),
        // 37: GetSampleDuration(LONGLONG *phnsSampleDuration)
        37 => sample_timestamp(ctx, this, false),
        // 38: SetSampleDuration(LONGLONG hnsSampleDuration)
        38 => sample_set_timestamp(ctx, this, false),
        // 39: GetBufferCount(DWORD *pdwBufferCount)
        39 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(record) = ctx.state.mf().samples.get(&this).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            write_u32(
                &mut *ctx.engine,
                out,
                u32::try_from(record.buffers.len()).unwrap_or(u32::MAX),
            )?;
            ctx.finish(S_OK)
        }
        // 40: GetBufferByIndex(DWORD dwIndex, IMFMediaBuffer **ppBuffer)
        40 => {
            let index = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "GetBufferByIndex")?;
            let out = ctx.engine.read_r8()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let buffer = ctx
                .state
                .mf()
                .samples
                .get(&this)
                .and_then(|record| {
                    record
                        .buffers
                        .get(usize::try_from(index).unwrap_or(usize::MAX))
                })
                .copied();
            let Some(buffer) = buffer else {
                return ctx.finish(E_INVALIDARG);
            };
            ctx.state.mf().add_ref(buffer);
            write_u64(&mut *ctx.engine, out, buffer)?;
            ctx.finish(S_OK)
        }
        // 41: ConvertToContiguousBuffer(IMFMediaBuffer **ppBuffer)
        41 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(bytes) = sample_bytes(ctx, this)? else {
                return ctx.finish(E_INVALIDARG);
            };
            if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_MEDIA_BYTES {
                return ctx.finish(E_OUTOFMEMORY);
            }
            let buffer = create_buffer(
                ctx,
                u32::try_from(bytes.len()).unwrap_or(u32::MAX),
                Some(&bytes),
            )?;
            if buffer == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, buffer)?;
            ctx.finish(S_OK)
        }
        // 42: AddBuffer(IMFMediaBuffer *pBuffer)
        42 => {
            let buffer = ctx.engine.read_rdx()?;
            if !ctx.state.mf().buffers.contains_key(&buffer) {
                return ctx.finish(E_INVALIDARG);
            }
            ctx.state.mf().add_ref(buffer);
            let Some(entry) = ctx.state.mf().samples.get_mut(&this) else {
                return ctx.finish(E_INVALIDARG);
            };
            entry.buffers.push(buffer);
            ctx.finish(S_OK)
        }
        // 43: RemoveBufferByIndex(DWORD dwIndex)
        43 => {
            let index = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "RemoveBufferByIndex")?;
            let removed = {
                let Some(entry) = ctx.state.mf().samples.get_mut(&this) else {
                    return ctx.finish(E_INVALIDARG);
                };
                let position = usize::try_from(index).unwrap_or(usize::MAX);
                if position >= entry.buffers.len() {
                    return ctx.finish(E_INVALIDARG);
                }
                entry.buffers.remove(position)
            };
            let mut freed = Vec::new();
            ctx.state.mf().drop_owned(removed, &mut freed);
            free_blocks(ctx, freed);
            ctx.finish(S_OK)
        }
        // 44: RemoveAllBuffers()
        44 => {
            let removed = {
                let Some(entry) = ctx.state.mf().samples.get_mut(&this) else {
                    return ctx.finish(E_INVALIDARG);
                };
                std::mem::take(&mut entry.buffers)
            };
            let mut freed = Vec::new();
            for buffer in removed {
                ctx.state.mf().drop_owned(buffer, &mut freed);
            }
            free_blocks(ctx, freed);
            ctx.finish(S_OK)
        }
        // 45: GetTotalLength(DWORD *pcbTotalLength)
        45 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(total) = ctx.state.mf().sample_total_length(this) else {
                return ctx.finish(E_INVALIDARG);
            };
            write_u32(&mut *ctx.engine, out, total)?;
            ctx.finish(S_OK)
        }
        // 46: CopyToBuffer(IMFMediaBuffer *pBuffer)
        46 => {
            let target = ctx.engine.read_rdx()?;
            let Some(bytes) = sample_bytes(ctx, this)? else {
                return ctx.finish(E_INVALIDARG);
            };
            let Some(record) = ctx.state.mf().buffers.get(&target).copied() else {
                return ctx.finish(E_INVALIDARG);
            };
            if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > u64::from(record.max_length) {
                return ctx.finish(E_INVALIDARG);
            }
            if !bytes.is_empty() {
                write_bytes(&mut *ctx.engine, record.data_va, &bytes)?;
            }
            if let Some(entry) = ctx.state.mf().buffers.get_mut(&target) {
                entry.current_length = u32::try_from(bytes.len()).unwrap_or(0);
            }
            ctx.finish(S_OK)
        }
        _ => match attributes_slot(ctx, this, slot)? {
            Some(result) => Ok(result),
            None => ctx.finish(E_NOTIMPL),
        },
    }
}

/// `IMFSample` slots 35/37: read the requested timestamp, or report which one is
/// unset.
fn sample_timestamp(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    time: bool,
) -> Result<WinApiHandlerResult> {
    let out = ctx.engine.read_rdx()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let Some(record) = ctx.state.mf().samples.get(&this).cloned() else {
        return ctx.finish(E_INVALIDARG);
    };
    let (value, missing) = if time {
        (record.time, MF_E_NO_SAMPLE_TIMESTAMP)
    } else {
        (record.duration, MF_E_NO_SAMPLE_DURATION)
    };
    let Some(value) = value else {
        return ctx.finish(missing);
    };
    write_u64(
        &mut *ctx.engine,
        out,
        u64::from_le_bytes(value.to_le_bytes()),
    )?;
    ctx.finish(S_OK)
}

/// `IMFSample` slots 36/38: set the requested timestamp.
fn sample_set_timestamp(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    time: bool,
) -> Result<WinApiHandlerResult> {
    let value = i64::from_le_bytes(ctx.engine.read_rdx()?.to_le_bytes());
    let Some(entry) = ctx.state.mf().samples.get_mut(&this) else {
        return ctx.finish(E_INVALIDARG);
    };
    if time {
        entry.time = Some(value);
    } else {
        entry.duration = Some(value);
    }
    ctx.finish(S_OK)
}

// ── IMFByteStream ───────────────────────────────────────────────────────────

/// `IMFByteStream` (16 slots).
fn dispatch_byte_stream(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    match slot {
        0 => query_interface(ctx, this, &[IID_IMF_BYTE_STREAM]),
        1 => add_ref(ctx),
        2 => release(ctx),
        // 3: GetCapabilities(DWORD *pdwCapabilities)
        3 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(record) = ctx.state.mf().byte_streams.get(&this).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            let mut capabilities = BYTESTREAM_READABLE | BYTESTREAM_SEEKABLE;
            if record.writable {
                capabilities |= BYTESTREAM_WRITABLE;
            }
            write_u32(&mut *ctx.engine, out, capabilities)?;
            ctx.finish(S_OK)
        }
        // 4: GetLength(QWORD *pqwLength)
        4 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(record) = ctx.state.mf().byte_streams.get(&this).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            write_u64(
                &mut *ctx.engine,
                out,
                u64::try_from(record.data.len()).unwrap_or(u64::MAX),
            )?;
            ctx.finish(S_OK)
        }
        // 5: SetLength(QWORD qwLength)
        5 => {
            let length = ctx.engine.read_rdx()?;
            if length > MAX_MEDIA_BYTES {
                return ctx.finish(E_INVALIDARG);
            }
            let Some(entry) = ctx.state.mf().byte_streams.get_mut(&this) else {
                return ctx.finish(E_INVALIDARG);
            };
            if !entry.writable {
                return ctx.finish(MF_E_INVALIDREQUEST);
            }
            entry
                .data
                .resize(usize::try_from(length).context("byte stream length")?, 0);
            ctx.finish(S_OK)
        }
        // 6: GetCurrentPosition(QWORD *pqwPosition)
        6 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(record) = ctx.state.mf().byte_streams.get(&this).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            write_u64(&mut *ctx.engine, out, record.position)?;
            ctx.finish(S_OK)
        }
        // 7: SetCurrentPosition(QWORD qwPosition)
        7 => {
            let position = ctx.engine.read_rdx()?;
            let Some(entry) = ctx.state.mf().byte_streams.get_mut(&this) else {
                return ctx.finish(E_INVALIDARG);
            };
            let length = u64::try_from(entry.data.len()).unwrap_or(u64::MAX);
            if position > length {
                return ctx.finish(E_INVALIDARG);
            }
            entry.position = position;
            ctx.finish(S_OK)
        }
        // 8: IsEndOfStream(BOOL *pfEndOfStream)
        8 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(record) = ctx.state.mf().byte_streams.get(&this).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            let end = record.position >= u64::try_from(record.data.len()).unwrap_or(u64::MAX);
            write_u32(&mut *ctx.engine, out, u32::from(end))?;
            ctx.finish(S_OK)
        }
        // 9: Read(BYTE *pb, ULONG cb, ULONG *pcbRead)
        9 => {
            let buffer = ctx.engine.read_rdx()?;
            let capacity = crate::kernel32::low_u32(ctx.engine.read_r8()?, "Read")?;
            let read_out = ctx.engine.read_r9()?;
            if buffer == 0 || read_out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(record) = ctx.state.mf().byte_streams.get(&this).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            let start = usize::try_from(record.position).context("byte stream position")?;
            let end = start
                .saturating_add(usize::try_from(capacity).unwrap_or(usize::MAX))
                .min(record.data.len());
            let chunk = record.data.get(start..end).unwrap_or(&[]);
            if !chunk.is_empty() {
                write_bytes(&mut *ctx.engine, buffer, chunk)?;
            }
            let read = u32::try_from(chunk.len()).unwrap_or(0);
            write_u32(&mut *ctx.engine, read_out, read)?;
            if let Some(entry) = ctx.state.mf().byte_streams.get_mut(&this) {
                entry.position = entry.position.saturating_add(u64::from(read));
            }
            ctx.finish(S_OK)
        }
        // 10/11: BeginRead / BeginWrite need an async work queue WIE has none of.
        10 | 11 => ctx.finish(E_NOTIMPL),
        // 12: Write(const BYTE *pb, ULONG cb, ULONG *pcbWritten)
        12 => {
            let buffer = ctx.engine.read_rdx()?;
            let size = crate::kernel32::low_u32(ctx.engine.read_r8()?, "Write")?;
            let written_out = ctx.engine.read_r9()?;
            if buffer == 0 || written_out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(record) = ctx.state.mf().byte_streams.get(&this).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            if !record.writable {
                return ctx.finish(MF_E_INVALIDREQUEST);
            }
            let start = usize::try_from(record.position).context("byte stream position")?;
            let end = start.saturating_add(usize::try_from(size).unwrap_or(usize::MAX));
            if u64::try_from(end).unwrap_or(u64::MAX) > MAX_MEDIA_BYTES {
                return ctx.finish(E_INVALIDARG);
            }
            let mut bytes = vec![0u8; usize::try_from(size).unwrap_or(0)];
            if !bytes.is_empty() {
                read_bytes(&mut *ctx.engine, buffer, &mut bytes)?;
            }
            let Some(entry) = ctx.state.mf().byte_streams.get_mut(&this) else {
                return ctx.finish(E_INVALIDARG);
            };
            if entry.data.len() < end {
                entry.data.resize(end, 0);
            }
            if let Some(target) = entry.data.get_mut(start..end) {
                target.copy_from_slice(&bytes);
            }
            entry.position = u64::try_from(end).unwrap_or(u64::MAX);
            write_u32(&mut *ctx.engine, written_out, size)?;
            ctx.finish(S_OK)
        }
        // 13: Seek(MFBYTESTREAM_SEEK_ORIGIN origin, LONGLONG offset,
        //     DWORD dwSeekFlags, QWORD *pqwSeekedPosition)
        13 => {
            let origin = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "Seek")?;
            let offset = i64::from_le_bytes(ctx.engine.read_r8()?.to_le_bytes());
            let position_out = arg(&mut *ctx.engine, 4)?;
            if position_out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(record) = ctx.state.mf().byte_streams.get(&this).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            // `MFBYTESTREAM_SEEK_ORIGIN_BEGIN` is 0, `_CURRENT` is 1.
            let base = if origin == 0 { 0 } else { record.position };
            let length = u64::try_from(record.data.len()).unwrap_or(u64::MAX);
            let target = if offset < 0 {
                base.checked_sub(offset.unsigned_abs())
            } else {
                base.checked_add(offset.unsigned_abs())
            };
            let Some(position) = target.filter(|value| *value <= length) else {
                return ctx.finish(E_INVALIDARG);
            };
            if let Some(entry) = ctx.state.mf().byte_streams.get_mut(&this) {
                entry.position = position;
            }
            write_u64(&mut *ctx.engine, position_out, position)?;
            ctx.finish(S_OK)
        }
        // 14: Flush()
        14 => ctx.finish(S_OK),
        // 15: Close() — a file-backed stream publishes what it holds.
        15 => {
            let Some(record) = ctx.state.mf().byte_streams.get(&this).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            flush_byte_stream(&record);
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── IMFSourceReader ─────────────────────────────────────────────────────────

/// `IMFSourceReader` (13 slots).
fn dispatch_source_reader(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    match slot {
        0 => query_interface(ctx, this, &[IID_IMF_SOURCE_READER]),
        1 => add_ref(ctx),
        2 => release(ctx),
        // 3: GetStreamSelection(DWORD dwStreamIndex, BOOL *pfSelected)
        3 => {
            let stream = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "GetStreamSelection")?;
            let out = ctx.engine.read_r8()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(record) = ctx.state.mf().readers.get(&this) else {
                return ctx.finish(E_INVALIDARG);
            };
            let Some(index) = single_stream(record, stream) else {
                return ctx.finish(MF_E_INVALIDSTREAMNUMBER);
            };
            let selected = record
                .streams
                .get(index)
                .is_some_and(|entry| entry.selected);
            write_u32(&mut *ctx.engine, out, u32::from(selected))?;
            ctx.finish(S_OK)
        }
        // 4: SetStreamSelection(DWORD dwStreamIndex, BOOL fSelected)
        4 => {
            let stream = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SetStreamSelection")?;
            let selected = ctx.engine.read_r8()? != 0;
            let Some(record) = ctx.state.mf().readers.get_mut(&this) else {
                return ctx.finish(E_INVALIDARG);
            };
            match resolve_stream(record, stream) {
                // `MF_SOURCE_READER_ALL_STREAMS` is the one selector that is
                // valid here and names more than one stream.
                Some(StreamSelector::Earliest) => {
                    for entry in &mut record.streams {
                        entry.selected = selected;
                    }
                    ctx.finish(S_OK)
                }
                Some(StreamSelector::One(index)) => match record.streams.get_mut(index) {
                    Some(entry) => {
                        entry.selected = selected;
                        ctx.finish(S_OK)
                    }
                    None => ctx.finish(MF_E_INVALIDSTREAMNUMBER),
                },
                None => ctx.finish(MF_E_INVALIDSTREAMNUMBER),
            }
        }
        // 5: GetNativeMediaType(DWORD dwStreamIndex, DWORD dwMediaTypeIndex,
        //                       IMFMediaType **ppMediaType)
        5 => {
            let stream = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "GetNativeMediaType")?;
            let media_index =
                crate::kernel32::low_u32(ctx.engine.read_r8()?, "GetNativeMediaType")?;
            let out = ctx.engine.read_r9()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            // Scoped so the borrow of the reader ends before the guest copy is
            // written: `hand_out_media_type` needs the state mutably.
            let media_type = {
                let Some(record) = ctx.state.mf().readers.get(&this) else {
                    return ctx.finish(E_INVALIDARG);
                };
                let Some(index) = single_stream(record, stream) else {
                    return ctx.finish(MF_E_INVALIDSTREAMNUMBER);
                };
                let Some(entry) = record.streams.get(index) else {
                    return ctx.finish(MF_E_INVALIDSTREAMNUMBER);
                };
                // Type 0 is what the container carries. Type 1 is the decoded
                // type when the reader converts at all, which is only true of a
                // video stream — an audio stream's two objects describe the same
                // format, so it enumerates one type, not two.
                match media_index {
                    0 => Some(entry.native),
                    1 if matches!(entry.media, StreamMedia::Video(_)) => Some(entry.current),
                    _ => None,
                }
            };
            match media_type {
                Some(media_type) => hand_out_media_type(ctx, media_type, out),
                None => ctx.finish(MF_E_NO_MORE_TYPES),
            }
        }
        // 6: GetCurrentMediaType(DWORD dwStreamIndex, IMFMediaType **ppMediaType)
        6 => {
            let stream = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "GetCurrentMediaType")?;
            let out = ctx.engine.read_r8()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let current = {
                let Some(record) = ctx.state.mf().readers.get(&this) else {
                    return ctx.finish(E_INVALIDARG);
                };
                let Some(index) = single_stream(record, stream) else {
                    return ctx.finish(MF_E_INVALIDSTREAMNUMBER);
                };
                record.streams.get(index).map(|entry| entry.current)
            };
            match current {
                Some(current) => hand_out_media_type(ctx, current, out),
                None => ctx.finish(MF_E_INVALIDSTREAMNUMBER),
            }
        }
        // 7: SetCurrentMediaType(DWORD, DWORD *pdwReserved, IMFMediaType *)
        7 => {
            let stream = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SetCurrentMediaType")?;
            let requested = ctx.engine.read_r9()?;
            if requested == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(request) = ctx.state.mf().stores.get(&requested).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            let Some(record) = ctx.state.mf().readers.get(&this) else {
                return ctx.finish(E_INVALIDARG);
            };
            let Some(index) = single_stream(record, stream) else {
                return ctx.finish(MF_E_INVALIDSTREAMNUMBER);
            };
            let Some(entry) = record.streams.get(index) else {
                return ctx.finish(MF_E_INVALIDSTREAMNUMBER);
            };
            // Either of the reader's own two types is a type it can produce;
            // anything else would need a converter WIE has none of.
            let acceptable = [entry.native, entry.current].iter().any(|ours| {
                ctx.state
                    .mf()
                    .stores
                    .get(ours)
                    .is_some_and(|ours| same_format(ours, &request))
            });
            if acceptable {
                ctx.finish(S_OK)
            } else {
                ctx.finish(MF_E_INVALIDMEDIATYPE)
            }
        }
        // 8: SetCurrentPosition(DWORD dwStreamIndex, const PROPVARIANT
        //     *pvarPosition)
        8 => {
            let stream = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SetCurrentPosition")?;
            let position_va = ctx.engine.read_r8()?;
            if position_va == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(position) = read_variant(ctx, position_va)? else {
                return ctx.finish(E_INVALIDARG);
            };
            // Only a 100 ns time is a position WIE can honour: a byte offset
            // would be a second, undocumented unit.
            let MfValue::U64(units) = position else {
                return ctx.finish(E_INVALIDARG);
            };
            let units = i64::try_from(units).unwrap_or(i64::MAX);
            let Some(mut record) = ctx.state.mf().readers.remove(&this) else {
                return ctx.finish(E_INVALIDARG);
            };
            let status = seek_reader(&mut record, stream, units);
            ctx.state.mf().readers.insert(this, record);
            ctx.finish(status)
        }
        // 9: ReadSample(DWORD, DWORD, DWORD *pActualStreamIndex,
        //              DWORD *pdwStreamFlags, LONGLONG *pllTimestamp,
        //              IMFSample **ppSample)
        9 => read_sample(ctx, this),
        // 10: Flush(DWORD dwStreamIndex) — WIE buffers nothing between calls
        // beyond one packet of decode-ahead, so reading simply continues.
        10 => ctx.finish(S_OK),
        // 11: GetServiceForStream — no media source service behind this reader.
        11 => ctx.finish(MF_E_UNSUPPORTED_SERVICE),
        // 12: GetPresentationAttribute — the reader exposes no presentation.
        12 => ctx.finish(MF_E_ATTRIBUTENOTFOUND),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// What a `dwStreamIndex` argument names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamSelector {
    /// One concrete stream.
    One(usize),
    /// Every selected stream, which only `ReadSample` and
    /// `SetStreamSelection` accept.
    Earliest,
}

/// Resolve a `dwStreamIndex` selector against a reader, or `None` when it names
/// a stream this reader does not have.
fn resolve_stream(record: &ReaderRecord, stream: u32) -> Option<StreamSelector> {
    match stream {
        STREAM_FIRST_AUDIO => record.audio.map(StreamSelector::One),
        STREAM_FIRST_VIDEO => record.video.map(StreamSelector::One),
        STREAM_ALL => Some(StreamSelector::Earliest),
        index => usize::try_from(index)
            .ok()
            .filter(|index| *index < record.streams.len())
            .map(StreamSelector::One),
    }
}

/// The one stream `stream` names, for the calls that cannot take a set.
fn single_stream(record: &ReaderRecord, stream: u32) -> Option<usize> {
    match resolve_stream(record, stream) {
        Some(StreamSelector::One(index)) => Some(index),
        _ => None,
    }
}

/// The selected stream whose next chunk comes first — what
/// `MF_SOURCE_READER_ALL_STREAMS` means to `ReadSample`.
fn earliest_stream(record: &ReaderRecord) -> Option<usize> {
    record
        .streams
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.selected)
        .min_by_key(|(_, entry)| match &entry.media {
            StreamMedia::Audio(stream) => stream.next_time(),
            StreamMedia::Video(stream) => stream.next_time(),
        })
        .map(|(index, _)| index)
}

/// Seek every stream `stream` names. `MF_E_INVALIDREQUEST` when the container
/// cannot seek — which a reader over an in-memory buffer never is, but a stream
/// whose track the demuxer could not index is.
fn seek_reader(record: &mut ReaderRecord, stream: u32, units: i64) -> u64 {
    match resolve_stream(record, stream) {
        None => MF_E_INVALIDSTREAMNUMBER,
        Some(StreamSelector::One(index)) => {
            if record
                .streams
                .get_mut(index)
                .is_some_and(|entry| seek_stream(entry, units))
            {
                S_OK
            } else {
                MF_E_INVALIDREQUEST
            }
        }
        Some(StreamSelector::Earliest) => {
            let mut any = false;
            let mut all = true;
            for entry in record.streams.iter_mut().filter(|entry| entry.selected) {
                any = true;
                all &= seek_stream(entry, units);
            }
            if any && all {
                S_OK
            } else {
                MF_E_INVALIDREQUEST
            }
        }
    }
}

/// Seek one stream, reporting whether its demuxer could honour the request.
fn seek_stream(entry: &mut StreamRecord, units: i64) -> bool {
    match &mut entry.media {
        StreamMedia::Audio(stream) => stream.seek(units),
        StreamMedia::Video(stream) => stream.seek(units),
    }
}

/// Hand out a reference to a media type the reader owns.
fn hand_out_media_type(
    ctx: &mut HandlerContext<'_>,
    media_type: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    ctx.state.mf().add_ref(media_type);
    write_u64(&mut *ctx.engine, out, media_type)?;
    ctx.finish(S_OK)
}

/// One pulled chunk: what `ReadSample` copies into an `IMFSample`.
enum Frame {
    Audio(source::AudioChunk),
    Video { frame: VideoFrame, at_end: bool },
}

/// Pull the next chunk from one stream, or `None` at its end.
fn pull(media: &mut StreamMedia) -> Option<Frame> {
    match media {
        StreamMedia::Audio(stream) => stream.read(READ_SAMPLE_FRAMES).map(Frame::Audio),
        StreamMedia::Video(stream) => {
            let frame = stream.read()?;
            let at_end = stream.is_at_end();
            Some(Frame::Video { frame, at_end })
        }
    }
}

/// `IMFSourceReader::ReadSample`: the next chunk of the named stream.
///
/// The record is taken out of the state map for the duration of the pull
/// because a stream needs `&mut` while the guest outputs need the engine; it is
/// put back before any guest memory is written, so a failure below leaves the
/// reader intact.
fn read_sample(ctx: &mut HandlerContext<'_>, reader: u64) -> Result<WinApiHandlerResult> {
    let stream = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "ReadSample")?;
    let control = crate::kernel32::low_u32(ctx.engine.read_r8()?, "ReadSample")?;
    let actual_out = ctx.engine.read_r9()?;
    let flags_out = arg(&mut *ctx.engine, 4)?;
    let timestamp_out = arg(&mut *ctx.engine, 5)?;
    let sample_out = arg(&mut *ctx.engine, 6)?;
    if sample_out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, sample_out, 0)?;
    // `MF_SOURCE_READER_CONTROLF_DRAIN` asks a reader to drain a live stream;
    // these are files that are already complete.
    if control != 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let Some(mut record) = ctx.state.mf().readers.remove(&reader) else {
        return ctx.finish(E_INVALIDARG);
    };
    let resolved = resolve_stream(&record, stream).and_then(|selector| match selector {
        StreamSelector::One(index) => Some(index),
        StreamSelector::Earliest => earliest_stream(&record),
    });
    let index = match resolved {
        Some(index) => index,
        None => {
            ctx.state.mf().readers.insert(reader, record);
            return ctx.finish(MF_E_INVALIDSTREAMNUMBER);
        }
    };
    // An unselected stream produces nothing, which `ReadSample` reports as the
    // end of that stream rather than as an error.
    let selected = record
        .streams
        .get(index)
        .is_some_and(|entry| entry.selected);
    let frame = if selected {
        record
            .streams
            .get_mut(index)
            .and_then(|entry| pull(&mut entry.media))
    } else {
        None
    };
    ctx.state.mf().readers.insert(reader, record);
    let actual = u32::try_from(index).unwrap_or(0);
    let Some(frame) = frame else {
        if actual_out != 0 {
            write_u32(&mut *ctx.engine, actual_out, actual)?;
        }
        if flags_out != 0 {
            write_u32(&mut *ctx.engine, flags_out, READER_F_ENDOFSTREAM)?;
        }
        return ctx.finish(S_OK);
    };
    let (bytes, time, duration, at_end) = match frame {
        Frame::Audio(chunk) => (chunk.pcm, chunk.time, chunk.duration, chunk.at_end),
        Frame::Video { frame, at_end } => (frame.bytes, frame.time, frame.duration, at_end),
    };
    let length = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    let buffer = create_buffer(ctx, length, Some(&bytes))?;
    if buffer == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    let sample = create_sample(ctx)?;
    if sample == 0 {
        let mut freed = Vec::new();
        ctx.state.mf().drop_owned(buffer, &mut freed);
        free_blocks(ctx, freed);
        return ctx.finish(E_OUTOFMEMORY);
    }
    // The sample takes the buffer's reference; the guest holds the sample.
    let Some(entry) = ctx.state.mf().samples.get_mut(&sample) else {
        return ctx.finish(E_INVALIDARG);
    };
    entry.buffers.push(buffer);
    entry.time = Some(time);
    entry.duration = Some(duration);
    if actual_out != 0 {
        write_u32(&mut *ctx.engine, actual_out, actual)?;
    }
    if flags_out != 0 {
        let flags = if at_end { READER_F_ENDOFSTREAM } else { 0 };
        write_u32(&mut *ctx.engine, flags_out, flags)?;
    }
    if timestamp_out != 0 {
        write_u64(
            &mut *ctx.engine,
            timestamp_out,
            u64::from_le_bytes(time.to_le_bytes()),
        )?;
    }
    write_u64(&mut *ctx.engine, sample_out, sample)?;
    ctx.finish(S_OK)
}
// ── IMFSinkWriter ───────────────────────────────────────────────────────────

/// `IMFSinkWriter` (14 slots).
fn dispatch_sink_writer(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    match slot {
        0 => query_interface(ctx, this, &[IID_IMF_SINK_WRITER]),
        1 => add_ref(ctx),
        2 => release(ctx),
        // 3: AddStream(IMFMediaType *pTargetMediaType, DWORD *pdwStreamIndex)
        3 => {
            let media_type = ctx.engine.read_rdx()?;
            let index_out = ctx.engine.read_r8()?;
            if index_out == 0 {
                return ctx.finish(E_POINTER);
            }
            let target = ctx.state.mf().format_of(media_type);
            let Some(target) = target else {
                return ctx.finish(MF_E_INVALIDMEDIATYPE);
            };
            // One stream per writer: a second `AddStream` would need a second
            // output track, and WIE's writer writes one WAVE stream.
            let taken = ctx
                .state
                .mf()
                .writers
                .get(&this)
                .is_some_and(|record| record.format.is_some());
            if taken {
                return ctx.finish(MF_E_INVALIDREQUEST);
            }
            if let Some(entry) = ctx.state.mf().writers.get_mut(&this) {
                entry.format = Some(target);
            }
            write_u32(&mut *ctx.engine, index_out, 0)?;
            ctx.finish(S_OK)
        }
        // 4: SetInputMediaType(DWORD dwStreamIndex, IMFMediaType
        //                      *pInputMediaType, IMFAttributes
        //                      *pEncodingParameters)
        4 => {
            let stream = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SetInputMediaType")?;
            let media_type = ctx.engine.read_r8()?;
            if stream != 0 {
                return ctx.finish(MF_E_INVALIDSTREAMNUMBER);
            }
            let input = ctx.state.mf().format_of(media_type);
            let Some(input) = input else {
                return ctx.finish(MF_E_INVALIDMEDIATYPE);
            };
            // The header will describe the samples `WriteSample` is handed, so
            // the format recorded here is the input one — WIE converts nothing.
            if let Some(entry) = ctx.state.mf().writers.get_mut(&this) {
                entry.format = Some(input);
            }
            ctx.finish(S_OK)
        }
        // 5: BeginWriting()
        5 => {
            let Some(entry) = ctx.state.mf().writers.get_mut(&this) else {
                return ctx.finish(E_INVALIDARG);
            };
            if entry.format.is_none() {
                return ctx.finish(MF_E_INVALIDMEDIATYPE);
            }
            entry.writing = true;
            ctx.finish(S_OK)
        }
        // 6: WriteSample(DWORD dwStreamIndex, IMFSample *pSample)
        6 => {
            let stream = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "WriteSample")?;
            let sample = ctx.engine.read_r8()?;
            if stream != 0 {
                return ctx.finish(MF_E_INVALIDSTREAMNUMBER);
            }
            let Some(record) = ctx.state.mf().writers.get(&this).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            if !record.writing {
                return ctx.finish(MF_E_NOT_INITIALIZED);
            }
            let Some(bytes) = sample_bytes(ctx, sample)? else {
                return ctx.finish(E_INVALIDARG);
            };
            let total =
                u64::try_from(record.pcm.len().saturating_add(bytes.len())).unwrap_or(u64::MAX);
            if total > MAX_MEDIA_BYTES {
                return ctx.finish(E_OUTOFMEMORY);
            }
            if let Some(entry) = ctx.state.mf().writers.get_mut(&this) {
                entry.pcm.extend_from_slice(&bytes);
            }
            ctx.finish(S_OK)
        }
        // 7..=9: SendStreamTick / PlaceMarker / NotifyEndOfSegment only mark a
        // stream whose timeline a media sink maintains; WIE has none.
        7..=9 => ctx.finish(S_OK),
        // 10: Flush(DWORD dwStreamIndex)
        10 => ctx.finish(S_OK),
        // 11: DoFinalize()
        11 => finalize_writer(ctx, this),
        // 12: GetServiceForStream — no sink service behind this writer.
        12 => ctx.finish(MF_E_UNSUPPORTED_SERVICE),
        // 13: GetStatistics — nothing is measured, and an all-zero block would
        // read as a real measurement.
        13 => ctx.finish(E_NOTIMPL),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IMFSinkWriter::DoFinalize`: stamp the RIFF header over everything
/// `WriteSample` appended, then put it where the writer was pointed.
fn finalize_writer(ctx: &mut HandlerContext<'_>, writer: u64) -> Result<WinApiHandlerResult> {
    let Some(record) = ctx.state.mf().writers.get(&writer).cloned() else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(format) = record.format else {
        return ctx.finish(MF_E_INVALIDMEDIATYPE);
    };
    let wav = build_wav(format, &record.pcm);
    let status = if let Some(path) = &record.host_path {
        write_host_file(path, &wav)
    } else if record.sink_stream != 0 {
        let flushed = {
            let Some(entry) = ctx.state.mf().byte_streams.get_mut(&record.sink_stream) else {
                return ctx.finish(E_INVALIDARG);
            };
            if !entry.writable {
                return ctx.finish(MF_E_INVALIDREQUEST);
            }
            entry.data = wav;
            entry.position = 0;
            entry.clone()
        };
        flush_byte_stream(&flushed);
        S_OK
    } else {
        // Nothing to write to: the writer was created with neither a URL nor a
        // byte stream.
        return ctx.finish(E_INVALIDARG);
    };
    if let Some(entry) = ctx.state.mf().writers.get_mut(&writer) {
        entry.writing = false;
    }
    ctx.finish(status)
}

// ── IMFDXGIDeviceManager ────────────────────────────────────────────────────

/// `IMFDXGIDeviceManager` (10 slots).
fn dispatch_device_manager(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    match slot {
        0 => query_interface(ctx, this, &[IID_IMF_DXGI_DEVICE_MANAGER]),
        1 => add_ref(ctx),
        2 => release(ctx),
        // 3: ResetDevice(IUnknown *pUnkDevice, UINT resetToken)
        3 => {
            let device = ctx.engine.read_rdx()?;
            let token = crate::kernel32::low_u32(ctx.engine.read_r8()?, "ResetDevice")?;
            if device == 0 {
                return ctx.finish(E_INVALIDARG);
            }
            let Some(entry) = ctx.state.mf().device_managers.get_mut(&this) else {
                return ctx.finish(E_INVALIDARG);
            };
            entry.device = device;
            entry.reset_token = token;
            ctx.finish(S_OK)
        }
        // 4: OpenDeviceHandle(HANDLE *phDevice)
        4 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let handle = mint_device_handle(ctx);
            let Some(entry) = ctx.state.mf().device_managers.get_mut(&this) else {
                return ctx.finish(E_INVALIDARG);
            };
            entry.handles.push(handle);
            write_u64(&mut *ctx.engine, out, handle)?;
            ctx.finish(S_OK)
        }
        // 5: CloseDeviceHandle(HANDLE hDevice)
        5 => {
            let handle = ctx.engine.read_rdx()?;
            let Some(entry) = ctx.state.mf().device_managers.get_mut(&this) else {
                return ctx.finish(E_INVALIDARG);
            };
            entry.handles.retain(|open| *open != handle);
            ctx.finish(S_OK)
        }
        // 6: TestDevice(HANDLE hDevice)
        6 => {
            let handle = ctx.engine.read_rdx()?;
            let known = ctx
                .state
                .mf()
                .device_managers
                .get(&this)
                .is_some_and(|entry| entry.handles.contains(&handle));
            // A stale handle is exactly what `TestDevice` exists to detect.
            ctx.finish(if known { S_OK } else { E_INVALIDARG })
        }
        // 7: LockDevice(HANDLE hDevice, IDXGIDevice **ppDevice, BOOL fBlock)
        7 => {
            let handle = ctx.engine.read_rdx()?;
            let out = ctx.engine.read_r8()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(entry) = ctx.state.mf().device_managers.get(&this).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            if entry.device == 0 {
                return ctx.finish(MF_E_NOT_INITIALIZED);
            }
            if !entry.handles.contains(&handle) {
                return ctx.finish(E_INVALIDARG);
            }
            // The device is handed back by identity: it is a guest object, and
            // `AddRef` on it would be a guest call.
            write_u64(&mut *ctx.engine, out, entry.device)?;
            ctx.finish(S_OK)
        }
        // 8: UnlockDevice(HANDLE hDevice, BOOL fSaveState)
        8 => ctx.finish(S_OK),
        // 9: GetVideoService(HANDLE hDevice, REFIID riid, void **ppService)
        9 => {
            let out = ctx.engine.read_r9()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, out, 0)?;
            ctx.finish(MF_E_UNSUPPORTED_SERVICE)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// Mint a guest device handle from one process-wide counter, so a handle from
/// one manager is never mistaken for another's.
fn mint_device_handle(ctx: &mut HandlerContext<'_>) -> u64 {
    let state = ctx.state.mf();
    let next = state.next_device_handle.max(0x0000_4D46_0000_0001);
    state.next_device_handle = next.wrapping_add(1);
    next
}

// ── IMediaObject ────────────────────────────────────────────────────────────

/// `IMediaObject` (24 slots) — a PCM pass-through sink.
///
/// Types are enumerated from the DMO's own PCM descriptor, so `GetInputType(0)`
/// describes the format this object really accepts rather than a guess.
fn dispatch_media_object(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    match slot {
        0 => query_interface(ctx, this, &[IID_IMEDIA_OBJECT]),
        1 => add_ref(ctx),
        2 => release(ctx),
        // 3: GetStreamCount(DWORD *pcInputStreams, DWORD *pcOutputStreams)
        3 => {
            let inputs = ctx.engine.read_rdx()?;
            let outputs = ctx.engine.read_r8()?;
            if inputs == 0 || outputs == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u32(&mut *ctx.engine, inputs, 1)?;
            write_u32(&mut *ctx.engine, outputs, 1)?;
            ctx.finish(S_OK)
        }
        // 4/5: GetInputStreamInfo / GetOutputStreamInfo(DWORD, DWORD *pdwFlags)
        4 | 5 => {
            let stream = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "GetStreamInfo")?;
            let out = ctx.engine.read_r8()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            if stream != 0 {
                return ctx.finish(DMO_E_INVALIDSTREAMINDEX);
            }
            write_u32(
                &mut *ctx.engine,
                out,
                DMO_STREAMF_WHOLE_SAMPLES | DMO_STREAMF_FIXED_SAMPLE_SIZE,
            )?;
            ctx.finish(S_OK)
        }
        // 6/7: GetInputType / GetOutputType(DWORD, DWORD dwTypeIndex,
        //     DMO_MEDIA_TYPE *pmt)
        6 | 7 => {
            let stream = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "GetType")?;
            let index = crate::kernel32::low_u32(ctx.engine.read_r8()?, "GetType")?;
            let type_out = ctx.engine.read_r9()?;
            if type_out == 0 {
                return ctx.finish(E_POINTER);
            }
            if stream != 0 {
                return ctx.finish(DMO_E_INVALIDSTREAMINDEX);
            }
            if index != 0 {
                return ctx.finish(DMO_E_NO_MORE_ITEMS);
            }
            write_dmo_media_type(ctx, this, type_out, dmo_default_format())
        }
        // 8/9: SetInputType / SetOutputType(DWORD, const DMO_MEDIA_TYPE *, DWORD)
        8 | 9 => {
            let stream = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SetType")?;
            let type_va = ctx.engine.read_r8()?;
            if stream != 0 {
                return ctx.finish(DMO_E_INVALIDSTREAMINDEX);
            }
            if type_va == 0 {
                // A NULL type clears the stream's type, which leaves the DMO
                // with nothing to negotiate against.
                let Some(entry) = ctx.state.mf().dmos.get_mut(&this) else {
                    return ctx.finish(E_INVALIDARG);
                };
                if slot == 8 {
                    entry.input_type = None;
                } else {
                    entry.output_type = None;
                }
                return ctx.finish(S_OK);
            }
            let Some(format) = read_dmo_media_type(ctx, type_va)? else {
                // Not a WAVEFORMATEX-backed PCM type: the one thing this DMO
                // cannot process.
                return ctx.finish(DMO_E_INVALIDTYPE);
            };
            let Some(entry) = ctx.state.mf().dmos.get_mut(&this) else {
                return ctx.finish(E_INVALIDARG);
            };
            if slot == 8 {
                entry.input_type = Some(format);
            } else {
                entry.output_type = Some(format);
            }
            ctx.finish(S_OK)
        }
        // 10/11: GetInputCurrentType / GetOutputCurrentType(DWORD,
        //         DMO_MEDIA_TYPE *)
        10 | 11 => {
            let stream = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "GetCurrentType")?;
            let type_out = ctx.engine.read_r8()?;
            if type_out == 0 {
                return ctx.finish(E_POINTER);
            }
            if stream != 0 {
                return ctx.finish(DMO_E_INVALIDSTREAMINDEX);
            }
            let current = ctx.state.mf().dmos.get(&this).and_then(|entry| {
                if slot == 10 {
                    entry.input_type
                } else {
                    entry.output_type
                }
            });
            let Some(format) = current else {
                return ctx.finish(DMO_E_TYPE_NOT_SET);
            };
            write_dmo_media_type(ctx, this, type_out, format)
        }
        // 12/13: GetInputSizeInfo / GetOutputSizeInfo(DWORD, DWORD *pcbSize,
        //         DWORD *pcbMaxLookahead, DWORD *pcbAlignment)
        12 | 13 => {
            let stream = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "GetSizeInfo")?;
            let size_out = ctx.engine.read_r8()?;
            let lookahead_out = ctx.engine.read_r9()?;
            let alignment_out = arg(&mut *ctx.engine, 4)?;
            if size_out == 0 || lookahead_out == 0 || alignment_out == 0 {
                return ctx.finish(E_POINTER);
            }
            if stream != 0 {
                return ctx.finish(DMO_E_INVALIDSTREAMINDEX);
            }
            let Some(entry) = ctx.state.mf().dmos.get(&this).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            let format = if slot == 12 {
                entry.input_type
            } else {
                entry.output_type
            };
            let Some(format) = format else {
                return ctx.finish(DMO_E_TYPE_NOT_SET);
            };
            write_u32(&mut *ctx.engine, size_out, u32::from(format.block_align))?;
            write_u32(&mut *ctx.engine, lookahead_out, 0)?;
            write_u32(&mut *ctx.engine, alignment_out, 1)?;
            ctx.finish(S_OK)
        }
        // 14: GetInputMaxLatency(DWORD, REFERENCE_TIME *prtMaxLatency)
        14 => {
            let out = ctx.engine.read_r8()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, out, 0)?;
            ctx.finish(S_OK)
        }
        // 15: SetInputMaxLatency(DWORD, REFERENCE_TIME)
        15 => ctx.finish(S_OK),
        // 16: Flush() — the DMO releases whatever input it was holding.
        16 => {
            let Some(entry) = ctx.state.mf().dmos.get_mut(&this) else {
                return ctx.finish(E_INVALIDARG);
            };
            entry.holding_input = false;
            ctx.finish(S_OK)
        }
        // 17: Discontinuity(DWORD) — a timeline marker with nothing to reset.
        17 => ctx.finish(S_OK),
        // 18/19: AllocateStreamingResources / FreeStreamingResources
        18 | 19 => ctx.finish(S_OK),
        // 20: GetInputStatus(DWORD, DWORD *pdwFlags)
        20 => {
            let out = ctx.engine.read_r8()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(entry) = ctx.state.mf().dmos.get(&this).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            if entry.input_type.is_none() {
                return ctx.finish(DMO_E_TYPE_NOT_SET);
            }
            write_u32(&mut *ctx.engine, out, DMO_INPUT_STATUSF_ACCEPT_DATA)?;
            ctx.finish(S_OK)
        }
        // 21: ProcessInput(DWORD dwInputStreamIndex, IMediaBuffer *pBuffer,
        //     DWORD dwFlags, REFERENCE_TIME rtTimestamp,
        //     REFERENCE_TIME rtTimelength)
        21 => {
            let stream = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "ProcessInput")?;
            let buffer = ctx.engine.read_r8()?;
            if stream != 0 {
                return ctx.finish(DMO_E_INVALIDSTREAMINDEX);
            }
            if buffer == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(entry) = ctx.state.mf().dmos.get_mut(&this) else {
                return ctx.finish(E_INVALIDARG);
            };
            if entry.input_type.is_none() {
                return ctx.finish(DMO_E_TYPE_NOT_SET);
            }
            if entry.holding_input {
                return ctx.finish(DMO_E_NOTACCEPTING);
            }
            // The bytes themselves live in a guest `IMediaBuffer`, whose accessor
            // is guest code; `ProcessOutput` is where that shows up as
            // `E_NOTIMPL`. What this call establishes is the buffer hand-off.
            entry.holding_input = true;
            ctx.finish(S_OK)
        }
        // 22: ProcessOutput — see the interface doc: handing decoded bytes back
        // means calling `IMediaBuffer::Lock` on a guest object.
        22 => ctx.finish(E_NOTIMPL),
        // 23: Lock(BOOL bLock) — handlers run one at a time, so the DMO's state
        // is already exclusive.
        23 => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// The single type a WIE DMO offers: 16-bit mono PCM at 44.1 kHz.
const fn dmo_default_format() -> PcmFormat {
    PcmFormat {
        channels: 1,
        sample_rate: 44_100,
        bits_per_sample: 16,
        block_align: 2,
        avg_bytes_per_second: 88_200,
        float: false,
    }
}

/// Write a `DMO_MEDIA_TYPE` describing `format`, pointing at a `WAVEFORMATEX`
/// the DMO keeps on the guest heap.
fn write_dmo_media_type(
    ctx: &mut HandlerContext<'_>,
    dmo: u64,
    type_va: u64,
    format: PcmFormat,
) -> Result<WinApiHandlerResult> {
    let existing = ctx
        .state
        .mf()
        .dmos
        .get(&dmo)
        .map_or(0, |entry| entry.format_va);
    let format_va = if existing != 0 {
        existing
    } else {
        let fresh = alloc_guest(ctx, WAVEFORMATEX_BYTES);
        if fresh == 0 {
            return ctx.finish(E_OUTOFMEMORY);
        }
        if let Some(entry) = ctx.state.mf().dmos.get_mut(&dmo) {
            entry.format_va = fresh;
        }
        fresh
    };
    // WAVEFORMATEX: wFormatTag, nChannels, nSamplesPerSec, nAvgBytesPerSec,
    // nBlockAlign, wBitsPerSample, cbSize.
    write_u16(&mut *ctx.engine, format_va, format.wave_tag())?;
    write_u16(
        &mut *ctx.engine,
        format_va.saturating_add(2),
        format.channels,
    )?;
    write_u32(
        &mut *ctx.engine,
        format_va.saturating_add(4),
        format.sample_rate,
    )?;
    write_u32(
        &mut *ctx.engine,
        format_va.saturating_add(8),
        format.avg_bytes_per_second,
    )?;
    write_u16(
        &mut *ctx.engine,
        format_va.saturating_add(12),
        format.block_align,
    )?;
    write_u16(
        &mut *ctx.engine,
        format_va.saturating_add(14),
        format.bits_per_sample,
    )?;
    write_u16(&mut *ctx.engine, format_va.saturating_add(16), 0)?;
    let zeros = [0u8; DMO_MEDIA_TYPE_BYTES];
    write_bytes(&mut *ctx.engine, type_va, &zeros)?;
    write_bytes(
        &mut *ctx.engine,
        type_va.saturating_add(DMO_MEDIA_TYPE_MAJOR),
        &MF_MEDIA_TYPE_AUDIO,
    )?;
    write_bytes(
        &mut *ctx.engine,
        type_va.saturating_add(DMO_MEDIA_TYPE_SUBTYPE),
        &format.subtype(),
    )?;
    write_u32(
        &mut *ctx.engine,
        type_va.saturating_add(DMO_MEDIA_TYPE_FIXED_SIZE),
        1,
    )?;
    write_u32(
        &mut *ctx.engine,
        type_va.saturating_add(DMO_MEDIA_TYPE_TEMPORAL),
        0,
    )?;
    write_u32(
        &mut *ctx.engine,
        type_va.saturating_add(DMO_MEDIA_TYPE_SAMPLE_SIZE),
        u32::from(format.block_align),
    )?;
    write_bytes(
        &mut *ctx.engine,
        type_va.saturating_add(DMO_MEDIA_TYPE_FORMATTYPE),
        &FORMAT_WAVEFORMATEX,
    )?;
    write_u64(
        &mut *ctx.engine,
        type_va.saturating_add(DMO_MEDIA_TYPE_UNK),
        0,
    )?;
    write_u32(
        &mut *ctx.engine,
        type_va.saturating_add(DMO_MEDIA_TYPE_CB_FORMAT),
        u32::try_from(WAVEFORMATEX_BYTES).unwrap_or(0),
    )?;
    write_u64(
        &mut *ctx.engine,
        type_va.saturating_add(DMO_MEDIA_TYPE_FORMAT),
        format_va,
    )?;
    ctx.finish(S_OK)
}

/// Read a `DMO_MEDIA_TYPE` back into a [`PcmFormat`]; `None` when it is not a
/// `WAVEFORMATEX`-backed PCM type.
fn read_dmo_media_type(ctx: &mut HandlerContext<'_>, type_va: u64) -> Result<Option<PcmFormat>> {
    let mut major = [0u8; 16];
    read_bytes(
        &mut *ctx.engine,
        type_va.saturating_add(DMO_MEDIA_TYPE_MAJOR),
        &mut major,
    )?;
    if major != MF_MEDIA_TYPE_AUDIO {
        return Ok(None);
    }
    let mut format_guid = [0u8; 16];
    read_bytes(
        &mut *ctx.engine,
        type_va.saturating_add(DMO_MEDIA_TYPE_FORMATTYPE),
        &mut format_guid,
    )?;
    if format_guid != FORMAT_WAVEFORMATEX {
        return Ok(None);
    }
    let mut subtype = [0u8; 16];
    read_bytes(
        &mut *ctx.engine,
        type_va.saturating_add(DMO_MEDIA_TYPE_SUBTYPE),
        &mut subtype,
    )?;
    let float = match subtype {
        MF_AUDIO_FORMAT_PCM => false,
        MF_AUDIO_FORMAT_FLOAT => true,
        _ => return Ok(None),
    };
    let cb_format = read_u32(
        &mut *ctx.engine,
        type_va.saturating_add(DMO_MEDIA_TYPE_CB_FORMAT),
    )?;
    let format_va = read_u64(
        &mut *ctx.engine,
        type_va.saturating_add(DMO_MEDIA_TYPE_FORMAT),
    )?;
    if format_va == 0
        || u64::from(cb_format) < u64::try_from(WAVEFORMAT_PREFIX_BYTES).unwrap_or(u64::MAX)
    {
        return Ok(None);
    }
    let mut wave_format = [0u8; WAVEFORMAT_PREFIX_BYTES];
    read_bytes(&mut *ctx.engine, format_va, &mut wave_format)?;
    let Some(parsed) = parse_wave_format(&wave_format) else {
        return Ok(None);
    };
    Ok(Some(PcmFormat { float, ..parsed }))
}

// ── platform exports ────────────────────────────────────────────────────────

/// `HRESULT MFStartup(ULONG Version, DWORD dwFlags)`
///
/// Only [`MF_VERSION`] is accepted, matching `mfplat`: a guest built against a
/// different SDK generation is told so instead of running against a platform
/// that would not honour its contract.
fn handle_mf_startup(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let version = crate::kernel32::low_u32(ctx.engine.read_rcx()?, "MFStartup")?;
    let flags = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "MFStartup")?;
    if version != MF_VERSION {
        tracing::debug!(version, "MFStartup: unsupported Media Foundation version");
        return ctx.finish(MF_E_BAD_STARTUP_VERSION);
    }
    // `MFSTARTUP_LITE`/`_NOSOCKET`/`_PARTIAL`/`_FULL` choose how much of the
    // platform the caller wants; WIE's is the same either way.
    tracing::debug!(flags, "MFStartup");
    let state = ctx.state.mf();
    state.startup_count = state.startup_count.saturating_add(1);
    ctx.finish(S_OK)
}

/// `HRESULT MFShutdown(void)` — unwinds one `MFStartup`.
fn handle_mf_shutdown(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let state = ctx.state.mf();
    state.startup_count = state.startup_count.saturating_sub(1);
    ctx.finish(S_OK)
}

/// `HRESULT MFLockPlatform(void)` — hold the platform up for a component that
/// outlives its creator.
fn handle_mf_lock_platform(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let state = ctx.state.mf();
    state.lock_count = state.lock_count.saturating_add(1);
    ctx.finish(S_OK)
}

/// `HRESULT MFUnlockPlatform(void)`
fn handle_mf_unlock_platform(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let state = ctx.state.mf();
    state.lock_count = state.lock_count.saturating_sub(1);
    ctx.finish(S_OK)
}

/// `HRESULT MFCreateAttributes(IMFAttributes **ppMFAttributes,
/// UINT32 cInitialSize)`
fn handle_mf_create_attributes(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = ctx.engine.read_rcx()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, 0)?;
    let object = create_attributes(ctx)?;
    object_out(ctx, out, object)
}

/// `HRESULT MFCreateMediaType(IMFMediaType **ppMFType)`
fn handle_mf_create_media_type(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = ctx.engine.read_rcx()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, 0)?;
    let object = create_media_type(ctx)?;
    object_out(ctx, out, object)
}

/// `HRESULT MFCreateSample(IMFSample **ppIMFSample)`
fn handle_mf_create_sample(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = ctx.engine.read_rcx()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, 0)?;
    let object = create_sample(ctx)?;
    object_out(ctx, out, object)
}

/// `HRESULT MFCreateMemoryBuffer(DWORD cbMaxLength, IMFMediaBuffer **ppBuffer)`
fn handle_mf_create_memory_buffer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let length = crate::kernel32::low_u32(ctx.engine.read_rcx()?, "MFCreateMemoryBuffer")?;
    let out = ctx.engine.read_rdx()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, 0)?;
    let buffer = create_buffer(ctx, length, None)?;
    object_out(ctx, out, buffer)
}

/// `HRESULT MFCreateAlignedMemoryBuffer(DWORD cbMaxLength, DWORD cbAligment,
/// IMFMediaBuffer **ppBuffer)`
///
/// The alignment has to be a power of two in `1..=65536`, which is what
/// `mfplat` enforces; the buffer's max length is rounded up to it, so a guest
/// asking for 1000 bytes at 64-byte alignment gets the 1024 it can address.
fn handle_mf_create_aligned_memory_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let length = crate::kernel32::low_u32(ctx.engine.read_rcx()?, "MFCreateAlignedMemoryBuffer")?;
    let alignment =
        crate::kernel32::low_u32(ctx.engine.read_rdx()?, "MFCreateAlignedMemoryBuffer")?;
    let out = ctx.engine.read_r8()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, 0)?;
    if !alignment.is_power_of_two() || alignment > 65_536 {
        return ctx.finish(E_INVALIDARG);
    }
    let aligned = length
        .div_ceil(alignment)
        .saturating_mul(alignment)
        .max(length);
    let buffer = create_buffer(ctx, aligned, None)?;
    object_out(ctx, out, buffer)
}

/// `MFCreateDXGIDeviceManager(UINT *resetToken,
/// IMFDXGIDeviceManager **ppDeviceManager)`
fn handle_mf_create_dxgi_device_manager(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let token_out = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_rdx()?;
    if token_out == 0 || out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, 0)?;
    let manager = create_object(ctx, HostComIface::MfDxgiDeviceManager, DEVICE_MANAGER_SLOTS)?;
    if manager == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    // The reset token is opaque to the guest: `ResetDevice` echoes it back.
    let token = u32::try_from(manager & 0xFFFF_FFFF).unwrap_or(0) | 1;
    ctx.state.mf().device_managers.insert(
        manager,
        DeviceManagerRecord {
            device: 0,
            reset_token: token,
            handles: Vec::new(),
        },
    );
    write_u32(&mut *ctx.engine, token_out, token)?;
    write_u64(&mut *ctx.engine, out, manager)?;
    ctx.finish(S_OK)
}

/// `HRESULT MFCreateEventQueue(IMFMediaEventQueue **ppMediaEventQueue)`
///
/// There is no event-queue object in this crate's host COM inventory, and no
/// media session to deliver events for, so the export says so.
fn handle_mf_create_event_queue(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_implemented_out(ctx, 0)
}

/// `HRESULT MFCreateAsyncResult(IUnknown *punkObject, IMFAsyncCallback
/// *pCallback, IUnknown *punkState, IMFAsyncResult **ppAsyncResult)`
fn handle_mf_create_async_result(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_implemented_out(ctx, 3)
}

/// `HRESULT MFCreatePresentationDescriptor(DWORD cStreamDescriptors,
/// IMFStreamDescriptor **apStreamDescriptors,
/// IMFPresentationDescriptor **ppPresentationDescriptor)`
fn handle_mf_create_presentation_descriptor(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    not_implemented_out(ctx, 2)
}

/// `HRESULT MFCreateStreamDescriptor(DWORD dwStreamIdentifier, DWORD
/// cMediaTypes, IMFMediaType **apMediaTypes, IMFStreamDescriptor
/// **ppDescriptor)`
fn handle_mf_create_stream_descriptor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_implemented_out(ctx, 3)
}

/// `HRESULT MFCreateByteStreamOnFile(LPCWSTR pwszFileURL,
/// IMFByteStream **ppByteStream)`
///
/// WIE's file-backed byte-stream entry point, the shape `MFCreateFile` has in
/// `mfplat`: an existing file opens read/write and is written back on `Close`,
/// and a missing one is reported as such rather than created behind the
/// caller's back.
fn handle_mf_create_byte_stream_on_file(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let url_va = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_rdx()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, 0)?;
    let Some(path) = bottle_path(ctx, url_va)? else {
        return ctx.finish(MF_E_UNSUPPORTED_BYTESTREAM_TYPE);
    };
    if !path.is_file() {
        return ctx.finish(HRESULT_FILE_NOT_FOUND);
    }
    let Some(bytes) = read_bottle_file(ctx, url_va)? else {
        return ctx.finish(MF_E_UNSUPPORTED_BYTESTREAM_TYPE);
    };
    let stream = create_byte_stream(ctx, bytes, Some(path), true)?;
    object_out(ctx, out, stream)
}

/// `HRESULT MFCreateSourceReaderFromURL(LPCWSTR pwszURL, IMFAttributes
/// *pAttributes, IMFSourceReader **ppSourceReader)`
fn handle_mf_create_source_reader_from_url(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let url_va = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_r8()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, 0)?;
    let Some(bytes) = read_bottle_file(ctx, url_va)? else {
        // The URL is not a file WIE can open — a protocol handler, or a path
        // outside every mapped volume.
        return ctx.finish(MF_E_UNSUPPORTED_BYTESTREAM_TYPE);
    };
    open_source_reader(ctx, bytes, out)
}

/// `HRESULT MFCreateSourceReaderFromByteStream(IMFByteStream *pByteStream,
/// IMFAttributes *pAttributes, IMFSourceReader **ppSourceReader)`
fn handle_mf_create_source_reader_from_byte_stream(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let stream = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_r8()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, 0)?;
    let Some(record) = ctx.state.mf().byte_streams.get(&stream).cloned() else {
        return ctx.finish(E_INVALIDARG);
    };
    open_source_reader(ctx, record.data, out)
}

/// Demux `bytes` and mint the reader that serves its streams.
///
/// Audio comes from [`source`] and video from [`iso`]; either may be absent, and
/// a container with neither is a byte stream WIE cannot read — which is also
/// what a container whose only audio track holds no decodable frame reports.
/// Stream numbering puts audio first: a file with both serves audio as stream 0
/// and video as stream 1, and the `MF_SOURCE_READER_FIRST_*_STREAM` selectors
/// resolve against those indices.
fn open_source_reader(
    ctx: &mut HandlerContext<'_>,
    bytes: Vec<u8>,
    out: u64,
) -> Result<WinApiHandlerResult> {
    // One allocation, two borrowers: `symphonia` reads the container through an
    // `Arc`, and a video sample is an offset into the same bytes.
    let container: Arc<[u8]> = Arc::from(bytes.into_boxed_slice());
    let audio = audio_stream(&container);
    let video = video_stream(&container);
    if audio.is_none() && video.is_none() {
        // A codec WIE knows and has no decoder for is a different failure from a
        // byte stream it cannot read, and `codecs` is what tells them apart.
        return ctx.finish(codecs::refused(&container));
    }

    let reader = create_object(ctx, HostComIface::MfSourceReader, SOURCE_READER_SLOTS)?;
    if reader == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }

    let mut streams = Vec::with_capacity(2);
    let mut audio_index = None;
    let mut video_index = None;
    let mut streams_ok = true;

    if let Some(stream) = audio {
        match build_audio_stream(ctx, stream) {
            Some(entry) => {
                audio_index = Some(streams.len());
                streams.push(entry);
            }
            None => streams_ok = false,
        }
    }
    if streams_ok && let Some(stream) = video {
        match build_video_stream(ctx, stream) {
            Some(entry) => {
                video_index = Some(streams.len());
                streams.push(entry);
            }
            None => streams_ok = false,
        }
    }

    if !streams_ok {
        release_streams(ctx, streams);
        let blocks = ctx.state.mf().forget(reader);
        free_blocks(ctx, blocks);
        return ctx.finish(E_OUTOFMEMORY);
    }

    ctx.state.mf().readers.insert(
        reader,
        ReaderRecord {
            streams,
            audio: audio_index,
            video: video_index,
        },
    );
    write_u64(&mut *ctx.engine, out, reader)?;
    ctx.finish(S_OK)
}

/// The audio stream of a container: its own track when `symphonia` can decode
/// it, and the AudioToolbox path for the G.711 WAVE streams it cannot.
fn audio_stream(container: &Arc<[u8]>) -> Option<AudioMedia> {
    if let Some(stream) = source::AudioStream::open(Arc::clone(container)) {
        return Some(AudioMedia::Source(Box::new(stream)));
    }
    law_audio(container)
}

/// The u-law / A-law half of the audio path, which only macOS has: it is
/// AudioToolbox's decoder.
#[cfg(target_os = "macos")]
fn law_audio(container: &Arc<[u8]>) -> Option<AudioMedia> {
    law::LawStream::open(Arc::clone(container)).map(|stream| AudioMedia::Law(Box::new(stream)))
}

#[cfg(not(target_os = "macos"))]
fn law_audio(_container: &Arc<[u8]>) -> Option<AudioMedia> {
    None
}

/// Demux the MP4 visual track, when it is one WIE can decode.
///
/// A track of any other codec is refused rather than exposed as an opaque byte
/// stream: a video stream that never produces a picture is not what
/// `GetCurrentMediaType` should promise, and the honest answer is that this byte
/// stream is unsupported.
fn video_stream(container: &Arc<[u8]>) -> Option<VideoStream> {
    let track = iso::open(container)?;
    let decoder = video_decoder(&track)?;
    let layout = decoder.layout();
    let cursor = track
        .samples
        .first()
        .map_or(0, |sample| track.pts_100ns(sample));
    Some(VideoStream {
        track,
        bytes: Arc::clone(container),
        decoder,
        layout,
        next_sample: 0,
        gop: Vec::new(),
        ready: VecDeque::new(),
        cursor,
        ended: false,
    })
}

/// The decoder for a track's codec.
///
/// H.264 always goes through the portable Rust decoder: it is the one codec WIE
/// decodes without the platform, so the same file plays on every host. Every
/// other codec is a question for [`safe_media::video`], which answers with the
/// decoders VideoToolbox has (HEVC, MPEG-4 Part 2, MJPEG, ProRes) and `None`
/// where it has none.
fn video_decoder(track: &iso::IsoVideoTrack) -> Option<VideoDecoder> {
    if track.codec == CODEC_AVC1 || track.codec == CODEC_AVC3 {
        return h264::H264Stream::open(&track.extradata)
            .map(|stream| VideoDecoder::H264(Box::new(stream)));
    }
    platform_video_decoder(track)
}

/// A VideoToolbox decoder for an MP4 track, when the platform has one.
#[cfg(target_os = "macos")]
fn platform_video_decoder(track: &iso::IsoVideoTrack) -> Option<VideoDecoder> {
    let codec = safe_media::video::Codec::from_fourcc(track.codec)?;
    let width = u32::from(track.width);
    let height = u32::from(track.height);
    let decoder = safe_media::video::Decoder::new(codec, width, height, &track.extradata).ok()?;
    tracing::debug!(codec = %codec, "decoding this MP4 video track with VideoToolbox");
    Some(VideoDecoder::Platform(Box::new(PlatformDecoder {
        decoder,
        codec,
        width,
        height,
        extradata: track.extradata.clone(),
    })))
}

/// Without VideoToolbox there is no decoder for these codecs, and the trace line
/// says which one was asked for.
#[cfg(not(target_os = "macos"))]
fn platform_video_decoder(track: &iso::IsoVideoTrack) -> Option<VideoDecoder> {
    tracing::debug!(
        codec = %String::from_utf8_lossy(&track.codec),
        "Media Foundation has no decoder for this MP4 video codec"
    );
    None
}

/// Build one audio stream: its decoded type, reported as both native and
/// current.
fn build_audio_stream(ctx: &mut HandlerContext<'_>, stream: AudioMedia) -> Option<StreamRecord> {
    let format = stream.format();
    let native = create_media_type(ctx).ok().filter(|va| *va != 0)?;
    publish_media_type(ctx, native, format);
    let Some(current) = create_media_type(ctx).ok().filter(|va| *va != 0) else {
        release_media_type(ctx, native);
        return None;
    };
    // The audio reader converts nothing on the way out, so both types describe
    // the same PCM format; they are still separate objects, because each is
    // handed out with its own reference and `Release` must not free the other.
    publish_media_type(ctx, current, format);
    Some(StreamRecord {
        media: StreamMedia::Audio(stream),
        native,
        current,
        selected: true,
    })
}

/// Build one video stream: the coded type as native, NV12 as current.
fn build_video_stream(ctx: &mut HandlerContext<'_>, stream: VideoStream) -> Option<StreamRecord> {
    let width = u32::from(stream.track.width);
    let height = u32::from(stream.track.height);
    let frame_rate = stream.track.frame_rate();
    let native = create_media_type(ctx).ok().filter(|va| *va != 0)?;
    publish_video_media_type(
        ctx,
        native,
        VideoType {
            // What the container carries, by its own fourcc: `H264` for an
            // `avc1` track, `HEVC` for `hvc1`, the sample-entry fourcc for a
            // codec Media Foundation has no name of its own for.
            subtype: coded_subtype(stream.track.codec),
            width,
            height,
            frame_rate,
        },
    );
    let Some(current) = create_media_type(ctx).ok().filter(|va| *va != 0) else {
        release_media_type(ctx, native);
        return None;
    };
    publish_video_media_type(
        ctx,
        current,
        VideoType {
            // What `ReadSample` produces: NV12 out of the portable decoder,
            // packed BGRA out of VideoToolbox.
            subtype: stream.layout.media_type(),
            width,
            height,
            frame_rate,
        },
    );
    Some(StreamRecord {
        media: StreamMedia::Video(Box::new(stream)),
        native,
        current,
        selected: true,
    })
}

/// Free the media types of streams that were built but never handed to a
/// reader.
fn release_streams(ctx: &mut HandlerContext<'_>, streams: Vec<StreamRecord>) {
    let mut freed = Vec::new();
    for stream in streams {
        ctx.state.mf().drop_owned(stream.native, &mut freed);
        ctx.state.mf().drop_owned(stream.current, &mut freed);
    }
    free_blocks(ctx, freed);
}

/// Free one media type nothing else references.
fn release_media_type(ctx: &mut HandlerContext<'_>, media_type: u64) {
    let mut freed = Vec::new();
    ctx.state.mf().drop_owned(media_type, &mut freed);
    free_blocks(ctx, freed);
}

/// Publish an `IMFMediaType`'s attributes for a PCM format.
fn publish_media_type(ctx: &mut HandlerContext<'_>, media_type: u64, format: PcmFormat) {
    let store = ctx.state.mf().store_mut(media_type);
    store.set(MF_MT_MAJOR_TYPE, MfValue::Guid(MF_MEDIA_TYPE_AUDIO));
    store.set(MF_MT_SUBTYPE, MfValue::Guid(format.subtype()));
    store.set(
        MF_MT_AUDIO_NUM_CHANNELS,
        MfValue::U32(u32::from(format.channels)),
    );
    store.set(
        MF_MT_AUDIO_SAMPLES_PER_SECOND,
        MfValue::U32(format.sample_rate),
    );
    store.set(
        MF_MT_AUDIO_BITS_PER_SAMPLE,
        MfValue::U32(u32::from(format.bits_per_sample)),
    );
    store.set(
        MF_MT_AUDIO_BLOCK_ALIGNMENT,
        MfValue::U32(u32::from(format.block_align)),
    );
    store.set(
        MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
        MfValue::U32(format.avg_bytes_per_second),
    );
    store.set(MF_MT_ALL_SAMPLES_INDEPENDENT, MfValue::U32(1));
    store.set(MF_MT_FIXED_SIZE_SAMPLES, MfValue::U32(1));
    store.set(
        MF_MT_SAMPLE_SIZE,
        MfValue::U32(u32::from(format.block_align)),
    );
}

/// What an `IMFMediaType` for a video stream carries.
#[derive(Debug, Clone, Copy)]
struct VideoType {
    subtype: [u8; 16],
    width: u32,
    height: u32,
    /// Numerator and denominator of the frame rate, when the sample table
    /// implies one.
    frame_rate: Option<(u32, u32)>,
}

/// Publish an `IMFMediaType`'s attributes for a video format.
fn publish_video_media_type(ctx: &mut HandlerContext<'_>, media_type: u64, spec: VideoType) {
    let store = ctx.state.mf().store_mut(media_type);
    store.set(MF_MT_MAJOR_TYPE, MfValue::Guid(MF_MEDIA_TYPE_VIDEO));
    store.set(MF_MT_SUBTYPE, MfValue::Guid(spec.subtype));
    store.set(
        MF_MT_FRAME_SIZE,
        MfValue::U64(u64::from(spec.width) << 32 | u64::from(spec.height)),
    );
    store.set(MF_MT_INTERLACE_MODE, MfValue::U32(INTERLACE_PROGRESSIVE));
    if let Some((numerator, denominator)) = spec.frame_rate {
        store.set(
            MF_MT_FRAME_RATE,
            MfValue::U64(u64::from(numerator) << 32 | u64::from(denominator)),
        );
    }
    // The stride is a fact about the frames the reader hands out, not a
    // preference: NV12's rows are `width` bytes (one luma sample each) and a
    // packed BGRA row is four per pixel.
    let stride = if spec.subtype == MF_VIDEO_FORMAT_NV12 {
        VideoLayout::Nv12.stride(spec.width)
    } else if spec.subtype == MF_VIDEO_FORMAT_RGB32 {
        VideoLayout::Rgb32.stride(spec.width)
    } else {
        0
    };
    if stride != 0 {
        store.set(MF_MT_DEFAULT_STRIDE, MfValue::U32(stride));
    }
}

/// Whether two media types name the same format.
///
/// Major type and subtype always; the frame size for video and the sample
/// geometry for audio, because a request that changes either is asking for a
/// conversion rather than for the type it already has.
fn same_format(ours: &AttributeStore, theirs: &AttributeStore) -> bool {
    let Some(major) = ours.get(&MF_MT_MAJOR_TYPE) else {
        return false;
    };
    if Some(major) != theirs.get(&MF_MT_MAJOR_TYPE)
        || ours.get(&MF_MT_SUBTYPE) != theirs.get(&MF_MT_SUBTYPE)
    {
        return false;
    }
    match major {
        MfValue::Guid(guid) if *guid == MF_MEDIA_TYPE_VIDEO => {
            ours.get(&MF_MT_FRAME_SIZE) == theirs.get(&MF_MT_FRAME_SIZE)
        }
        MfValue::Guid(guid) if *guid == MF_MEDIA_TYPE_AUDIO => [
            MF_MT_AUDIO_NUM_CHANNELS,
            MF_MT_AUDIO_SAMPLES_PER_SECOND,
            MF_MT_AUDIO_BITS_PER_SAMPLE,
            MF_MT_AUDIO_BLOCK_ALIGNMENT,
        ]
        .iter()
        .all(|key| ours.get(key) == theirs.get(key)),
        _ => false,
    }
}

/// `HRESULT MFCreateSinkWriterFromURL(LPCWSTR pwszOutputURL, IMFByteStream
/// *pByteStream, IMFAttributes *pAttributes, IMFSinkWriter **ppSinkWriter)`
fn handle_mf_create_sink_writer_from_url(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let url_va = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_r9()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, 0)?;
    let Some(path) = bottle_path(ctx, url_va)? else {
        // Outside every mapped volume: there is nowhere to put the file.
        return ctx.finish(HRESULT_PATH_NOT_FOUND);
    };
    create_writer(ctx, out, Some(path), 0)
}

/// `HRESULT MFCreateSinkWriterFromByteStream(IMFByteStream *pByteStream,
/// IMFAttributes *pAttributes, IMFSinkWriter **ppSinkWriter)`
fn handle_mf_create_sink_writer_from_byte_stream(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let stream = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_r8()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, 0)?;
    let Some(record) = ctx.state.mf().byte_streams.get(&stream).cloned() else {
        return ctx.finish(E_INVALIDARG);
    };
    if !record.writable {
        return ctx.finish(MF_E_INVALIDREQUEST);
    }
    create_writer(ctx, out, None, stream)
}

/// Mint a sink writer over a host file, a guest byte stream, or neither.
fn create_writer(
    ctx: &mut HandlerContext<'_>,
    out: u64,
    host_path: Option<PathBuf>,
    sink_stream: u64,
) -> Result<WinApiHandlerResult> {
    let writer = create_object(ctx, HostComIface::MfSinkWriter, SINK_WRITER_SLOTS)?;
    if writer == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    ctx.state.mf().writers.insert(
        writer,
        WriterRecord {
            format: None,
            writing: false,
            pcm: Vec::new(),
            sink_stream,
            host_path,
        },
    );
    write_u64(&mut *ctx.engine, out, writer)?;
    ctx.finish(S_OK)
}

/// Mint an `IMFByteStream` over `bytes`.
fn create_byte_stream(
    ctx: &mut HandlerContext<'_>,
    bytes: Vec<u8>,
    host_path: Option<PathBuf>,
    writable: bool,
) -> Result<u64> {
    let object = create_object(ctx, HostComIface::MfByteStream, BYTESTREAM_SLOTS)?;
    if object == 0 {
        return Ok(0);
    }
    ctx.state.mf().byte_streams.insert(
        object,
        ByteStreamRecord {
            data: bytes,
            position: 0,
            host_path,
            writable,
        },
    );
    Ok(object)
}

/// `HRESULT MFEnumDeviceSources(IMFAttributes *pAttributes,
/// IMFActivate ***pppDevices, UINT32 *pcDevices)`
///
/// Zero devices, and that is the true answer: WIE exposes no camera or
/// microphone to a guest, so a caller enumerating them gets an empty list rather
/// than an error it would have to interpret.
fn handle_mf_enum_device_sources(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let devices_out = ctx.engine.read_rdx()?;
    let count_out = ctx.engine.read_r8()?;
    if devices_out == 0 || count_out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, devices_out, 0)?;
    write_u32(&mut *ctx.engine, count_out, 0)?;
    ctx.finish(S_OK)
}

// ── exports WIE has no implementation for ───────────────────────────────────

/// `MFCreateVideoRenderer(REFIID riid, void **ppVideoRenderer)` — the EVR is a
/// D3D9 renderer WIE has no instance of.
fn handle_mf_create_video_renderer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_implemented_out(ctx, 1)
}

/// `MFCreateVideoRendererActivate(HWND hwnd, IMFActivate **ppActivate)`
fn handle_mf_create_video_renderer_activate(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    not_implemented_out(ctx, 1)
}

/// `MFPCreateMediaPlayer(LPCWSTR pwszURL, BOOL fStartPlayback, DWORD
/// creationOptions, IMediaPlayerCallback *pCallback, HWND hWnd,
/// IMFPMediaPlayer **ppMediaPlayer)`
fn handle_mf_pc_create_media_player(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_implemented_out(ctx, 5)
}

/// `DXVA2CreateDirect3DDeviceManager9(UINT *pResetToken,
/// IDirect3DDeviceManager9 **ppDeviceManager)`
fn handle_dxva2_create_device_manager9(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let token_out = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_rdx()?;
    if token_out == 0 || out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, 0)?;
    ctx.finish(E_NOTIMPL)
}

/// `DXVA2CreateVideoService(IDirect3DDevice9 *pDD, REFIID riid,
/// void **ppService)` — with no D3D9 device pointer there is no service to
/// resolve at all, which is a different answer from "not implemented".
fn handle_dxva2_create_video_service(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_r8()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, 0)?;
    if device == 0 {
        return ctx.finish(E_POINTER);
    }
    ctx.finish(E_NOTIMPL)
}

/// `HRESULT DllCanUnloadNow(void)` — `S_FALSE` while any object of this group is
/// still referenced, which is the answer the loader acts on.
fn handle_dll_can_unload_now(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let live = ctx.state.mf().has_live_objects();
    ctx.finish(u64::from(live))
}

/// `HRESULT DllGetClassObject(REFCLSID rclsid, REFIID riid, LPVOID *ppv)`
///
/// Media Foundation objects are created through the `MFCreate*` functions, not
/// through class factories, so no CLSID here has one. `CLASS_E_CLASSNOTAVAILABLE`
/// is what a caller's `CoCreateInstance` path expects from a DLL that does not
/// host the class.
fn handle_dll_get_class_object(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ppv = ctx.engine.read_r8()?;
    if ppv == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, ppv, 0)?;
    ctx.finish(CLASS_E_CLASSNOTAVAILABLE)
}

/// Store `object` through `out`, or report the exhausted heap.
fn object_out(ctx: &mut HandlerContext<'_>, out: u64, object: u64) -> Result<WinApiHandlerResult> {
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// Clear the out-pointer at argument `pp_out_index` and answer `E_NOTIMPL`.
fn not_implemented_out(
    ctx: &mut HandlerContext<'_>,
    pp_out_index: usize,
) -> Result<WinApiHandlerResult> {
    let pp_out = arg(&mut *ctx.engine, pp_out_index)?;
    if pp_out != 0 {
        write_u64(&mut *ctx.engine, pp_out, 0)?;
    }
    ctx.finish(E_NOTIMPL)
}

/// A call WIE cannot serve whose out pointer is argument `OUT`.
fn handle_mf_not_implemented<const OUT: usize>(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    not_implemented_out(ctx, OUT)
}

/// A call WIE cannot serve that has nothing to hand out.
fn handle_mf_unsupported(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(E_NOTIMPL)
}

/// `MFTIME MFGetSystemTime()`: 100 ns ticks since the machine started.
fn handle_mf_get_system_time(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    // The performance counter counts at 10 MHz, which is that unit.
    ctx.finish(crate::kernel32::clock::performance_counter())
}

/// `MFTEnumEx(category, flags, input, output, ***activate, *count)`: no
/// transforms, as on a machine without hardware codecs.
fn handle_mft_enum_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (activate, count) = (arg(&mut *ctx.engine, 4)?, arg(&mut *ctx.engine, 5)?);
    write_u64(&mut *ctx.engine, activate, 0)?;
    write_u32(&mut *ctx.engine, count, 0)?;
    ctx.finish(S_OK)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wie_cpu::{CpuEngine, IcedCpu};

    /// One parsed RIFF/WAVE container: its format and where the PCM payload
    /// lives.
    ///
    /// Test-only: the reader demuxes through `source`, and this is what checks
    /// that [`build_wav`] — which the sink writer stamps — produces a container
    /// a RIFF parser reads back.
    #[derive(Debug, Clone, Copy)]
    struct WavData {
        format: PcmFormat,
        offset: usize,
        len: usize,
    }

    /// Parse a RIFF/WAVE container into its PCM format and payload window.
    ///
    /// `None` when the buffer is not a RIFF/WAVE container, when either required
    /// chunk is missing, or when the format is not one WIE can frame (integer or
    /// IEEE-float PCM). Every chunk walk is bounds-checked, so a truncated or
    /// hostile file fails here instead of reaching a handler.
    fn parse_wav(bytes: &[u8]) -> Option<WavData> {
        if bytes.get(..4)? != b"RIFF" || bytes.get(8..12)? != b"WAVE" {
            return None;
        }
        let mut format = None;
        let mut payload = None;
        let mut cursor = 12usize;
        while cursor.checked_add(8)? <= bytes.len() {
            let id = bytes.get(cursor..cursor.checked_add(4)?)?;
            let size = usize::try_from(read_le_u32(bytes, cursor.checked_add(4)?)?).ok()?;
            let body = cursor.checked_add(8)?;
            match id {
                b"fmt " => format = parse_wave_format(bytes.get(body..body.checked_add(size)?)?),
                b"data" => {
                    // A streamed WAV may carry 0 (or an overstated) `data` size;
                    // the bytes actually present are the payload.
                    let available = bytes.len().checked_sub(body)?;
                    payload = Some((body, size.min(available)));
                }
                _ => {}
            }
            // Chunks are word-aligned: an odd payload carries one pad byte.
            cursor = body.checked_add(size)?.checked_add(size % 2)?;
        }
        let (offset, len) = payload?;
        Some(WavData {
            format: format?,
            offset,
            len,
        })
    }

    use crate::WinApiState;
    use crate::test_support::{test_engine, test_environment, test_state};
    use crate::vfs::VolumeConfig;

    /// The stack top `test_support::test_engine` seeds; every handler call resets
    /// `rsp` here so the argument spill window is at a known address each time.
    const STACK_TOP: u64 = 0x100_FF00;
    /// Scratch guest page for arguments and buffers, outside the test heap
    /// window `0x2000..0x10000` so nothing collides with a host allocation.
    const SCRATCH: u64 = 0x2_0000;
    /// `IMediaObject`'s vtable length. No export mints a DMO — a guest would
    /// reach one through `DllGetClassObject`, which answers
    /// `CLASS_E_CLASSNOTAVAILABLE` — so only these tests need the size.
    const MEDIA_OBJECT_SLOTS: usize = 24;

    fn set_args(engine: &mut IcedCpu, rcx: u64, rdx: u64, r8: u64, r9: u64) {
        engine.write_rcx(rcx).expect("write RCX");
        engine.write_rdx(rdx).expect("write RDX");
        engine.write_r8(r8).expect("write R8");
        engine.write_r9(r9).expect("write R9");
        engine.write_rsp(STACK_TOP).expect("write RSP");
        engine
            .mem_write(STACK_TOP, &0_u64.to_le_bytes())
            .expect("write return address");
    }

    /// Write argument `index` (4 and up) into the caller's spill window.
    fn set_stack_arg(engine: &mut IcedCpu, index: usize, value: u64) {
        let slots = u64::try_from(index - 4).expect("stack argument index");
        engine
            .mem_write(STACK_TOP + 0x28 + 8 * slots, &value.to_le_bytes())
            .expect("write stack argument");
    }

    fn run(engine: &mut IcedCpu, state: &mut WinApiState, name: &str) -> u64 {
        let mut ctx = HandlerContext::new(engine, test_environment(), state);
        dispatch_mf(&mut ctx, name)
            .expect("dispatch should not fail")
            .expect("the name should be handled")
            .return_value
    }

    fn put_utf16(engine: &mut IcedCpu, address: u64, text: &str) {
        write_utf16_c_string(engine, address, 256, text).expect("write UTF-16");
    }

    fn put_bytes(engine: &mut IcedCpu, address: u64, bytes: &[u8]) {
        engine.mem_write(address, bytes).expect("write guest bytes");
    }

    fn get_bytes(engine: &mut IcedCpu, address: u64, out: &mut [u8]) {
        engine.mem_read(address, out).expect("read guest bytes");
    }

    fn get_u32(engine: &mut IcedCpu, address: u64) -> u32 {
        let mut raw = [0u8; 4];
        get_bytes(engine, address, &mut raw);
        u32::from_le_bytes(raw)
    }

    fn get_u64(engine: &mut IcedCpu, address: u64) -> u64 {
        let mut raw = [0u8; 8];
        get_bytes(engine, address, &mut raw);
        u64::from_le_bytes(raw)
    }

    /// Mint an `IMFMediaBuffer` of `bytes.len()` holding `bytes`, through the
    /// handlers, and return its object VA.
    fn make_buffer(engine: &mut IcedCpu, state: &mut WinApiState, slot: u64, bytes: &[u8]) -> u64 {
        let length = u64::try_from(bytes.len()).expect("buffer length");
        set_args(engine, length, slot, 0, 0);
        assert_eq!(run(engine, state, "MFCreateMemoryBuffer"), S_OK);
        let buffer = get_u64(engine, slot);
        assert_ne!(buffer, 0);
        set_args(engine, buffer, slot + 0x10, slot + 0x20, slot + 0x30);
        assert_eq!(run(engine, state, "IMFMediaBuffer::Slot3"), S_OK);
        let payload = get_u64(engine, slot + 0x10);
        put_bytes(engine, payload, bytes);
        set_args(engine, buffer, 0, 0, 0);
        assert_eq!(run(engine, state, "IMFMediaBuffer::Slot4"), S_OK);
        set_args(engine, buffer, length, 0, 0);
        assert_eq!(run(engine, state, "IMFMediaBuffer::Slot6"), S_OK);
        buffer
    }

    /// A 16-bit stereo 44.1 kHz WAV holding `frames` frames of `0xA5`.
    fn test_wav(frames: u32) -> (PcmFormat, Vec<u8>) {
        let format = PcmFormat {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 16,
            block_align: 4,
            avg_bytes_per_second: 44_100 * 4,
            float: false,
        };
        let pcm = vec![0xA5u8; usize::try_from(frames).expect("frame count") * 4];
        let wav = build_wav(format, &pcm);
        (format, wav)
    }

    /// A `WinApiState` whose `C:` volume is the temp directory `root`.
    fn state_with_bottle(root: &Path) -> WinApiState {
        std::fs::create_dir_all(root.join("drive_c")).expect("create bottle drive_c");
        let mut state = test_state();
        state.set_volumes(VolumeConfig::from_parts(Some(root.to_path_buf()), None));
        state
    }

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("wie-mf-{tag}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root).expect("create temp root");
        root
    }

    /// Mint an `IMFMediaType` describing `format`, through the handlers.
    fn make_pcm_media_type(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        slot: u64,
        format: PcmFormat,
    ) -> u64 {
        set_args(engine, slot, 0, 0, 0);
        assert_eq!(run(engine, state, "MFCreateMediaType"), S_OK);
        let media_type = get_u64(engine, slot);
        assert_ne!(media_type, 0);

        let mut key = slot + 0x1000;
        for (attribute, guid) in [
            (MF_MT_MAJOR_TYPE, MF_MEDIA_TYPE_AUDIO),
            (MF_MT_SUBTYPE, format.subtype()),
        ] {
            put_bytes(engine, key, &attribute);
            put_bytes(engine, key + 0x100, &guid);
            set_args(engine, media_type, key, key + 0x100, 0);
            assert_eq!(run(engine, state, "IMFMediaType::Slot24"), S_OK);
            key += 0x200;
        }
        for (attribute, value) in [
            (MF_MT_AUDIO_NUM_CHANNELS, u32::from(format.channels)),
            (MF_MT_AUDIO_SAMPLES_PER_SECOND, format.sample_rate),
            (
                MF_MT_AUDIO_BITS_PER_SAMPLE,
                u32::from(format.bits_per_sample),
            ),
            (MF_MT_AUDIO_BLOCK_ALIGNMENT, u32::from(format.block_align)),
            (
                MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                format.avg_bytes_per_second,
            ),
        ] {
            put_bytes(engine, key, &attribute);
            set_args(engine, media_type, key, u64::from(value), 0);
            assert_eq!(run(engine, state, "IMFMediaType::Slot21"), S_OK);
            key += 0x200;
        }
        media_type
    }

    // ── attribute store ────────────────────────────────────────────────────

    #[test]
    fn a_repeated_set_replaces_in_place_and_keeps_the_order() {
        let mut store = AttributeStore::default();
        let first = [1u8; 16];
        let second = [2u8; 16];
        store.set(first, MfValue::U32(1));
        store.set(second, MfValue::U32(2));
        store.set(first, MfValue::U32(9));
        assert_eq!(store.len(), 2);
        assert_eq!(store.at(0).map(|(key, _)| *key), Some(first));
        assert_eq!(store.get(&first), Some(&MfValue::U32(9)));
    }

    #[test]
    fn deleting_a_key_leaves_the_rest_indexable() {
        let mut store = AttributeStore::default();
        store.set([1u8; 16], MfValue::U32(1));
        store.set([2u8; 16], MfValue::U32(2));
        assert!(store.remove(&[1u8; 16]).is_some());
        assert_eq!(store.len(), 1);
        assert_eq!(store.at(0).map(|(key, _)| *key), Some([2u8; 16]));
        assert!(store.remove(&[3u8; 16]).is_none());
    }

    // ── RIFF/WAVE ──────────────────────────────────────────────────────────

    #[test]
    fn a_built_wav_parses_back_to_its_format_and_payload() {
        let (format, wav) = test_wav(1000);
        let parsed = parse_wav(&wav).expect("built container should parse");
        assert_eq!(parsed.format, format);
        assert_eq!(parsed.len, 4000);
        assert_eq!(
            wav.get(parsed.offset..parsed.offset + parsed.len),
            Some(&[0xA5u8; 4000][..])
        );
    }

    #[test]
    fn a_truncated_or_foreign_container_is_refused() {
        let (_, wav) = test_wav(10);
        assert!(
            parse_wav(&wav[..20]).is_none(),
            "a cut chunk table is unusable"
        );
        assert!(parse_wav(b"RIFX\0\0\0\0WAVE").is_none(), "not RIFF");
        assert!(parse_wav(b"").is_none());
        // A `fmt ` claiming an encoding WIE cannot frame is refused too.
        let mut compressed = wav.clone();
        compressed[20..22].copy_from_slice(&0x0055u16.to_le_bytes());
        assert!(parse_wav(&compressed).is_none(), "not PCM");
    }

    // ── platform exports ───────────────────────────────────────────────────

    #[test]
    fn mf_startup_only_accepts_the_platform_version_it_implements() {
        let mut engine = test_engine();
        let mut state = test_state();
        set_args(&mut engine, u64::from(MF_VERSION), 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "mfstartup"), S_OK);
        assert_eq!(state.mf().startup_count, 1);

        set_args(&mut engine, 0x0001_0000, 0, 0, 0);
        assert_eq!(
            run(&mut engine, &mut state, "MFStartup"),
            MF_E_BAD_STARTUP_VERSION
        );

        set_args(&mut engine, 0, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "mfshutdown"), S_OK);
        assert_eq!(state.mf().startup_count, 0);
    }

    #[test]
    fn mf_create_attributes_hands_back_a_live_object() {
        let mut engine = test_engine();
        let mut state = test_state();
        set_args(&mut engine, SCRATCH, 4, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "MFCreateAttributes"), S_OK);
        let attributes = get_u64(&mut engine, SCRATCH);
        assert_ne!(attributes, 0);
        assert!(state.mf().stores.contains_key(&attributes));

        // `Release` drops it; releasing again reports zero references.
        set_args(&mut engine, attributes, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFAttributes::Slot2"), 0);
        assert!(!state.mf().stores.contains_key(&attributes));
        assert_eq!(run(&mut engine, &mut state, "IMFAttributes::Slot2"), 0);
    }

    #[test]
    fn a_null_out_pointer_is_reported_not_dereferenced() {
        let mut engine = test_engine();
        let mut state = test_state();
        set_args(&mut engine, 0, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "MFCreateSample"), E_POINTER);
    }

    #[test]
    fn dll_can_unload_now_tracks_live_objects() {
        let mut engine = test_engine();
        let mut state = test_state();
        set_args(&mut engine, 0, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "DllCanUnloadNow"), S_OK);

        set_args(&mut engine, SCRATCH, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "MFCreateSample"), S_OK);
        let sample = get_u64(&mut engine, SCRATCH);
        set_args(&mut engine, 0, 0, 0, 0);
        assert_eq!(
            run(&mut engine, &mut state, "DllCanUnloadNow"),
            S_FALSE,
            "a live object keeps the DLL loaded"
        );

        set_args(&mut engine, sample, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSample::Slot2"), 0);
        set_args(&mut engine, 0, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "DllCanUnloadNow"), S_OK);
    }

    // ── attributes ─────────────────────────────────────────────────────────

    #[test]
    fn an_attribute_round_trips_a_uint32_and_a_string() {
        let mut engine = test_engine();
        let mut state = test_state();
        set_args(&mut engine, SCRATCH, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "MFCreateAttributes"), S_OK);
        let attributes = get_u64(&mut engine, SCRATCH);

        // SetUINT32(MF_MT_AUDIO_NUM_CHANNELS, 2), then read it back.
        put_bytes(&mut engine, SCRATCH + 0x40, &MF_MT_AUDIO_NUM_CHANNELS);
        set_args(&mut engine, attributes, SCRATCH + 0x40, 2, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFAttributes::Slot21"), S_OK);
        set_args(&mut engine, attributes, SCRATCH + 0x40, SCRATCH + 0x80, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFAttributes::Slot7"), S_OK);
        assert_eq!(get_u32(&mut engine, SCRATCH + 0x80), 2);

        // SetString under its own key, then GetString + GetStringLength.
        put_bytes(&mut engine, SCRATCH + 0x60, &MF_MT_SUBTYPE);
        put_utf16(&mut engine, SCRATCH + 0x4000, "WIE audio");
        set_args(&mut engine, attributes, SCRATCH + 0x60, SCRATCH + 0x4000, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFAttributes::Slot25"), S_OK);

        set_args(
            &mut engine,
            attributes,
            SCRATCH + 0x60,
            SCRATCH + 0x4500,
            32,
        );
        set_stack_arg(&mut engine, 4, SCRATCH + 0x4800);
        assert_eq!(run(&mut engine, &mut state, "IMFAttributes::Slot12"), S_OK);
        let mut text = [0u8; 20];
        get_bytes(&mut engine, SCRATCH + 0x4500, &mut text);
        assert_eq!(&text[..18], &utf16_c_bytes("WIE audio")[..18]);
        assert_eq!(get_u32(&mut engine, SCRATCH + 0x4800), 9);

        // GetCount sees both keys, and GetItemByIndex walks them in insertion
        // order — the first key set is the first key enumerated.
        set_args(&mut engine, attributes, SCRATCH + 0x80, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFAttributes::Slot30"), S_OK);
        assert_eq!(get_u32(&mut engine, SCRATCH + 0x80), 2);

        set_args(
            &mut engine,
            attributes,
            1,
            SCRATCH + 0x5000,
            SCRATCH + 0x5100,
        );
        assert_eq!(run(&mut engine, &mut state, "IMFAttributes::Slot31"), S_OK);
        let mut key = [0u8; 16];
        get_bytes(&mut engine, SCRATCH + 0x5000, &mut key);
        assert_eq!(key, MF_MT_SUBTYPE);
        // The second entry is the string, so its variant tag is `VT_LPWSTR`.
        assert_eq!(get_u32(&mut engine, SCRATCH + 0x5100), u32::from(VT_LPWSTR));
    }

    #[test]
    fn an_unset_attribute_reports_not_found() {
        let mut engine = test_engine();
        let mut state = test_state();
        set_args(&mut engine, SCRATCH, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "MFCreateAttributes"), S_OK);
        let attributes = get_u64(&mut engine, SCRATCH);
        put_bytes(&mut engine, SCRATCH + 0x40, &MF_MT_SUBTYPE);
        set_args(&mut engine, attributes, SCRATCH + 0x40, SCRATCH + 0x80, 0);
        assert_eq!(
            run(&mut engine, &mut state, "IMFAttributes::Slot7"),
            MF_E_ATTRIBUTENOTFOUND
        );
    }

    #[test]
    fn a_media_type_reports_the_major_type_it_stores() {
        let mut engine = test_engine();
        let mut state = test_state();
        set_args(&mut engine, SCRATCH, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "MFCreateMediaType"), S_OK);
        let media_type = get_u64(&mut engine, SCRATCH);

        // No major type yet.
        set_args(&mut engine, media_type, SCRATCH + 0x80, 0, 0);
        assert_eq!(
            run(&mut engine, &mut state, "IMFMediaType::Slot33"),
            MF_E_ATTRIBUTENOTFOUND
        );

        put_bytes(&mut engine, SCRATCH + 0x40, &MF_MT_MAJOR_TYPE);
        put_bytes(&mut engine, SCRATCH + 0x60, &MF_MEDIA_TYPE_AUDIO);
        set_args(&mut engine, media_type, SCRATCH + 0x40, SCRATCH + 0x60, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFMediaType::Slot24"), S_OK);

        set_args(&mut engine, media_type, SCRATCH + 0x80, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFMediaType::Slot33"), S_OK);
        let mut major = [0u8; 16];
        get_bytes(&mut engine, SCRATCH + 0x80, &mut major);
        assert_eq!(major, MF_MEDIA_TYPE_AUDIO);
    }

    // ── buffers and samples ────────────────────────────────────────────────

    #[test]
    fn a_locked_buffer_hands_out_its_payload_for_the_guest_to_write() {
        let mut engine = test_engine();
        let mut state = test_state();
        set_args(&mut engine, 16, SCRATCH, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "MFCreateMemoryBuffer"), S_OK);
        let buffer = get_u64(&mut engine, SCRATCH);

        set_args(
            &mut engine,
            buffer,
            SCRATCH + 0x40,
            SCRATCH + 0x50,
            SCRATCH + 0x60,
        );
        assert_eq!(run(&mut engine, &mut state, "IMFMediaBuffer::Slot3"), S_OK);
        let payload = get_u64(&mut engine, SCRATCH + 0x40);
        assert_ne!(payload, 0);
        assert_eq!(get_u32(&mut engine, SCRATCH + 0x50), 16);
        assert_eq!(get_u32(&mut engine, SCRATCH + 0x60), 0);

        // A second `Lock` before `Unlock` is the request MF rejects.
        set_args(
            &mut engine,
            buffer,
            SCRATCH + 0x40,
            SCRATCH + 0x50,
            SCRATCH + 0x60,
        );
        assert_eq!(
            run(&mut engine, &mut state, "IMFMediaBuffer::Slot3"),
            MF_E_INVALIDREQUEST
        );

        // The guest writes through the pointer it was handed.
        put_bytes(&mut engine, payload, b"WIE!");
        set_args(&mut engine, buffer, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFMediaBuffer::Slot4"), S_OK);
        set_args(&mut engine, buffer, 4, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFMediaBuffer::Slot6"), S_OK);

        let mut read_back = [0u8; 4];
        get_bytes(&mut engine, payload, &mut read_back);
        assert_eq!(&read_back, b"WIE!");

        // Longer than the buffer allows is refused rather than truncated.
        set_args(&mut engine, buffer, 17, 0, 0);
        assert_eq!(
            run(&mut engine, &mut state, "IMFMediaBuffer::Slot6"),
            E_INVALIDARG
        );
        set_args(&mut engine, buffer, SCRATCH + 0x80, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFMediaBuffer::Slot5"), S_OK);
        assert_eq!(get_u32(&mut engine, SCRATCH + 0x80), 4);
    }

    #[test]
    fn a_sample_sums_its_buffers_and_contiguizes_them() {
        let mut engine = test_engine();
        let mut state = test_state();
        set_args(&mut engine, SCRATCH, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "MFCreateSample"), S_OK);
        let sample = get_u64(&mut engine, SCRATCH);

        let first = make_buffer(&mut engine, &mut state, SCRATCH + 0x1000, &[1, 2, 3]);
        let second = make_buffer(&mut engine, &mut state, SCRATCH + 0x2000, &[4, 5]);
        for buffer in [first, second] {
            set_args(&mut engine, sample, buffer, 0, 0);
            assert_eq!(run(&mut engine, &mut state, "IMFSample::Slot42"), S_OK);
            // `AddBuffer` took its own reference; the harness gives up the one
            // `MFCreateMemoryBuffer` handed it, as a real caller would.
            set_args(&mut engine, buffer, 0, 0, 0);
            assert_eq!(run(&mut engine, &mut state, "IMFMediaBuffer::Slot2"), 1);
        }

        set_args(&mut engine, sample, SCRATCH + 0x300, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSample::Slot45"), S_OK);
        assert_eq!(get_u32(&mut engine, SCRATCH + 0x300), 5);

        set_args(&mut engine, sample, SCRATCH + 0x320, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSample::Slot41"), S_OK);
        let contiguous = get_u64(&mut engine, SCRATCH + 0x320);
        assert_ne!(contiguous, 0);
        set_args(
            &mut engine,
            contiguous,
            SCRATCH + 0x330,
            SCRATCH + 0x340,
            SCRATCH + 0x350,
        );
        assert_eq!(run(&mut engine, &mut state, "IMFMediaBuffer::Slot3"), S_OK);
        let mut bytes = [0u8; 5];
        let payload = get_u64(&mut engine, SCRATCH + 0x330);
        get_bytes(&mut engine, payload, &mut bytes);
        assert_eq!(&bytes, &[1, 2, 3, 4, 5]);
        set_args(&mut engine, contiguous, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFMediaBuffer::Slot2"), 0);

        // Timing starts unset, and reports which field is missing.
        set_args(&mut engine, sample, SCRATCH + 0x360, 0, 0);
        assert_eq!(
            run(&mut engine, &mut state, "IMFSample::Slot35"),
            MF_E_NO_SAMPLE_TIMESTAMP
        );
        set_args(&mut engine, sample, SCRATCH + 0x360, 0, 0);
        assert_eq!(
            run(&mut engine, &mut state, "IMFSample::Slot37"),
            MF_E_NO_SAMPLE_DURATION
        );
        set_args(&mut engine, sample, 1_000_000, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSample::Slot36"), S_OK);
        set_args(&mut engine, sample, SCRATCH + 0x360, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSample::Slot35"), S_OK);
        assert_eq!(get_u64(&mut engine, SCRATCH + 0x360), 1_000_000);

        // Release drops the sample and, with it, the buffers it owned.
        set_args(&mut engine, sample, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSample::Slot2"), 0);
        assert!(state.mf().samples.is_empty());
        assert!(
            state.mf().buffers.is_empty(),
            "the sample's buffers go with it"
        );
    }

    // ── source reader ──────────────────────────────────────────────────────

    #[test]
    fn a_wav_source_reader_hands_out_real_pcm_chunks() {
        let root = temp_root("reader");
        let mut state = state_with_bottle(&root);
        let (format, wav) = test_wav(1000);
        std::fs::write(root.join("drive_c").join("clip.wav"), &wav).expect("write clip.wav");

        let mut engine = test_engine();
        put_utf16(&mut engine, SCRATCH + 0x1000, r"C:\clip.wav");
        set_args(&mut engine, SCRATCH + 0x1000, 0, SCRATCH + 0x2000, 0);
        assert_eq!(
            run(&mut engine, &mut state, "MFCreateSourceReaderFromURL"),
            S_OK
        );
        let reader = get_u64(&mut engine, SCRATCH + 0x2000);
        assert_ne!(reader, 0);

        // The reader reports the file's own format.
        set_args(&mut engine, reader, 0, SCRATCH + 0x2100, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSourceReader::Slot6"), S_OK);
        let media_type = get_u64(&mut engine, SCRATCH + 0x2100);
        assert_eq!(state.mf().format_of(media_type), Some(format));

        // One chunk covers the whole 1000-frame payload, and it is the last.
        set_args(
            &mut engine,
            reader,
            u64::from(STREAM_FIRST_AUDIO),
            0,
            SCRATCH + 0x2200,
        );
        set_stack_arg(&mut engine, 4, SCRATCH + 0x2208);
        set_stack_arg(&mut engine, 5, SCRATCH + 0x2210);
        set_stack_arg(&mut engine, 6, SCRATCH + 0x2218);
        assert_eq!(run(&mut engine, &mut state, "IMFSourceReader::Slot9"), S_OK);
        assert_eq!(get_u32(&mut engine, SCRATCH + 0x2208), READER_F_ENDOFSTREAM);
        assert_eq!(get_u64(&mut engine, SCRATCH + 0x2210), 0, "first timestamp");
        let sample = get_u64(&mut engine, SCRATCH + 0x2218);
        assert_ne!(sample, 0);

        set_args(&mut engine, sample, SCRATCH + 0x2300, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSample::Slot45"), S_OK);
        assert_eq!(get_u32(&mut engine, SCRATCH + 0x2300), 4000);
        set_args(&mut engine, sample, SCRATCH + 0x2308, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSample::Slot37"), S_OK);
        // 1000 frames at 44.1 kHz, in 100 ns units.
        assert_eq!(get_u64(&mut engine, SCRATCH + 0x2308), 226_757);

        // The next read is the end of the stream: no sample, the flag set.
        set_args(&mut engine, reader, 0, 0, SCRATCH + 0x2400);
        set_stack_arg(&mut engine, 4, SCRATCH + 0x2408);
        set_stack_arg(&mut engine, 5, SCRATCH + 0x2410);
        set_stack_arg(&mut engine, 6, SCRATCH + 0x2418);
        assert_eq!(run(&mut engine, &mut state, "IMFSourceReader::Slot9"), S_OK);
        assert_eq!(get_u32(&mut engine, SCRATCH + 0x2408), READER_F_ENDOFSTREAM);
        assert_eq!(get_u64(&mut engine, SCRATCH + 0x2418), 0);

        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn a_media_file_wie_cannot_parse_reports_the_bytestream_error() {
        let root = temp_root("unsupported");
        let mut state = state_with_bottle(&root);
        std::fs::write(root.join("drive_c").join("clip.mp3"), b"ID3\x02not really")
            .expect("write clip.mp3");

        let mut engine = test_engine();
        put_utf16(&mut engine, SCRATCH + 0x1000, r"C:\clip.mp3");
        set_args(&mut engine, SCRATCH + 0x1000, 0, SCRATCH + 0x2000, 0);
        assert_eq!(
            run(&mut engine, &mut state, "MFCreateSourceReaderFromURL"),
            MF_E_UNSUPPORTED_BYTESTREAM_TYPE
        );
        assert_eq!(get_u64(&mut engine, SCRATCH + 0x2000), 0);

        // A path outside every mapped volume is unsupported too, not an open.
        put_utf16(&mut engine, SCRATCH + 0x1000, r"Z:\nowhere.wav");
        set_args(&mut engine, SCRATCH + 0x1000, 0, SCRATCH + 0x2000, 0);
        assert_eq!(
            run(&mut engine, &mut state, "MFCreateSourceReaderFromURL"),
            MF_E_UNSUPPORTED_BYTESTREAM_TYPE
        );

        drop(std::fs::remove_dir_all(&root));
    }

    // ── sink writer ────────────────────────────────────────────────────────

    #[test]
    fn a_sink_writer_writes_a_wav_that_parses_back() {
        let root = temp_root("writer");
        let mut state = state_with_bottle(&root);
        let mut engine = test_engine();
        let (format, _) = test_wav(0);

        put_utf16(&mut engine, SCRATCH + 0x1000, r"C:\out.wav");
        set_args(&mut engine, SCRATCH + 0x1000, 0, 0, SCRATCH + 0x2000);
        assert_eq!(
            run(&mut engine, &mut state, "MFCreateSinkWriterFromURL"),
            S_OK
        );
        let writer = get_u64(&mut engine, SCRATCH + 0x2000);
        assert_ne!(writer, 0);

        let media_type = make_pcm_media_type(&mut engine, &mut state, SCRATCH + 0x8000, format);
        set_args(&mut engine, writer, media_type, SCRATCH + 0x2500, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSinkWriter::Slot3"), S_OK);
        assert_eq!(get_u32(&mut engine, SCRATCH + 0x2500), 0);

        set_args(&mut engine, writer, 0, media_type, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSinkWriter::Slot4"), S_OK);
        set_args(&mut engine, writer, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSinkWriter::Slot5"), S_OK);

        // One 400-byte sample: 100 frames of 0xA5.
        set_args(&mut engine, SCRATCH, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "MFCreateSample"), S_OK);
        let sample = get_u64(&mut engine, SCRATCH);
        let buffer = make_buffer(&mut engine, &mut state, SCRATCH + 0x3000, &[0xA5u8; 400]);
        set_args(&mut engine, sample, buffer, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSample::Slot42"), S_OK);

        set_args(&mut engine, writer, 0, sample, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSinkWriter::Slot6"), S_OK);
        set_args(&mut engine, writer, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSinkWriter::Slot11"), S_OK);

        let written = std::fs::read(root.join("drive_c").join("out.wav")).expect("read out.wav");
        let parsed = parse_wav(&written).expect("the writer's output must be a WAV");
        assert_eq!(parsed.format, format);
        assert_eq!(parsed.len, 400);
        assert_eq!(
            written.get(parsed.offset..parsed.offset + parsed.len),
            Some(&[0xA5u8; 400][..])
        );

        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn writing_before_begin_writing_is_refused() {
        let root = temp_root("writer-order");
        let mut state = state_with_bottle(&root);
        let mut engine = test_engine();
        put_utf16(&mut engine, SCRATCH + 0x1000, r"C:\out.wav");
        set_args(&mut engine, SCRATCH + 0x1000, 0, 0, SCRATCH + 0x2000);
        assert_eq!(
            run(&mut engine, &mut state, "MFCreateSinkWriterFromURL"),
            S_OK
        );
        let writer = get_u64(&mut engine, SCRATCH + 0x2000);

        set_args(&mut engine, SCRATCH, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "MFCreateSample"), S_OK);
        let sample = get_u64(&mut engine, SCRATCH);
        set_args(&mut engine, writer, 0, sample, 0);
        assert_eq!(
            run(&mut engine, &mut state, "IMFSinkWriter::Slot6"),
            MF_E_NOT_INITIALIZED
        );

        // No media type yet: `BeginWriting` has nothing to stamp a header with.
        set_args(&mut engine, writer, 0, 0, 0);
        assert_eq!(
            run(&mut engine, &mut state, "IMFSinkWriter::Slot5"),
            MF_E_INVALIDMEDIATYPE
        );
        assert!(!root.join("drive_c").join("out.wav").exists());

        drop(std::fs::remove_dir_all(&root));
    }

    // ── byte stream and DMO ────────────────────────────────────────────────

    #[test]
    fn a_file_byte_stream_reads_and_seeks() {
        let root = temp_root("bytestream");
        let mut state = state_with_bottle(&root);
        std::fs::write(root.join("drive_c").join("data.bin"), b"0123456789")
            .expect("write data.bin");

        let mut engine = test_engine();
        put_utf16(&mut engine, SCRATCH + 0x1000, r"C:\data.bin");
        set_args(&mut engine, SCRATCH + 0x1000, SCRATCH + 0x2000, 0, 0);
        assert_eq!(
            run(&mut engine, &mut state, "MFCreateByteStreamOnFile"),
            S_OK
        );
        let stream = get_u64(&mut engine, SCRATCH + 0x2000);

        set_args(&mut engine, stream, SCRATCH + 0x2100, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFByteStream::Slot4"), S_OK);
        assert_eq!(get_u64(&mut engine, SCRATCH + 0x2100), 10);

        set_args(&mut engine, stream, SCRATCH + 0x2200, 4, SCRATCH + 0x2208);
        assert_eq!(run(&mut engine, &mut state, "IMFByteStream::Slot9"), S_OK);
        assert_eq!(get_u32(&mut engine, SCRATCH + 0x2208), 4);
        let mut read = [0u8; 4];
        get_bytes(&mut engine, SCRATCH + 0x2200, &mut read);
        assert_eq!(&read, b"0123");

        set_args(&mut engine, stream, 0, 6, 0);
        set_stack_arg(&mut engine, 4, SCRATCH + 0x2300);
        assert_eq!(run(&mut engine, &mut state, "IMFByteStream::Slot13"), S_OK);
        assert_eq!(get_u64(&mut engine, SCRATCH + 0x2300), 6);

        // Seeking past the end is refused rather than clamped.
        set_args(&mut engine, stream, 0, 99, 0);
        set_stack_arg(&mut engine, 4, SCRATCH + 0x2308);
        assert_eq!(
            run(&mut engine, &mut state, "IMFByteStream::Slot13"),
            E_INVALIDARG
        );

        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn a_dmo_enumerates_one_pcm_type_and_refuses_output() {
        let mut engine = test_engine();
        let mut state = test_state();
        set_args(&mut engine, SCRATCH, 0, 0, 0);
        assert_eq!(
            run(&mut engine, &mut state, "MFCreateEventQueue"),
            E_NOTIMPL,
            "the event queue has no host object behind it"
        );

        // The DMO object comes from the same host COM allocator.
        let dmo = {
            let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
            let dmo = create_object(&mut ctx, HostComIface::MfMediaObject, MEDIA_OBJECT_SLOTS)
                .expect("create the DMO");
            assert_ne!(dmo, 0);
            ctx.state.mf().dmos.insert(
                dmo,
                DmoRecord {
                    input_type: None,
                    output_type: None,
                    format_va: 0,
                    holding_input: false,
                },
            );
            dmo
        };

        set_args(&mut engine, dmo, SCRATCH + 0x40, SCRATCH + 0x50, 0);
        assert_eq!(run(&mut engine, &mut state, "IMediaObject::Slot3"), S_OK);
        assert_eq!(get_u32(&mut engine, SCRATCH + 0x40), 1);
        assert_eq!(get_u32(&mut engine, SCRATCH + 0x50), 1);

        // Type 0 is described; type 1 is past the end of the enumeration.
        set_args(&mut engine, dmo, 0, 0, SCRATCH + 0x800);
        assert_eq!(run(&mut engine, &mut state, "IMediaObject::Slot6"), S_OK);
        let mut major = [0u8; 16];
        get_bytes(&mut engine, SCRATCH + 0x800, &mut major);
        assert_eq!(major, MF_MEDIA_TYPE_AUDIO);
        set_args(&mut engine, dmo, 0, 1, SCRATCH + 0x800);
        assert_eq!(
            run(&mut engine, &mut state, "IMediaObject::Slot6"),
            DMO_E_NO_MORE_ITEMS
        );

        // `ProcessInput` needs a negotiated type first.
        set_args(&mut engine, dmo, 0, SCRATCH + 0x900, 0);
        assert_eq!(
            run(&mut engine, &mut state, "IMediaObject::Slot21"),
            DMO_E_TYPE_NOT_SET
        );
        set_args(&mut engine, dmo, 0, SCRATCH + 0x800, 0);
        assert_eq!(run(&mut engine, &mut state, "IMediaObject::Slot8"), S_OK);
        set_args(&mut engine, dmo, 0, SCRATCH + 0x900, 0);
        assert_eq!(run(&mut engine, &mut state, "IMediaObject::Slot21"), S_OK);
        // A second buffer while the first is still held is not accepted.
        set_args(&mut engine, dmo, 0, SCRATCH + 0x900, 0);
        assert_eq!(
            run(&mut engine, &mut state, "IMediaObject::Slot21"),
            DMO_E_NOTACCEPTING
        );
        set_args(&mut engine, dmo, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMediaObject::Slot16"), S_OK);
        // `Sort` is not part of `IMediaObject`; slot 22 is `ProcessOutput`.
        set_args(&mut engine, dmo, 0, 0, 0);
        assert_eq!(
            run(&mut engine, &mut state, "IMediaObject::Slot22"),
            E_NOTIMPL,
            "handing bytes back needs a guest IMediaBuffer call"
        );
    }

    // ── decoded containers ─────────────────────────────────────────────────

    /// Write a `PROPVARIANT` holding `units` of 100 ns — the shape
    /// `IMFSourceReader::SetCurrentPosition` takes.
    fn put_time_variant(engine: &mut IcedCpu, address: u64, units: i64) {
        let mut block = [0u8; PROPVARIANT_SIZE];
        block[0..2].copy_from_slice(&VT_I8.to_le_bytes());
        block
            .get_mut(8..16)
            .expect("variant payload")
            .copy_from_slice(&units.to_le_bytes());
        put_bytes(engine, address, &block);
    }

    /// Open a reader over a bottle file, through the handlers.
    fn open_reader(engine: &mut IcedCpu, state: &mut WinApiState, file: &str, out: u64) -> u64 {
        put_utf16(engine, SCRATCH + 0x1000, file);
        set_args(engine, SCRATCH + 0x1000, 0, out, 0);
        assert_eq!(
            run(engine, state, "MFCreateSourceReaderFromURL"),
            S_OK,
            "{file} should open"
        );
        let reader = get_u64(engine, out);
        assert_ne!(reader, 0);
        reader
    }

    /// One `ReadSample` through the handlers, as
    /// `(actual stream, flags, timestamp, sample)`.
    fn read_one(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        reader: u64,
        stream: u32,
        out: u64,
    ) -> (u32, u32, u64, u64) {
        set_args(engine, reader, u64::from(stream), 0, out);
        set_stack_arg(engine, 4, out + 0x8);
        set_stack_arg(engine, 5, out + 0x10);
        set_stack_arg(engine, 6, out + 0x18);
        assert_eq!(run(engine, state, "IMFSourceReader::Slot9"), S_OK);
        (
            get_u32(engine, out),
            get_u32(engine, out + 0x8),
            get_u64(engine, out + 0x10),
            get_u64(engine, out + 0x18),
        )
    }

    /// The value stored under `key` in a media type's attribute store.
    fn type_attribute(state: &mut WinApiState, media_type: u64, key: &[u8; 16]) -> Option<MfValue> {
        state
            .mf()
            .stores
            .get(&media_type)
            .and_then(|store| store.get(key))
            .cloned()
    }

    /// A silent MPEG-1 Layer III frame, repeated `count` times.
    ///
    /// 128 kbps, 44.1 kHz, joint stereo: a 417-byte frame whose side information
    /// is all zeros, which means every granule codes nothing and a decoder emits
    /// 1152 silent frames. WIE has no MP3 encoder behind it, and a synthetic
    /// frame is enough to prove the reader's own path — probe, track, decoder,
    /// timestamps — without one.
    fn silent_mp3(count: usize) -> Vec<u8> {
        const FRAME_BYTES: usize = 417;
        let mut out = Vec::with_capacity(count.saturating_mul(FRAME_BYTES));
        for _ in 0..count {
            let mut frame = vec![0u8; FRAME_BYTES];
            frame
                .get_mut(..4)
                .expect("frame header")
                .copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
            out.extend_from_slice(&frame);
        }
        out
    }

    /// An `avcC` record naming a four-byte NAL prefix with one SPS and one PPS.
    fn avcc_record() -> Vec<u8> {
        let mut record = vec![1, 0x42, 0x00, 0x1E, 0xFF, 0xE1];
        record.extend_from_slice(&[0x00, 0x02, 0x67, 0x42]);
        record.push(0x01);
        record.extend_from_slice(&[0x00, 0x01, 0x68]);
        record
    }

    #[test]
    fn a_reader_reports_its_media_types_and_stream_selection() {
        let root = temp_root("types");
        let mut state = state_with_bottle(&root);
        let (format, wav) = test_wav(1000);
        std::fs::write(root.join("drive_c").join("clip.wav"), &wav).expect("write clip.wav");

        let mut engine = test_engine();
        let reader = open_reader(&mut engine, &mut state, r"C:\clip.wav", SCRATCH + 0x2000);

        // Both the native and the current type describe the decoded PCM. The
        // native getter takes a type index in R8 and the out-pointer in R9; the
        // current one takes the out-pointer in R8.
        for (method, r8, r9) in [
            ("IMFSourceReader::Slot5", 0u64, SCRATCH + 0x2100),
            ("IMFSourceReader::Slot6", SCRATCH + 0x2100, 0u64),
        ] {
            set_args(&mut engine, reader, 0, r8, r9);
            assert_eq!(run(&mut engine, &mut state, method), S_OK);
            let media_type = get_u64(&mut engine, SCRATCH + 0x2100);
            assert_eq!(state.mf().format_of(media_type), Some(format));
            assert_eq!(
                type_attribute(&mut state, media_type, &MF_MT_SUBTYPE),
                Some(MfValue::Guid(MF_AUDIO_FORMAT_PCM))
            );
            assert_eq!(
                type_attribute(&mut state, media_type, &MF_MT_AUDIO_SAMPLES_PER_SECOND),
                Some(MfValue::U32(44_100))
            );
            // The guest gives its reference back; the reader keeps its own.
            set_args(&mut engine, media_type, 0, 0, 0);
            assert_eq!(run(&mut engine, &mut state, "IMFMediaType::Slot2"), 1);
        }

        // An audio stream has one type, not two.
        set_args(&mut engine, reader, 0, 1, SCRATCH + 0x2200);
        assert_eq!(
            run(&mut engine, &mut state, "IMFSourceReader::Slot5"),
            MF_E_NO_MORE_TYPES
        );

        // Stream 0 is the audio stream; there is no video stream behind it.
        set_args(
            &mut engine,
            reader,
            u64::from(STREAM_FIRST_AUDIO),
            SCRATCH + 0x2300,
            0,
        );
        assert_eq!(run(&mut engine, &mut state, "IMFSourceReader::Slot3"), S_OK);
        assert_eq!(get_u32(&mut engine, SCRATCH + 0x2300), 1);
        set_args(
            &mut engine,
            reader,
            u64::from(STREAM_FIRST_VIDEO),
            SCRATCH + 0x2300,
            0,
        );
        assert_eq!(
            run(&mut engine, &mut state, "IMFSourceReader::Slot3"),
            MF_E_INVALIDSTREAMNUMBER
        );

        // Deselecting turns `ReadSample` into an immediate end of stream.
        set_args(&mut engine, reader, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSourceReader::Slot4"), S_OK);
        let (actual, flags, _, sample) =
            read_one(&mut engine, &mut state, reader, 0, SCRATCH + 0x2400);
        assert_eq!(actual, 0);
        assert_eq!(flags, READER_F_ENDOFSTREAM);
        assert_eq!(sample, 0);

        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn a_reader_seeks_to_a_requested_time() {
        let root = temp_root("seek");
        let mut state = state_with_bottle(&root);
        let (_, wav) = test_wav(44_100);
        std::fs::write(root.join("drive_c").join("clip.wav"), &wav).expect("write clip.wav");

        let mut engine = test_engine();
        let reader = open_reader(&mut engine, &mut state, r"C:\clip.wav", SCRATCH + 0x2000);

        // Half a second in: the demuxer lands on the packet at or before the
        // requested time, and the next sample says where reading really resumed.
        put_time_variant(&mut engine, SCRATCH + 0x2500, 5_000_000);
        set_args(&mut engine, reader, 0, SCRATCH + 0x2500, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSourceReader::Slot8"), S_OK);
        let (actual, _, timestamp, sample) =
            read_one(&mut engine, &mut state, reader, 0, SCRATCH + 0x2600);
        assert_eq!(actual, 0);
        assert_ne!(sample, 0);
        assert!(
            (4_500_000..=5_000_000).contains(&timestamp),
            "an accurate seek lands at or before the request, and near it: {timestamp}"
        );

        // A position naming no time is refused rather than guessed at.
        put_bytes(&mut engine, SCRATCH + 0x2700, &[0u8; PROPVARIANT_SIZE]);
        set_args(&mut engine, reader, 0, SCRATCH + 0x2700, 0);
        assert_eq!(
            run(&mut engine, &mut state, "IMFSourceReader::Slot8"),
            E_INVALIDARG
        );

        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn an_mp3_reader_decodes_real_frames() {
        let root = temp_root("mp3");
        let mut state = state_with_bottle(&root);
        // Four frames of 1152 samples: 4608 frames at 44.1 kHz.
        std::fs::write(root.join("drive_c").join("clip.mp3"), silent_mp3(4))
            .expect("write clip.mp3");

        let mut engine = test_engine();
        let reader = open_reader(&mut engine, &mut state, r"C:\clip.mp3", SCRATCH + 0x2000);

        // MP3 states no channel count in its frame headers, so the format the
        // reader reports is the one its decoder actually produced.
        set_args(&mut engine, reader, 0, SCRATCH + 0x2100, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSourceReader::Slot6"), S_OK);
        let media_type = get_u64(&mut engine, SCRATCH + 0x2100);
        let format = state.mf().format_of(media_type).expect("a PCM format");
        assert_eq!(format.channels, 2);
        assert_eq!(format.sample_rate, 44_100);
        assert_eq!(format.bits_per_sample, 16);

        // 1024-frame chunks, and every one of them is whole frames.
        let mut frames = 0u64;
        let mut first_time = None;
        for index in 0..6u64 {
            let out = SCRATCH + 0x2200 + index * 0x40;
            let (_, flags, timestamp, sample) = read_one(&mut engine, &mut state, reader, 0, out);
            if sample == 0 {
                assert_eq!(flags, READER_F_ENDOFSTREAM);
                break;
            }
            if first_time.is_none() {
                first_time = Some(timestamp);
            }
            set_args(&mut engine, sample, out + 0x20, 0, 0);
            assert_eq!(run(&mut engine, &mut state, "IMFSample::Slot45"), S_OK);
            let length = get_u32(&mut engine, out + 0x20);
            assert_eq!(
                u64::from(length) % u64::from(format.block_align),
                0,
                "a chunk is whole frames"
            );
            frames = frames.saturating_add(u64::from(length) / u64::from(format.block_align));
        }
        assert_eq!(frames, 4 * 1152, "every sample the file holds is decoded");
        assert_eq!(first_time, Some(0));

        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn an_mp4_video_track_reaches_the_guest_as_coded_and_decoded_types() {
        let root = temp_root("mp4");
        let mut state = state_with_bottle(&root);
        // Two IDR-shaped samples of bytes this decoder cannot reconstruct. What
        // is real, and what this test covers, is the demux: geometry, sample
        // table, media types, seeking. A decoder that refuses is reported as the
        // end of the stream, never as an invented frame.
        // Filler NAL units (type 12) are not coded pictures, so this track
        // decodes to nothing and the end-of-stream path is what the guest sees.
        let samples = vec![
            vec![0u8, 0, 0, 2, 0x0C, 0x80],
            vec![0u8, 0, 0, 2, 0x0C, 0x80],
        ];
        let mp4 = iso::fixture::mp4_avc1(&samples, &avcc_record(), 16, 16);
        std::fs::write(root.join("drive_c").join("clip.mp4"), &mp4).expect("write clip.mp4");

        let mut engine = test_engine();
        let reader = open_reader(&mut engine, &mut state, r"C:\clip.mp4", SCRATCH + 0x2000);

        // Native type 0 is the coded track. A video-only file serves it as
        // stream 0: stream numbers are the reader's own, in container order.
        set_args(&mut engine, reader, 0, 0, SCRATCH + 0x2100);
        assert_eq!(run(&mut engine, &mut state, "IMFSourceReader::Slot5"), S_OK);
        let coded = get_u64(&mut engine, SCRATCH + 0x2100);
        assert_eq!(
            type_attribute(&mut state, coded, &MF_MT_MAJOR_TYPE),
            Some(MfValue::Guid(MF_MEDIA_TYPE_VIDEO))
        );
        assert_eq!(
            type_attribute(&mut state, coded, &MF_MT_SUBTYPE),
            Some(MfValue::Guid(MF_VIDEO_FORMAT_H264))
        );
        assert_eq!(
            type_attribute(&mut state, coded, &MF_MT_FRAME_SIZE),
            Some(MfValue::U64(u64::from(16u32) << 32 | 16))
        );

        // Native type 1 is what the reader decodes to.
        set_args(&mut engine, reader, 0, 1, SCRATCH + 0x2200);
        assert_eq!(run(&mut engine, &mut state, "IMFSourceReader::Slot5"), S_OK);
        let decoded = get_u64(&mut engine, SCRATCH + 0x2200);
        assert_ne!(decoded, coded);
        assert_eq!(
            type_attribute(&mut state, decoded, &MF_MT_SUBTYPE),
            Some(MfValue::Guid(MF_VIDEO_FORMAT_NV12))
        );
        assert_eq!(
            type_attribute(&mut state, decoded, &MF_MT_DEFAULT_STRIDE),
            Some(MfValue::U32(16))
        );

        // The current type is the decoded one, as `mfreadwrite` reports.
        set_args(&mut engine, reader, 0, SCRATCH + 0x2300, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSourceReader::Slot6"), S_OK);
        assert_eq!(get_u64(&mut engine, SCRATCH + 0x2300), decoded);

        // A third native type does not exist.
        set_args(&mut engine, reader, 0, 2, SCRATCH + 0x2400);
        assert_eq!(
            run(&mut engine, &mut state, "IMFSourceReader::Slot5"),
            MF_E_NO_MORE_TYPES
        );

        // Video is stream 0 here; the audio selectors resolve to nothing.
        set_args(
            &mut engine,
            reader,
            u64::from(STREAM_FIRST_VIDEO),
            SCRATCH + 0x2500,
            0,
        );
        assert_eq!(run(&mut engine, &mut state, "IMFSourceReader::Slot3"), S_OK);
        // `GetStreamSelection` reports a BOOL, not the stream index.
        assert_eq!(get_u32(&mut engine, SCRATCH + 0x2500), 1);
        set_args(
            &mut engine,
            reader,
            u64::from(STREAM_FIRST_AUDIO),
            SCRATCH + 0x2500,
            0,
        );
        assert_eq!(
            run(&mut engine, &mut state, "IMFSourceReader::Slot3"),
            MF_E_INVALIDSTREAMNUMBER
        );

        // Seeking is the sample table's job, and it answers for video too.
        put_time_variant(&mut engine, SCRATCH + 0x2600, 100_000);
        set_args(&mut engine, reader, 0, SCRATCH + 0x2600, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSourceReader::Slot8"), S_OK);

        // The samples are not real H.264, so the decoder yields no frames.
        let (_, flags, _, sample) = read_one(&mut engine, &mut state, reader, 0, SCRATCH + 0x2700);
        assert_eq!(sample, 0);
        assert_eq!(flags, READER_F_ENDOFSTREAM);

        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn a_byte_stream_reader_serves_the_same_stream_as_a_url_reader() {
        let root = temp_root("bytestream-reader");
        let mut state = state_with_bottle(&root);
        let (format, wav) = test_wav(100);
        std::fs::write(root.join("drive_c").join("clip.wav"), &wav).expect("write clip.wav");

        let mut engine = test_engine();
        put_utf16(&mut engine, SCRATCH + 0x1000, r"C:\clip.wav");
        set_args(&mut engine, SCRATCH + 0x1000, SCRATCH + 0x2000, 0, 0);
        assert_eq!(
            run(&mut engine, &mut state, "MFCreateByteStreamOnFile"),
            S_OK
        );
        let stream = get_u64(&mut engine, SCRATCH + 0x2000);

        set_args(&mut engine, stream, 0, SCRATCH + 0x2100, 0);
        assert_eq!(
            run(
                &mut engine,
                &mut state,
                "MFCreateSourceReaderFromByteStream"
            ),
            S_OK
        );
        let reader = get_u64(&mut engine, SCRATCH + 0x2100);
        assert_ne!(reader, 0);

        set_args(
            &mut engine,
            reader,
            u64::from(STREAM_FIRST_AUDIO),
            SCRATCH + 0x2200,
            0,
        );
        assert_eq!(run(&mut engine, &mut state, "IMFSourceReader::Slot6"), S_OK);
        let media_type = get_u64(&mut engine, SCRATCH + 0x2200);
        assert_eq!(state.mf().format_of(media_type), Some(format));

        let (_, flags, _, sample) = read_one(&mut engine, &mut state, reader, 0, SCRATCH + 0x2300);
        assert_ne!(sample, 0);
        assert_eq!(flags, READER_F_ENDOFSTREAM, "100 frames fit one chunk");

        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn a_container_with_nothing_decodable_in_it_is_refused() {
        let root = temp_root("undecodable");
        let mut state = state_with_bottle(&root);
        // A FLAC stream marker with no frames in it: the container probes, the
        // decoder exists, and there is nothing to hand out.
        let mut flac = b"fLaC".to_vec();
        flac.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);
        flac.extend_from_slice(&[0u8; 34]);
        std::fs::write(root.join("drive_c").join("empty.flac"), &flac).expect("write empty.flac");

        let mut engine = test_engine();
        put_utf16(&mut engine, SCRATCH + 0x1000, r"C:\empty.flac");
        set_args(&mut engine, SCRATCH + 0x1000, 0, SCRATCH + 0x2000, 0);
        assert_eq!(
            run(&mut engine, &mut state, "MFCreateSourceReaderFromURL"),
            MF_E_UNSUPPORTED_BYTESTREAM_TYPE
        );
        assert_eq!(get_u64(&mut engine, SCRATCH + 0x2000), 0);

        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn a_stale_device_handle_is_reported_by_test_device() {
        let mut engine = test_engine();
        let mut state = test_state();
        set_args(&mut engine, SCRATCH, SCRATCH + 0x40, 0, 0);
        assert_eq!(
            run(&mut engine, &mut state, "MFCreateDXGIDeviceManager"),
            S_OK
        );
        let manager = get_u64(&mut engine, SCRATCH + 0x40);
        let token = get_u32(&mut engine, SCRATCH);
        assert_ne!(manager, 0);

        set_args(&mut engine, manager, SCRATCH + 0x80, 0, 0);
        assert_eq!(
            run(&mut engine, &mut state, "IMFDXGIDeviceManager::Slot4"),
            S_OK
        );
        let handle = get_u64(&mut engine, SCRATCH + 0x80);
        assert_ne!(handle, 0);

        // `LockDevice` has no device to hand out before `ResetDevice`.
        set_args(&mut engine, manager, handle, SCRATCH + 0x90, 0);
        assert_eq!(
            run(&mut engine, &mut state, "IMFDXGIDeviceManager::Slot7"),
            MF_E_NOT_INITIALIZED
        );

        set_args(&mut engine, manager, 0xDEAD_BEEF, u64::from(token), 0);
        assert_eq!(
            run(&mut engine, &mut state, "IMFDXGIDeviceManager::Slot3"),
            S_OK
        );
        set_args(&mut engine, manager, handle, SCRATCH + 0x90, 0);
        assert_eq!(
            run(&mut engine, &mut state, "IMFDXGIDeviceManager::Slot7"),
            S_OK
        );
        assert_eq!(get_u64(&mut engine, SCRATCH + 0x90), 0xDEAD_BEEF);

        set_args(&mut engine, manager, handle, 0, 0);
        assert_eq!(
            run(&mut engine, &mut state, "IMFDXGIDeviceManager::Slot5"),
            S_OK
        );
        set_args(&mut engine, manager, handle, 0, 0);
        assert_eq!(
            run(&mut engine, &mut state, "IMFDXGIDeviceManager::Slot6"),
            E_INVALIDARG,
            "a closed handle is stale"
        );
    }

    // ── platform codecs ────────────────────────────────────────────────────

    /// A RIFF/WAVE file whose `fmt ` chunk carries `tag` and whose `data` chunk
    /// holds `samples` verbatim.
    fn wave_file(tag: u16, channels: u16, rate: u32, samples: &[u8]) -> Vec<u8> {
        let byte_rate = rate * u32::from(channels) * 2;
        let mut file = b"RIFF".to_vec();
        file.extend_from_slice(
            &(36 + u32::try_from(samples.len()).expect("sample count")).to_le_bytes(),
        );
        file.extend_from_slice(b"WAVE");
        file.extend_from_slice(b"fmt ");
        file.extend_from_slice(&16_u32.to_le_bytes());
        file.extend_from_slice(&tag.to_le_bytes());
        file.extend_from_slice(&channels.to_le_bytes());
        file.extend_from_slice(&rate.to_le_bytes());
        file.extend_from_slice(&byte_rate.to_le_bytes());
        file.extend_from_slice(&(channels * 2).to_le_bytes());
        file.extend_from_slice(&16_u16.to_le_bytes());
        file.extend_from_slice(b"data");
        file.extend_from_slice(
            &u32::try_from(samples.len())
                .expect("sample count")
                .to_le_bytes(),
        );
        file.extend_from_slice(samples);
        file
    }

    #[test]
    fn a_fourcc_guid_is_the_constant_media_foundation_names_that_codec_by() {
        // One construction covers every codec: the named constants are what it
        // produces for the codecs `mfapi.h` has a constant for.
        // `MFVideoFormat_H264` = `{34363248-0000-0010-8000-00AA00389B71}`: the
        // first four bytes are the fourcc Media Foundation names the codec by.
        assert_eq!(coded_subtype(*b"avc1"), MF_VIDEO_FORMAT_H264);
        assert_eq!(fourcc_guid(mf_fourcc(*b"avc1")), MF_VIDEO_FORMAT_H264);
        assert_eq!(fourcc_guid(*b"NV12"), MF_VIDEO_FORMAT_NV12);
        assert_eq!(fourcc_guid(mf_fourcc(*b"hvc1")), fourcc_guid(*b"HEVC"));
        assert_eq!(fourcc_guid(mf_fourcc(*b"mp4v")), fourcc_guid(*b"MP4V"));
        // A codec Media Foundation has no name of its own for says what it is.
        assert_eq!(mf_fourcc(*b"apch"), *b"apch");
    }

    #[test]
    fn a_layouts_stride_is_its_width_in_bytes() {
        assert_eq!(VideoLayout::Nv12.stride(640), 640);
        assert_eq!(VideoLayout::Rgb32.stride(640), 2560);
        assert_eq!(VideoLayout::Nv12.media_type(), MF_VIDEO_FORMAT_NV12);
        assert_eq!(VideoLayout::Rgb32.media_type(), MF_VIDEO_FORMAT_RGB32);
        // VideoToolbox reorders internally; the portable decoder does not.
        assert!(VideoLayout::Rgb32.is_display_ordered());
        assert!(!VideoLayout::Nv12.is_display_ordered());
    }

    #[test]
    fn a_wma_wave_file_reports_that_the_codec_is_missing() {
        let root = temp_root("wma");
        let mut state = state_with_bottle(&root);
        // 0x0161 is Windows Media Audio 2: a codec WIE knows and AudioToolbox
        // does not decode either.
        std::fs::write(
            root.join("drive_c").join("song.wav"),
            wave_file(0x0161, 2, 44_100, &[0u8; 128]),
        )
        .expect("write song.wav");

        let mut engine = test_engine();
        put_utf16(&mut engine, SCRATCH + 0x1000, r"C:\song.wav");
        set_args(&mut engine, SCRATCH + 0x1000, 0, SCRATCH + 0x2000, 0);
        assert_eq!(
            run(&mut engine, &mut state, "MFCreateSourceReaderFromURL"),
            codecs::MF_E_TOPO_CODEC_NOT_FOUND,
            "a known codec with no decoder is not an unreadable byte stream"
        );
        assert_eq!(get_u64(&mut engine, SCRATCH + 0x2000), 0);

        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn an_asf_file_reports_that_the_codec_is_missing() {
        let root = temp_root("asf");
        let mut state = state_with_bottle(&root);
        let mut asf = vec![
            0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62,
            0xCE, 0x6C,
        ];
        asf.extend_from_slice(&[0u8; 64]);
        std::fs::write(root.join("drive_c").join("movie.wmv"), &asf).expect("write movie.wmv");

        let mut engine = test_engine();
        put_utf16(&mut engine, SCRATCH + 0x1000, r"C:\movie.wmv");
        set_args(&mut engine, SCRATCH + 0x1000, 0, SCRATCH + 0x2000, 0);
        assert_eq!(
            run(&mut engine, &mut state, "MFCreateSourceReaderFromURL"),
            codecs::MF_E_TOPO_CODEC_NOT_FOUND
        );
        assert_eq!(get_u64(&mut engine, SCRATCH + 0x2000), 0);

        drop(std::fs::remove_dir_all(&root));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_u_law_wave_file_is_decoded_to_pcm16_by_audiotoolbox() {
        let root = temp_root("ulaw");
        let mut state = state_with_bottle(&root);
        // 200 stereo frames of u-law silence: one byte per channel per frame.
        std::fs::write(
            root.join("drive_c").join("phone.wav"),
            wave_file(0x0007, 2, 8000, &[0xFFu8; 400]),
        )
        .expect("write phone.wav");

        let mut engine = test_engine();
        let reader = open_reader(&mut engine, &mut state, r"C:\phone.wav", SCRATCH + 0x2000);

        // The current type describes the converter's output, not the file's
        // 8-bit format: PCM16 at 8 kHz, two channels.
        set_args(&mut engine, reader, 0, SCRATCH + 0x2100, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFSourceReader::Slot6"), S_OK);
        let media_type = get_u64(&mut engine, SCRATCH + 0x2100);
        assert_eq!(
            state.mf().format_of(media_type),
            Some(source::pcm_format(8000, 2))
        );
        assert_eq!(
            type_attribute(&mut state, media_type, &MF_MT_SUBTYPE),
            Some(MfValue::Guid(MF_AUDIO_FORMAT_PCM))
        );
        set_args(&mut engine, media_type, 0, 0, 0);
        assert_eq!(run(&mut engine, &mut state, "IMFMediaType::Slot2"), 1);

        let (actual, flags, timestamp, sample) =
            read_one(&mut engine, &mut state, reader, 0, SCRATCH + 0x2400);
        assert_eq!(actual, 0);
        assert_ne!(sample, 0, "the first chunk is a sample");
        assert_eq!(timestamp, 0);
        assert_eq!(flags, READER_F_ENDOFSTREAM, "200 frames fit one chunk");

        drop(std::fs::remove_dir_all(&root));
    }
}
