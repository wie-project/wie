//! What a program shows outside its windows: icons in the menu bar, a bar on
//! the Dock icon, notifications.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::process::{Command, Stdio};

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSBeep, NSBox, NSBoxType, NSColor, NSEventMask, NSEventModifierFlags,
    NSEventType, NSImage, NSImageView, NSRequestUserAttentionType, NSScreen, NSStatusBar,
    NSStatusBarButton, NSStatusItem, NSTitlePosition,
};
use objc2_foundation::{NSCopying, NSObject, NSPoint, NSRect, NSSize, NSString};
use wie_runtime::GuestHandle;
use wie_runtime::host::{DesktopRequest, Progress, TrayIcon, host_scale};

/// The height of a picture in the menu bar, in points.
const TRAY_SIDE: f64 = 18.0;

/// The kinds of click an icon can get.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Click {
    Left,
    Double,
    Right,
}

/// The messages Windows sends for `click` at a point of the screen, as wParam
/// and lParam of the icon's callback message.
fn click_messages(icon: &TrayIcon, click: Click, (x, y): (i32, i32)) -> Vec<(u64, u64)> {
    const NOTIFYICON_VERSION: u32 = 3;
    const NOTIFYICON_VERSION_4: u32 = 4;
    const WM_LBUTTONDOWN: u64 = 0x201;
    const WM_LBUTTONUP: u64 = 0x202;
    const WM_LBUTTONDBLCLK: u64 = 0x203;
    const WM_RBUTTONDOWN: u64 = 0x204;
    const WM_RBUTTONUP: u64 = 0x205;
    const WM_CONTEXTMENU: u64 = 0x7B;
    const NIN_SELECT: u64 = 0x400;
    let (mouse, selects) = match click {
        Click::Left => ([WM_LBUTTONDOWN, WM_LBUTTONUP], Some(NIN_SELECT)),
        Click::Double => ([WM_LBUTTONDBLCLK, WM_LBUTTONUP], None),
        Click::Right => ([WM_RBUTTONDOWN, WM_RBUTTONUP], Some(WM_CONTEXTMENU)),
    };
    let selects = selects.filter(|_| icon.version >= NOTIFYICON_VERSION);
    let word = |value: i32| u64::from(value as u16);
    mouse
        .into_iter()
        .chain(selects)
        .map(|event| {
            if icon.version >= NOTIFYICON_VERSION_4 {
                let id = u64::from(icon.id) & 0xffff;
                (word(x) | word(y) << 16, event | id << 16)
            } else {
                (u64::from(icon.id), event)
            }
        })
        .collect()
}

struct TrayIvars {
    handle: GuestHandle,
    icon: RefCell<TrayIcon>,
}

// SAFETY: `NSObject` may be subclassed, and the class has no `Drop`.
define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "WieTrayTarget"]
    #[ivars = TrayIvars]
    struct TrayTarget;

    impl TrayTarget {
        #[unsafe(method(clicked:))]
        fn clicked(&self, button: &NSStatusBarButton) {
            let marker = self.mtm();
            let event = NSApplication::sharedApplication(marker).currentEvent();
            let click = event.map_or(Click::Left, |event| {
                let kind = event.r#type();
                let control = event.modifierFlags().contains(NSEventModifierFlags::Control);
                if kind == NSEventType::RightMouseUp || control {
                    Click::Right
                } else if kind == NSEventType::LeftMouseUp && event.clickCount() == 2 {
                    Click::Double
                } else {
                    Click::Left
                }
            });
            // A menu the program opens here hangs from the menu bar.
            let height = NSScreen::screens(marker)
                .firstObject()
                .map_or(0.0, |screen| screen.frame().size.height);
            let corner = button.window().map_or(NSPoint::new(0.0, height), |window| {
                window.frame().origin
            });
            let guest = |length: f64| (length * host_scale()).round() as i32;
            let at = (guest(corner.x), guest(height - corner.y));

            let TrayIvars { handle, icon } = self.ivars();
            let icon = icon.borrow();
            handle.set_cursor_pos(at.0, at.1);
            for (wparam, lparam) in click_messages(&icon, click, at) {
                handle.post_message(icon.window.as_u64(), icon.callback, wparam, lparam);
            }
        }
    }
);

/// An icon in the menu bar; it goes with this value.
struct Item {
    item: Retained<NSStatusItem>,
    target: Retained<TrayTarget>,
}

impl Drop for Item {
    fn drop(&mut self) {
        NSStatusBar::systemStatusBar().removeStatusItem(&self.item);
    }
}

impl Item {
    #[expect(unsafe_code)]
    fn new(handle: &GuestHandle, marker: MainThreadMarker) -> Self {
        /// `NSVariableStatusItemLength`.
        const FITTING: f64 = -1.0;
        let target = TrayTarget::alloc(marker).set_ivars(TrayIvars {
            handle: handle.clone(),
            icon: RefCell::default(),
        });
        // SAFETY: `-init` of `NSObject`.
        let target: Retained<TrayTarget> = unsafe { msg_send![super(target), init] };
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(FITTING);
        if let Some(button) = item.button(marker) {
            let receiver: &AnyObject = target.as_ref();
            // SAFETY: the target has this method and lives as long as the item.
            unsafe {
                button.setTarget(Some(receiver));
                button.setAction(Some(sel!(clicked:)));
            }
            let _previous =
                button.sendActionOn(NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp);
        }
        Self { item, target }
    }

    fn show(&self, icon: TrayIcon, marker: MainThreadMarker) {
        let image = icon
            .icon
            .as_ref()
            .and_then(|icon| icon.pixels())
            .and_then(|pixels| crate::gui::identity::ns_image(&pixels))
            .or_else(|| application_icon(marker));
        if let Some(image) = &image {
            image.setSize(NSSize::new(TRAY_SIDE, TRAY_SIDE));
        }
        if let Some(button) = self.item.button(marker) {
            button.setImage(image.as_deref());
            let tip = (!icon.tip.is_empty()).then(|| NSString::from_str(&icon.tip));
            button.setToolTip(tip.as_deref());
        }
        self.item.setVisible(!icon.hidden);
        *self.target.ivars().icon.borrow_mut() = icon;
    }
}

/// A copy of the program's icon, to resize.
fn application_icon(marker: MainThreadMarker) -> Option<Retained<NSImage>> {
    let icon = NSApplication::sharedApplication(marker).applicationIconImage()?;
    Some(icon.copy())
}

/// A round-ended bar `inset` from the lower left corner of the Dock icon.
fn bar(
    inset: f64,
    width: f64,
    height: f64,
    color: &NSColor,
    marker: MainThreadMarker,
) -> Retained<NSBox> {
    let frame = NSRect::new(NSPoint::new(inset, inset), NSSize::new(width, height));
    let bar = NSBox::initWithFrame(NSBox::alloc(marker), frame);
    bar.setBoxType(NSBoxType::Custom);
    bar.setTitlePosition(NSTitlePosition::NoTitle);
    bar.setBorderWidth(0.0);
    bar.setCornerRadius(height / 2.0);
    bar.setFillColor(color);
    bar
}

/// The bar over the Dock icon.
fn show_progress(progress: Progress, marker: MainThreadMarker) {
    const TILE: f64 = 128.0;
    let tile = NSApplication::sharedApplication(marker).dockTile();
    let busy = progress == Progress::Busy;
    tile.setBadgeLabel(busy.then(|| NSString::from_str("…")).as_deref());
    let view = match (progress, application_icon(marker)) {
        (Progress::Done(done), Some(icon)) => {
            let view = NSImageView::imageViewWithImage(&icon, marker);
            icon.setSize(NSSize::new(TILE, TILE));
            view.setFrame(NSRect::new(NSPoint::ZERO, NSSize::new(TILE, TILE)));
            // Not an `NSProgressIndicator`: outside a window it draws no value.
            let track = NSColor::blackColor().colorWithAlphaComponent(0.6);
            view.addSubview(&bar(10.0, TILE - 20.0, 16.0, &track, marker));
            let filled = ((TILE - 24.0) * done).max(12.0);
            view.addSubview(&bar(12.0, filled, 12.0, &NSColor::whiteColor(), marker));
            Some(view)
        }
        _ => None,
    };
    tile.setContentView(view.as_deref().map(|view| &***view));
    tile.display();
}

/// Show a notification.
///
/// shortcut: it comes from "Script Editor", because macOS takes notifications
/// only from a bundled app; use `UNUserNotificationCenter` once `wie` is one.
fn notify(title: &str, text: &str) {
    let mut command = Command::new("/usr/bin/osascript");
    // The texts are arguments, never part of the script.
    for line in [
        "on run argv",
        "display notification (item 2 of argv) with title (item 1 of argv)",
        "end run",
    ] {
        let _ = command.args(["-e", line]);
    }
    let _ = command
        .args(["--", title, text])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Its end has to be waited for, and it takes a while.
    drop(std::thread::spawn(move || command.status()));
}

/// Everything the guest processes show outside their windows.
#[derive(Default)]
pub(super) struct Desktop {
    /// By process, window and id.
    tray: BTreeMap<(u32, u64, u32), Item>,
    /// The process whose bar the Dock icon has.
    progress: Option<u32>,
    attention: Option<isize>,
}

impl Desktop {
    /// Do what the process `pid` asked for. `name` heads a notification that has
    /// no title of its own.
    pub(super) fn serve(
        &mut self,
        pid: u32,
        handle: &GuestHandle,
        name: &str,
        program_dir: Option<&std::path::Path>,
    ) {
        let Some(marker) = MainThreadMarker::new() else {
            return;
        };
        for request in handle.take_desktop_requests() {
            tracing::info!(target: "wiegui", pid, ?request, "desktop");
            match request {
                DesktopRequest::Beep => NSBeep(),
                DesktopRequest::Attention { until_active } => {
                    self.end_attention(marker);
                    let kind = if until_active {
                        NSRequestUserAttentionType::CriticalRequest
                    } else {
                        NSRequestUserAttentionType::InformationalRequest
                    };
                    let app = NSApplication::sharedApplication(marker);
                    self.attention = Some(app.requestUserAttention(kind));
                }
                DesktopRequest::AttentionOver => self.end_attention(marker),
                DesktopRequest::Notification { title, text } => {
                    notify(if title.is_empty() { name } else { &title }, &text);
                }
                DesktopRequest::Tray(icon) => self
                    .tray
                    .entry((pid, icon.window.as_u64(), icon.id))
                    .or_insert_with(|| Item::new(handle, marker))
                    .show(icon, marker),
                DesktopRequest::TrayGone { window, id } => {
                    drop(self.tray.remove(&(pid, window.as_u64(), id)));
                }
                DesktopRequest::Progress(progress) => {
                    self.progress = (progress != Progress::None).then_some(pid);
                    show_progress(progress, marker);
                }
                DesktopRequest::RegisterUrlScheme { scheme } => {
                    if let (Some(applications), Some(dir)) =
                        (crate::commands::launcher::applications_dir(), program_dir)
                    {
                        match crate::commands::launcher::register_url_scheme(
                            &applications,
                            dir,
                            &scheme,
                        ) {
                            Ok(true) => tracing::info!(
                                target: "wiegui",
                                %scheme,
                                dir = %dir.display(),
                                "registered URL scheme on macOS application bundle"
                            ),
                            Ok(false) => {}
                            Err(error) => tracing::warn!(
                                target: "wiegui",
                                %scheme,
                                %error,
                                "failed to register URL scheme on macOS application bundle"
                            ),
                        }
                    }
                }
            }
        }
    }

    fn end_attention(&mut self, marker: MainThreadMarker) {
        if let Some(request) = self.attention.take() {
            NSApplication::sharedApplication(marker).cancelUserAttentionRequest(request);
        }
    }

    /// The process `pid` has ended.
    pub(super) fn forget(&mut self, pid: u32) {
        self.tray.retain(|&(owner, _, _), _| owner != pid);
        if self.progress == Some(pid)
            && let Some(marker) = MainThreadMarker::new()
        {
            self.progress = None;
            show_progress(Progress::None, marker);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_is_told_the_way_the_program_asked_for() {
        let mut icon = TrayIcon {
            id: 5,
            ..TrayIcon::default()
        };
        let at = (300, 24);
        assert_eq!(
            click_messages(&icon, Click::Left, at),
            [(5, 0x201), (5, 0x202)]
        );
        icon.version = 3;
        assert_eq!(
            click_messages(&icon, Click::Right, at),
            [(5, 0x204), (5, 0x205), (5, 0x7B)]
        );
        icon.version = 4;
        let place = 300 | 24 << 16;
        assert_eq!(
            click_messages(&icon, Click::Left, at),
            [
                (place, 5 << 16 | 0x201),
                (place, 5 << 16 | 0x202),
                (place, 5 << 16 | 0x400)
            ]
        );
        assert_eq!(
            click_messages(&icon, Click::Double, (-1, 24)),
            [(0x18_FFFF, 5 << 16 | 0x203), (0x18_FFFF, 5 << 16 | 0x202)]
        );
    }
}
