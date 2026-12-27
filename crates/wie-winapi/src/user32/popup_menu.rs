//! Context menus: `TrackPopupMenu(Ex)` and the one every edit control has.
//!
//! The menu is a native one, shown by the host while the guest thread waits in
//! the call. A call runs in several entries of its handler, like a message box:
//! the guest gets `WM_INITMENUPOPUP` for each menu first, then the host shows the
//! result, and the last entry returns the pick.

use anyhow::Result;
use wie_cpu::CpuEngine;

use super::menu::{MenuEntry, MenuRecord};
use super::window::{find_window, window_screen_origin};
use super::{WM_COMMAND, WM_CONTEXTMENU, WinMsg, high_word, low_i32, low_word};
use crate::handles::{Hmenu, Hwnd};
use crate::state::{GuestCallbackRequest, OuterReturn};
use crate::win64_args::{ArgReg, arg, read_arg};
use crate::{HandlerContext, WinApiControlSignal, WinApiHandlerResult, WinApiState};

const TPM_NONOTIFY: u64 = 0x0080;
const TPM_RETURNCMD: u64 = 0x0100;

/// Menus of one tree that are announced, at most: a guest may link them in a ring.
const MAX_MENUS: usize = 64;

/// What the host shows: `menu` and the records it leads to.
#[derive(Debug, Clone)]
pub struct PopupMenuRequest {
    pub menu: Hmenu,
    pub menus: Vec<MenuRecord>,
    /// Where, in guest screen coordinates.
    pub point: (i32, i32),
}

/// Where a thread is in its call.
#[derive(Debug, Clone)]
pub enum PendingPopupMenu {
    /// The guest was told these menus open.
    Announced(Vec<Hmenu>),
    /// The host showed the menu; the command picked, if any.
    Shown(Option<u32>),
}

/// Handles `USER32.dll!TrackPopupMenu`.
pub fn handle_track_popup_menu(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let owner = arg(ctx.engine, 5)?;
    track(ctx, owner, "TrackPopupMenu")
}

/// Handles `USER32.dll!TrackPopupMenuEx`. `lptpm` names a rectangle to leave
/// free, which macOS's own placement stands in for.
pub fn handle_track_popup_menu_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let owner = arg(ctx.engine, 4)?;
    track(ctx, owner, "TrackPopupMenuEx")
}

fn track(ctx: &mut HandlerContext<'_>, owner: u64, api_name: &str) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let menu = Hmenu::from(read_arg(engine, ArgReg::Rcx, api_name)?);
    let flags = read_arg(engine, ArgReg::Rdx, api_name)?;
    let point = (
        low_i32(read_arg(engine, ArgReg::R8, api_name)?, api_name)?,
        low_i32(read_arg(engine, ArgReg::R9, api_name)?, api_name)?,
    );
    let tid = state.current_tid();
    let mut told = match state.window_state().pending_popup_menus.remove(&tid) {
        Some(PendingPopupMenu::Shown(pick)) => {
            let command = pick.unwrap_or(0);
            if flags & TPM_RETURNCMD != 0 {
                return ctx.finish(u64::from(command));
            }
            if command != 0 {
                state.post_message(Hwnd::from(owner), WM_COMMAND, u64::from(command), 0)?;
            }
            return ctx.finish(1);
        }
        Some(PendingPopupMenu::Announced(told)) => told,
        None => Vec::new(),
    };
    if !has_bridge(state)
        || !state
            .window_state()
            .menus
            .iter()
            .any(|it| it.handle == menu)
    {
        return ctx.finish(0);
    }
    if flags & TPM_NONOTIFY == 0
        && let Some((next, index)) = next_menu(&state.window_state().menus, menu, &told)
        && let Some(request) = call_window_then_again(
            engine,
            state,
            owner,
            WinMsg::WM_INITMENUPOPUP.as_u32(),
            (next.as_u64(), u64::try_from(index).unwrap_or(0)),
        )?
    {
        told.push(next);
        let pending = PendingPopupMenu::Announced(told);
        drop(
            state
                .window_state()
                .pending_popup_menus
                .insert(tid, pending),
        );
        return Err(WinApiControlSignal::GuestCallbackRequested { request }.into());
    }
    Err(show(state, menu, point).into())
}

fn has_bridge(state: &WinApiState) -> bool {
    state
        .try_present()
        .is_some_and(|present| present.popup_menu_bridge.is_some())
}

/// Ask the host to show `menu`; the thread's call goes on in its next entry.
fn show(state: &mut WinApiState, menu: Hmenu, point: (i32, i32)) -> WinApiControlSignal {
    let tid = state.current_tid();
    let windows = state.window_state();
    let pending = PendingPopupMenu::Shown(None);
    drop(windows.pending_popup_menus.insert(tid, pending));
    WinApiControlSignal::PopupMenuBridgeRequested {
        request: PopupMenuRequest {
            menu,
            menus: windows.menus.clone(),
            point,
        },
    }
}

/// The first menu under `root` the guest has not been told about, and its
/// position in its parent.
fn next_menu(menus: &[MenuRecord], root: Hmenu, told: &[Hmenu]) -> Option<(Hmenu, usize)> {
    if told.len() >= MAX_MENUS {
        return None;
    }
    if !told.contains(&root) {
        return Some((root, 0));
    }
    // Every menu told about is reachable, so its entries are all that is left.
    told.iter().find_map(|parent| {
        let record = menus.iter().find(|record| record.handle == *parent)?;
        let mut entries = record.items.iter().enumerate();
        entries.find_map(|(index, entry)| match entry {
            MenuEntry::Popup { submenu, .. } if !told.contains(submenu) => Some((*submenu, index)),
            _ => None,
        })
    })
}

/// `message` to the window procedure of `window`, after which the API call that is
/// running starts over. `None` when the guest has no procedure for the window.
pub(crate) fn call_window_then_again(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    window_handle: u64,
    message: u32,
    (word_parameter, long_parameter): (u64, u64),
) -> Result<Option<GuestCallbackRequest>> {
    let Some(window) = find_window(state, window_handle) else {
        return Ok(None);
    };
    let (callback_address, unicode) = if window.window_proc != 0 {
        (window.window_proc, window.unicode)
    } else {
        (window.dialog_proc, window.dialog_unicode)
    };
    if callback_address == 0 {
        return Ok(None);
    }
    Ok(Some(GuestCallbackRequest {
        callback_address,
        window_handle,
        message,
        word_parameter,
        long_parameter,
        unicode,
        outer_return: OuterReturn::CallAgain {
            api: engine.read_rip()?,
            arguments: [
                engine.read_rcx()?,
                engine.read_rdx()?,
                engine.read_r8()?,
                engine.read_r9()?,
            ],
        },
    }))
}

/// The commands of an edit control's menu, as the messages they stand for.
const EDIT_COMMANDS: [(WinMsg, &str); 6] = [
    (WinMsg::WM_UNDO, "Undo"),
    (WinMsg::WM_CUT, "Cut"),
    (WinMsg::WM_COPY, "Copy"),
    (WinMsg::WM_PASTE, "Paste"),
    (WinMsg::WM_CLEAR, "Delete"),
    (WinMsg::EM_SETSEL, "Select All"),
];

/// Let the user pick one of `items` from a menu at `(x, y)` in the client area of
/// `hwnd`: the id of the item, or `None`.
///
/// # Errors
///
/// The request to show the menu: the message is dispatched again after it.
pub(crate) fn pick(
    state: &mut WinApiState,
    hwnd: u64,
    (x, y): (i32, i32),
    items: impl FnOnce(&mut WinApiState) -> Vec<MenuEntry>,
) -> Result<Option<u32>> {
    if !has_bridge(state) {
        return Ok(None);
    }
    let tid = state.current_tid();
    let pending = state.window_state().pending_popup_menus.remove(&tid);
    if let Some(PendingPopupMenu::Shown(pick)) = pending {
        return Ok(pick);
    }
    let items = items(state);
    let (left, top) = window_screen_origin(state, hwnd).unwrap_or((0, 0));
    let point = (left.saturating_add(x), top.saturating_add(y));
    let mut signal = show(state, Hmenu::NULL, point);
    if let WinApiControlSignal::PopupMenuBridgeRequested { request } = &mut signal {
        request.menus = vec![MenuRecord {
            handle: Hmenu::NULL,
            items,
        }];
    }
    Err(signal.into())
}

/// A right click in an edit control at `long_parameter` (client coordinates).
///
/// # Errors
///
/// The request to show the menu: the message is dispatched again after it.
pub(crate) fn edit_menu(
    state: &mut WinApiState,
    hwnd: u64,
    long_parameter: u64,
    can_run: impl Fn(&mut WinApiState, u64, WinMsg) -> bool,
) -> Result<()> {
    let point = (
        i32::from(low_word(long_parameter).cast_signed()),
        i32::from(high_word(long_parameter).cast_signed()),
    );
    let picked = pick(state, hwnd, point, |state| {
        let mut items = Vec::new();
        for (message, text) in EDIT_COMMANDS {
            if matches!(message, WinMsg::WM_CUT | WinMsg::EM_SETSEL) {
                items.push(MenuEntry::Separator);
            }
            items.push(MenuEntry::Item {
                id: message.as_u32(),
                text: text.to_owned(),
                enabled: can_run(state, hwnd, message),
                checked: false,
            });
        }
        items
    })?;
    if let Some(message) = picked {
        let end = if message == WinMsg::EM_SETSEL.as_u32() {
            u64::MAX
        } else {
            0
        };
        state.post_message(Hwnd::from(hwnd), message, 0, end)?;
    }
    Ok(())
}

/// `DefWindowProc` for a released right button: `WM_CONTEXTMENU` with the point in
/// screen coordinates.
pub(crate) fn default_right_click(
    state: &mut WinApiState,
    hwnd: u64,
    long_parameter: u64,
) -> Result<()> {
    let (x, y) = window_screen_origin(state, hwnd).unwrap_or((0, 0));
    let part = |origin: i32, client: u16| {
        let screen = origin.saturating_add(i32::from(client.cast_signed()));
        u64::from(u32::from_ne_bytes(screen.to_ne_bytes()) & 0xFFFF)
    };
    let point = part(x, low_word(long_parameter)) | part(y, high_word(long_parameter)) << 16;
    let _ = state.post_message(Hwnd::from(hwnd), WM_CONTEXTMENU, hwnd, point)?;
    Ok(())
}

/// A context menu or a wheel turn a child has no use for: its parent gets it.
pub(crate) fn pass_to_parent(
    state: &mut WinApiState,
    hwnd: u64,
    message: u32,
    word_parameter: u64,
    long_parameter: u64,
) -> Result<u64> {
    let parent = find_window(state, hwnd)
        .filter(|window| window.style & crate::user32::WS_CHILD != 0)
        .map(|window| window.parent_handle);
    if let Some(parent) = parent {
        let _ = state.post_message(parent, message, word_parameter, long_parameter)?;
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn popup(handle: u64, submenus: &[u64]) -> MenuRecord {
        let entry = |submenu: &u64| MenuEntry::Popup {
            text: String::new(),
            submenu: Hmenu::from(*submenu),
        };
        MenuRecord {
            handle: Hmenu::from(handle),
            items: submenus.iter().map(entry).collect(),
        }
    }

    /// Each menu once, also in a tree that leads back to itself.
    #[test]
    fn every_menu_is_announced_once() {
        let menus = [
            popup(1, &[2, 3]),
            popup(2, &[4]),
            popup(3, &[1]),
            popup(4, &[]),
        ];
        let mut told = Vec::new();
        while let Some((menu, _)) = next_menu(&menus, Hmenu::from(1), &told) {
            told.push(menu);
        }
        told.sort_by_key(|menu| menu.as_u64());
        assert_eq!(told, [1, 2, 3, 4].map(Hmenu::from));
    }
}
