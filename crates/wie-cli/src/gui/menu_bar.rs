//! Safe bridge from the guest's window menu to the macOS application menu bar.
//!
//! Built on the `muda` crate, which wraps AppKit behind a safe API: the few raw
//! AppKit calls menus need are in `app/chrome.rs`. muda objects may only be
//! touched on the main thread, where the event loop and AppKit's menu tracking
//! both run.

use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::time::{Duration, Instant};

use muda::accelerator::{Accelerator, Code, Modifiers};
use muda::{
    CheckMenuItem, ContextMenu, IsMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem,
    Submenu,
};
use wie_runtime::{GuestHandle, MenuNode};
use winit::event_loop::EventLoopProxy;

use super::app::WieEvent;
use super::input;

/// Encodes a guest menu item id (`u32`) into muda's string-form [`MenuId`]
/// (muda has no integer id form).
fn guest_id_to_menu_id(id: u32) -> MenuId {
    MenuId::new(id.to_string())
}

/// Menu id of the host's own **Quit** item — the app-menu slot's Cmd+Q.
///
/// Deliberately non-numeric: [`menu_id_to_guest_id`] decodes digits only and
/// yields 0 for anything else, so the guest command space cannot collide with it,
/// and the event handler can tell the two apart by identity rather than by a
/// reserved number the guest might also use.
const QUIT_MENU_ID: &str = "wie:quit";

/// Before the command id of an item in a context menu, whose pick goes back to
/// the guest call that opened it and not to the event loop.
const CONTEXT_PREFIX: &str = "context:";

/// Decodes a [`MenuId`] back into the guest menu item id.
///
/// Non-numeric ids (defensive — we only ever create numeric ones) decode to 0.
pub fn menu_id_to_guest_id(id: &MenuId) -> u32 {
    id.0.parse::<u32>().unwrap_or(0)
}

/// Parse a Windows-style menu shortcut suffix — the exact forms RNotepad's
/// resources use (`"Ctrl+N"`, `"Ctrl+Shift+N"`, `"F5"`, `"Del"`, plus the
/// German `"Strg+…"`/`"Umschalt"` and Turkish `"Sil"` spellings) — into a
/// muda [`Accelerator`].
///
/// Windows menu strings label the primary shortcut "Ctrl" while modern macOS
/// apps use Command, so `Ctrl`/`Strg` normalize to muda's `CmdOrCtrl` token
/// (Command on macOS, Control elsewhere — the
/// [`muda::accelerator::CMD_OR_CTRL`] convention). Localized delete labels
/// (`Del`/`Entf`/`Sil`) map to the Delete key. Anything outside that grammar
/// — or muda cannot parse — falls back to `None`, and the native item is
/// simply left without a key equivalent.
fn parse_menu_accelerator(suffix: &str) -> Option<Accelerator> {
    let normalized = normalize_accelerator_tokens(suffix)?;
    normalized.parse::<Accelerator>().ok()
}

/// Rewrite a guest shortcut suffix into the token spelling muda understands.
fn normalize_accelerator_tokens(suffix: &str) -> Option<String> {
    let tokens: Vec<&str> = suffix.split('+').collect();
    let (key, modifiers) = tokens.split_last()?;
    let mut normalized: Vec<String> = Vec::new();
    for token in modifiers {
        match token.to_ascii_uppercase().as_str() {
            "CTRL" | "STRG" => normalized.push("CmdOrCtrl".to_owned()),
            "SHIFT" | "UMSCHALT" => normalized.push("Shift".to_owned()),
            "ALT" => normalized.push("Alt".to_owned()),
            _ => return None, // unknown modifier — do not guess
        }
    }
    let key = match key.to_ascii_uppercase().as_str() {
        "DEL" | "ENTF" | "SIL" => "Delete".to_owned(),
        other => other.to_owned(),
    };
    normalized.push(key);
    Some(normalized.join("+"))
}

/// The muda state one leaf menu item must reflect: its guest command id plus
/// the enabled/checked flags taken from the `MenuNode` tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuItemState {
    /// Guest command id — the `MenuId` the bar stamps the item with, so
    /// states match items by their id path.
    pub id: u32,
    /// `false` when the guest greyed the item (`MF_GRAYED`/`MF_DISABLED`).
    pub enabled: bool,
    /// `true` when the guest checked the item (`MF_CHECKED`).
    pub checked: bool,
}

/// Map a `MenuNode` tree onto the per-leaf muda states, in the same
/// depth-first order [`append_nodes`] adds the items.
///
/// This is the pure "node → host state" half of the menu-state round trip:
/// the guest's `EnableMenuItem`/`CheckMenuItem` calls flip the `MenuNode`
/// flags (wie-runtime), and this walk turns them into the states the bar
/// applies via muda's `set_enabled`/`set_checked`. Being pure, it is unit
/// testable without a live muda bar or window.
pub fn menu_item_states(nodes: &[MenuNode]) -> Vec<MenuItemState> {
    let mut states = Vec::new();
    collect_item_states(nodes, &mut states);
    states
}

/// Depth-first leaf walk shared by [`menu_item_states`] and the bar build,
/// so the state list always lines up with the append order. Separator nodes
/// contribute no state — the bar renders them as lines, not items.
fn collect_item_states(nodes: &[MenuNode], out: &mut Vec<MenuItemState>) {
    for node in nodes {
        if node.separator {
            continue;
        }
        if !node.popup {
            out.push(MenuItemState {
                id: node.id,
                enabled: node.enabled,
                checked: node.checked,
            });
        } else {
            collect_item_states(&node.children, out);
        }
    }
}

/// A guest menu text without its Windows mnemonic: `&File` is `File`, and `&&`
/// a real ampersand.
fn without_mnemonic(title: &str) -> String {
    let mut plain = String::with_capacity(title.len());
    let mut chars = title.chars();
    while let Some(c) = chars.next() {
        if c != '&' {
            plain.push(c);
        } else if let Some(next) = chars.next() {
            plain.push(next);
        }
    }
    plain
}

/// Host items take ⌘H and ⌘M, as in every Mac app. A guest item that wants one
/// is labelled ⌃H instead, which is also what still reaches the guest.
fn guest_accelerator(suffix: &str) -> Option<Accelerator> {
    let accelerator = parse_menu_accelerator(suffix)?;
    let taken = accelerator.modifiers() == Modifiers::SUPER
        && matches!(accelerator.key(), Code::KeyH | Code::KeyM | Code::KeyQ);
    Some(if taken {
        Accelerator::new(Some(Modifiers::CONTROL), accelerator.key())
    } else {
        accelerator
    })
}

/// A leaf item. Every one can show a check mark; [`apply_item_states`] sets it.
/// muda flips the mark of a clicked item by itself, so the guest's state is
/// stamped again whenever the bar opens.
fn leaf_item(node: &MenuNode, id: MenuId) -> CheckMenuItem {
    let accelerator = node.accelerator.as_deref().and_then(guest_accelerator);
    CheckMenuItem::with_id(id, without_mnemonic(&node.title), true, false, accelerator)
}

/// Stamp the guest's enabled and checked state on the retained leaves, which
/// were appended in the order of `states`.
fn apply_item_states(leaves: &[CheckMenuItem], states: &[MenuItemState]) {
    for (state, leaf) in states.iter().zip(leaves) {
        leaf.set_enabled(state.enabled);
        leaf.set_checked(state.checked);
    }
}

/// Append `nodes` through `append`, submenus included, keeping every leaf in the
/// order [`menu_item_states`] walks.
fn append_nodes(
    append: &dyn Fn(&dyn IsMenuItem) -> muda::Result<()>,
    nodes: &[MenuNode],
    id: &dyn Fn(u32) -> MenuId,
    leaves: &mut Vec<CheckMenuItem>,
) {
    for node in nodes {
        let appended = if node.separator {
            append(&PredefinedMenuItem::separator())
        } else if node.popup {
            let submenu = Submenu::new(without_mnemonic(&node.title), true);
            append_nodes(&|item| submenu.append(item), &node.children, id, leaves);
            append(&submenu)
        } else {
            let item = leaf_item(node, id(node.id));
            let appended = append(&item);
            leaves.push(item);
            appended
        };
        if let Err(error) = appended {
            tracing::warn!(error = %error, "muda: failed to append a menu item");
        }
    }
}

/// Whether two menus differ in nothing but the enabled and checked states.
fn same_items(a: &[MenuNode], b: &[MenuNode]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(a, b)| same_entry(a, b) && a.id == b.id && same_items(&a.children, &b.children))
}

/// Whether two entries look the same in the bar itself, whatever they contain.
fn same_entry(a: &MenuNode, b: &MenuNode) -> bool {
    (&a.title, a.separator, a.popup, &a.accelerator)
        == (&b.title, b.separator, b.popup, &b.accelerator)
}

/// One top-level entry of the installed bar.
struct Entry {
    /// `None` for a command or a separator in the bar itself.
    submenu: Option<Submenu>,
    leaves: Vec<CheckMenuItem>,
}

/// What is in the menu bar now. One per process, like the bar.
struct Installed {
    menu: Menu,
    entries: Vec<Entry>,
    nodes: Arc<Vec<MenuNode>>,
    /// The process these menus belong to.
    guest: GuestHandle,
}

thread_local! {
    /// Only the main thread fills it: muda objects live there.
    static BAR: RefCell<Option<Installed>> = const { RefCell::new(None) };
    /// The user has a menu of the bar open.
    static TRACKING: Cell<bool> = const { Cell::new(false) };
    /// The command picked in the context menu that is open.
    static PICKED: Cell<Option<u32>> = const { Cell::new(None) };
}

impl Installed {
    /// Show `nodes`, touching only what changed so an open menu stays open.
    /// `false` when the bar itself needs other entries.
    fn update(&mut self, nodes: &Arc<Vec<MenuNode>>) -> bool {
        if self.nodes.len() != nodes.len()
            || !self
                .nodes
                .iter()
                .zip(nodes.iter())
                .all(|(a, b)| same_entry(a, b))
        {
            return false;
        }
        for ((entry, old), new) in self
            .entries
            .iter_mut()
            .zip(self.nodes.iter())
            .zip(nodes.iter())
        {
            if let Some(submenu) = &entry.submenu
                && !same_items(&old.children, &new.children)
            {
                while submenu.remove_at(0).is_some() {}
                entry.leaves.clear();
                append_nodes(
                    &|item| submenu.append(item),
                    &new.children,
                    &guest_id_to_menu_id,
                    &mut entry.leaves,
                );
            }
            apply_item_states(&entry.leaves, &menu_item_states(std::slice::from_ref(new)));
        }
        self.nodes = Arc::clone(nodes);
        true
    }

    /// Tell the guest its menus are about to open, so it can fill them and grey
    /// what does not apply, and show the result. macOS waits here with the click,
    /// so a guest that is busy gets its old menus instead.
    fn refresh(&mut self) {
        const MARK: u64 = 0x5749_454D; // no guest posts this
        const LIMIT: Duration = Duration::from_millis(120);
        let Some((owner, menu)) = self.guest.menu_window() else {
            return;
        };
        self.guest.post_message(owner, input::WM_INITMENU, menu, 0);
        announce_popups(&self.guest, owner, &self.nodes);
        self.guest.post_message(owner, input::WM_NULL, MARK, 0);
        let start = Instant::now();
        while self.guest.is_queued(input::WM_NULL, MARK) && start.elapsed() < LIMIT {
            std::thread::sleep(Duration::from_millis(1));
        }
        let nodes = self.guest.window_menu_items();
        let _ = self.update(&nodes);
    }
}

fn announce_popups(guest: &GuestHandle, owner: u64, nodes: &[MenuNode]) {
    for (index, node) in nodes.iter().enumerate().filter(|(_, node)| node.popup) {
        let index = u64::try_from(index).unwrap_or(0);
        guest.post_message(owner, input::WM_INITMENUPOPUP, u64::from(node.id), index);
        announce_popups(guest, owner, &node.children);
    }
}

/// The app menu: what every Mac app has, under the guest's name.
fn app_menu(name: &str) -> muda::Result<Submenu> {
    // A plain command and not `PredefinedMenuItem::quit`: that one calls
    // `terminate:`, which ends the process under the guest.
    let quit = MenuItem::with_id(
        QUIT_MENU_ID,
        format!("Quit {name}"),
        true,
        Some(Accelerator::new(Some(Modifiers::META), Code::KeyQ)),
    );
    Submenu::with_items(
        name,
        true,
        &[
            &PredefinedMenuItem::hide(Some(&format!("Hide {name}"))),
            &PredefinedMenuItem::hide_others(Some("Hide Others")),
            &PredefinedMenuItem::show_all(Some("Show All")),
            &PredefinedMenuItem::separator(),
            &quit,
        ],
    )
}

/// macOS adds the list of windows to it.
fn window_menu() -> muda::Result<Submenu> {
    Submenu::with_items(
        "Window",
        true,
        &[
            &PredefinedMenuItem::minimize(Some("Minimize")),
            &PredefinedMenuItem::maximize(Some("Zoom")),
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::bring_all_to_front(Some("Bring All to Front")),
        ],
    )
}

/// Send the clicks of every menu to the event loop, and ask the guest for fresh
/// menus whenever the bar opens. Called once, before the first bar.
pub fn connect(proxy: EventLoopProxy<WieEvent>) {
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        match event.id().0.strip_prefix(CONTEXT_PREFIX) {
            Some(id) => PICKED.set(id.parse().ok()),
            None if event.id().0 == QUIT_MENU_ID => drop(proxy.send_event(WieEvent::Quit)),
            None => drop(proxy.send_event(WieEvent::MenuEvent(event))),
        }
    }));
    super::app::on_menu_tracking(|menu, begins| {
        let ours =
            BAR.with_borrow(|bar| bar.as_ref().is_some_and(|bar| bar.menu.ns_menu() == menu));
        if !ours {
            return;
        }
        TRACKING.set(begins);
        if begins {
            BAR.with_borrow_mut(|bar| {
                if let Some(bar) = bar {
                    bar.refresh();
                }
            });
        }
    });
}

/// Show `nodes` in the macOS menu bar as the menus of `guest`, whose name is
/// `name`. `false` when that has to wait: the user has a menu open. Main thread
/// only.
pub fn show(name: &str, guest: &GuestHandle, nodes: &Arc<Vec<MenuNode>>, replace: bool) -> bool {
    if !replace && BAR.with_borrow_mut(|bar| bar.as_mut().is_some_and(|bar| bar.update(nodes))) {
        return true;
    }
    if TRACKING.get() {
        return false;
    }
    let menu = Menu::new();
    let mut entries = Vec::new();
    let mut window = None;
    let built = (|| -> muda::Result<()> {
        // AppKit shows the first submenu under the name of the app.
        menu.append(&app_menu(name)?)?;
        for node in nodes.iter() {
            let mut leaves = Vec::new();
            let submenu = if node.separator {
                menu.append(&PredefinedMenuItem::separator())?;
                None
            } else if node.popup {
                let submenu = Submenu::new(without_mnemonic(&node.title), true);
                append_nodes(
                    &|item| submenu.append(item),
                    &node.children,
                    &guest_id_to_menu_id,
                    &mut leaves,
                );
                menu.append(&submenu)?;
                Some(submenu)
            } else {
                let item = leaf_item(node, guest_id_to_menu_id(node.id));
                menu.append(&item)?;
                leaves.push(item);
                None
            };
            apply_item_states(&leaves, &menu_item_states(std::slice::from_ref(node)));
            entries.push(Entry { submenu, leaves });
        }
        let last = window_menu()?;
        menu.append(&last)?;
        window = Some(last);
        Ok(())
    })();
    if let Err(error) = built {
        tracing::warn!(error = %error, "muda: the menu bar is incomplete");
    }
    menu.init_for_nsapp();
    if let Some(window) = window {
        window.set_as_windows_menu_for_nsapp();
    }
    BAR.set(Some(Installed {
        menu,
        entries,
        nodes: Arc::clone(nodes),
        guest: guest.clone(),
    }));
    true
}

/// The command of the item a script names by its text.
pub fn find_item(nodes: &[MenuNode], title: &str) -> Option<u32> {
    nodes.iter().find_map(|node| {
        if node.popup {
            find_item(&node.children, title)
        } else {
            (without_mnemonic(&node.title) == title && node.enabled).then_some(node.id)
        }
    })
}

/// Open `nodes` as a context menu at a guest screen position and wait for the
/// user. Returns the command picked. Main thread only.
pub fn show_context_menu(nodes: &[MenuNode], (x, y): (i32, i32)) -> Option<u32> {
    let menu = Menu::new();
    let mut leaves = Vec::new();
    append_nodes(
        &|item| menu.append(item),
        nodes,
        &|id| MenuId::new(format!("{CONTEXT_PREFIX}{id}")),
        &mut leaves,
    );
    apply_item_states(&leaves, &menu_item_states(nodes));
    PICKED.set(None);
    super::app::pop_up_menu(menu.ns_menu(), (x, y));
    PICKED.take()
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    /// The host's Quit item must be distinguishable from every guest command.
    ///
    /// `menu_id_to_guest_id` decodes digits only, so a non-numeric id is the one
    /// form the guest cannot occupy — a reserved number would collide with a guest
    /// item the first time an app happened to use it.
    #[test]
    fn quit_id_is_not_a_guest_command() {
        assert_eq!(
            menu_id_to_guest_id(&MenuId::new(QUIT_MENU_ID)),
            0,
            "the host Quit id must not decode to a guest command"
        );
        assert!(
            QUIT_MENU_ID.parse::<u32>().is_err(),
            "the id stays non-numeric so the guest id space cannot collide with it"
        );
        // And a real guest command still round-trips, so the check above is not
        // passing because the decoder is broken for everything.
        assert_eq!(menu_id_to_guest_id(&MenuId::new("264")), 264);
    }

    fn leaf(id: u32, title: &str, enabled: bool, checked: bool) -> MenuNode {
        MenuNode {
            id,
            title: title.to_owned(),
            enabled,
            checked,
            separator: false,
            accelerator: None,
            popup: false,
            children: Vec::new(),
        }
    }

    fn separator() -> MenuNode {
        MenuNode {
            id: 0,
            title: String::new(),
            enabled: true,
            checked: false,
            separator: true,
            accelerator: None,
            popup: false,
            children: Vec::new(),
        }
    }

    /// `menu_item_states` walks the tree depth-first — the same order the bar
    /// appends items — emitting one state per leaf with the flags from the
    /// node, skipping separator nodes (the bar renders them as lines, so
    /// they carry no state to stamp). This pins the host-side half of the
    /// F4 round trip without any live muda bar.
    #[test]
    fn menu_item_states_maps_leaves_in_bar_order() {
        let nodes = vec![
            MenuNode {
                id: 1,
                title: "File".to_owned(),
                enabled: true,
                checked: false,
                separator: false,
                accelerator: None,
                popup: true,
                children: vec![
                    // Greys out, like notepad's Paste when the clipboard is
                    // empty (EnableMenuItem MF_GRAYED|MF_BYCOMMAND).
                    leaf(100, "Paste", false, false),
                    separator(),
                    leaf(101, "Exit", true, false),
                ],
            },
            MenuNode {
                id: 2,
                title: "Format".to_owned(),
                enabled: true,
                checked: false,
                separator: false,
                accelerator: None,
                popup: true,
                children: vec![
                    // Checked, like notepad's Word Wrap (CheckMenuItem
                    // MF_CHECKED|MF_BYCOMMAND).
                    leaf(200, "Word Wrap", true, true),
                ],
            },
            // A leaf at the top level appends directly to the root menu.
            leaf(300, "Toggle", true, false),
        ];
        assert_eq!(
            menu_item_states(&nodes),
            vec![
                MenuItemState {
                    id: 100,
                    enabled: false,
                    checked: false
                },
                MenuItemState {
                    id: 101,
                    enabled: true,
                    checked: false
                },
                MenuItemState {
                    id: 200,
                    enabled: true,
                    checked: true
                },
                MenuItemState {
                    id: 300,
                    enabled: true,
                    checked: false
                },
            ],
            "separator nodes contribute no state"
        );
    }

    /// Every leaf — popup children and top-level leaves alike — yields a
    /// state, so a guest flipping any item is picked up by the bar sync.
    #[test]
    fn menu_item_states_covers_every_leaf_once() {
        let nodes = vec![
            MenuNode {
                id: 1,
                title: "Edit".to_owned(),
                enabled: true,
                checked: false,
                separator: false,
                accelerator: None,
                popup: true,
                children: vec![leaf(10, "Undo", false, false)],
            },
            MenuNode {
                id: 2,
                title: "View".to_owned(),
                enabled: true,
                checked: false,
                separator: false,
                accelerator: None,
                popup: true,
                children: vec![
                    leaf(20, "Status Bar", true, true),
                    MenuNode {
                        id: 3,
                        title: "Zoom".to_owned(),
                        enabled: true,
                        checked: false,
                        separator: false,
                        accelerator: None,
                        popup: true,
                        children: vec![leaf(30, "Zoom In", true, false)],
                    },
                ],
            },
        ];
        let ids: Vec<u32> = menu_item_states(&nodes).iter().map(|s| s.id).collect();
        assert_eq!(ids, vec![10, 20, 30], "one state per leaf, DFS order");
    }

    /// The macOS bar has no mnemonics, and muda strips them from plain items only.
    #[test]
    fn titles_lose_their_mnemonic() {
        assert_eq!(without_mnemonic("&Grid"), "Grid");
        assert_eq!(without_mnemonic("Save &As..."), "Save As...");
        assert_eq!(without_mnemonic("Cut && Paste"), "Cut & Paste");
    }

    /// Hide, Minimise and Quit are the host's; the guest item stays reachable.
    #[test]
    fn a_guest_shortcut_does_not_take_a_host_one() {
        let modifiers = |suffix| guest_accelerator(suffix).map(|it| it.modifiers());
        assert_eq!(modifiers("Ctrl+H"), Some(Modifiers::CONTROL));
        assert_eq!(modifiers("Ctrl+S"), Some(Modifiers::SUPER));
        assert_eq!(
            modifiers("Ctrl+Shift+H"),
            Some(Modifiers::SUPER | Modifiers::SHIFT)
        );
    }

    /// Greying an item must not rebuild a menu that may be open.
    #[test]
    fn a_state_change_keeps_the_items() {
        let a = [leaf(1, "Paste", true, false)];
        assert!(same_items(&a, &[leaf(1, "Paste", false, true)]));
        assert!(!same_items(&a, &[leaf(1, "Paste Special", true, false)]));
        assert!(!same_items(&a, &[leaf(2, "Paste", true, false)]));
    }

    /// The guest's Windows-style shortcut suffixes — the exact set found in
    /// RNotepad's resources — parse into muda accelerators, with "Ctrl"
    /// normalized to the platform's primary command modifier.
    #[test]
    fn parse_menu_accelerator_handles_rnotepad_suffixes() {
        use muda::accelerator::Modifiers;

        let cases = [
            "Ctrl+N",
            "Ctrl+O",
            "Ctrl+Shift+N",
            "F3",
            "F5",
            "Del",
            "Strg+Umschalt+N", // German
            "Entf",            // German delete
            "Sil",             // Turkish delete
            "Ctrl+Shift+S",
        ];
        for suffix in cases {
            let parsed = parse_menu_accelerator(suffix);
            assert!(
                parsed.is_some(),
                "suffix {suffix:?} must parse to an accelerator"
            );
        }

        // Ctrl/Strg map to Command on macOS (muda's CMD_OR_CTRL), matching
        // how modern macOS apps present the primary shortcut.
        let ctrl_n = parse_menu_accelerator("Ctrl+N").expect("Ctrl+N");
        let strg_n = parse_menu_accelerator("Strg+N").expect("Strg+N");
        assert_eq!(ctrl_n, strg_n, "Ctrl and Strg are the same modifier");
        assert!(
            ctrl_n.modifiers().contains(Modifiers::SUPER),
            "Ctrl → Command"
        );
        // F5 keeps its bare function key.
        let f5 = parse_menu_accelerator("F5").expect("F5");
        assert!(f5.modifiers().is_empty(), "bare F5 has no modifiers");
        assert_eq!(
            f5,
            "F5".parse::<Accelerator>().expect("muda parses F5"),
            "F5 passes through to muda unchanged"
        );

        // Garbage falls back to None — the item renders without a shortcut.
        assert_eq!(parse_menu_accelerator("Ctrl+MouseClick"), None);
        assert_eq!(parse_menu_accelerator(""), None);
    }

    /// A separator node contributes no state, so the state list stays
    /// aligned with the retained leaves when a menu groups its items with
    /// separators — `append_nodes` skips separator nodes with the same
    /// walk, so both sides of the zip line up by construction.
    #[test]
    fn separators_do_not_shift_state_alignment() {
        let nodes = vec![MenuNode {
            id: 1,
            title: "Edit".to_owned(),
            enabled: true,
            checked: false,
            separator: false,
            accelerator: None,
            popup: true,
            children: vec![
                leaf(10, "Cut", true, false),
                separator(),
                leaf(11, "Find", true, false),
                separator(),
                leaf(12, "Select All", true, false),
            ],
        }];
        let states = menu_item_states(&nodes);
        assert_eq!(
            states.iter().map(|s| s.id).collect::<Vec<u32>>(),
            vec![10, 11, 12],
            "separators are transparent to the state walk"
        );
    }
}
