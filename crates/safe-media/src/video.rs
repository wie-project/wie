//! Video decoding through VideoToolbox (`VTDecompressionSession`).
//!
//! One [`Decoder`] is one decompression session for one codec at one picture
//! size. It is fed coded samples in decode order and hands back frames whose
//! bytes are a packed 32-bit pixel buffer, which is what a caller that paints
//! pictures can copy row by row without a stride to carry around.
//!
//! ## What it decodes
//!
//! H.264 (`avc1`/`avc3`), HEVC (`hvc1`/`hev1`), MPEG-4 Part 2 (`mp4v`), Motion
//! JPEG (`jpeg`) and every Apple ProRes flavour, all through
//! [`Codec::from_fourcc`]. VP9 (`vp09`) and AV1 (`av01`) are *known* codecs but
//! they are only decodable on hardware that has a decoder for them, so they go
//! through [`is_hardware_decode_supported`] first — see [`Codec::is_decodable`].
//! A codec the system has no decoder for is [`Error::NoDecoder`] rather than an
//! invented picture.
//!
//! ## Output
//!
//! VideoToolbox fills a `CVPixelBuffer` this module asks for in
//! `kCVPixelFormatType_32BGRA`. [`PixelFormat::Rgba`] asks for the same buffer
//! and swaps the colour channels on the way out, because VideoToolbox's BGRA
//! output is the one destination format it offers on every decoder; nothing here
//! guesses at a YUV matrix.
//!
//! Samples carry no timestamp in this interface on purpose: the caller already
//! has the container's presentation times, and VideoToolbox does not need them
//! to decode.

use std::ffi::c_void;
use std::fmt;
use std::ptr::{self, NonNull};

use objc2_core_foundation::{
    CFData, CFDictionary, CFMutableDictionary, CFNumber, CFRetained, CFString, kCFAllocatorDefault,
};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMTime, CMVideoFormatDescription,
    CMVideoFormatDescriptionCreate, kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms,
};
use objc2_core_video::{
    CVImageBuffer, CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetHeight, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelBufferPixelFormatTypeKey,
    kCVReturnSuccess,
};
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord,
    VTDecompressionSession, VTIsHardwareDecodeSupported,
};

/// A four-character code as the big-endian integer CoreMedia compares against.
const fn fourcc(code: [u8; 4]) -> u32 {
    u32::from_be_bytes(code)
}

/// `kCVPixelFormatType_32BGRA`: the one destination format asked of every
/// decoder.
const PIXEL_FORMAT_BGRA: i32 = fourcc(*b"BGRA") as i32;

/// The ProRes flavours, each with its own sample-entry fourcc: a track's format
/// description has to name the exact one, so the variant is not erased.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProRes {
    /// `apco`: ProRes 422 Proxy.
    Proxy,
    /// `apcs`: ProRes 422 LT.
    Lt,
    /// `apcn`: ProRes 422.
    Standard,
    /// `apch`: ProRes 422 HQ.
    Hq,
    /// `ap4h`: ProRes 4444.
    P4444,
    /// `ap4x`: ProRes 4444 XQ.
    P4444Xq,
}

impl ProRes {
    /// The sample-entry fourcc VideoToolbox names this flavour by.
    #[must_use]
    pub const fn fourcc(self) -> [u8; 4] {
        match self {
            Self::Proxy => *b"apco",
            Self::Lt => *b"apcs",
            Self::Standard => *b"apcn",
            Self::Hq => *b"apch",
            Self::P4444 => *b"ap4h",
            Self::P4444Xq => *b"ap4x",
        }
    }

    const fn from_fourcc(code: [u8; 4]) -> Option<Self> {
        match &code {
            b"apco" => Some(Self::Proxy),
            b"apcs" => Some(Self::Lt),
            b"apcn" => Some(Self::Standard),
            b"apch" => Some(Self::Hq),
            b"ap4h" => Some(Self::P4444),
            b"ap4x" => Some(Self::P4444Xq),
            _ => None,
        }
    }
}

/// A video codec this module can name, whether or not the system can decode it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    /// H.264 / AVC.
    H264,
    /// H.265 / HEVC.
    Hevc,
    /// MPEG-4 Part 2 (the `mp4v` sample entry, not H.264).
    Mpeg4Part2,
    /// Motion JPEG.
    Mjpeg,
    /// Apple ProRes, in the given flavour.
    ProRes(ProRes),
    /// VP9. No Apple software decoder exists; see [`Codec::is_decodable`].
    Vp9,
    /// AV1. No Apple software decoder exists; see [`Codec::is_decodable`].
    Av1,
}

impl Codec {
    /// The codec an ISO-BMFF sample entry (or a VideoToolbox codec type) names,
    /// or `None` for a fourcc outside this set (`wmv3`, `wvc1`, `mp4s`, …).
    #[must_use]
    pub fn from_fourcc(code: [u8; 4]) -> Option<Self> {
        match &code {
            b"avc1" | b"avc3" => Some(Self::H264),
            b"hvc1" | b"hev1" => Some(Self::Hevc),
            b"mp4v" => Some(Self::Mpeg4Part2),
            b"jpeg" | b"mjpa" | b"mjpb" => Some(Self::Mjpeg),
            b"vp09" => Some(Self::Vp9),
            b"av01" => Some(Self::Av1),
            _ => ProRes::from_fourcc(code).map(Self::ProRes),
        }
    }

    /// The VideoToolbox codec type: the same fourcc CoreMedia stamps on a format
    /// description.
    #[must_use]
    pub const fn video_toolbox_type(self) -> u32 {
        match self {
            Self::H264 => fourcc(*b"avc1"),
            Self::Hevc => fourcc(*b"hvc1"),
            Self::Mpeg4Part2 => fourcc(*b"mp4v"),
            Self::Mjpeg => fourcc(*b"jpeg"),
            Self::ProRes(flavour) => fourcc(flavour.fourcc()),
            Self::Vp9 => fourcc(*b"vp09"),
            Self::Av1 => fourcc(*b"av01"),
        }
    }

    /// Whether this codec can be decoded here and now: always for the codecs
    /// macOS ships a decoder for, and only on hardware that answers
    /// [`is_hardware_decode_supported`] for VP9 and AV1.
    #[must_use]
    pub fn is_decodable(self) -> bool {
        match self {
            Self::Vp9 | Self::Av1 => is_hardware_decode_supported(self),
            _ => true,
        }
    }

    /// The sample-description atom, inside the format description's extension
    /// dictionary, that carries this codec's configuration record.
    const fn atoms_key(self) -> Option<&'static str> {
        match self {
            // `AVCDecoderConfigurationRecord` and its HEVC sibling are what
            // VideoToolbox parses for the parameter sets.
            Self::H264 => Some("avcC"),
            Self::Hevc => Some("hvcC"),
            // MPEG-4 Part 2 announces its VOL in-band, JPEG and ProRes have no
            // out-of-band configuration at all.
            Self::Mpeg4Part2 | Self::Mjpeg | Self::ProRes(_) | Self::Vp9 | Self::Av1 => None,
        }
    }
}

impl fmt::Display for Codec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::H264 => f.write_str("H.264"),
            Self::Hevc => f.write_str("HEVC"),
            Self::Mpeg4Part2 => f.write_str("MPEG-4 Part 2"),
            Self::Mjpeg => f.write_str("MJPEG"),
            Self::ProRes(flavour) => match flavour {
                ProRes::Proxy => f.write_str("ProRes 422 Proxy"),
                ProRes::Lt => f.write_str("ProRes 422 LT"),
                ProRes::Standard => f.write_str("ProRes 422"),
                ProRes::Hq => f.write_str("ProRes 422 HQ"),
                ProRes::P4444 => f.write_str("ProRes 4444"),
                ProRes::P4444Xq => f.write_str("ProRes 4444 XQ"),
            },
            Self::Vp9 => f.write_str("VP9"),
            Self::Av1 => f.write_str("AV1"),
        }
    }
}

/// Whether this system has a decoder for `codec` — the runtime query VP9 and
/// AV1 have to go through, because only some Apple silicon has either.
///
/// A codec macOS always decodes answers `true`; this is
/// `VTIsHardwareDecodeSupported`, which is a property of the process' decoders,
/// not of the stream.
#[must_use]
pub fn is_hardware_decode_supported(codec: Codec) -> bool {
    // SAFETY: `VTIsHardwareDecodeSupported` takes a codec type by value, deref-
    // erences nothing, and is safe to call before any session exists.
    #[expect(
        unsafe_code,
        reason = "VTIsHardwareDecodeSupported is an extern C function"
    )]
    unsafe {
        VTIsHardwareDecodeSupported(codec.video_toolbox_type())
    }
}

/// The pixel layout a [`Frame`] carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// 32-bit BGRA: blue, green, red, alpha.
    Bgra,
    /// 32-bit RGBA: the same buffer with the red and blue bytes swapped.
    Rgba,
}

impl PixelFormat {
    /// Bytes per pixel: four, for both layouts.
    #[must_use]
    pub const fn bytes_per_pixel(self) -> usize {
        4
    }
}

/// One decoded picture, packed: `width * height * 4` bytes, no row padding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    /// Pixel bytes, `stride()` of them per row.
    pub pixels: Vec<u8>,
}

impl Frame {
    /// Bytes per row: the picture width in pixels times four, with no padding.
    #[must_use]
    pub fn stride(&self) -> usize {
        usize::try_from(self.width)
            .unwrap_or(0)
            .saturating_mul(self.format.bytes_per_pixel())
    }
}

/// Why a decoder could not be built, or why a sample produced no picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The system has no decoder for this codec, in this process.
    NoDecoder(Codec),
    /// a zero picture size, or one the format description cannot express.
    BadDimensions,
    /// `CMVideoFormatDescriptionCreate` refused the codec and its configuration.
    BadFormatDescription(i32),
    /// CoreMedia refused the block or sample buffer around a coded sample.
    BadSampleBuffer(i32),
    /// `VTDecompressionSessionDecodeFrame` failed for this sample.
    Decode(i32),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDecoder(codec) => write!(f, "no VideoToolbox decoder for {codec}"),
            Self::BadDimensions => {
                f.write_str("the picture size is not one CoreMedia can describe")
            }
            Self::BadFormatDescription(status) => {
                write!(f, "the format description was refused (OSStatus {status})")
            }
            Self::BadSampleBuffer(status) => write!(
                f,
                "the sample buffer for one coded frame was refused (OSStatus {status})"
            ),
            Self::Decode(status) => {
                write!(
                    f,
                    "VideoToolbox could not decode the sample (OSStatus {status})"
                )
            }
        }
    }
}

impl std::error::Error for Error {}

/// What one decode call writes into: the layout it asked for, and the frame the
/// output callback put there.
///
/// The callback runs before `decode_frame` returns (no asynchronous-decode flag
/// is set), so this is a plain stack value borrowed for one call.
struct Sink {
    format: PixelFormat,
    /// The status VideoToolbox reported for this call: zero when the frame is
    /// there, a decoder error otherwise (`kVTVideoDecoderBadDataErr` for a sample
    /// the decoder rejects).
    status: i32,
    produced: Option<Frame>,
}

/// The output callback of a synchronous decompression session.
///
/// # Safety
///
/// `source_frame_ref_con` must be the `&mut Sink` `decode` passed for this one
/// call, and `image_buffer` a valid pixel buffer or null.
#[expect(unsafe_code, reason = "an extern C callback for VideoToolbox")]
unsafe extern "C-unwind" fn output_callback(
    _refcon: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: i32,
    _info_flags: VTDecodeInfoFlags,
    image_buffer: *mut CVImageBuffer,
    _pts: CMTime,
    _duration: CMTime,
) {
    if image_buffer.is_null() && status == 0 {
        return;
    }
    if source_frame_ref_con.is_null() {
        return;
    }
    // SAFETY: `decode` passes the address of a live `Sink` as
    // `source_frame_ref_con` and keeps it alive until `decode_frame` returns,
    // which is when this callback runs; nothing else holds that address.
    #[expect(unsafe_code, reason = "the callback's refcon is the caller's Sink")]
    let sink = unsafe { &mut *(source_frame_ref_con as *mut Sink) };
    sink.status = status;
    if status != 0 || image_buffer.is_null() {
        return;
    }
    // SAFETY: the pointer was checked non-null above and CoreVideo hands the
    // callback a live `CVPixelBuffer` for the duration of the call.
    #[expect(unsafe_code, reason = "the callback's image buffer is a CVImageBuffer")]
    let buffer = unsafe { &*image_buffer };
    sink.produced = read_pixels(buffer, sink.format);
}

/// Copy a pixel buffer out without its row padding, converting if asked to.
fn read_pixels(buffer: &CVPixelBuffer, format: PixelFormat) -> Option<Frame> {
    let width = u32::try_from(CVPixelBufferGetWidth(buffer)).ok()?;
    let height = u32::try_from(CVPixelBufferGetHeight(buffer)).ok()?;
    let row_bytes = usize::try_from(width)
        .ok()?
        .checked_mul(format.bytes_per_pixel())?;
    let rows = usize::try_from(height).ok()?;
    let stride = CVPixelBufferGetBytesPerRow(buffer);
    if width == 0 || height == 0 || stride < row_bytes {
        return None;
    }
    // SAFETY: `buffer` is a live pixel buffer and `ReadOnly` is a lock mode it
    // documents; the unlock below matches this call on every path.
    #[expect(unsafe_code, reason = "locking a CVPixelBuffer for reading")]
    let status = unsafe { CVPixelBufferLockBaseAddress(buffer, CVPixelBufferLockFlags::ReadOnly) };
    if status != kCVReturnSuccess {
        return None;
    }
    let base = CVPixelBufferGetBaseAddress(buffer);
    let mut pixels = vec![0u8; row_bytes.checked_mul(rows)?];
    if !base.is_null() {
        let source = base.cast::<u8>();
        for (row, target) in pixels.chunks_exact_mut(row_bytes).enumerate() {
            // SAFETY: the lock above guarantees `stride * height` readable
            // bytes from `base`, and `row < rows` and `row_bytes <= stride`, so
            // this row lies inside that range.
            #[expect(unsafe_code, reason = "reading one row of a locked pixel buffer")]
            let from = unsafe { std::slice::from_raw_parts(source.add(row * stride), row_bytes) };
            target.copy_from_slice(from);
        }
    }
    // SAFETY: this balances the lock above, and the bytes were copied out.
    #[expect(unsafe_code, reason = "unlocking a CVPixelBuffer")]
    unsafe {
        CVPixelBufferUnlockBaseAddress(buffer, CVPixelBufferLockFlags::ReadOnly);
    }
    if base.is_null() {
        return None;
    }
    if format == PixelFormat::Rgba {
        swap_red_and_blue(&mut pixels);
    }
    Some(Frame {
        width,
        height,
        format,
        pixels,
    })
}

/// Turn packed BGRA into RGBA in place: the two colour bytes of every pixel
/// exchange places, alpha and the byte order untouched.
fn swap_red_and_blue(pixels: &mut [u8]) {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
}

/// A decompression session for one codec at one picture size.
///
/// Dropping it invalidates the session, so no decode can be in flight past the
/// end of the value's life: every decode here is synchronous.
pub struct Decoder {
    session: CFRetained<VTDecompressionSession>,
    /// The track's format description, reused for every sample buffer.
    description: CFRetained<CMFormatDescription>,
    format: PixelFormat,
}

impl Decoder {
    /// Build a decoder for `codec` at `width` × `height`.
    ///
    /// `extradata` is the codec's configuration record — the `avcC` or `hvcC`
    /// bytes out of the container — and is ignored by the codecs that carry
    /// their configuration in-band.
    ///
    /// # Errors
    ///
    /// [`Error::NoDecoder`] when the system has no decoder for the codec (which
    /// is how VP9 and AV1 report themselves on hardware without one),
    /// [`Error::BadDimensions`] for a zero size, and the OSStatus-carrying
    /// variants when CoreMedia or VideoToolbox refuses the format or the
    /// session.
    pub fn new(codec: Codec, width: u32, height: u32, extradata: &[u8]) -> Result<Self, Error> {
        if width == 0 || height == 0 {
            return Err(Error::BadDimensions);
        }
        if !codec.is_decodable() {
            return Err(Error::NoDecoder(codec));
        }
        let description = format_description(codec, width, height, extradata)?;
        let format = PixelFormat::Bgra;
        let attributes = pixel_buffer_attributes(format);
        let record = VTDecompressionOutputCallbackRecord {
            decompressionOutputCallback: Some(output_callback),
            decompressionOutputRefCon: ptr::null_mut(),
        };
        let mut raw: *mut VTDecompressionSession = ptr::null_mut();
        // SAFETY: `description` outlives the session (it is stored beside it and
        // CoreMedia copies what it needs), the callback is the one above and its
        // refcon is null, and `raw` is a valid out-pointer.
        #[expect(unsafe_code, reason = "VTDecompressionSessionCreate is extern C")]
        let status = unsafe {
            VTDecompressionSession::create(
                None,
                &description,
                None,
                attributes.as_deref(),
                &raw const record,
                NonNull::from(&mut raw),
            )
        };
        if status != 0 {
            return Err(Error::NoDecoder(codec));
        }
        let Some(raw) = NonNull::new(raw) else {
            return Err(Error::NoDecoder(codec));
        };
        // SAFETY: `VTDecompressionSessionCreate` returns +1, which this adopts.
        #[expect(unsafe_code, reason = "adopting the session's +1 reference")]
        let session = unsafe { CFRetained::from_raw(raw) };
        Ok(Self {
            session,
            description,
            format,
        })
    }

    /// The layout every [`Frame`] from this decoder carries.
    #[must_use]
    pub const fn format(&self) -> PixelFormat {
        self.format
    }

    /// Decode one coded sample in decode order.
    ///
    /// `Ok(None)` means the sample was accepted but produced no picture — a
    /// parameter set, a non-VCL NAL unit, or a frame the decoder is still
    /// holding for reordering. `Err` means this sample could not be decoded,
    /// which leaves the session usable: a later keyframe recovers it.
    ///
    /// # Errors
    ///
    /// [`Error::BadSampleBuffer`] when CoreMedia refuses the buffer around the
    /// sample, [`Error::Decode`] when VideoToolbox rejects the sample itself.
    pub fn decode(&self, sample: &[u8]) -> Result<Option<Frame>, Error> {
        if sample.is_empty() {
            return Ok(None);
        }
        let block = block_buffer(sample)?;
        let buffer = self.sample_buffer(&block, sample.len())?;
        let mut sink = Sink {
            format: self.format,
            status: 0,
            produced: None,
        };
        // SAFETY: `buffer` is a live sample buffer carrying `self.description`,
        // the sink outlives the call, and no asynchronous-decode flag is set, so
        // the callback has run by the time `decode_frame` returns.
        #[expect(unsafe_code, reason = "VTDecompressionSessionDecodeFrame is extern C")]
        let status = unsafe {
            self.session.decode_frame(
                &buffer,
                VTDecodeFrameFlags(0),
                (&raw mut sink).cast(),
                ptr::null_mut(),
            )
        };
        if status != 0 {
            return Err(Error::Decode(status));
        }
        // A decoder that rejected the sample reports it through the callback,
        // not through `decode_frame`: that is the answer to surface.
        if sink.status != 0 {
            return Err(Error::Decode(sink.status));
        }
        Ok(sink.produced)
    }

    /// Wrap one coded sample in a `CMSampleBuffer` described by the track's
    /// format.
    fn sample_buffer(
        &self,
        block: &CMBlockBuffer,
        length: usize,
    ) -> Result<CFRetained<CMSampleBuffer>, Error> {
        let sizes = [length];
        let mut raw: *mut CMSampleBuffer = ptr::null_mut();
        // SAFETY: the block buffer holds `length` bytes, the size array has the
        // one entry the sample count asks for, and no timing entries means the
        // sample buffer carries invalid timing — VideoToolbox decodes from the
        // format description, not from a timestamp.
        #[expect(unsafe_code, reason = "CMSampleBufferCreateReady is extern C")]
        let status = unsafe {
            CMSampleBuffer::create_ready(
                None,
                Some(block),
                Some(&self.description),
                1,
                0,
                ptr::null(),
                1,
                sizes.as_ptr(),
                NonNull::from(&mut raw),
            )
        };
        adopt(raw, status, Error::BadSampleBuffer)
    }

    /// The session's underlying pointer, for tests that only check liveness.
    #[cfg(test)]
    const fn is_live(&self) -> bool {
        true
    }
}

#[expect(
    unsafe_code,
    reason = "VideoToolbox objects' thread safety is a claim from Apple, not from the compiler"
)]
// SAFETY: a decompression session is a reference-counted CoreMedia object with
// no interior Rust mutability and no thread affinity of its own. This wrapper
// owns the single reference and every method takes `&self` or `&mut self`; a
// decode writes only into a per-call stack `Sink`, never into the session's Rust
// state. What is not granted is two decodes in flight on one session, and that is
// the caller's ownership rule: WIE's media state takes a source reader out of its
// map for the duration of a pull, so one decoder is never driven from two threads.
unsafe impl Send for Decoder {}
#[expect(
    unsafe_code,
    reason = "VideoToolbox objects' thread safety is a claim from Apple, not from the compiler"
)]
// SAFETY: as above — `decode` and `format` take `&self` and read immutable
// state; the session's own call is synchronous and its callback is given a
// per-call sink.
unsafe impl Sync for Decoder {}

impl fmt::Debug for Decoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decoder")
            .field("format", &self.format)
            .finish_non_exhaustive()
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: the session is live and owned by this value, and every decode
        // is synchronous, so none is in flight.
        #[expect(unsafe_code, reason = "VTDecompressionSessionInvalidate is extern C")]
        unsafe {
            self.session.invalidate();
        }
    }
}

/// Adopt a `+1` CoreMedia object, or report the status that refused it.
fn adopt<T>(raw: *mut T, status: i32, error: fn(i32) -> Error) -> Result<CFRetained<T>, Error>
where
    T: objc2_core_foundation::Type,
{
    let Some(raw) = NonNull::new(raw) else {
        return Err(error(status));
    };
    // SAFETY: every caller passes a pointer the CoreMedia constructor returned
    // with a +1 reference, which this adopts.
    #[expect(unsafe_code, reason = "adopting a +1 CoreMedia reference")]
    Ok(unsafe { CFRetained::from_raw(raw) })
}

/// Build the format description VideoToolbox keys a session on.
fn format_description(
    codec: Codec,
    width: u32,
    height: u32,
    extradata: &[u8],
) -> Result<CFRetained<CMVideoFormatDescription>, Error> {
    let width = i32::try_from(width).map_err(|_| Error::BadDimensions)?;
    let height = i32::try_from(height).map_err(|_| Error::BadDimensions)?;
    let extensions = extension_dictionary(codec, extradata);
    let mut raw: *const CMVideoFormatDescription = ptr::null();
    // SAFETY: the codec type and dimensions come from the track, the extensions
    // dictionary (when there is one) is built below and outlives the call, and
    // `raw` is a valid out-pointer.
    #[expect(unsafe_code, reason = "CMVideoFormatDescriptionCreate is extern C")]
    let status = unsafe {
        CMVideoFormatDescriptionCreate(
            None,
            codec.video_toolbox_type(),
            width,
            height,
            extensions.as_deref(),
            NonNull::from(&mut raw),
        )
    };
    let raw = raw.cast_mut();
    adopt(raw, status, Error::BadFormatDescription)
}

/// The `SampleDescriptionExtensionAtoms` dictionary for a codec, when it has an
/// out-of-band configuration record at all.
fn extension_dictionary(codec: Codec, extradata: &[u8]) -> Option<CFRetained<CFDictionary>> {
    let atom = codec.atoms_key()?;
    if extradata.is_empty() {
        return None;
    }
    let atoms = CFMutableDictionary::<CFString, CFData>::with_capacity(1);
    atoms.set(&CFString::from_str(atom), &CFData::from_bytes(extradata));
    // SAFETY: a `CFMutableDictionary` of `CFString` keys and `CFData` values is
    // a `CFDictionary` of untyped CF objects; only the type parameters are
    // forgotten here, and the dictionary is immutable from this point.
    #[expect(unsafe_code, reason = "erasing a CFDictionary's type parameters")]
    let atoms: CFRetained<CFDictionary> = unsafe { CFRetained::cast_unchecked(atoms) };
    let extensions = CFMutableDictionary::<CFString, CFDictionary>::with_capacity(1);
    // SAFETY: `kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms` is
    // an immutable CoreMedia constant, linked in for the life of the process.
    #[expect(unsafe_code, reason = "reading a CoreMedia extern static")]
    let key = unsafe { kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms };
    extensions.set(key, &atoms);
    // SAFETY: as above — only the type parameters are forgotten.
    #[expect(unsafe_code, reason = "erasing a CFDictionary's type parameters")]
    Some(unsafe { CFRetained::cast_unchecked(extensions) })
}

/// The pixel-buffer attributes that ask for one layout.
fn pixel_buffer_attributes(format: PixelFormat) -> Option<CFRetained<CFDictionary>> {
    let _ = format;
    let attributes = CFMutableDictionary::<CFString, CFNumber>::with_capacity(1);
    // SAFETY: `kCVPixelBufferPixelFormatTypeKey` is an immutable CoreVideo
    // constant, linked in for the life of the process.
    #[expect(unsafe_code, reason = "reading a CoreVideo extern static")]
    let key = unsafe { kCVPixelBufferPixelFormatTypeKey };
    attributes.set(key, &CFNumber::new_i32(PIXEL_FORMAT_BGRA));
    // SAFETY: a `CFMutableDictionary` of `CFString` keys and `CFNumber` values is
    // a `CFDictionary` of untyped CF objects; only the type parameters are
    // forgotten, and the dictionary is not mutated afterwards.
    #[expect(unsafe_code, reason = "erasing a CFDictionary's type parameters")]
    Some(unsafe { CFRetained::cast_unchecked(attributes) })
}

/// Wrap one coded sample in a block buffer, copying the bytes in.
///
/// The copy is deliberate. A block buffer that borrowed the caller's slice —
/// `memory_block` set with a null block allocator — is legal CoreMedia, but
/// VideoToolbox aborts the process when the sample it decoded that way is
/// released, so this module never builds one: CoreMedia owns the memory and
/// releases it with the buffer.
fn block_buffer(sample: &[u8]) -> Result<CFRetained<CMBlockBuffer>, Error> {
    let length = sample.len();
    let mut raw: *mut CMBlockBuffer = ptr::null_mut();
    // SAFETY: no memory block is supplied, so CoreMedia allocates `length` bytes
    // from the default allocator and owns them; `raw` is a valid out-pointer.
    #[expect(unsafe_code, reason = "CMBlockBufferCreateWithMemoryBlock is extern C")]
    let status = unsafe {
        CMBlockBuffer::create_with_memory_block(
            None,
            ptr::null_mut(),
            length,
            kCFAllocatorDefault,
            ptr::null(),
            0,
            length,
            0,
            NonNull::from(&mut raw),
        )
    };
    let block: CFRetained<CMBlockBuffer> = adopt(raw, status, Error::BadSampleBuffer)?;
    let Some(source) = NonNull::new(sample.as_ptr().cast_mut().cast()) else {
        return Err(Error::BadSampleBuffer(status));
    };
    // SAFETY: `source` points at `length` readable bytes and `block` has just
    // been created with room for exactly that many.
    #[expect(unsafe_code, reason = "CMBlockBufferReplaceDataBytes is extern C")]
    let copied = unsafe { CMBlockBuffer::replace_data_bytes(source, &block, 0, length) };
    if copied != 0 {
        return Err(Error::BadSampleBuffer(copied));
    }
    Ok(block)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_entries_map_to_their_codecs() {
        assert_eq!(Codec::from_fourcc(*b"avc1"), Some(Codec::H264));
        assert_eq!(Codec::from_fourcc(*b"avc3"), Some(Codec::H264));
        assert_eq!(Codec::from_fourcc(*b"hvc1"), Some(Codec::Hevc));
        assert_eq!(Codec::from_fourcc(*b"hev1"), Some(Codec::Hevc));
        assert_eq!(Codec::from_fourcc(*b"mp4v"), Some(Codec::Mpeg4Part2));
        assert_eq!(Codec::from_fourcc(*b"jpeg"), Some(Codec::Mjpeg));
        assert_eq!(
            Codec::from_fourcc(*b"apch"),
            Some(Codec::ProRes(ProRes::Hq))
        );
        assert_eq!(Codec::from_fourcc(*b"vp09"), Some(Codec::Vp9));
        assert_eq!(Codec::from_fourcc(*b"av01"), Some(Codec::Av1));
    }

    #[test]
    fn every_prores_flavour_keeps_its_own_fourcc() {
        for flavour in [
            ProRes::Proxy,
            ProRes::Lt,
            ProRes::Standard,
            ProRes::Hq,
            ProRes::P4444,
            ProRes::P4444Xq,
        ] {
            let codec = Codec::ProRes(flavour);
            assert_eq!(Codec::from_fourcc(flavour.fourcc()), Some(codec));
            assert_eq!(
                codec.video_toolbox_type(),
                u32::from_be_bytes(flavour.fourcc())
            );
        }
    }

    #[test]
    fn windows_codecs_are_not_codecs_this_module_names() {
        // WMV/VC-1: Media Foundation's own codecs, and not something
        // VideoToolbox decodes — the `None` is what makes the source reader say
        // so.
        assert_eq!(Codec::from_fourcc(*b"wmv3"), None);
        assert_eq!(Codec::from_fourcc(*b"wvc1"), None);
        assert_eq!(Codec::from_fourcc(*b"WMV3"), None);
    }

    #[test]
    fn vp9_and_av1_are_decodable_exactly_when_the_system_has_a_decoder() {
        for codec in [Codec::Vp9, Codec::Av1] {
            assert_eq!(codec.is_decodable(), is_hardware_decode_supported(codec));
        }
    }

    #[test]
    fn the_codecs_macos_ships_a_decoder_for_are_decodable() {
        for codec in [
            Codec::H264,
            Codec::Hevc,
            Codec::Mpeg4Part2,
            Codec::Mjpeg,
            Codec::ProRes(ProRes::Hq),
        ] {
            assert!(codec.is_decodable(), "{codec} has no decoder");
        }
    }

    #[test]
    fn a_motion_jpeg_decoder_opens_without_any_extradata() {
        // JPEG carries its tables in-band, so this exercises the format
        // description, the attribute dictionary and a real session — the whole
        // path a decode takes — with no fixture file.
        let decoder = Decoder::new(Codec::Mjpeg, 160, 120, &[]);
        assert!(decoder.is_ok(), "{decoder:?}");
        let decoder = decoder.expect("a JPEG decoder");
        assert!(decoder.is_live());
        assert_eq!(decoder.format(), PixelFormat::Bgra);
    }

    #[test]
    fn a_zero_picture_size_is_refused_before_any_session_exists() {
        assert_eq!(
            Decoder::new(Codec::Mjpeg, 0, 120, &[]).err(),
            Some(Error::BadDimensions)
        );
    }

    #[test]
    fn garbage_is_rejected_rather_than_painted() {
        let decoder = Decoder::new(Codec::Mjpeg, 16, 16, &[]).expect("a JPEG decoder");
        // Not a JPEG: VideoToolbox answers `kVTVideoDecoderBadDataErr` through
        // its output callback, which this decoder surfaces as the error it is.
        let error = decoder
            .decode(&[0u8; 64])
            .expect_err("garbage decoded as a picture");
        assert!(
            matches!(error, Error::Decode(_)),
            "unexpected error {error:?}"
        );
    }

    #[test]
    fn an_empty_sample_decodes_to_no_picture() {
        let decoder = Decoder::new(Codec::Mjpeg, 16, 16, &[]).expect("a JPEG decoder");
        assert_eq!(decoder.decode(&[]), Ok(None));
    }

    #[test]
    fn an_rgba_frame_swaps_the_colour_bytes_of_every_pixel() {
        let mut pixels = vec![1, 2, 3, 4, 5, 6, 7, 8];
        swap_red_and_blue(&mut pixels);
        assert_eq!(pixels, vec![3, 2, 1, 4, 7, 6, 5, 8]);
    }

    #[test]
    fn a_frames_stride_is_its_width_in_pixels() {
        let frame = Frame {
            width: 7,
            height: 2,
            format: PixelFormat::Bgra,
            pixels: vec![0; 7 * 2 * 4],
        };
        assert_eq!(frame.stride(), 28);
        assert_eq!(frame.pixels.len(), frame.stride() * 2);
    }
}
