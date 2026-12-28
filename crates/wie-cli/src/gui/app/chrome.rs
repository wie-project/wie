//! What a Mac app has and winit and muda offer no call for: the app's name, a
//! quit that asks first, menu tracking, and title bars.

use std::ffi::{CStr, c_void};
use std::sync::{Arc, OnceLock};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, Sel};
use objc2::{MainThreadMarker, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSAppearance, NSAppearanceCustomization,
    NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSApplication,
    NSApplicationDidChangeScreenParametersNotification, NSColor, NSMenu,
    NSMenuDidBeginTrackingNotification, NSMenuDidEndTrackingNotification, NSScreen, NSWindow,
    NSWindowButton, NSWindowStyleMask, NSWindowTitleVisibility,
};
use objc2_foundation::{
    NSDistributedNotificationCenter, NSMutableDictionary, NSNotification, NSNotificationCenter,
    NSNotificationName, NSPoint, NSString, NSUserDefaults,
};
use wie_runtime::host::{FrameStyle, WindowLook};
use winit::event_loop::EventLoopProxy;
use winit::window::Window;

use super::WieEvent;
use super::native_dialog::ns_window_of;

/// Name the app menu. An unbundled program has none to read a name from, but
/// AppKit takes what the main bundle's dictionary says when it starts, so this
/// comes before the event loop. The Dock keeps the name of the binary.
#[expect(unsafe_code)]
pub(super) fn set_app_name(name: &str) {
    let info =
        objc2_core_foundation::CFBundle::main_bundle().and_then(|bundle| bundle.info_dictionary());
    let Some(info) = info else {
        return;
    };
    let info: *const objc2_core_foundation::CFDictionary = &raw const *info;
    // SAFETY: Core Foundation's dictionaries are `NSDictionary` objects, and the
    // one it builds for the main bundle is mutable; nothing reads it yet, since
    // AppKit has not started. `info` is retained by the bundle.
    unsafe {
        let info = &*info.cast::<NSMutableDictionary<NSString, NSString>>();
        info.insert(
            &*NSString::from_str("CFBundleName"),
            &*NSString::from_str(name),
        );
    }
}

/// A window with a side below this, in points, is a tooltip or a short menu. The
/// system's corners would cut into its text.
const SMALL_WINDOW: f64 = 60.0;
const SMALL_RADIUS: f64 = 6.0;

/// Where a request to quit that did not come from the menu bar goes.
pub(super) static QUIT: OnceLock<EventLoopProxy<WieEvent>> = OnceLock::new();

/// `-applicationShouldTerminate:`: "Quit" in the Dock, a logout, another app.
/// AppKit would end the process here, with whatever the guest had not saved.
#[expect(unsafe_code)]
unsafe extern "C-unwind" fn should_terminate(
    _this: &AnyObject,
    _cmd: Sel,
    _app: *mut AnyObject,
) -> usize {
    const TERMINATE_CANCEL: usize = 0;
    if let Some(proxy) = QUIT.get() {
        drop(proxy.send_event(WieEvent::Quit));
    }
    TERMINATE_CANCEL
}

/// `-mouseDownCanMoveWindow`: the guest decides what its title bar does.
#[expect(unsafe_code)]
unsafe extern "C-unwind" fn never_moves_window(_this: &AnyObject, _cmd: Sel) -> Bool {
    Bool::NO
}

/// Add a method to a class of winit's that does not have it. The second call for
/// a class changes nothing.
#[expect(unsafe_code)]
fn add_method(class: &AnyClass, name: Sel, method: Imp, types: &CStr) {
    let class: *const AnyClass = class;
    // SAFETY: `types` describes `method`, both given by the two callers below,
    // and the class is registered: it has a live instance.
    let _ = unsafe { objc2::ffi::class_addMethod(class.cast_mut(), name, method, types.as_ptr()) };
}

/// Tell the guests whether macOS is dark, now and at every change.
#[expect(unsafe_code)]
fn follow_system_colors(proxy: EventLoopProxy<WieEvent>) {
    let update = || {
        let style = NSUserDefaults::standardUserDefaults()
            .stringForKey(&NSString::from_str("AppleInterfaceStyle"));
        wie_runtime::host::set_host_dark(style.is_some_and(|style| style.to_string() == "Dark"));
    };
    update();
    let block = RcBlock::new(move |_: std::ptr::NonNull<NSNotification>| {
        update();
        drop(proxy.send_event(WieEvent::ColorsChanged));
    });
    // SAFETY: as in `on_menu_tracking`; this centre posts on the main thread too.
    let token = unsafe {
        NSDistributedNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(&NSString::from_str(
                "AppleInterfaceThemeChangedNotification",
            )),
            None,
            None,
            &block,
        )
    };
    drop(token);
}

/// Report every change of the displays.
#[expect(unsafe_code)]
fn follow_displays(proxy: EventLoopProxy<WieEvent>) {
    let block = RcBlock::new(move |_: std::ptr::NonNull<NSNotification>| {
        drop(proxy.send_event(WieEvent::DisplaysChanged));
    });
    // SAFETY: as in `on_menu_tracking`; AppKit posts this on the main thread.
    let token = unsafe {
        NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(NSApplicationDidChangeScreenParametersNotification),
            None,
            None,
            &block,
        )
    };
    drop(token);
}

/// Set up what holds for the whole process. The event loop exists by now, and
/// with it winit's app delegate.
#[expect(unsafe_code)]
pub(super) fn install(proxy: &EventLoopProxy<WieEvent>) {
    let Some(marker) = MainThreadMarker::new() else {
        return;
    };
    // Windows tabs would add "Show Tab Bar" to the guest's View menu.
    NSWindow::setAllowsAutomaticWindowTabbing(false, marker);
    drop(QUIT.set(proxy.clone()));
    if let Some(delegate) = NSApplication::sharedApplication(marker).delegate() {
        let delegate: &AnyObject = delegate.as_ref();
        // SAFETY: only the type of the function pointer changes, to the untyped
        // one the runtime stores; it is called with the arguments named in the
        // type string, an `NSUInteger` answer for an object.
        let method = unsafe {
            std::mem::transmute::<
                unsafe extern "C-unwind" fn(&AnyObject, Sel, *mut AnyObject) -> usize,
                Imp,
            >(should_terminate)
        };
        add_method(
            delegate.class(),
            sel!(applicationShouldTerminate:),
            method,
            c"Q@:@",
        );
    }
    follow_system_colors(proxy.clone());
    follow_displays(proxy.clone());
    crate::gui::menu_bar::connect(proxy.clone());
}

/// Call `changed` with the menu when the user opens (`true`) or leaves a menu.
#[expect(unsafe_code)]
pub(crate) fn on_menu_tracking(changed: impl Fn(*mut c_void, bool) + Clone + 'static) {
    let observe =
        |name: &NSNotificationName, begins: bool| {
            let changed = changed.clone();
            let block = RcBlock::new(move |note: std::ptr::NonNull<NSNotification>| {
                // SAFETY: AppKit passes a live notification.
                let menu = unsafe { note.as_ref() }.object();
                if let Some(menu) = menu {
                    changed(Retained::as_ptr(&menu).cast_mut().cast(), begins);
                }
            });
            // SAFETY: with no queue the block runs where AppKit posts, which is the
            // main thread this is called on, so it need not be `Send`.
            let token =
                unsafe {
                    NSNotificationCenter::defaultCenter()
                        .addObserverForName_object_queue_usingBlock(Some(name), None, None, &block)
                };
            // The centre retains it until it is removed, which never happens.
            drop(token);
        };
    // SAFETY: AppKit's own notification names.
    unsafe {
        observe(NSMenuDidBeginTrackingNotification, true);
        observe(NSMenuDidEndTrackingNotification, false);
    }
}

/// Open `menu` (an `NSMenu`) at a guest screen position and wait until it closes.
#[expect(unsafe_code)]
pub(crate) fn pop_up_menu(menu: *mut c_void, (x, y): (i32, i32)) {
    let Some(marker) = MainThreadMarker::new() else {
        return;
    };
    // AppKit counts from the bottom of the first screen.
    let height = NSScreen::screens(marker)
        .firstObject()
        .map_or(0.0, |screen| screen.frame().size.height);
    let at = super::host_position(x, y);
    let location = NSPoint::new(at.x, height - at.y);
    // SAFETY: the caller's live `NSMenu`, on the main thread.
    let menu: &NSMenu = unsafe { &*menu.cast::<NSMenu>() };
    let _ = menu.popUpMenuPositioningItem_atLocation_inView(None, location, None);
}

/// Whether a panel or an alert waits for the user.
pub(super) fn asks_the_user() -> bool {
    MainThreadMarker::new().is_some_and(|marker| {
        NSApplication::sharedApplication(marker)
            .modalWindow()
            .is_some()
    })
}

/// The program did not react to a quit: offer to stop it. Runs after the event
/// loop has finished with the current event, because the alert has its own loop.
pub(super) fn offer_force_quit(name: String, proxy: EventLoopProxy<WieEvent>) {
    dispatch2::DispatchQueue::main().exec_async(move || {
        let Some(marker) = MainThreadMarker::new() else {
            return;
        };
        let force = if let Some(answer) = crate::gui::file_dialog::next_scripted_answer() {
            answer == "Force Quit"
        } else {
            let alert = NSAlert::new(marker);
            alert.setAlertStyle(NSAlertStyle::Warning);
            alert.setMessageText(&NSString::from_str(&format!("{name} is not responding.")));
            alert.setInformativeText(&NSString::from_str(
                "If you force it to quit, you lose any unsaved changes.",
            ));
            for label in ["Wait", "Force Quit"] {
                drop(alert.addButtonWithTitle(&NSString::from_str(label)));
            }
            alert.runModal() == NSAlertFirstButtonReturn + 1
        };
        drop(proxy.send_event(if force {
            WieEvent::ForceQuit
        } else {
            WieEvent::KeepWaiting
        }));
    });
}

/// Where the mouse pointer is in a window's content, from its top left.
pub(super) fn pointer_in(window: &Arc<Window>) -> Option<(i32, i32)> {
    let ns_window = ns_window_of(window)?;
    let at = ns_window.mouseLocationOutsideOfEventStream();
    let height = ns_window.contentView()?.frame().size.height;
    let scale = wie_runtime::host::host_scale();
    Some(((at.x * scale) as i32, ((height - at.y) * scale) as i32))
}

/// Give a host window the title bar its guest asked for.
///
/// A guest that draws its own caption gets the hidden style: rounded corners and
/// the system shadow, with nothing over its content. Any other title bar is
/// light unless the guest says otherwise, as on Windows: a light app under a dark
/// bar looks broken.
#[expect(unsafe_code)]
pub(super) fn style_title_bar(window: &Arc<Window>, frame: FrameStyle, look: WindowLook) {
    if !frame.is_titled() {
        return;
    }
    let Some(ns_window) = ns_window_of(window) else {
        return;
    };
    let mut mask = ns_window.styleMask();
    mask.set(NSWindowStyleMask::FullSizeContentView, frame.own_caption);
    if mask != ns_window.styleMask() {
        ns_window.setStyleMask(mask);
    }
    ns_window.setTitlebarAppearsTransparent(frame.own_caption || look.caption.is_some());
    ns_window.setTitleVisibility(if frame.own_caption {
        NSWindowTitleVisibility::Hidden
    } else {
        NSWindowTitleVisibility::Visible
    });
    for button in [
        NSWindowButton::CloseButton,
        NSWindowButton::MiniaturizeButton,
        NSWindowButton::ZoomButton,
    ] {
        if let Some(button) = ns_window.standardWindowButton(button) {
            button.setHidden(frame.own_caption);
        }
    }
    let dark = look.caption.map_or(look.dark, is_dark);
    // SAFETY: AppKit's own appearance names.
    let appearance = unsafe {
        NSAppearance::appearanceNamed(if dark {
            NSAppearanceNameDarkAqua
        } else {
            NSAppearanceNameAqua
        })
    };
    ns_window.setAppearance(appearance.as_deref());
    if let Some((red, green, blue)) = look.caption {
        let part = |value: u8| f64::from(value) / 255.0;
        ns_window.setBackgroundColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
            part(red),
            part(green),
            part(blue),
            1.0,
        )));
    }
    if let Some(view) = ns_window.contentView() {
        let view: &AnyObject = view.as_ref();
        // SAFETY: as in `install`; a `BOOL` answer and no argument.
        let method = unsafe {
            std::mem::transmute::<unsafe extern "C-unwind" fn(&AnyObject, Sel) -> Bool, Imp>(
                never_moves_window,
            )
        };
        add_method(view.class(), sel!(mouseDownCanMoveWindow), method, c"B@:");
    }
}

/// Round the corners of a window that has no title bar, which AppKit leaves
/// square. A titled one is rounded by the system, and a fullscreen surface has
/// the corners of the display.
pub(super) fn round_corners(window: &Arc<Window>, frame: FrameStyle, fullscreen: bool) {
    let Some(ns_window) = ns_window_of(window) else {
        return;
    };
    let Some(view) = ns_window.contentView() else {
        return;
    };
    let size = view.bounds().size;
    let radius = if fullscreen || frame.is_titled() {
        0.0
    } else if size.width.min(size.height) < SMALL_WINDOW {
        SMALL_RADIUS
    } else if objc2::available!(macos = 26.0) {
        16.0
    } else {
        10.0
    };
    view.setWantsLayer(true);
    let Some(layer) = view.layer() else {
        return;
    };
    if layer.cornerRadius() == radius {
        return;
    }
    layer.setCornerRadius(radius);
    layer.setMasksToBounds(radius > 0.0);
    if radius > 0.0 {
        // What the corners leave free shows the desktop.
        ns_window.setOpaque(false);
        ns_window.setBackgroundColor(Some(&NSColor::clearColor()));
        // The shadow follows the shape, which AppKit worked out before.
        ns_window.invalidateShadow();
    } else {
        ns_window.setOpaque(true);
        ns_window.setBackgroundColor(Some(&NSColor::windowBackgroundColor()));
    }
}

/// Whether white text reads better on it (relative luminance below half).
fn is_dark((red, green, blue): (u8, u8, u8)) -> bool {
    u32::from(red) * 299 + u32::from(green) * 587 + u32::from(blue) * 114 < 128_000
}

#[cfg(test)]
mod tests {
    use super::is_dark;

    #[test]
    fn the_title_contrasts_with_its_bar() {
        assert!(is_dark((0x1F, 0x1F, 0x1F)));
        assert!(is_dark((0, 0x67, 0xC0)), "the Windows accent blue");
        assert!(!is_dark((0xF3, 0xF3, 0xF3)));
    }
}
