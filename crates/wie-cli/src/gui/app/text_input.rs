//! Accents, the emoji panel and the input methods for Chinese, Japanese and
//! Korean.
//!
//! winit passes on what the input method composes, but not text that replaces what
//! was typed (the accents of a held key) nor text that comes from no key (the emoji
//! panel). Its view class gets both here.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use objc2::runtime::{AnyObject, Bool, Imp, Sel};
use objc2::{MainThreadMarker, msg_send, sel};
use objc2_app_kit::{NSApplication, NSEventType};
use objc2_foundation::{NSNotFound, NSRange, NSString};
use wie_runtime::host::Composition;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::{Ime, KeyEvent};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::WindowId;

use super::chrome::QUIT;
use super::native_dialog::ns_window_of;
use super::{WieApp, WieEvent};
use crate::gui::input;

const VK_BACK: u16 = 0x08;

/// What the focused window was last told.
#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
pub(super) struct TextInputState {
    window: Option<WindowId>,
    allowed: bool,
    caret: Option<(i32, i32, i32)>,
    /// The guest was told that a composition started.
    composing: bool,
    /// The composed text is gone; whether for good shows in the events that follow.
    emptied: bool,
}

impl WieApp {
    /// Keep macOS informed of whether the guest edits text, and where.
    pub(super) fn sync_text_input(&mut self) {
        if self.text_input.emptied
            && let Some(window) = self.focused_window
        {
            self.compose(window, Composition::default(), true);
        }
        let Some((id, rt)) = self
            .focused_window
            .and_then(|id| Some((id, self.windows.get(&id)?)))
        else {
            return;
        };
        let hwnd = rt.hwnd.as_u64();
        let Some(handle) = self.handle.as_ref() else {
            return;
        };
        let Some(input) = handle.text_input(hwnd) else {
            return;
        };
        // A game must keep its raw keys, and draws with the GPU; an editor that
        // does so too gives its window an input context.
        let allowed = input.wanted.unwrap_or_else(|| !handle.gpu_class(hwnd));
        let new_window = self.text_input.window != Some(id);
        if new_window || self.text_input.allowed != allowed {
            take_over_text(&rt.window);
            rt.window.set_ime_allowed(allowed);
        }
        if let Some((x, y, height)) = input.caret
            && (new_window || self.text_input.caret != input.caret)
        {
            rt.window
                .set_ime_cursor_area(LogicalPosition::new(x, y), LogicalSize::new(1, height));
        }
        ACCENTS.store(allowed && input.caret.is_some(), Ordering::Relaxed);
        self.text_input = TextInputState {
            window: Some(id),
            allowed,
            caret: input.caret,
            ..self.text_input
        };
    }

    pub(super) fn input_method(&mut self, window: WindowId, event: &Ime) {
        match event {
            Ime::Enabled => {}
            Ime::Preedit(text, _) if text.is_empty() => {
                self.text_input.emptied = self.text_input.composing;
            }
            Ime::Preedit(text, cursor) => {
                let cursor = cursor.unwrap_or((text.len(), text.len()));
                self.compose(
                    window,
                    Composition {
                        text: text.clone(),
                        cursor,
                        result: String::new(),
                    },
                    false,
                );
            }
            Ime::Commit(text) => self.commit(window, text),
            Ime::Disabled => {
                if self.text_input.composing {
                    self.compose(window, Composition::default(), true);
                }
            }
        }
    }

    /// Text that comes from no key, in place of the last `replace` characters.
    pub(super) fn type_text(&mut self, text: &str, replace: usize) {
        let (Some(window), Some(handle)) = (self.focused_window, self.handle.as_ref()) else {
            return;
        };
        if let Some(hwnd) = handle.focus_window() {
            let vk = u64::from(VK_BACK);
            for _ in 0..replace {
                for (message, pressed) in [(input::WM_KEYDOWN, true), (input::WM_KEYUP, false)] {
                    let lparam = input::key_lparam(VK_BACK, wie_runtime::Side::Right, pressed);
                    handle.post_message(hwnd, message, vk, lparam);
                    if pressed {
                        handle.post_message(hwnd, input::WM_CHAR, vk, lparam);
                    }
                }
            }
        }
        self.commit(window, text);
    }

    fn commit(&mut self, window: WindowId, text: &str) {
        let composition = Composition {
            result: text.to_owned(),
            ..Composition::default()
        };
        self.compose(window, composition, true);
    }

    fn compose(&mut self, window: WindowId, composition: Composition, end: bool) {
        let (Some(handle), Some(rt)) = (self.handle.as_ref(), self.windows.get(&window)) else {
            return;
        };
        let hwnd = handle.focus_window().unwrap_or(rt.hwnd.as_u64());
        if !self.text_input.composing {
            handle.post_message(hwnd, input::WM_IME_STARTCOMPOSITION, 0, 0);
        }
        handle.post_composition(hwnd, composition);
        if end {
            handle.post_message(hwnd, input::WM_IME_ENDCOMPOSITION, 0, 0);
        }
        self.text_input.composing = !end;
        self.text_input.emptied = false;
    }
}

/// A caret is on screen, so a held key offers its accents. Without one it repeats:
/// a game with an input context, like those of SDL, must not get the menu.
static ACCENTS: AtomicBool = AtomicBool::new(false);
/// The key being handled reached the view as text or as a command.
static ARRIVED: AtomicBool = AtomicBool::new(false);

/// Whether macOS used a key press for the accent menu. winit reports it all the
/// same.
pub(super) fn was_taken(event: &KeyEvent, modifiers: ModifiersState) -> bool {
    let arrived = ARRIVED.swap(false, Ordering::Relaxed);
    let steers_menu = event.text.is_some()
        || matches!(
            event.physical_key,
            PhysicalKey::Code(
                KeyCode::ArrowLeft | KeyCode::ArrowRight | KeyCode::ArrowUp | KeyCode::ArrowDown
            )
        );
    ACCENTS.load(Ordering::Relaxed)
        && !arrived
        && steers_menu
        && !modifiers.intersects(ModifiersState::CONTROL | ModifiersState::SUPER)
}

type Insert = unsafe extern "C-unwind" fn(&AnyObject, Sel, *mut AnyObject, NSRange);
type Command = unsafe extern "C-unwind" fn(&AnyObject, Sel, Sel);
type Selected = unsafe extern "C-unwind" fn(&AnyObject, Sel) -> NSRange;

/// winit's own `-insertText:replacementRange:` and `-doCommandBySelector:`.
static WINIT: OnceLock<(Option<Imp>, Option<Imp>)> = OnceLock::new();

/// Replace the text methods of winit's view, once.
#[expect(unsafe_code)]
fn take_over_text(window: &std::sync::Arc<winit::window::Window>) {
    let Some(view) = ns_window_of(window).and_then(|window| window.contentView()) else {
        return;
    };
    let view: &AnyObject = view.as_ref();
    let _ = WINIT.get_or_init(|| {
        let class = std::ptr::from_ref(view.class()).cast_mut();
        // SAFETY: the class is winit's, registered and in use, and each function
        // has the signature its type string gives, which is the one of the method
        // it stands in for. Only the pointers' static types change.
        unsafe {
            let insert = std::mem::transmute::<Insert, Imp>(insert_text);
            let command = std::mem::transmute::<Command, Imp>(do_command);
            let selected = std::mem::transmute::<Selected, Imp>(selected_range);
            let replace = |name: Sel, method: Imp, types: &std::ffi::CStr| {
                objc2::ffi::class_replaceMethod(class, name, method, types.as_ptr())
            };
            let _ = replace(sel!(selectedRange), selected, c"{_NSRange=QQ}@:");
            (
                replace(
                    sel!(insertText:replacementRange:),
                    insert,
                    c"v@:@{_NSRange=QQ}",
                ),
                replace(sel!(doCommandBySelector:), command, c"v@::"),
            )
        }
    });
}

#[expect(unsafe_code)]
fn has_marked_text(view: &AnyObject) -> bool {
    // SAFETY: `NSTextInputClient`'s method, which winit's view has.
    let marked: Bool = unsafe { msg_send![view, hasMarkedText] };
    marked.as_bool()
}

/// Nothing to replace before the caret means no accent menu, so claim one
/// character.
#[expect(unsafe_code)]
unsafe extern "C-unwind" fn selected_range(view: &AnyObject, _cmd: Sel) -> NSRange {
    if ACCENTS.load(Ordering::Relaxed) && !has_marked_text(view) {
        NSRange::new(1, 0)
    } else {
        NSRange::new(usize::try_from(NSNotFound).unwrap_or(usize::MAX), 0)
    }
}

#[expect(unsafe_code)]
unsafe extern "C-unwind" fn do_command(view: &AnyObject, cmd: Sel, command: Sel) {
    ARRIVED.store(true, Ordering::Relaxed);
    if let Some((_, Some(winit))) = WINIT.get() {
        // SAFETY: the method this one replaced, with its own arguments.
        unsafe { std::mem::transmute::<Imp, Command>(*winit)(view, cmd, command) }
    }
}

#[expect(unsafe_code)]
unsafe extern "C-unwind" fn insert_text(
    view: &AnyObject,
    cmd: Sel,
    text: *mut AnyObject,
    range: NSRange,
) {
    let replaces = usize::try_from(NSNotFound) != Ok(range.location) && range.length > 0;
    let from_key = MainThreadMarker::new()
        .and_then(|marker| NSApplication::sharedApplication(marker).currentEvent())
        .is_some_and(|event| event.r#type() == NSEventType::KeyDown);
    if has_marked_text(view) || (from_key && !replaces) {
        ARRIVED.store(true, Ordering::Relaxed);
        if let Some((Some(winit), _)) = WINIT.get() {
            // SAFETY: as in `do_command`.
            unsafe { std::mem::transmute::<Imp, Insert>(*winit)(view, cmd, text, range) }
        }
        return;
    }
    // SAFETY: AppKit passes a live `NSString` or `NSAttributedString`.
    let text = unsafe {
        let attributed: Bool = msg_send![text, isKindOfClass: objc2::class!(NSAttributedString)];
        let text: *mut NSString = if attributed.as_bool() {
            msg_send![text, string]
        } else {
            text.cast()
        };
        text.as_ref().map(ToString::to_string)
    };
    if let (Some(text), Some(proxy)) = (text, QUIT.get()) {
        let replace = if replaces { range.length } else { 0 };
        drop(proxy.send_event(WieEvent::Typed { text, replace }));
    }
}
