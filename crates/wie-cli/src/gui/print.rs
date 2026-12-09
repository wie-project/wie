//! Native printing integration (host side).
//!
//! The guest's own `comdlg32.dll` now owns the print *dialogs*, so what is left
//! on the host side is the print *job*: `gdi32!EndDoc` hands the finished pages
//! to the bridge registered here, which runs a real macOS `NSPrintOperation`.
//! The operation uses a fresh `NSPrintInfo` — the user picks the printer and
//! its options in the system print panel that the operation itself shows.
//!
//! Headless runs and `trace` register no bridge, so `EndDoc` keeps the
//! `WIE_PRINT_TO` BMP oracle instead of opening a print panel.

// Names the `define_class!` print-view definition needs at MODULE scope (the
// macro expands where it is invoked, not inside the bridge function): the
// class's ivars and method bodies name the AppKit/foundation types directly.
#[cfg(target_os = "macos")]
use objc2::rc::Retained;
#[cfg(target_os = "macos")]
use objc2::{DefinedClass, MainThreadOnly, define_class};
#[cfg(target_os = "macos")]
use objc2_app_kit::{NSImage, NSView};
#[cfg(target_os = "macos")]
use objc2_foundation::{NSPoint, NSRect, NSSize};

/// `EndDoc` handler returns the operation's success flag. Sessions that never
/// register a bridge keep the BMP oracle (headless runs, `trace`).
#[cfg(target_os = "macos")]
pub fn register_native_print_job_bridge(handle: &wie_runtime::GuestHandle) {
    handle.set_print_job_bridge(Box::new(run_native_print_job));
}

/// Run one native print operation from the EndDoc bridge callback.
///
/// Runs on the guest thread; [`dispatch2::run_on_main`] dispatches the
/// whole operation to the main thread's runloop (AppKit print APIs are
/// main-thread-only) and blocks until it finishes — the same mechanism the
/// print panel uses. The completed pages MOVE into NSImages, a minimal
/// multi-page print view ([`PrintPagesView`]) presents them to the
/// `NSPrintOperation` seeded with a fresh `NSPrintInfo`, and the operation
/// shows the system print panel so the user picks the printer and options.
#[cfg(target_os = "macos")]
#[expect(unsafe_code)]
fn run_native_print_job(request: wie_runtime::host::PrintJobRequest) -> bool {
    use dispatch2::run_on_main;
    use objc2::AnyThread;
    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2_app_kit::{
        NSBitmapFormat, NSBitmapImageRep, NSDeviceRGBColorSpace, NSImage, NSPrintCopies,
        NSPrintInfo, NSPrintOperation,
    };
    use objc2_foundation::{NSNumber, NSPoint, NSRect, NSSize, NSString};

    run_on_main(|mtm| {
        if request.pages.is_empty() {
            tracing::warn!("EndDoc: no pages to print");
            return false;
        }

        // A fresh NSPrintInfo: the system print panel the operation shows is
        // where the user picks the printer, the paper and the destination.
        //
        // Alloc + init: the standard pair (the object is owned by the
        // returned Retained).
        let print_info = NSPrintInfo::init(NSPrintInfo::alloc());
        // Seed the copies the guest requested. SAFETY: `NSPrintCopies` is the
        // documented key for the copies count and NSNumber the documented value
        // type.
        unsafe {
            print_info.dictionary().setObject_forKey(
                &NSNumber::new_u32(request.copies.max(1)),
                ProtocolObject::from_ref(NSPrintCopies),
            );
        }
        // The sheet size in points: the NSPrintInfo's paper (the system default
        // until the user picks another in the panel). Each page band is one
        // sheet; the raster content fills it (fit-to-page).
        let sheet = print_info.paperSize();
        let page_count = request.pages.len();

        // One NSImage per page: the 0RGB canvas pixels (MOVE — no copy) get
        // an opaque alpha byte in place, then land in an NSBitmapImageRep
        // whose format declares exactly that layout (see below), and the rep
        // is attached to an NSImage sized to the sheet.
        let mut images: Vec<Retained<NSImage>> = Vec::with_capacity(page_count);
        for page in request.pages {
            let width = usize::try_from(page.width).unwrap_or(0);
            let height = usize::try_from(page.height).unwrap_or(0);
            // SAFETY: the page was moved in, so the canvas is ours to mutate.
            // The 0RGB pixel becomes 0xAARRGGBB (opaque alpha).
            let mut pixels = page.pixels;
            for px in &mut pixels {
                *px |= 0xFF00_0000;
            }
            let Some(rep) = (unsafe {
                // SAFETY: init + the bitmap initializer (the standard
                // alloc/init pair). planes = NULL lets AppKit allocate the
                // pixel buffer; `bitmapData()` below returns it.
                NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bitmapFormat_bytesPerRow_bitsPerPixel(
                    NSBitmapImageRep::alloc(),
                    std::ptr::null_mut(),
                    width as objc2_foundation::NSInteger,
                    height as objc2_foundation::NSInteger,
                    8,
                    4,
                    true,
                    false,
                    NSDeviceRGBColorSpace,
                    // ThirtyTwoBitLittleEndian + AlphaFirst: each pixel is
                    // a native 32-bit LE word 0xAARRGGBB — byte layout
                    // [B,G,R,A] — exactly the 0xFFRRGGBB words above, so
                    // the copy below is a straight memcpy.
                    NSBitmapFormat::ThirtyTwoBitLittleEndian
                        .union(NSBitmapFormat::AlphaFirst)
                        .union(NSBitmapFormat::AlphaNonpremultiplied),
                    width.saturating_mul(4) as objc2_foundation::NSInteger,
                    32,
                )
            }) else {
                tracing::error!("EndDoc: NSBitmapImageRep allocation failed");
                return false;
            };
            // SAFETY: AppKit allocated the buffer (planes NULL) and
            // bitmapData: returns it; the copy fills exactly the declared
            // width×height×4 bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    pixels.as_ptr().cast::<u8>(),
                    rep.bitmapData(),
                    width.saturating_mul(height).saturating_mul(4),
                );
            }
            // initWithSize: is the standard NSImage initializer; the
            // size (in points) is the sheet, so the rep scales 1:1 onto it.
            let image = NSImage::initWithSize(NSImage::alloc(), sheet);
            // addRepresentation: attaches the rep (auto-deref to NSImageRep) to
            // the owned image.
            image.addRepresentation(&rep);
            images.push(image);
        }

        let view = PrintPagesView::new(mtm, sheet, images);
        // setFrame: is a plain property setter on the owned view; the
        // frame stacks the page bands vertically (AppKit's default non-flipped
        // coordinates are bottom-up, so band i sits at y = i × sheet height).
        view.setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(sheet.width, sheet.height * (page_count as f64)),
        ));

        // printOperationWithView:printInfo: is the standard AppKit print
        // constructor — it retains both the view and the print info for the
        // operation's lifetime.
        let operation = NSPrintOperation::printOperationWithView_printInfo(&view, &print_info);
        // setShowsPrintPanel: / setJobTitle: are plain property setters. The
        // panel already ran (PrintDlgW) — never re-show it.
        operation.setShowsPrintPanel(false);
        if !request.doc_name.is_empty() {
            // setJobTitle: is a plain property setter; the string is retained
            // by the operation.
            let title = NSString::from_str(&request.doc_name);
            operation.setJobTitle(Some(&title));
        }

        tracing::info!(
            target: "wiegui",
            pages = page_count,
            doc_name = request.doc_name,
            print_info_id = request.print_info_id,
            "EndDoc: native print operation running"
        );
        // runOperation: is the standard blocking print call; it returns whether
        // the print job completed successfully.
        operation.runOperation()
    })
}

/// One page (sheet) of the print document, for the print view's band layout.
///
/// Kept as a plain struct so the class ivars stay `Copy`-free and `Sized`:
/// the pages are stacked vertically in the (non-flipped) view, one sheet per
/// band, and `rectForPage:` returns the band for each page.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug)]
struct PrintSheet {
    /// The sheet size in points.
    size: NSSize,
}

/// The declared ivars of [`PrintPagesView`].
#[cfg(target_os = "macos")]
struct PrintPagesViewIvars {
    /// The sheet size in points (== the NSPrintInfo paper size).
    sheet: PrintSheet,
    /// One NSImage per page, in print order; page `i` is drawn into band `i`.
    images: Vec<Retained<NSImage>>,
}

// A minimal multi-page print view: one sheet-sized band per page.
//
// Implements the three `NSView`/`NSPrinting` hooks the print system needs:
// `knowsPageRange:` (1..N), `rectForPage:` (the page's band — pages are
// stacked vertically in the view, so each band is exactly the sheet rect),
// and `drawRect:` (draw page `i`'s image to fill the band). The frame is
// `N × sheet` tall; AppKit paginates it into one printed page per band.
//
// SAFETY:
// - The superclass NSView has no subclassing requirements.
// - MainThreadOnly matches the superclass's declared mutability.
// - `PrintPagesView` does not implement `Drop`.
#[cfg(target_os = "macos")]
define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "WiePrintPagesView"]
    #[ivars = PrintPagesViewIvars]
    struct PrintPagesView;

    impl PrintPagesView {
        #[unsafe(method(knowsPageRange:))]
        #[expect(unsafe_code)]
        fn knows_page_range(&self, range: objc2_foundation::NSRangePointer) -> bool {
            // SAFETY: AppKit hands a valid pointer to the range it wants
            // filled; the length is the page count (1-indexed range).
            unsafe {
                *range = objc2_foundation::NSRange::new(1, self.ivars().images.len());
            }
            true
        }

        #[unsafe(method(rectForPage:))]
        fn rect_for_page(&self, page: objc2_foundation::NSInteger) -> NSRect {
            let ivars = self.ivars();
            NSRect::new(
                NSPoint::new(0.0, (page - 1) as f64 * ivars.sheet.size.height),
                ivars.sheet.size,
            )
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, dirty_rect: NSRect) {
            let ivars = self.ivars();
            // The band whose y-range contains the dirty rect IS the page.
            let page = (dirty_rect.origin.y / ivars.sheet.size.height).floor() as usize;
            if let Some(image) = ivars.images.get(page) {
                // drawInRect: is a plain drawing call; self (and thus the
                // image) outlives the call — AppKit retains the view for the
                // whole print operation.
                image.drawInRect(NSRect::new(
                    NSPoint::new(0.0, dirty_rect.origin.y),
                    ivars.sheet.size,
                ));
            }
        }
    }
);

#[cfg(target_os = "macos")]
impl PrintPagesView {
    /// Allocate + initialize the print view with the given sheet and images.
    ///
    /// Runs on the main thread only (the caller passes its `MainThreadMarker`
    /// — the `MainThreadOnly` mutability forbids allocating on any other).
    #[expect(unsafe_code)]
    fn new(
        mtm: objc2::MainThreadMarker,
        sheet: NSSize,
        images: Vec<Retained<NSImage>>,
    ) -> Retained<Self> {
        use objc2::msg_send;
        let this = mtm.alloc::<Self>().set_ivars(PrintPagesViewIvars {
            sheet: PrintSheet { size: sheet },
            images,
        });
        // SAFETY: init is the standard NSView initializer (the canonical
        // alloc/init pair; the returned Retained owns the object). The frame
        // is set by the caller after construction.
        unsafe { msg_send![super(this), init] }
    }
}
