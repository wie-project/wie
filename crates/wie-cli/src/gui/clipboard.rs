//! The Mac's clipboard (`NSPasteboard`) for the guest's: see
//! [`wie_runtime::host::HostClipboard`].

use std::path::PathBuf;

use objc2::AnyThread;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardType,
    NSPasteboardTypeFileURL, NSPasteboardTypeHTML, NSPasteboardTypePNG, NSPasteboardTypeString,
    NSPasteboardTypeTIFF, NSPasteboardWriting,
};
use objc2_foundation::{NSArray, NSData, NSDictionary, NSString, NSURL};
use wie_runtime::host::{ClipItem, ClipKind, HostClipboard, set_host_clipboard};

/// Size of a `BITMAPFILEHEADER`: what a BMP file has before a packed DIB.
const FILE_HEADER: usize = 14;

struct MacClipboard {
    /// A pasteboard of its own, for tests; the general one otherwise.
    name: Option<String>,
}

/// Join the guest's clipboard with the Mac's.
pub(crate) fn connect() {
    let name = std::env::var("WIE_PASTEBOARD").ok();
    set_host_clipboard(Box::new(MacClipboard { name }));
}

impl MacClipboard {
    fn pasteboard(&self) -> Retained<NSPasteboard> {
        match &self.name {
            Some(name) => NSPasteboard::pasteboardWithName(&NSString::from_str(name)),
            None => NSPasteboard::generalPasteboard(),
        }
    }
}

/// The pasteboard types that carry `kind`, best first.
#[expect(unsafe_code)]
fn types_of(kind: ClipKind) -> Vec<&'static NSPasteboardType> {
    // SAFETY: AppKit's own constants, set before any code of the process runs.
    unsafe {
        match kind {
            ClipKind::Text => vec![NSPasteboardTypeString],
            ClipKind::Html => vec![NSPasteboardTypeHTML],
            ClipKind::Image => vec![NSPasteboardTypePNG, NSPasteboardTypeTIFF],
            ClipKind::Files => vec![NSPasteboardTypeFileURL],
        }
    }
}

impl HostClipboard for MacClipboard {
    fn change_count(&self) -> i64 {
        autoreleasepool(|_| i64::try_from(self.pasteboard().changeCount()).unwrap_or(0))
    }

    fn kinds(&self) -> Vec<ClipKind> {
        autoreleasepool(|_| {
            let Some(held) = self.pasteboard().types() else {
                return Vec::new();
            };
            let files = types_of(ClipKind::Files)
                .into_iter()
                .any(|it| held.containsObject(it));
            // The Finder adds the names as text and the icons as pictures.
            let wanted: &[ClipKind] = if files {
                &[ClipKind::Files]
            } else {
                &[ClipKind::Text, ClipKind::Html, ClipKind::Image]
            };
            let has = |kind: &ClipKind| {
                types_of(*kind)
                    .into_iter()
                    .any(|it| held.containsObject(it))
            };
            wanted.iter().copied().filter(has).collect()
        })
    }

    fn read(&self, kind: ClipKind) -> Option<ClipItem> {
        autoreleasepool(|_| {
            let board = self.pasteboard();
            let types = types_of(kind);
            let text = || board.stringForType(types.first()?).map(|it| it.to_string());
            match kind {
                ClipKind::Text => text().map(ClipItem::Text),
                ClipKind::Html => text().map(ClipItem::Html),
                ClipKind::Image => {
                    let data = types.iter().find_map(|it| board.dataForType(it))?;
                    dib_of(&data).map(ClipItem::Image)
                }
                ClipKind::Files => {
                    let url_type = types.first()?;
                    let items = board.pasteboardItems()?;
                    let paths = items.iter().filter_map(|item| {
                        let url = NSURL::URLWithString(&*item.stringForType(url_type)?)?;
                        // A `file:///.file/id=…` reference becomes a path.
                        Some(PathBuf::from(url.filePathURL()?.path()?.to_string()))
                    });
                    Some(ClipItem::Files(paths.collect()))
                }
            }
        })
    }

    fn write(&self, items: Vec<ClipItem>) -> i64 {
        autoreleasepool(|_| {
            let board = self.pasteboard();
            let _ = board.clearContents();
            // The files are the pasteboard's items; the rest joins the first.
            for item in &items {
                if let ClipItem::Files(paths) = item {
                    let urls: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = paths
                        .iter()
                        // A bottle given by a relative path has relative files.
                        .filter_map(|path| std::path::absolute(path).ok())
                        .filter_map(|path| Some(NSString::from_str(path.to_str()?)))
                        .map(|path| NSURL::fileURLWithPath(&path))
                        .map(ProtocolObject::from_retained)
                        .collect();
                    let _ = board.writeObjects(&NSArray::from_retained_slice(&urls));
                }
            }
            for item in &items {
                let (kind, text) = match item {
                    ClipItem::Text(text) => (ClipKind::Text, text),
                    ClipItem::Html(html) => (ClipKind::Html, html),
                    ClipItem::Image(dib) => {
                        if let (Some(png), Some(png_type)) =
                            (png_of(dib), types_of(ClipKind::Image).first())
                        {
                            let _ = board.setData_forType(Some(&png), png_type);
                        }
                        continue;
                    }
                    ClipItem::Files(_) => continue,
                };
                if let Some(text_type) = types_of(kind).first() {
                    let _ = board.setString_forType(&NSString::from_str(text), text_type);
                }
            }
            i64::try_from(board.changeCount()).unwrap_or(0)
        })
    }
}

#[expect(unsafe_code)]
fn convert(data: &NSData, to: NSBitmapImageFileType) -> Option<Retained<NSData>> {
    let image = NSBitmapImageRep::initWithData(NSBitmapImageRep::alloc(), data)?;
    // SAFETY: an empty dictionary has no value of a wrong type.
    unsafe { image.representationUsingType_properties(to, &NSDictionary::new()) }
}

/// A picture file as the packed DIB of `CF_DIB`: a BMP without its file header.
fn dib_of(data: &NSData) -> Option<Vec<u8>> {
    let bmp = convert(data, NSBitmapImageFileType::BMP)?.to_vec();
    let dib = bmp.get(FILE_HEADER..)?;
    let pixels = usize::try_from(dword(&bmp, 10)?).ok()?;
    // Readers take the pixels to start right after the header and colours.
    let start = pixels_offset(dib)?;
    let mut packed = dib.get(..start)?.to_vec();
    let pixels = bmp.get(pixels..)?;
    let height = dword(dib, 8)?.cast_signed();
    if height < 0 {
        // macOS starts with the top row, which not every Windows program reads.
        let rows = height.unsigned_abs();
        packed.get_mut(8..12)?.copy_from_slice(&rows.to_le_bytes());
        let row = pixels
            .len()
            .checked_div(usize::try_from(rows).ok()?)?
            .max(1);
        pixels
            .chunks_exact(row)
            .rev()
            .for_each(|row| packed.extend_from_slice(row));
    } else {
        packed.extend_from_slice(pixels);
    }
    Some(packed)
}

/// A packed DIB as a PNG file.
fn png_of(dib: &[u8]) -> Option<Retained<NSData>> {
    let pixels = pixels_offset(dib)?.checked_add(FILE_HEADER)?;
    let size = dib.len().checked_add(FILE_HEADER)?;
    let mut bmp = b"BM".to_vec();
    bmp.extend_from_slice(&u32::try_from(size).ok()?.to_le_bytes());
    bmp.extend_from_slice(&[0; 4]);
    bmp.extend_from_slice(&u32::try_from(pixels).ok()?.to_le_bytes());
    bmp.extend_from_slice(dib);
    convert(&NSData::with_bytes(&bmp), NSBitmapImageFileType::PNG)
}

fn dword(bytes: &[u8], at: usize) -> Option<u32> {
    let bytes = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

/// Where the pixels of a packed DIB start (`BITMAPINFOHEADER` and later): after
/// the header, the colour masks and the colour table.
fn pixels_offset(dib: &[u8]) -> Option<usize> {
    const BITMAPINFOHEADER: u32 = 40;
    const BI_BITFIELDS: u32 = 3;
    let header = dword(dib, 0)?;
    if header < BITMAPINFOHEADER {
        return None;
    }
    let depth = dword(dib, 12)? >> 16;
    // The longer headers have the masks inside.
    let masks = header == BITMAPINFOHEADER && dword(dib, 16)? == BI_BITFIELDS;
    let colours = match dword(dib, 32)? {
        0 if depth <= 8 => 1_u32.checked_shl(depth)?,
        used => used.min(256),
    };
    let bytes = header
        .checked_add(if masks { 12 } else { 0 })?
        .checked_add(colours.checked_mul(4)?)?;
    usize::try_from(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On a pasteboard of the test's own.
    #[test]
    fn what_is_written_is_read_back() {
        let clipboard = MacClipboard {
            name: Some(format!("wie-test-{}", std::process::id())),
        };
        // Two red pixels over two blue ones, 24-bit, rows padded to 8 bytes.
        let mut dib = Vec::new();
        for value in [40_u32, 2, 2, 1 | 24 << 16, 0, 16, 0, 0, 0, 0] {
            dib.extend_from_slice(&value.to_le_bytes());
        }
        dib.extend_from_slice(&[255, 0, 0, 255, 0, 0, 0, 0]);
        dib.extend_from_slice(&[0, 0, 255, 0, 0, 255, 0, 0]);

        let before = clipboard.change_count();
        let text = ClipItem::Text("é\n2".to_owned());
        let html = ClipItem::Html("<b>é</b>".to_owned());
        let count = clipboard.write(vec![text.clone(), html.clone(), ClipItem::Image(dib)]);
        assert_ne!(count, before);
        assert_eq!(count, clipboard.change_count());
        assert_eq!(
            clipboard.kinds(),
            [ClipKind::Text, ClipKind::Html, ClipKind::Image]
        );
        assert_eq!(clipboard.read(ClipKind::Text), Some(text));
        assert_eq!(clipboard.read(ClipKind::Html), Some(html));
        let Some(ClipItem::Image(read)) = clipboard.read(ClipKind::Image) else {
            panic!("no picture");
        };
        assert_eq!((dword(&read, 4), dword(&read, 8)), (Some(2), Some(2)));
        let depth = dword(&read, 12).map(|it| it >> 16);
        let pixels = pixels_offset(&read).expect("a header");
        let row = if depth == Some(24) { 8 } else { 2 * 4 };
        assert_eq!(
            read.len(),
            pixels + 2 * row,
            "nothing but the pixels follows"
        );
        assert_eq!(
            &read[pixels..pixels + 3],
            [255, 0, 0],
            "blue is at the bottom"
        );

        let files = ClipItem::Files(vec![PathBuf::from("/bin/ls"), PathBuf::from("/bin/ps")]);
        let _ = clipboard.write(vec![files.clone()]);
        assert_eq!(clipboard.kinds(), [ClipKind::Files]);
        assert_eq!(clipboard.read(ClipKind::Files), Some(files));
        let _ = clipboard.write(Vec::new());
    }

    #[test]
    fn pixels_follow_masks_and_colours() {
        let header = |size: u32, depth: u32, compression: u32, used: u32| {
            [size, 1, 1, 1 | depth << 16, compression, 0, 0, 0, used, 0]
                .iter()
                .flat_map(|it| it.to_le_bytes())
                .collect::<Vec<_>>()
        };
        assert_eq!(pixels_offset(&header(40, 24, 0, 0)), Some(40));
        assert_eq!(pixels_offset(&header(40, 32, 3, 0)), Some(52));
        assert_eq!(pixels_offset(&header(124, 32, 3, 0)), Some(124));
        assert_eq!(pixels_offset(&header(40, 8, 0, 0)), Some(40 + 1024));
        assert_eq!(pixels_offset(&header(40, 8, 0, 2)), Some(48));
        assert_eq!(pixels_offset(&header(12, 8, 0, 2)), None);
        assert_eq!(pixels_offset(&[]), None);
    }
}
