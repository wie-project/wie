use super::{
    Context, Result, WinApiHandlerResult, WinApiState, WindowClassRecord, allocate_menu_handle,
    is_known_window, low_i32, read_guest_ansi_lossy, read_guest_utf16_lossy, read_typed_copy,
    write_guest_ansi_c_string, write_guest_utf16_c_string, write_typed_copy,
};
use crate::HandlerContext;
use crate::guest_layout::MenuItemInfo;
use crate::handles::{Hmenu, Hwnd};
use crate::kernel32::low_u32;
use crate::win64_args::{ArgReg, read_arg};
use wie_pe::resources::{MenuItemTemplate, MenuTemplate, parse_menu_template};

/// One fake USER32 menu: its handle and the ordered item list. A `Popup`
/// entry references another menu by handle, so the flat `Vec<MenuRecord>`
/// actually forms a tree.
#[derive(Debug, Clone)]
pub struct MenuRecord {
    /// Fake menu handle.
    pub handle: Hmenu,
    /// Items in append order; a `Vec` index is the `MF_BYPOSITION` position.
    pub items: Vec<MenuEntry>,
}

/// One item of a fake menu.
#[derive(Debug, Clone)]
pub enum MenuEntry {
    /// `MF_STRING` command item.
    Item {
        /// Command id (`wID`).
        id: u32,
        /// Item text.
        text: String,
        /// Whether the item is enabled (`MF_GRAYED`/`MF_DISABLED` clear it).
        enabled: bool,
        /// Whether the item is checked (`MF_CHECKED`).
        checked: bool,
    },
    /// `MF_POPUP` item — a structural link to another menu.
    Popup {
        /// Popup label text.
        text: String,
        /// Handle of the submenu this entry opens.
        submenu: Hmenu,
    },
    /// `MF_SEPARATOR`.
    Separator,
}

/// `MF_*` flags relevant to the mechanical menu tier. `MF_POPUP` and
/// `MF_SEPARATOR` are `pub(crate)` so the lib tests name the flags instead of
/// hardcoding the values.
pub(crate) const MF_SEPARATOR: u32 = 0x0800;
const MF_BYPOSITION: u32 = 0x0400;
pub(crate) const MF_POPUP: u32 = 0x0010;
const MF_CHECKED: u32 = 0x0008;
const MF_DISABLED: u32 = 0x0002;
const MF_GRAYED: u32 = 0x0001;

/// `MENUITEMINFO` `fMask` bits.
const MIIM_STATE: u32 = 0x0001;
const MIIM_ID: u32 = 0x0002;
const MIIM_SUBMENU: u32 = 0x0004;
const MIIM_TYPE: u32 = 0x0010;
/// `MIIM_STRING` — `dwTypeData`/`cch` carry the item text (the modern alias of
/// `MIIM_TYPE` for the string half; either bit makes the text authoritative).
const MIIM_STRING: u32 = 0x0040;
/// `MIIM_FTYPE` — `fType` carries the item type (`MFT_SEPARATOR`, …).
const MIIM_FTYPE: u32 = 0x0100;

/// `MENUITEMINFO` `fType` for a string item.
const MFT_STRING: u32 = 0x0000;
/// `MENUITEMINFO` `fType` for a separator (`MFT_SEPARATOR`).
const MFT_SEPARATOR: u32 = 0x0800;

/// Handles `USER32.dll!EnableMenuItem`.
pub fn handle_enable_menu_item(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let menu_handle = Hmenu::from(read_arg(engine, ArgReg::Rcx, "EnableMenuItem")?);

    let item_raw = read_arg(engine, ArgReg::Rdx, "EnableMenuItem")?;

    let flags_raw = read_arg(engine, ArgReg::R8, "EnableMenuItem")?;

    let item = low_u32(item_raw, "EnableMenuItem item")?;

    let flags = low_u32(flags_raw, "EnableMenuItem flags")?;

    let new_enabled = flags & (MF_GRAYED | MF_DISABLED) == 0;
    let (previous_flags, mutated) = mutate_item(
        state,
        menu_handle,
        item,
        flags & MF_BYPOSITION != 0,
        |entry| {
            if let MenuEntry::Item { enabled, .. } = entry {
                *enabled = new_enabled;
                true
            } else {
                false
            }
        },
    );

    if mutated {
        state.window_state().menu_dirty = true;
        state.window_state().touch_window_mirror();
    }

    // Windows returns -1 when no item matches; otherwise the previous state.
    let return_value = u64::from(if mutated { previous_flags } else { u32::MAX });

    ctx.finish(return_value)
}
/// Handles `USER32.dll!CheckMenuItem`.
pub fn handle_check_menu_item(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let menu_handle = Hmenu::from(read_arg(engine, ArgReg::Rcx, "CheckMenuItem")?);

    let item_raw = read_arg(engine, ArgReg::Rdx, "CheckMenuItem")?;

    let flags_raw = read_arg(engine, ArgReg::R8, "CheckMenuItem")?;

    let item = low_u32(item_raw, "CheckMenuItem item")?;

    let flags = low_u32(flags_raw, "CheckMenuItem flags")?;

    let new_checked = flags & MF_CHECKED != 0;
    let (previous_flags, mutated) = mutate_item(
        state,
        menu_handle,
        item,
        flags & MF_BYPOSITION != 0,
        |entry| {
            if let MenuEntry::Item { checked, .. } = entry {
                *checked = new_checked;
                true
            } else {
                false
            }
        },
    );

    if mutated {
        state.window_state().menu_dirty = true;
        state.window_state().touch_window_mirror();
    }

    let return_value = u64::from(if mutated { previous_flags } else { u32::MAX });

    ctx.finish(return_value)
}
pub(crate) fn handle_menu_success(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}
/// Handles `USER32.dll!GetMenu` — returns the HMENU for a window, or 0.
pub fn handle_get_menu(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hwnd = Hwnd::from(engine.read_rcx()?);
    let menu_handle = state
        .window_state()
        .windows
        .iter()
        .find(|w| w.handle == hwnd)
        .map_or(0, |w| w.menu_handle);
    ctx.finish(menu_handle)
}
/// Handles `USER32.dll!GetSubMenu` — the `HMENU` behind an `MF_POPUP` item.
///
/// `nPos` is a POSITION, always: `GetSubMenu` has no `MF_BYCOMMAND` form, so a
/// non-popup entry at that position (a command item or a separator) answers 0
/// the way an out-of-range position does.
pub fn handle_get_sub_menu(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let menu_handle = Hmenu::from(read_arg(engine, ArgReg::Rcx, "GetSubMenu")?);

    let position = low_i32(
        read_arg(engine, ArgReg::Rdx, "GetSubMenu")?,
        "GetSubMenu nPos",
    )?;

    let submenu = usize::try_from(position)
        .ok()
        .and_then(|position| {
            state
                .window_state()
                .menus
                .iter()
                .find(|menu| menu.handle == menu_handle)?
                .items
                .get(position)
                .and_then(|entry| match entry {
                    MenuEntry::Popup { submenu, .. } => Some(submenu.as_u64()),
                    _ => None,
                })
        })
        .unwrap_or(0);

    ctx.finish(submenu)
}

pub fn handle_create_menu(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let state = &mut *ctx.state;
    let handle = allocate_menu_handle(state)?;
    state.window_state().menus.push(MenuRecord {
        handle: Hmenu::from(handle),
        items: Vec::new(),
    });
    ctx.finish(handle)
}
/// Handles `USER32.dll!CreatePopupMenu`.
pub fn handle_create_popup_menu(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let state = &mut *ctx.state;
    let handle = allocate_menu_handle(state)?;
    state.window_state().menus.push(MenuRecord {
        handle: Hmenu::from(handle),
        items: Vec::new(),
    });
    ctx.finish(handle)
}
/// One loaded fake resource menu (`LoadMenuA/W` or a class `lpszMenuName`).
///
/// The parsed items live on `ProcessState::main_module_menus`, so the record
/// only carries the (module, resource id) pair needed to resolve them — and
/// that pair doubles as the cache key, so repeated loads return the same
/// `HMENU` (mirrors `AccelRecord`).
#[derive(Debug, Clone)]
pub struct ResourceMenuRecord {
    /// Fake `HMENU` returned to the guest.
    pub handle: Hmenu,
    /// Module instance the menu was loaded from.
    pub instance_handle: u64,
    /// Resource id the menu was loaded under.
    pub menu_id: u16,
}

/// Handles `USER32.dll!LoadMenuW`.
pub fn handle_load_menu_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_load_menu_impl(ctx, "LoadMenuW", true)
}
/// Handles `USER32.dll!LoadMenuA`.
pub fn handle_load_menu_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_load_menu_impl(ctx, "LoadMenuA", false)
}

/// Shared `LoadMenuA/W` implementation.
///
/// Win64 ABI: `rcx` = hinst, `rdx` = `lpMenuName`. The numbered menus of the
/// main EXE were parsed when it was loaded; a menu named by a string, or one of
/// another module, is read from that module's image.
fn handle_load_menu_impl(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let instance_handle = read_arg(engine, ArgReg::Rcx, api_name)?;
    let menu_name_raw = read_arg(engine, ArgReg::Rdx, api_name)?;

    let menu_id = if menu_name_raw >> 16 == 0 {
        u16::try_from(menu_name_raw & u64::from(u16::MAX)).unwrap_or(0)
    } else {
        0
    };

    let return_value = if menu_id == 0 || instance_handle != ctx.environment.image_base {
        load_image_menu(
            engine,
            state,
            ctx.environment,
            (instance_handle, menu_name_raw, wide),
        )?
    } else {
        load_resource_menu(state, instance_handle, menu_id)?
    };

    tracing::debug!(
        target: "wiegui",
        instance_handle,
        menu_id,
        hmenu = return_value,
        "{api_name}"
    );

    ctx.finish(return_value)
}

/// Resolve `(instance_handle, menu_id)` to a fake `HMENU`, caching it.
///
/// The template is converted into the same flat `MenuRecord` tree the
/// programmatic `CreateMenu`/`AppendMenu` path builds, so `GetMenuState`,
/// `GetMenuItemInfo` and the host `MacMenuBar` mirror work unchanged. An id
/// that does not match any parsed template resolves to `NULL`; a repeat load
/// of the same pair returns the previously allocated handle.
pub(crate) fn load_resource_menu(
    state: &mut WinApiState,
    instance_handle: u64,
    menu_id: u16,
) -> Result<u64> {
    // When the id exists in several locales, the UI language picks the
    // template (exact LANGID → neutral → en-US → first in directory order).
    let ui_language = state.ui_language();
    let template = super::lang::resolve_block(
        state
            .process
            .main_module_menus
            .iter()
            .filter(|template| template.id == u32::from(menu_id))
            .map(|template| (u32::from(template.lang), template)),
        ui_language,
    )
    .cloned();
    let Some(template) = template else {
        return Ok(0);
    };

    if let Some(record) = state
        .window_state()
        .resource_menus
        .iter()
        .find(|record| record.instance_handle == instance_handle && record.menu_id == menu_id)
    {
        return Ok(record.handle.as_u64());
    }

    let handle = allocate_menu_handle(state)?;
    build_template_menu_records(state, &template, handle)?;
    state
        .window_state()
        .resource_menus
        .push(ResourceMenuRecord {
            handle: Hmenu::from(handle),
            instance_handle,
            menu_id,
        });
    state.window_state().menu_dirty = true;
    state.window_state().touch_window_mirror();
    Ok(handle)
}

/// A new menu from the resource `(module, name, whether the name is UTF-16)`
/// of a mapped module; 0 when there is none.
fn load_image_menu(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    environment: crate::WinApiEnvironment,
    resource: (u64, u64, bool),
) -> Result<u64> {
    const RT_MENU: u16 = 4;
    let found =
        crate::kernel32::module::module_resource(engine, state, environment, resource, RT_MENU)?;
    let Some(template) = found.and_then(|(bytes, lang)| parse_menu_template(0, lang, &bytes))
    else {
        return Ok(0);
    };
    let handle = allocate_menu_handle(state)?;
    build_template_menu_records(state, &template, handle)?;
    state.window_state().menu_dirty = true;
    state.window_state().touch_window_mirror();
    Ok(handle)
}

/// A copy of a class's `lpszMenuName` that lives as long as the class: the
/// program may free its own once `RegisterClass` returns. A resource id is
/// returned as it is, and an empty or unreadable name is no menu.
pub(crate) fn keep_menu_name(
    engine: &mut dyn wie_cpu::CpuEngine,
    heap: &std::sync::Mutex<crate::GuestHeap>,
    name: u64,
    wide: bool,
) -> Result<u64> {
    if name >> 16 == 0 {
        return Ok(name);
    }
    let bytes = if wide {
        let text = read_guest_utf16_lossy(engine, name, 256).unwrap_or_default();
        let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
        crate::guest_string::utf16_units_to_le(&units)
    } else {
        let mut text = Vec::new();
        let mut unit = [0_u8];
        while text.len() < 256
            && engine.mem_read(name + text.len() as u64, &mut unit).is_ok()
            && unit != [0]
        {
            text.extend(unit);
        }
        text.push(0);
        text
    };
    if bytes.iter().all(|byte| *byte == 0) {
        return Ok(0);
    }
    let copy = heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .alloc_coherent(engine, bytes.len() as u64);
    if copy != 0 {
        engine.mem_write(copy, &bytes)?;
    }
    Ok(copy)
}

/// The menu a class names by a string (`lpszMenuName`), or 0.
pub(crate) fn load_named_class_menu(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    environment: crate::WinApiEnvironment,
    class: &super::WindowClassIdentifier,
    unicode: bool,
) -> Result<u64> {
    let named = super::find_window_class(state, class, unicode)
        .filter(|class| class.menu_name >> 16 != 0)
        .map(|class| (class.instance_handle, class.menu_name, class.unicode));
    match named {
        Some(resource) => load_image_menu(engine, state, environment, resource),
        None => Ok(0),
    }
}

/// Build the `MenuRecord` tree for a parsed `MenuTemplate`.
///
/// The top-level record gets `handle`; `MF_POPUP` items get fresh child
/// records (allocated before their parent entry references them), and
/// `MF_STRING`/`MF_SEPARATOR` items map 1:1 onto `MenuEntry`.
fn build_template_menu_records(
    state: &mut WinApiState,
    template: &MenuTemplate,
    handle: u64,
) -> Result<()> {
    let mut items = Vec::new();
    for item in &template.items {
        items.push(build_template_menu_entry(state, item)?);
    }
    state.window_state().menus.push(MenuRecord {
        handle: Hmenu::from(handle),
        items,
    });
    Ok(())
}

/// Convert one parsed `MenuItemTemplate` into the native `MenuEntry` the
/// programmatic path uses, building child records for popup submenus.
///
/// A separator is recognized two ways: the explicit `MF_SEPARATOR` bit, or
/// `text: None` — `windres` emits a `MENUITEM SEPARATOR` as a zero option
/// word + empty string, which the parser keeps as `flags: 0, text: None`.
fn build_template_menu_entry(
    state: &mut WinApiState,
    item: &MenuItemTemplate,
) -> Result<MenuEntry> {
    if item.flags & MF_POPUP != 0 {
        let submenu_handle = allocate_menu_handle(state)?;
        let mut sub_items = Vec::new();
        for sub in &item.sub {
            sub_items.push(build_template_menu_entry(state, sub)?);
        }
        state.window_state().menus.push(MenuRecord {
            handle: Hmenu::from(submenu_handle),
            items: sub_items,
        });
        Ok(MenuEntry::Popup {
            text: item.text.clone().unwrap_or_default(),
            submenu: Hmenu::from(submenu_handle),
        })
    } else if item.flags & MF_SEPARATOR != 0 || item.text.is_none() {
        Ok(MenuEntry::Separator)
    } else {
        Ok(MenuEntry::Item {
            id: item.id,
            text: item.text.clone().unwrap_or_default(),
            enabled: item.flags & (MF_GRAYED | MF_DISABLED) == 0,
            checked: item.flags & MF_CHECKED != 0,
        })
    }
}

/// Resolve the `HMENU` a new window record carries.
///
/// An explicit `hMenu` argument wins; otherwise a registered class's
/// `lpszMenuName` — a `MAKEINTRESOURCE` menu resource of the class's
/// module — is loaded (Windows applies the class menu to top-level windows
/// created without a menu). Unknown ids resolve to no menu; `CreateWindowEx`
/// loads a menu named by a string before it comes here.
pub(crate) fn resolve_class_menu(
    state: &mut WinApiState,
    explicit_menu: u64,
    class: Option<&WindowClassRecord>,
) -> Result<u64> {
    if explicit_menu != 0 {
        return Ok(explicit_menu);
    }
    let Some(class) = class else {
        return Ok(0);
    };
    if class.instance_handle == 0 || class.menu_name == 0 {
        return Ok(0);
    }
    if class.menu_name >> 16 != 0 {
        return Ok(0);
    }
    let menu_id = u16::try_from(class.menu_name & u64::from(u16::MAX)).unwrap_or(0);
    if menu_id == 0 {
        return Ok(0);
    }
    load_resource_menu(state, class.instance_handle, menu_id)
}
/// Handles `USER32.dll!AppendMenuA`.
pub fn handle_append_menu_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_append_menu_impl(ctx, "AppendMenuA", false)
}
/// Handles `USER32.dll!AppendMenuW`.
pub fn handle_append_menu_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_append_menu_impl(ctx, "AppendMenuW", true)
}
fn handle_append_menu_impl(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    unicode: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let menu_handle = Hmenu::from(read_arg(engine, ArgReg::Rcx, api_name)?);

    let flags_raw = read_arg(engine, ArgReg::Rdx, api_name)?;

    let item_id_raw = read_arg(engine, ArgReg::R8, api_name)?;

    let item_text_va = read_arg(engine, ArgReg::R9, api_name)?;

    let flags = u32::try_from(flags_raw & u64::from(u32::MAX))
        .with_context(|| format!("{api_name} flags do not fit u32"))?;

    let item_id = u32::try_from(item_id_raw & u64::from(u32::MAX))
        .with_context(|| format!("{api_name} item id does not fit u32"))?;

    let entry = read_menu_entry(engine, api_name, flags, item_id, item_text_va, unicode)?;

    let window_state = state.window_state();
    if !window_state.menus.iter().any(|m| m.handle == menu_handle) {
        // Lazily create the record for handles that bypassed CreateMenu /
        // CreatePopupMenu (e.g. GetSystemMenu).
        window_state.menus.push(MenuRecord {
            handle: menu_handle,
            items: Vec::new(),
        });
    }
    let record = window_state
        .menus
        .iter_mut()
        .find(|m| m.handle == menu_handle)
        .with_context(|| {
            format!(
                "{api_name}: menu {:#x} record missing",
                menu_handle.as_u64()
            )
        })?;
    record.items.push(entry);
    window_state.menu_dirty = true;
    window_state.touch_window_mirror();

    ctx.finish(1)
}

/// The entry that `AppendMenu` and `ModifyMenu` describe with `MF_*` flags, an
/// id or a submenu, and a text.
fn read_menu_entry(
    engine: &mut dyn wie_cpu::CpuEngine,
    api_name: &str,
    flags: u32,
    id: u32,
    text_va: u64,
    unicode: bool,
) -> Result<MenuEntry> {
    if flags & MF_SEPARATOR != 0 {
        return Ok(MenuEntry::Separator);
    }
    let text = if text_va == 0 {
        String::new()
    } else if unicode {
        read_guest_utf16_lossy(engine, text_va, 1024)
            .with_context(|| format!("failed to read {api_name} item text"))?
    } else {
        read_guest_ansi_lossy(engine, text_va, 1024)
            .with_context(|| format!("failed to read {api_name} item text"))?
    };
    Ok(if flags & MF_POPUP != 0 {
        MenuEntry::Popup {
            text,
            submenu: Hmenu::from(u64::from(id)),
        }
    } else {
        MenuEntry::Item {
            id,
            text,
            enabled: flags & (MF_GRAYED | MF_DISABLED) == 0,
            checked: flags & MF_CHECKED != 0,
        }
    })
}
/// Handles `USER32.dll!InsertMenuItemA`.
pub fn handle_insert_menu_item_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_insert_menu_item_impl(ctx, "InsertMenuItemA", false)
}
/// Handles `USER32.dll!InsertMenuItemW`.
pub fn handle_insert_menu_item_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_insert_menu_item_impl(ctx, "InsertMenuItemW", true)
}
fn handle_insert_menu_item_impl(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    unicode: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let menu_handle = Hmenu::from(read_arg(engine, ArgReg::Rcx, api_name)?);

    let item_value = read_arg(engine, ArgReg::Rdx, api_name)?;

    let by_position = read_arg(engine, ArgReg::R8, api_name)? != 0;

    let info_va = read_arg(engine, ArgReg::R9, api_name)?;

    if info_va == 0 {
        // The MENUITEMINFO *is* the item; without it there is nothing to insert.
        return ctx.finish(0);
    }

    let info = read_typed_copy::<MenuItemInfo>(engine, info_va)
        .with_context(|| format!("failed to read {api_name} MENUITEMINFO"))?;

    let text = read_menu_item_info_text(engine, &info, unicode)
        .with_context(|| format!("failed to read {api_name} item text"))?;

    let entry = menu_entry_from_info(&info, text);
    let item_id = low_u32(item_value, api_name)?;

    let window_state = state.window_state();
    if !window_state.menus.iter().any(|m| m.handle == menu_handle) {
        // A handle that bypassed CreateMenu/CreatePopupMenu (GetSystemMenu)
        // gets its record on first use, exactly as AppendMenu does.
        window_state.menus.push(MenuRecord {
            handle: menu_handle,
            items: Vec::new(),
        });
    }
    let record = window_state
        .menus
        .iter_mut()
        .find(|m| m.handle == menu_handle)
        .with_context(|| {
            format!(
                "{api_name}: menu {:#x} record missing",
                menu_handle.as_u64()
            )
        })?;
    // `fByPosition` inserts AT the index; otherwise at the item whose command
    // id matches, and at the end when no item carries that id (Windows appends
    // in that case too).
    let index = if by_position {
        usize::try_from(item_value)
            .unwrap_or(usize::MAX)
            .min(record.items.len())
    } else {
        record
            .items
            .iter()
            .position(|entry| entry_id(entry) == item_id)
            .unwrap_or(record.items.len())
    };
    record.items.insert(index, entry);
    window_state.menu_dirty = true;
    window_state.touch_window_mirror();

    ctx.finish(1)
}

/// Build the menu entry a guest `MENUITEMINFO` describes.
///
/// The `fMask` bits select which fields are meaningful; an unset bit leaves the
/// corresponding default (`wID` 0, enabled, unchecked, string type).
fn menu_entry_from_info(info: &MenuItemInfo, text: String) -> MenuEntry {
    let typed = info.f_mask & (MIIM_TYPE | MIIM_FTYPE) != 0;
    if typed && info.f_type & MFT_SEPARATOR != 0 {
        return MenuEntry::Separator;
    }
    if info.f_mask & MIIM_SUBMENU != 0 && info.submenu_handle != 0 {
        return MenuEntry::Popup {
            text,
            submenu: Hmenu::from(info.submenu_handle),
        };
    }
    MenuEntry::Item {
        id: info.w_id,
        text,
        enabled: info.f_state & (MF_GRAYED | MF_DISABLED) == 0,
        checked: info.f_state & MF_CHECKED != 0,
    }
}

/// The item text a `MENUITEMINFO` carries, or "" when this `fMask` has no text
/// half.
///
/// `cch` is the caller's length when it is nonzero (a menu item string is not
/// required to be NUL-terminated); a zero `cch` falls back to the
/// NUL-terminated read.
fn read_menu_item_info_text(
    engine: &mut dyn wie_cpu::CpuEngine,
    info: &MenuItemInfo,
    unicode: bool,
) -> Result<String> {
    if info.f_mask & (MIIM_TYPE | MIIM_STRING) == 0 || info.type_data_ptr == 0 {
        return Ok(String::new());
    }
    let max_characters = if info.cch == 0 {
        1024
    } else {
        usize::try_from(info.cch).context("MENUITEMINFO.cch does not fit usize")?
    };
    if unicode {
        read_guest_utf16_lossy(engine, info.type_data_ptr, max_characters)
    } else {
        read_guest_ansi_lossy(engine, info.type_data_ptr, max_characters)
    }
}

/// Handles `USER32.dll!SetMenu` — stores the handle on the window record.
///
/// The host reads `WindowRecord.menu_handle` (via `GetMenu`) to surface the
/// window's menu in the macOS application menu bar, so a success stub that
/// drops the handle would leave that path empty.
pub fn handle_set_menu(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hwnd = Hwnd::from(read_arg(engine, ArgReg::Rcx, "SetMenu")?);
    let menu_handle = read_arg(engine, ArgReg::Rdx, "SetMenu")?;
    let window_state = state.window_state();
    if let Some(window) = window_state.windows.iter_mut().find(|w| w.handle == hwnd) {
        window.menu_handle = menu_handle;
        window_state.menu_dirty = true;
        window_state.touch_window_mirror();
    }
    ctx.finish(1)
}
/// Handles `USER32.dll!DestroyMenu`.
pub fn handle_destroy_menu(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let menu_handle = Hmenu::from(read_arg(engine, ArgReg::Rcx, "DestroyMenu")?);
    let window_state = state.window_state();
    // YAGNI: DestroyMenu does not tear down resource_menus entries — a
    // resource menu is a (module, id)-keyed cache shared by repeated
    // LoadMenu calls, not a per-destroy handle.
    let before = window_state.menus.len();
    window_state.menus.retain(|m| m.handle != menu_handle);
    if window_state.menus.len() != before {
        window_state.menu_dirty = true;
        window_state.touch_window_mirror();
    }
    handle_menu_success(ctx)
}
/// Handles `USER32.dll!RemoveMenu`: the item goes, a submenu it opened stays.
pub fn handle_remove_menu(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    remove_menu_item(ctx, "RemoveMenu", false)
}
/// Handles `USER32.dll!DeleteMenu`: the item goes, with the submenu it opened.
pub fn handle_delete_menu(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    remove_menu_item(ctx, "DeleteMenu", true)
}

fn remove_menu_item(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    with_submenu: bool,
) -> Result<WinApiHandlerResult> {
    let menu_handle = Hmenu::from(read_arg(ctx.engine, ArgReg::Rcx, api_name)?);
    let item = read_arg(ctx.engine, ArgReg::Rdx, api_name)?;
    let flags = low_u32(read_arg(ctx.engine, ArgReg::R8, api_name)?, api_name)?;
    let window_state = ctx.state.window_state();
    let by_position = flags & MF_BYPOSITION != 0;
    let Some(at) = resolve_entry_pos(&window_state.menus, menu_handle, item, by_position) else {
        return ctx.finish(0);
    };
    let removed = window_state
        .menus
        .get_mut(at.record)
        .map(|record| record.items.remove(at.item));
    if with_submenu && let Some(MenuEntry::Popup { submenu, .. }) = removed {
        window_state.menus.retain(|menu| menu.handle != submenu);
    }
    window_state.menu_dirty = true;
    window_state.touch_window_mirror();
    ctx.finish(1)
}
/// Handles `USER32.dll!ModifyMenuA`.
pub fn handle_modify_menu_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    modify_menu(ctx, "ModifyMenuA", false)
}
/// Handles `USER32.dll!ModifyMenuW`.
pub fn handle_modify_menu_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    modify_menu(ctx, "ModifyMenuW", true)
}

/// `BOOL ModifyMenu(HMENU, UINT uPosition, UINT uFlags, UINT_PTR, LPCTSTR)`.
fn modify_menu(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    unicode: bool,
) -> Result<WinApiHandlerResult> {
    let menu_handle = Hmenu::from(read_arg(ctx.engine, ArgReg::Rcx, api_name)?);
    let item = low_u32(read_arg(ctx.engine, ArgReg::Rdx, api_name)?, api_name)?;
    let flags = low_u32(read_arg(ctx.engine, ArgReg::R8, api_name)?, api_name)?;
    let id = low_u32(read_arg(ctx.engine, ArgReg::R9, api_name)?, api_name)?;
    let text_va = crate::win64_args::arg(ctx.engine, 4)?;
    let entry = read_menu_entry(ctx.engine, api_name, flags, id, text_va, unicode)?;
    let by_position = flags & MF_BYPOSITION != 0;
    let (_, replaced) = mutate_item(ctx.state, menu_handle, item, by_position, |old| {
        *old = entry;
        true
    });
    if replaced {
        ctx.state.window_state().menu_dirty = true;
        ctx.state.window_state().touch_window_mirror();
    }
    ctx.finish(u64::from(replaced))
}

/// Handles `USER32.dll!GetMenuItemCount`: -1 for what is no menu.
pub fn handle_get_menu_item_count(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let menu_handle = Hmenu::from(read_arg(ctx.engine, ArgReg::Rcx, "GetMenuItemCount")?);
    let menus = &ctx.state.window_state().menus;
    let count = menus
        .iter()
        .find(|menu| menu.handle == menu_handle)
        .map_or(u32::MAX, |menu| {
            u32::try_from(menu.items.len()).unwrap_or(u32::MAX)
        });
    ctx.finish(u64::from(count))
}

/// Handles `USER32.dll!GetMenuItemID(HMENU, int)`: -1 for a submenu or for no
/// item.
pub fn handle_get_menu_item_id(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let menu_handle = Hmenu::from(read_arg(ctx.engine, ArgReg::Rcx, "GetMenuItemID")?);
    let position = read_arg(ctx.engine, ArgReg::Rdx, "GetMenuItemID")? & u64::from(u32::MAX);
    let position = usize::try_from(position)?;
    let menus = &ctx.state.window_state().menus;
    let menu = menus.iter().find(|menu| menu.handle == menu_handle);
    let id = match menu.and_then(|menu| menu.items.get(position)) {
        Some(MenuEntry::Item { id, .. }) => *id,
        Some(MenuEntry::Separator) => 0,
        Some(MenuEntry::Popup { .. }) | None => u32::MAX,
    };
    ctx.finish(u64::from(id))
}

/// Handles `USER32.dll!InsertMenuA/W(HMENU, UINT position, UINT flags, UINT_PTR
/// id, LPCTSTR text)`: at the end when there is no such item.
pub fn handle_insert_menu<const WIDE: bool>(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const API: &str = "InsertMenu";
    let engine = &mut *ctx.engine;
    let menu_handle = Hmenu::from(read_arg(engine, ArgReg::Rcx, API)?);
    let position = low_u32(read_arg(engine, ArgReg::Rdx, API)?, API)?;
    let flags = low_u32(read_arg(engine, ArgReg::R8, API)?, API)?;
    let id = low_u32(read_arg(engine, ArgReg::R9, API)?, API)?;
    let text_va = crate::win64_args::arg(engine, 4)?;
    let entry = read_menu_entry(engine, API, flags, id, text_va, WIDE)?;
    let window_state = ctx.state.window_state();
    let menu = window_state
        .menus
        .iter_mut()
        .find(|menu| menu.handle == menu_handle);
    let Some(menu) = menu else {
        return ctx.finish(0);
    };
    let at = if flags & MF_BYPOSITION == 0 {
        menu.items
            .iter()
            .position(|item| entry_id(item) == position)
    } else {
        usize::try_from(position).ok()
    };
    let end = menu.items.len();
    menu.items.insert(at.unwrap_or(end).min(end), entry);
    window_state.menu_dirty = true;
    window_state.touch_window_mirror();
    ctx.finish(1)
}

/// `int GetMenuString(HMENU, UINT uIDItem, LPTSTR, int cchMax, UINT flags)`:
/// the characters copied, or the length of the text when there is no buffer.
pub fn handle_get_menu_string(
    ctx: &mut HandlerContext<'_>,
    unicode: bool,
) -> Result<WinApiHandlerResult> {
    const API: &str = "GetMenuString";
    let menu_handle = Hmenu::from(read_arg(ctx.engine, ArgReg::Rcx, API)?);
    let item = read_arg(ctx.engine, ArgReg::Rdx, API)?;
    let buffer_va = read_arg(ctx.engine, ArgReg::R8, API)?;
    let capacity = usize::try_from(low_u32(read_arg(ctx.engine, ArgReg::R9, API)?, API)?)?;
    let by_position = crate::win64_args::arg(ctx.engine, 4)? & u64::from(MF_BYPOSITION) != 0;
    let menus = &ctx.state.window_state().menus;
    let Some(entry) = find_menu_entry(menus, menu_handle, item, by_position) else {
        return ctx.finish(0);
    };
    let length = if buffer_va == 0 || capacity == 0 {
        entry.text.encode_utf16().count()
    } else if unicode {
        write_guest_utf16_c_string(ctx.engine, buffer_va, capacity, &entry.text)?
    } else {
        write_guest_ansi_c_string(ctx.engine, buffer_va, capacity, &entry.text)?
    };
    ctx.finish(u64::try_from(length)?)
}
/// Handles `USER32.dll!GetSystemMenu`: the window's own menu, with the standard
/// commands. Guests read and set the state of a title bar button there: Electron
/// ignores a click on its close button unless `SC_CLOSE` is there and enabled.
pub fn handle_get_system_menu(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const COMMANDS: [(u32, &str); 7] = [
        (0xF120, "&Restore"),
        (0xF010, "&Move"),
        (0xF000, "&Size"),
        (0xF020, "Mi&nimize"),
        (0xF030, "Ma&ximize"),
        (0, ""),
        (0xF060, "&Close\tAlt+F4"),
    ];
    let window_handle = read_arg(&mut *ctx.engine, ArgReg::Rcx, "GetSystemMenu")?;
    let revert = read_arg(&mut *ctx.engine, ArgReg::Rdx, "GetSystemMenu")? as u32 != 0;
    let state = &mut *ctx.state;
    if !is_known_window(state, window_handle) {
        return ctx.finish(0);
    }
    if revert {
        forget_system_menu(state, window_handle);
        return ctx.finish(0);
    }
    if let Some(menu) = state.window_state().system_menus.get(&window_handle) {
        let menu = menu.as_u64();
        return ctx.finish(menu);
    }
    let handle = allocate_menu_handle(state)?;
    let items = COMMANDS
        .iter()
        .map(|&(id, text)| match id {
            0 => MenuEntry::Separator,
            _ => MenuEntry::Item {
                id,
                text: text.to_owned(),
                enabled: true,
                checked: false,
            },
        })
        .collect();
    let menu = Hmenu::from(handle);
    let window_state = state.window_state();
    window_state.menus.push(MenuRecord {
        handle: menu,
        items,
    });
    window_state.system_menus.insert(window_handle, menu);
    ctx.finish(handle)
}

/// Drop the system menu of a window: `GetSystemMenu` with `bRevert`, and the end
/// of the window.
pub(crate) fn forget_system_menu(state: &mut WinApiState, window_handle: u64) {
    let window_state = state.window_state();
    if let Some(menu) = window_state.system_menus.remove(&window_handle) {
        window_state.menus.retain(|record| record.handle != menu);
    }
}
pub fn handle_get_menu_item_info_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_get_menu_item_info_impl(ctx, "GetMenuItemInfoA", false)
}
/// Handles `USER32.dll!GetMenuItemInfoW`.
pub fn handle_get_menu_item_info_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_get_menu_item_info_impl(ctx, "GetMenuItemInfoW", true)
}
fn handle_get_menu_item_info_impl(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    unicode: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let menu_handle = Hmenu::from(read_arg(engine, ArgReg::Rcx, api_name)?);

    let item_value = read_arg(engine, ArgReg::Rdx, api_name)?;

    let by_position_raw = read_arg(engine, ArgReg::R8, api_name)?;

    let info_va = read_arg(engine, ArgReg::R9, api_name)?;

    let by_position = by_position_raw != 0;
    let success = info_va != 0
        && fill_menu_item_info(
            engine,
            state,
            menu_handle,
            item_value,
            by_position,
            info_va,
            unicode,
        )
        .with_context(|| format!("failed to fill {api_name} MENUITEMINFO"))?;

    let return_value = u64::from(success);

    ctx.finish(return_value)
}

/// Reconstructed `MF_*` state flags for an entry, as reported by
/// `GetMenuState` and `MENUITEMINFO.fState`.
fn entry_flags(entry: &MenuEntry) -> u32 {
    match entry {
        MenuEntry::Item {
            enabled, checked, ..
        } => {
            let mut flags = 0;
            if !*enabled {
                flags |= MF_GRAYED;
            }
            if *checked {
                flags |= MF_CHECKED;
            }
            flags
        }
        MenuEntry::Popup { .. } => MF_POPUP,
        MenuEntry::Separator => MF_SEPARATOR,
    }
}

/// `wID` a menu entry reports; popups report their submenu handle, matching
/// the `(UINT_PTR)` id AppendMenu stored.
fn entry_id(entry: &MenuEntry) -> u32 {
    match entry {
        MenuEntry::Item { id, .. } => *id,
        MenuEntry::Popup { submenu, .. } => u32::try_from(submenu.as_u64()).unwrap_or(u32::MAX),
        MenuEntry::Separator => 0,
    }
}

/// Position of an entry within the menus tree.
struct EntryPos {
    record: usize,
    item: usize,
}

/// Depth-first search for the first entry with command id `item_id`, starting
/// at the menu `menu_handle` and descending into popup submenus.
fn find_entry_pos(menus: &[MenuRecord], menu_handle: Hmenu, item_id: u32) -> Option<EntryPos> {
    let record_index = menus.iter().position(|m| m.handle == menu_handle)?;
    let mut visited = vec![record_index];
    find_in_record(menus, record_index, item_id, &mut visited)
}

fn find_in_record(
    menus: &[MenuRecord],
    record_index: usize,
    item_id: u32,
    visited: &mut Vec<usize>,
) -> Option<EntryPos> {
    let record = menus.get(record_index)?;
    for (index, entry) in record.items.iter().enumerate() {
        match entry {
            MenuEntry::Item { id, .. } if *id == item_id => {
                return Some(EntryPos {
                    record: record_index,
                    item: index,
                });
            }
            MenuEntry::Popup { submenu, .. } => {
                let Some(sub_index) = menus.iter().position(|m| m.handle == *submenu) else {
                    continue;
                };
                if visited.contains(&sub_index) {
                    continue; // cycle guard
                }
                visited.push(sub_index);
                if let Some(pos) = find_in_record(menus, sub_index, item_id, visited) {
                    return Some(pos);
                }
                visited.pop();
            }
            _ => {}
        }
    }
    None
}

/// Resolve `(menu_handle, item_value, by_position)` to an entry position:
/// by position the value is a `Vec` index of that menu's items; otherwise a
/// depth-first command-id search.
fn resolve_entry_pos(
    menus: &[MenuRecord],
    menu_handle: Hmenu,
    item_value: u64,
    by_position: bool,
) -> Option<EntryPos> {
    let record_index = menus.iter().position(|m| m.handle == menu_handle)?;
    if by_position {
        let position = usize::try_from(item_value).ok()?;
        menus.get(record_index)?.items.get(position)?;
        Some(EntryPos {
            record: record_index,
            item: position,
        })
    } else {
        let item_id = u32::try_from(item_value & u64::from(u32::MAX)).ok()?;
        find_entry_pos(menus, menu_handle, item_id)
    }
}

/// Apply `mutate` to the item found by `(menu_handle, item_value, by_position)`.
/// Returns the previous reconstructed flags and whether the item was mutated.
fn mutate_item(
    state: &mut WinApiState,
    menu_handle: Hmenu,
    item_value: u32,
    by_position: bool,
    mutate: impl FnOnce(&mut MenuEntry) -> bool,
) -> (u32, bool) {
    let window_state = state.window_state();
    let Some(pos) = resolve_entry_pos(
        &window_state.menus,
        menu_handle,
        u64::from(item_value),
        by_position,
    ) else {
        return (u32::MAX, false);
    };
    let Some(entry) = window_state
        .menus
        .get_mut(pos.record)
        .and_then(|m| m.items.get_mut(pos.item))
    else {
        return (u32::MAX, false);
    };
    let previous = entry_flags(entry);
    (previous, mutate(entry))
}

/// Data a guest-visible menu query needs (`GetMenuState`, `GetMenuItemInfo`).
struct ResolvedMenuEntry {
    /// `wID` reported to the guest (submenu handle for popups).
    id: u32,
    /// Item text (empty for separators).
    text: String,
    /// Reconstructed `MF_*` state flags.
    flags: u32,
}

/// Look up a menu entry by id (recursive) or by position.
fn find_menu_entry(
    menus: &[MenuRecord],
    menu_handle: Hmenu,
    item_value: u64,
    by_position: bool,
) -> Option<ResolvedMenuEntry> {
    let record_index = menus.iter().position(|m| m.handle == menu_handle)?;
    let entry = if by_position {
        let position = usize::try_from(item_value).ok()?;
        menus.get(record_index)?.items.get(position)?
    } else {
        let item_id = u32::try_from(item_value & u64::from(u32::MAX)).ok()?;
        let pos = find_entry_pos(menus, menu_handle, item_id)?;
        menus.get(pos.record)?.items.get(pos.item)?
    };
    Some(ResolvedMenuEntry {
        id: entry_id(entry),
        text: match entry {
            MenuEntry::Item { text, .. } | MenuEntry::Popup { text, .. } => text.clone(),
            MenuEntry::Separator => String::new(),
        },
        flags: entry_flags(entry),
    })
}

/// Fill the guest `MENUITEMINFO` for the requested `fMask` bits.
fn fill_menu_item_info(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    menu_handle: Hmenu,
    item_value: u64,
    by_position: bool,
    info_va: u64,
    unicode: bool,
) -> Result<bool> {
    let Some(item) = find_menu_entry(
        &state.window_state().menus,
        menu_handle,
        item_value,
        by_position,
    ) else {
        return Ok(false);
    };

    // MENUITEMINFO is an in/out struct: the guest's untouched fields (cbSize,
    // hSubMenu, hbmp*, dwItemData, hbmpItem) must survive the write. Snapshot
    // the whole struct (it is Copy), edit the mask-selected fields, write it
    // back — two shared-lock borrows with engine I/O (the string writes)
    // between them. The layout + pinned offsets (dwTypeData @56, cch @64)
    // live in `crate::guest_layout::MenuItemInfo`.
    let mut info =
        read_typed_copy::<MenuItemInfo>(engine, info_va).context("failed to read MENUITEMINFO")?;

    if info.f_mask & MIIM_STATE != 0 {
        info.f_state = item.flags & 0x00ff;
    }

    if info.f_mask & MIIM_ID != 0 {
        info.w_id = item.id;
    }

    if info.f_mask & MIIM_TYPE != 0 {
        info.f_type = MFT_STRING;

        let capacity = usize::try_from(info.cch).context("MENUITEMINFO.cch does not fit usize")?;

        if info.type_data_ptr != 0 && capacity > 0 {
            let copied = if unicode {
                write_guest_utf16_c_string(engine, info.type_data_ptr, capacity, &item.text)?
            } else {
                write_guest_ansi_c_string(engine, info.type_data_ptr, capacity, &item.text)?
            };
            info.cch = u32::try_from(copied).context("menu text length does not fit u32")?;
        }
    }

    write_typed_copy(engine, info_va, info).context("failed to write MENUITEMINFO")?;

    Ok(true)
}

/// Handles `USER32.dll!GetMenuState`.
pub fn handle_get_menu_state(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let menu_handle = Hmenu::from(read_arg(engine, ArgReg::Rcx, "GetMenuState")?);

    let item_value = read_arg(engine, ArgReg::Rdx, "GetMenuState")?;

    let flags_raw = read_arg(engine, ArgReg::R8, "GetMenuState")?;

    let flags = low_u32(flags_raw, "GetMenuState flags")?;

    let by_position = flags & MF_BYPOSITION != 0;

    let return_value = find_menu_entry(
        &state.window_state().menus,
        menu_handle,
        item_value,
        by_position,
    )
    .map_or(u64::from(u32::MAX), |item| u64::from(item.flags));

    ctx.finish(return_value)
}

/// Handles `USER32.dll!DrawMenuBar` (rendering deferred; always succeeds).
pub fn handle_draw_menu_bar(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_menu_success(ctx)
}
/// Handles `USER32.dll!SetMenuItemInfoA`.
pub fn handle_set_menu_item_info_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_set_menu_item_info_impl(ctx, "SetMenuItemInfoA", false)
}
/// Handles `USER32.dll!SetMenuItemInfoW`.
pub fn handle_set_menu_item_info_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_set_menu_item_info_impl(ctx, "SetMenuItemInfoW", true)
}
fn handle_set_menu_item_info_impl(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    unicode: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let menu_handle = Hmenu::from(read_arg(engine, ArgReg::Rcx, api_name)?);

    let item_value = read_arg(engine, ArgReg::Rdx, api_name)?;

    let by_position = read_arg(engine, ArgReg::R8, api_name)? != 0;

    let info_va = read_arg(engine, ArgReg::R9, api_name)?;

    if info_va == 0 {
        return ctx.finish(0);
    }

    let info = read_typed_copy::<MenuItemInfo>(engine, info_va)
        .with_context(|| format!("failed to read {api_name} MENUITEMINFO"))?;

    // Only a mask bit that carries text makes the text authoritative; a caller
    // that asks about state alone must not blank the item's label.
    let text = (info.f_mask & (MIIM_TYPE | MIIM_STRING) != 0)
        .then(|| read_menu_item_info_text(engine, &info, unicode))
        .transpose()
        .with_context(|| format!("failed to read {api_name} item text"))?;

    let window_state = state.window_state();
    let Some(pos) = resolve_entry_pos(&window_state.menus, menu_handle, item_value, by_position)
    else {
        return ctx.finish(0);
    };
    let Some(entry) = window_state
        .menus
        .get_mut(pos.record)
        .and_then(|menu| menu.items.get_mut(pos.item))
    else {
        return ctx.finish(0);
    };

    if info.f_mask & MIIM_STATE != 0
        && let MenuEntry::Item {
            enabled, checked, ..
        } = entry
    {
        *enabled = info.f_state & (MF_GRAYED | MF_DISABLED) == 0;
        *checked = info.f_state & MF_CHECKED != 0;
    }
    if info.f_mask & MIIM_ID != 0
        && let MenuEntry::Item { id, .. } = entry
    {
        *id = info.w_id;
    }
    if info.f_mask & MIIM_SUBMENU != 0
        && let MenuEntry::Popup { submenu, .. } = entry
    {
        *submenu = Hmenu::from(info.submenu_handle);
    }
    if let Some(text) = text {
        match entry {
            MenuEntry::Item {
                text: item_text, ..
            }
            | MenuEntry::Popup {
                text: item_text, ..
            } => {
                *item_text = text;
            }
            // A separator has no label to set; the call still succeeded.
            MenuEntry::Separator => {}
        }
    }
    window_state.menu_dirty = true;
    window_state.touch_window_mirror();

    ctx.finish(1)
}
/// Handles `USER32.dll!CheckMenuRadioItem`.
pub fn handle_check_menu_radio_item(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_menu_success(ctx)
}
