//! What a program asks of the desktop around its windows: icons in the
//! notification area, notifications, progress on its taskbar button, attention,
//! and the system beep. The host shows them in the menu bar and the Dock.

use std::sync::Arc;

use anyhow::Result;
use foldhash::HashMap;

use crate::capability::PresentAccess;
use crate::fake_va::EXT_COM_SHELL_BASE;
use crate::guest_memory::{read_bytes, read_u32, read_u64, write_u64};
use crate::guest_string::{read_ansi_lossy, read_utf16_lossy};
use crate::handles::Hwnd;
use crate::host_com::{
    ComRefCounter, IID_ICLASSFACTORY, IID_IUNKNOWN, alloc_ext_com_object, guid, parse_com_slot,
};
use crate::user32::icons::Icon;
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

/// One thing for the host to do.
#[derive(Debug, Clone, PartialEq)]
pub enum DesktopRequest {
    Beep,
    /// Bounce the Dock icon, once or until the user comes to the program.
    Attention {
        until_active: bool,
    },
    AttentionOver,
    Notification {
        title: String,
        text: String,
    },
    /// Show this icon, or replace the one with the same window and id.
    Tray(TrayIcon),
    TrayGone {
        window: Hwnd,
        id: u32,
    },
    Progress(Progress),
    /// The guest registered a custom URL protocol (e.g. `x-github-desktop-auth`)
    /// under `HKCU\Software\Classes\<scheme>`.
    RegisterUrlScheme {
        scheme: String,
    },
}

/// The bar on the taskbar button.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Progress {
    None,
    /// Busy for an unknown time.
    Busy,
    /// From 0 to 1.
    Done(f64),
}

/// An icon in the notification area.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TrayIcon {
    pub window: Hwnd,
    pub id: u32,
    /// The message the window gets for a click, 0 for none.
    pub callback: u32,
    /// `NOTIFYICON_VERSION*`, which decides what the message carries.
    pub version: u32,
    /// `None` when its picture is unknown.
    pub icon: Option<Arc<Icon>>,
    pub tip: String,
    pub hidden: bool,
}

/// What the program has on the desktop now.
#[derive(Debug, Clone, Default)]
pub struct DesktopState {
    tray: Vec<TrayIcon>,
    /// `TBPFLAG` of the taskbar button.
    progress: u32,
    done: f64,
    /// The live `ITaskbarList` objects and their class factories.
    objects: HashMap<u64, ComRefCounter>,
    /// Process-wide AppUserModelID set via `SetCurrentProcessExplicitAppUserModelID`.
    pub(crate) app_user_model_id: Option<String>,
}

fn request(state: &mut WinApiState, request: DesktopRequest) {
    state.present().channel.push_desktop_request(request);
    state.wake_presenter();
}

/// Internal message posted to the primary thread when the macOS host receives
/// a custom URL callback (`kAEGetURL`) for this app.
pub const DELIVER_URL_MESSAGE: u32 = 0x7FFE;

static PENDING_URLS: std::sync::OnceLock<std::sync::Mutex<std::collections::VecDeque<String>>> =
    std::sync::OnceLock::new();

/// Queue a custom-scheme URL received from macOS so `DispatchMessage` delivers
/// it to the guest's `ProcessSingleton` window via `WM_COPYDATA`.
pub fn queue_open_url(url: String) {
    let queue = PENDING_URLS.get_or_init(Default::default);
    if let Ok(mut guard) = queue.lock() {
        guard.push_back(url);
    }
}

/// Pop the next queued custom-scheme URL for delivery on the guest thread.
pub(crate) fn take_open_url() -> Option<String> {
    PENDING_URLS
        .get()?
        .lock()
        .ok()
        .and_then(|mut guard| guard.pop_front())
}

/// Ask the host to register `scheme` (e.g. `x-github-desktop-auth`) on the
/// macOS application bundle for this guest.
pub(crate) fn notify_url_scheme(state: &mut WinApiState, scheme: String) {
    request(state, DesktopRequest::RegisterUrlScheme { scheme });
}

/// Forward a WinRT toast notification to the host desktop notification center.
pub(crate) fn notify_toast(state: &mut WinApiState, title: String, text: String) {
    request(state, DesktopRequest::Notification { title, text });
}

/// The two layouts of `NOTIFYICONDATA`: where the fields after the tip are.
struct Layout {
    state: u64,
    info: u64,
    version: u64,
    title: u64,
    /// Up to and including the balloon.
    size: u32,
}

const WIDE: Layout = Layout {
    state: 296,
    info: 304,
    version: 816,
    title: 820,
    size: 952,
};
const ANSI: Layout = Layout {
    state: 168,
    info: 176,
    version: 432,
    title: 436,
    size: 504,
};
/// The fields both layouts begin with.
const WINDOW: u64 = 8;
const ID: u64 = 16;
const FLAGS: u64 = 20;
const CALLBACK: u64 = 24;
const ICON: u64 = 32;
const TIP: u64 = 40;

fn text(ctx: &mut HandlerContext<'_>, at: u64, units: usize, wide: bool) -> Result<String> {
    if wide {
        read_utf16_lossy(ctx.engine, at, units)
    } else {
        read_ansi_lossy(ctx.engine, at, units)
    }
}

/// Handles `SHELL32.dll!Shell_NotifyIcon(message, data)`.
///
/// shortcut: an icon named only by its `guidItem` is not found again; key by
/// the GUID when a program leaves the window and id out.
pub(crate) fn handle_notify_icon(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    const NIM_ADD: u64 = 0;
    const NIM_MODIFY: u64 = 1;
    const NIM_DELETE: u64 = 2;
    const NIM_SETFOCUS: u64 = 3;
    const NIM_SETVERSION: u64 = 4;
    const NIF_MESSAGE: u32 = 1;
    const NIF_ICON: u32 = 2;
    const NIF_TIP: u32 = 4;
    const NIF_STATE: u32 = 8;
    const NIF_INFO: u32 = 0x10;
    const NIS_HIDDEN: u32 = 1;

    let message = ctx.engine.read_rcx()? & 0xffff_ffff;
    let data = ctx.engine.read_rdx()?;
    if data == 0 {
        return ctx.finish(0);
    }
    let layout = if wide { WIDE } else { ANSI };
    let size = read_u32(ctx.engine, data)?;
    let modern = size >= layout.size;
    let window = Hwnd::from(read_u64(ctx.engine, data + WINDOW)?);
    let id = read_u32(ctx.engine, data + ID)?;
    let known = |icon: &TrayIcon| icon.window == window && icon.id == id;
    let at = ctx.state.desktop().tray.iter().position(known);

    let mut icon = match (message, at) {
        (NIM_ADD, None) => TrayIcon {
            window,
            id,
            ..TrayIcon::default()
        },
        (NIM_SETFOCUS, Some(_)) => return ctx.finish(1),
        (NIM_DELETE, Some(at)) => {
            drop(ctx.state.desktop().tray.remove(at));
            request(ctx.state, DesktopRequest::TrayGone { window, id });
            return ctx.finish(1);
        }
        (NIM_MODIFY | NIM_SETVERSION, Some(at)) => ctx.state.desktop().tray[at].clone(),
        // No such icon, or one more with the same name.
        _ => return ctx.finish(0),
    };
    if message == NIM_SETVERSION {
        icon.version = read_u32(ctx.engine, data + layout.version)?;
    } else {
        let flags = read_u32(ctx.engine, data + FLAGS)?;
        if flags & NIF_MESSAGE != 0 {
            icon.callback = read_u32(ctx.engine, data + CALLBACK)?;
        }
        if flags & NIF_ICON != 0 {
            let handle = read_u64(ctx.engine, data + ICON)?;
            icon.icon = ctx.state.window_state().icons.get(handle);
        }
        if flags & NIF_TIP != 0 {
            // The first version of the structure ends after 64 characters.
            icon.tip = text(ctx, data + TIP, if modern { 128 } else { 64 }, wide)?;
        }
        if flags & NIF_STATE != 0 && modern {
            let state = read_u32(ctx.engine, data + layout.state)?;
            let mask = read_u32(ctx.engine, data + layout.state + 4)?;
            if mask & NIS_HIDDEN != 0 {
                icon.hidden = state & NIS_HIDDEN != 0;
            }
        }
        if flags & NIF_INFO != 0 && modern {
            let text_ = text(ctx, data + layout.info, 256, wide)?;
            let title = text(ctx, data + layout.title, 64, wide)?;
            // Without a text it takes back the last one.
            if !text_.is_empty() {
                let notification = DesktopRequest::Notification { title, text: text_ };
                request(ctx.state, notification);
            }
        }
    }
    let tray = &mut ctx.state.desktop().tray;
    match at {
        Some(at) => tray[at] = icon.clone(),
        None => tray.push(icon.clone()),
    }
    request(ctx.state, DesktopRequest::Tray(icon));
    ctx.finish(1)
}

/// Handles `USER32.dll!FlashWindowEx(FLASHWINFO*)`.
pub fn handle_flash_window_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const FLAGS: u64 = 16;
    const FLASHW_TIMER: u32 = 4;
    let info = ctx.engine.read_rcx()?;
    if info == 0 {
        return ctx.finish(0);
    }
    let wanted = match read_u32(ctx.engine, info + FLAGS)? {
        0 => DesktopRequest::AttentionOver,
        flags => DesktopRequest::Attention {
            until_active: flags & FLASHW_TIMER != 0,
        },
    };
    request(ctx.state, wanted);
    ctx.finish(1)
}

/// Handles `USER32.dll!FlashWindow(window, invert)`.
pub fn handle_flash_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if ctx.engine.read_rdx()? & 0xffff_ffff != 0 {
        let until_active = false;
        request(ctx.state, DesktopRequest::Attention { until_active });
    }
    ctx.finish(0)
}

/// Handles `USER32.dll!MessageBeep`.
pub fn handle_message_beep(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    request(ctx.state, DesktopRequest::Beep);
    ctx.finish(1)
}

const CLSID_TASKBAR_LIST: [u8; 16] = guid(0x56FD_F344, 0xFD6D, 0x11D0, 0x958A_0060_97C9_A090);
/// `ITaskbarList`, `2`, `3` and `4`: each adds methods to the one before.
const TASKBAR_LIST_IIDS: [[u8; 16]; 4] = [
    guid(0x56FD_F342, 0xFD6D, 0x11D0, 0x958A_0060_97C9_A090),
    guid(0x602D_4995, 0xB13A, 0x429B, 0xA66E_1935_E44F_4317),
    guid(0xEA1A_FB91, 0x9E28, 0x4B86, 0x90E9_9E9F_8A5E_EFAF),
    guid(0xC43D_C798, 0x95D1, 0x4BEA, 0x9030_BB99_E298_3A1A),
];
const IFACE_FACTORY: u16 = EXT_COM_SHELL_BASE;
const IFACE_TASKBAR: u16 = EXT_COM_SHELL_BASE + 1;

const S_OK: u64 = 0;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_OUTOFMEMORY: u64 = 0x8007_000E;

fn read_guid(ctx: &mut HandlerContext<'_>, at: u64) -> Result<[u8; 16]> {
    let mut bytes = [0; 16];
    if at != 0 {
        read_bytes(ctx.engine, at, &mut bytes)?;
    }
    Ok(bytes)
}

/// Handles `SHELL32.dll!DllGetClassObject(class, interface, out)` for the
/// taskbar; `None` for every other class, which is Wine's.
pub(crate) fn get_class_object(
    ctx: &mut HandlerContext<'_>,
) -> Result<Option<WinApiHandlerResult>> {
    let class = ctx.engine.read_rcx()?;
    if read_guid(ctx, class)? != CLSID_TASKBAR_LIST {
        return Ok(None);
    }
    let iid = ctx.engine.read_rdx()?;
    let iid = read_guid(ctx, iid)?;
    let out = ctx.engine.read_r8()?;
    hand_out(ctx, out, IFACE_FACTORY, iid).map(Some)
}

fn answers(iface: u16, iid: &[u8; 16]) -> bool {
    *iid == IID_IUNKNOWN
        || match iface {
            IFACE_FACTORY => *iid == IID_ICLASSFACTORY,
            _ => TASKBAR_LIST_IIDS.contains(iid),
        }
}

/// Store a new object of `iface` at `out`.
fn hand_out(
    ctx: &mut HandlerContext<'_>,
    out: u64,
    iface: u16,
    iid: [u8; 16],
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(ctx.engine, out, 0)?;
    if !answers(iface, &iid) {
        return ctx.finish(E_NOINTERFACE);
    }
    let slots = if iface == IFACE_FACTORY { 5 } else { 22 };
    let object = alloc_ext_com_object(ctx.engine, ctx.state, iface, slots)?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(ctx.engine, out, object)?;
    let objects = &mut ctx.state.desktop().objects;
    let _previous = objects.insert(object, ComRefCounter::new());
    ctx.finish(S_OK)
}

/// A method of the taskbar's objects; `Ok(None)` for any other name.
pub(crate) fn dispatch_com(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    let Some((prefix, slot)) = parse_com_slot(name) else {
        return Ok(None);
    };
    let iface = prefix
        .strip_prefix("IShell_")
        .and_then(|hex| u16::from_str_radix(hex, 16).ok());
    let Some(iface) = iface else {
        return Ok(None);
    };
    let this = ctx.engine.read_rcx()?;
    let result = match (iface, slot) {
        (_, 0) => {
            let iid = ctx.engine.read_rdx()?;
            let iid = read_guid(ctx, iid)?;
            let out = ctx.engine.read_r8()?;
            if out == 0 {
                return ctx.finish(E_POINTER).map(Some);
            }
            let known = answers(iface, &iid);
            write_u64(ctx.engine, out, if known { this } else { 0 })?;
            if known && let Some(count) = ctx.state.desktop().objects.get_mut(&this) {
                let _count = count.add_ref();
            }
            if known { S_OK } else { E_NOINTERFACE }
        }
        (_, 1 | 2) => {
            let objects = &mut ctx.state.desktop().objects;
            let Some(count) = objects.get_mut(&this) else {
                return ctx.finish(0).map(Some);
            };
            if slot == 1 {
                u64::from(count.add_ref())
            } else if count.release() {
                let _last = objects.remove(&this);
                0
            } else {
                u64::from(count.count())
            }
        }
        // `CreateInstance(this, outer, interface, out)`.
        (IFACE_FACTORY, 3) => {
            let iid = ctx.engine.read_r8()?;
            let iid = read_guid(ctx, iid)?;
            let out = ctx.engine.read_r9()?;
            return hand_out(ctx, out, IFACE_TASKBAR, iid).map(Some);
        }
        (IFACE_TASKBAR, 9) => {
            let done = ctx.engine.read_r8()?;
            let total = ctx.engine.read_r9()?;
            let desktop = ctx.state.desktop();
            desktop.done = done.min(total) as f64 / total.max(1) as f64;
            // A value ends "busy" and "none", and keeps "paused" and "error".
            if desktop.progress & (TBPF_ERROR | TBPF_PAUSED) == 0 {
                desktop.progress = TBPF_NORMAL;
            }
            show_progress(ctx.state);
            S_OK
        }
        (IFACE_TASKBAR, 10) => {
            let flags = ctx.engine.read_r8()? & 0xffff_ffff;
            ctx.state.desktop().progress = u32::try_from(flags).unwrap_or(0);
            show_progress(ctx.state);
            S_OK
        }
        // Buttons, thumbnails and order of a taskbar the Mac does not have.
        _ => S_OK,
    };
    ctx.finish(result).map(Some)
}

/// `TBPFLAG`.
const TBPF_INDETERMINATE: u32 = 1;
const TBPF_NORMAL: u32 = 2;
const TBPF_ERROR: u32 = 4;
const TBPF_PAUSED: u32 = 8;

fn show_progress(state: &mut WinApiState) {
    let desktop = state.desktop();
    let progress = match desktop.progress {
        0 => Progress::None,
        TBPF_INDETERMINATE => Progress::Busy,
        _ => Progress::Done(desktop.done),
    };
    request(state, DesktopRequest::Progress(progress));
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "a failed step is a failed test")]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use wie_cpu::CpuEngine;

    const DATA: u64 = 0x1_0000;

    fn wide(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    #[test]
    fn a_tray_icon_is_added_changed_and_removed() {
        let mut engine = test_engine();
        let stack = engine.read_rsp().expect("rsp");
        let mut state = test_state_with_bump_heap();
        let mut data = vec![0_u8; 976];
        let mut put = |at: u64, bytes: &[u8]| {
            let at = usize::try_from(at).expect("offset");
            data[at..at + bytes.len()].copy_from_slice(bytes);
            data.clone()
        };
        put(0, &976_u32.to_le_bytes());
        put(WINDOW, &0x77_u64.to_le_bytes());
        put(ID, &5_u32.to_le_bytes());
        put(FLAGS, &0x15_u32.to_le_bytes());
        put(CALLBACK, &0x8001_u32.to_le_bytes());
        put(TIP, &wide("Tip"));
        put(WIDE.info, &wide("Done"));
        let added = put(WIDE.title, &wide("Copy"));
        // Hide it, and leave the tip alone.
        put(FLAGS, &8_u32.to_le_bytes());
        let hidden = put(WIDE.state, &[1, 0, 0, 0, 1, 0, 0, 0]);

        let mut call = |message: u64, data: &[u8]| {
            engine.mem_write(DATA, data).expect("data");
            engine.write_rcx(message).expect("rcx");
            engine.write_rdx(DATA).expect("rdx");
            engine.write_rsp(stack).expect("rsp");
            let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
            let answer = handle_notify_icon(&mut ctx, true).expect("handled");
            let requests = state.present().channel.take_desktop_requests();
            (answer.return_value, requests)
        };
        assert_eq!(call(1, &added), (0, vec![]), "nothing to change yet");

        let icon = TrayIcon {
            window: Hwnd::from(0x77),
            id: 5,
            callback: 0x8001,
            tip: "Tip".into(),
            ..TrayIcon::default()
        };
        let notification = DesktopRequest::Notification {
            title: "Copy".into(),
            text: "Done".into(),
        };
        let shown = DesktopRequest::Tray(icon.clone());
        assert_eq!(call(0, &added), (1, vec![notification, shown]));
        assert_eq!(call(0, &added), (0, vec![]), "it is there already");

        let hidden_icon = TrayIcon {
            hidden: true,
            ..icon
        };
        let hides = DesktopRequest::Tray(hidden_icon);
        assert_eq!(call(1, &hidden), (1, vec![hides]));

        let (window, id) = (Hwnd::from(0x77), 5);
        let gone = DesktopRequest::TrayGone { window, id };
        assert_eq!(call(2, &hidden), (1, vec![gone]));
        assert_eq!(call(2, &hidden).0, 0);
    }

    #[test]
    fn progress_follows_value_and_state() {
        let mut engine = test_engine();
        let stack = engine.read_rsp().expect("rsp");
        let mut state = test_state_with_bump_heap();
        let mut call = |slot: u8, r8: u64, r9: u64| {
            engine.write_r8(r8).expect("r8");
            engine.write_r9(r9).expect("r9");
            engine.write_rsp(stack).expect("rsp");
            let name = format!("IShell_{IFACE_TASKBAR:04X}::Slot{slot:03}");
            let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
            let handled = dispatch_com(&mut ctx, &name).expect("handled");
            assert!(handled.is_some());
            state.present().channel.take_desktop_requests().pop()
        };
        let shows = |progress| Some(DesktopRequest::Progress(progress));
        assert_eq!(call(10, 1, 0), shows(Progress::Busy));
        assert_eq!(call(9, 1, 4), shows(Progress::Done(0.25)));
        assert_eq!(call(10, 4, 0), shows(Progress::Done(0.25)), "an error");
        assert_eq!(call(9, 3, 0), shows(Progress::Done(0.0)), "of nothing");
        assert_eq!(call(10, 0, 0), shows(Progress::None));
        assert_eq!(call(3, 0, 0), None, "HrInit");
    }
}
