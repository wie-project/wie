//! `IFileOpenDialog` / `IFileSaveDialog`: the COM file dialogs, on the native
//! macOS panels.
//!
//! Chromium, Electron and most applications since Vista ask for a file here
//! and never call `GetOpenFileName`. The panel is the same one, reached through
//! the same bridge: `Show` parks the guest thread on the first entry and
//! records the pick on the second (see [`super::file`]).
//!
//! The pick comes back as `IShellItem` objects that know one thing, their file
//! system path. An item the guest passes *in* (`SetFolder`) is an object of the
//! guest's own `shell32`, which a host handler cannot call, so the panel opens
//! where the user last was instead.

use anyhow::Result;
use foldhash::HashMap;

use super::file::{apply_default_extension, guest_paths_for_pick, parse_ofn_filter};
use crate::fake_va::EXT_COM_COMDLG_BASE;
use crate::guest_memory::{read_bytes, read_u64, write_u32, write_u64};
use crate::guest_string::read_utf16_lossy;
use crate::host_com::{IID_ICLASSFACTORY, IID_IUNKNOWN, alloc_ext_com_object, parse_com_slot};
use crate::state::{FileDialogRequest, GuestCallbackRequest, OuterReturn, PendingNativeFileDialog};
use crate::user32::dialog::{ModalFrame, ModalResult, NativePanelCtx, NativePanelKind};
use crate::{HandlerContext, WinApiControlSignal, WinApiHandlerResult, WinApiState};

const S_OK: u64 = 0;
const S_FALSE: u64 = 1;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_FAIL: u64 = 0x8000_4005;
const E_UNEXPECTED: u64 = 0x8000_FFFF;
const E_INVALIDARG: u64 = 0x8007_0057;
const E_OUTOFMEMORY: u64 = 0x8007_000E;
const CLASS_E_CLASSNOTAVAILABLE: u64 = 0x8004_0111;
/// `HRESULT_FROM_WIN32(ERROR_CANCELLED)`: the user closed the panel.
const E_CANCELLED: u64 = 0x8007_04C7;

/// `FILEOPENDIALOGOPTIONS` bits the panel can honour.
const FOS_PICKFOLDERS: u32 = 0x20;
const FOS_ALLOWMULTISELECT: u32 = 0x200;
/// What a new dialog reports: `NOCHANGEDIR | PATHMUSTEXIST` plus
/// `FILEMUSTEXIST` (open) or `OVERWRITEPROMPT | NOREADONLYRETURN` (save).
const OPEN_DEFAULTS: u32 = 0x1808;
const SAVE_DEFAULTS: u32 = 0x880A;

/// `SFGAO_FILESYSTEM` and `SFGAO_FOLDER`.
const SFGAO_FILESYSTEM: u32 = 0x4000_0000;
const SFGAO_FOLDER: u32 = 0x2000_0000;

/// Cap for the strings a dialog is configured with, in UTF-16 units.
const MAX_TEXT: usize = 32_768;

const IFACE_FACTORY: u16 = EXT_COM_COMDLG_BASE;
const IFACE_DIALOG: u16 = EXT_COM_COMDLG_BASE + 1;
const IFACE_ITEM: u16 = EXT_COM_COMDLG_BASE + 2;
const IFACE_ITEM_ARRAY: u16 = EXT_COM_COMDLG_BASE + 3;

/// The guest memory form of a GUID whose last eight bytes are `tail`.
const fn guid(data1: u32, data2: u16, data3: u16, tail: u64) -> [u8; 16] {
    let [a, b, c, d] = data1.to_le_bytes();
    let [e, f] = data2.to_le_bytes();
    let [g, h] = data3.to_le_bytes();
    let [i, j, k, l, m, n, o, p] = tail.to_be_bytes();
    [a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p]
}

const CLSID_FILE_OPEN_DIALOG: [u8; 16] = guid(0xDC1C_5A9C, 0xE88A, 0x4DDE, 0xA5A1_60F8_2A20_AEF7);
const CLSID_FILE_SAVE_DIALOG: [u8; 16] = guid(0xC0B4_E2F3, 0xBA21, 0x4773, 0x8DBA_335E_C946_EB8B);
const IID_IMODAL_WINDOW: [u8; 16] = guid(0xB4DB_1657, 0x70D7, 0x485E, 0x8E3E_6FCB_5A5C_1802);
const IID_IFILE_DIALOG: [u8; 16] = guid(0x42F8_5136, 0xDB7E, 0x439C, 0x85F1_E407_5D13_5FC8);
const IID_IFILE_OPEN_DIALOG: [u8; 16] = guid(0xD57C_7288, 0xD4AD, 0x4768, 0xBE02_9D96_9532_D960);
const IID_IFILE_SAVE_DIALOG: [u8; 16] = guid(0x84BC_CD23, 0x5FDE, 0x4CDB, 0xAEA4_AF64_B83D_78AB);
const IID_ISHELL_ITEM: [u8; 16] = guid(0x4382_6D1E, 0xE718, 0x42EE, 0xBC55_A1E2_61C3_7BFE);
const IID_ISHELL_ITEM_ARRAY: [u8; 16] = guid(0xB63E_A76D, 0x1F85, 0x456F, 0xA19C_4815_9EFA_858B);

/// One picked file or folder.
#[derive(Debug, Clone)]
struct Item {
    path: String,
    is_folder: bool,
}

/// How the guest configured one dialog, and what the user picked in it.
#[derive(Debug, Default)]
struct Dialog {
    save: bool,
    options: u32,
    type_index: u32,
    title: String,
    file_name: String,
    default_extension: String,
    /// `[name, patterns, name, patterns, …]`, the `lpstrFilter` order.
    filters: Vec<String>,
    picked: Vec<Item>,
    /// The guest's `IFileDialogEvents`, or 0.
    events: u64,
    /// The modal frame of a panel whose `OnFileOk` is running.
    closing: Option<ModalFrame>,
}

#[derive(Debug)]
enum Object {
    Factory { save: bool },
    Dialog(Box<Dialog>),
    Item(Item),
    Items(Vec<Item>),
}

/// The live COM objects of this module, by guest address, with their counts.
#[derive(Debug, Default)]
pub(crate) struct ItemDialogState {
    objects: HashMap<u64, (u32, Object)>,
}

impl ItemDialogState {
    fn dialog(&mut self, this: u64) -> Option<&mut Dialog> {
        match self.objects.get_mut(&this) {
            Some((_, Object::Dialog(dialog))) => Some(dialog),
            _ => None,
        }
    }

    fn count(&mut self, this: u64, up: bool) -> u32 {
        let Some((count, _)) = self.objects.get_mut(&this) else {
            return 0;
        };
        *count = if up {
            count.saturating_add(1)
        } else {
            count.saturating_sub(1)
        };
        let left = *count;
        if left == 0 {
            self.objects.remove(&this);
        }
        left
    }
}

/// `DllGetClassObject` of `comdlg32.dll`, which serves only the two dialogs.
pub(super) fn handle_dll_get_class_object(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let clsid = guid_arg(ctx, 0)?;
    let riid = guid_arg(ctx, 1)?;
    let out = ctx_arg(ctx, 2)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, 0)?;
    let save = match clsid {
        CLSID_FILE_OPEN_DIALOG => false,
        CLSID_FILE_SAVE_DIALOG => true,
        _ => return ctx.finish(CLASS_E_CLASSNOTAVAILABLE),
    };
    if riid != IID_ICLASSFACTORY && riid != IID_IUNKNOWN {
        return ctx.finish(E_NOINTERFACE);
    }
    hand_out(ctx, out, Object::Factory { save })
}

/// Dispatch a vtable slot of this module's objects; `Ok(None)` for any other
/// name.
pub(super) fn dispatch(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    let Some((prefix, slot)) = parse_com_slot(name) else {
        return Ok(None);
    };
    let Some(iface) = prefix
        .strip_prefix("ICommDlg_")
        .and_then(|hex| u16::from_str_radix(hex, 16).ok())
    else {
        return Ok(None);
    };
    let this = ctx_arg(ctx, 0)?;
    let result = match (iface, slot) {
        (_, 0) => query_interface(ctx, iface, this)?,
        (_, 1 | 2) => {
            let count = ctx.state.item_dialogs().count(this, slot == 1);
            ctx.finish(u64::from(count))?
        }
        (IFACE_FACTORY, 3) => create_instance(ctx, this)?,
        // LockServer.
        (IFACE_FACTORY, 4) => ctx.finish(S_OK)?,
        (IFACE_DIALOG, _) => dispatch_dialog(ctx, this, slot)?,
        (IFACE_ITEM, _) => dispatch_item(ctx, this, slot)?,
        (IFACE_ITEM_ARRAY, _) => dispatch_item_array(ctx, this, slot)?,
        _ => ctx.finish(E_NOTIMPL)?,
    };
    Ok(Some(result))
}

/// The first four integer arguments of a Win64 call, by position.
fn ctx_arg(ctx: &mut HandlerContext<'_>, index: u8) -> Result<u64> {
    Ok(match index {
        0 => ctx.engine.read_rcx()?,
        1 => ctx.engine.read_rdx()?,
        2 => ctx.engine.read_r8()?,
        _ => ctx.engine.read_r9()?,
    })
}

/// The GUID the `index`th argument points at; all zero for NULL, which names
/// nothing.
fn guid_arg(ctx: &mut HandlerContext<'_>, index: u8) -> Result<[u8; 16]> {
    let address = ctx_arg(ctx, index)?;
    let mut bytes = [0_u8; 16];
    if address != 0 {
        read_bytes(&mut *ctx.engine, address, &mut bytes)?;
    }
    Ok(bytes)
}

fn read_text(ctx: &mut HandlerContext<'_>, address: u64) -> Result<String> {
    if address == 0 {
        return Ok(String::new());
    }
    read_utf16_lossy(&mut *ctx.engine, address, MAX_TEXT)
}

/// Store a new guest object for `object` at `out`, holding one reference.
fn hand_out(ctx: &mut HandlerContext<'_>, out: u64, object: Object) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    // The slot counts of the four vtables: `IFileSaveDialog` is the longer of
    // the two dialogs.
    let (iface, slots) = match object {
        Object::Factory { .. } => (IFACE_FACTORY, 5),
        Object::Dialog(_) => (IFACE_DIALOG, 32),
        Object::Item(_) => (IFACE_ITEM, 8),
        Object::Items(_) => (IFACE_ITEM_ARRAY, 10),
    };
    let address = alloc_ext_com_object(&mut *ctx.engine, ctx.state, iface, slots)?;
    write_u64(&mut *ctx.engine, out, address)?;
    if address == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    ctx.state
        .item_dialogs()
        .objects
        .insert(address, (1, object));
    ctx.finish(S_OK)
}

/// Store a new `CoTaskMemAlloc` string at `out`.
///
/// The task allocator is the process heap, which is what the guest frees it to.
fn hand_out_text(
    ctx: &mut HandlerContext<'_>,
    out: u64,
    text: &str,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let address = crate::webview2::alloc_wide_string(ctx, text)?;
    write_u64(&mut *ctx.engine, out, address)?;
    ctx.finish(if address == 0 { E_OUTOFMEMORY } else { S_OK })
}

fn query_interface(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    this: u64,
) -> Result<WinApiHandlerResult> {
    let riid = guid_arg(ctx, 1)?;
    let out = ctx_arg(ctx, 2)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let save = ctx.state.item_dialogs().dialog(this).map(|it| it.save);
    let known = riid == IID_IUNKNOWN
        || match iface {
            IFACE_FACTORY => riid == IID_ICLASSFACTORY,
            IFACE_DIALOG => {
                riid == IID_IMODAL_WINDOW
                    || riid == IID_IFILE_DIALOG
                    || (riid == IID_IFILE_OPEN_DIALOG && save == Some(false))
                    || (riid == IID_IFILE_SAVE_DIALOG && save == Some(true))
            }
            IFACE_ITEM => riid == IID_ISHELL_ITEM,
            _ => riid == IID_ISHELL_ITEM_ARRAY,
        };
    write_u64(&mut *ctx.engine, out, if known { this } else { 0 })?;
    if !known {
        return ctx.finish(E_NOINTERFACE);
    }
    ctx.state.item_dialogs().count(this, true);
    ctx.finish(S_OK)
}

/// `IClassFactory::CreateInstance(this, outer, riid, out)`.
fn create_instance(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let riid = guid_arg(ctx, 2)?;
    let out = ctx_arg(ctx, 3)?;
    let save = match ctx.state.item_dialogs().objects.get(&this) {
        Some((_, Object::Factory { save })) => *save,
        _ => return ctx.finish(E_UNEXPECTED),
    };
    let own = if save {
        IID_IFILE_SAVE_DIALOG
    } else {
        IID_IFILE_OPEN_DIALOG
    };
    if ![IID_IUNKNOWN, IID_IMODAL_WINDOW, IID_IFILE_DIALOG, own].contains(&riid) {
        if out != 0 {
            write_u64(&mut *ctx.engine, out, 0)?;
        }
        return ctx.finish(E_NOINTERFACE);
    }
    let dialog = Dialog {
        save,
        options: if save { SAVE_DEFAULTS } else { OPEN_DEFAULTS },
        type_index: 1,
        ..Dialog::default()
    };
    hand_out(ctx, out, Object::Dialog(Box::new(dialog)))
}

fn dispatch_dialog(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let argument = ctx_arg(ctx, 1)?;
    // The setters that take one string read it before the dialog is borrowed.
    let text = match slot {
        15 | 17 | 22 => read_text(ctx, argument)?,
        _ => String::new(),
    };
    let specs = if slot == 4 {
        read_filter_specs(ctx, argument)?
    } else {
        Vec::new()
    };
    let cookie = if slot == 7 { ctx_arg(ctx, 2)? } else { 0 };
    let Some(dialog) = ctx.state.item_dialogs().dialog(this) else {
        return ctx.finish(E_UNEXPECTED);
    };
    // Flags and indexes are 32-bit arguments; the upper register half is noise.
    let low = (argument & u64::from(u32::MAX)) as u32;
    match slot {
        3 => return show(ctx, this),
        4 => dialog.filters = specs,
        5 => dialog.type_index = low,
        6 | 10 => {
            let value = if slot == 6 {
                dialog.type_index
            } else {
                dialog.options
            };
            if argument == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u32(&mut *ctx.engine, argument, value)?;
        }
        // Advise(events, *cookie), for one listener: nobody has had two.
        7 => {
            if cookie == 0 || argument == 0 {
                return ctx.finish(E_POINTER);
            }
            dialog.events = argument;
            write_u32(&mut *ctx.engine, cookie, 1)?;
            return call_events(ctx, argument, EVENTS_ADD_REF, 0, OuterReturn::Fixed(S_OK));
        }
        // Unadvise(cookie).
        8 => {
            let events = std::mem::take(&mut dialog.events);
            if events != 0 {
                return call_events(ctx, events, EVENTS_RELEASE, 0, OuterReturn::Fixed(S_OK));
            }
        }
        9 => dialog.options = low,
        15 => dialog.file_name = text,
        16 => {
            let name = dialog.file_name.clone();
            return hand_out_text(ctx, argument, &name);
        }
        17 => dialog.title = text,
        // GetResult; GetResults and GetSelectedItems exist on the open dialog
        // only, the save dialog has its property methods in those slots.
        20 => {
            let Some(item) = dialog.picked.first().cloned() else {
                return ctx.finish(E_UNEXPECTED);
            };
            return hand_out(ctx, argument, Object::Item(item));
        }
        27 | 28 if !dialog.save => {
            if dialog.picked.is_empty() {
                return ctx.finish(E_UNEXPECTED);
            }
            let items = dialog.picked.clone();
            return hand_out(ctx, argument, Object::Items(items));
        }
        22 => dialog.default_extension = text,
        // SetDefaultFolder, SetFolder, SetOkButtonLabel,
        // SetFileNameLabel, AddPlace, Close, SetClientGuid, ClearClientData,
        // SetFilter, SetSaveAsItem: hints the native panel has no use for.
        11 | 12 | 18 | 19 | 21 | 23..=27 => {}
        _ => return ctx.finish(E_NOTIMPL),
    }
    ctx.finish(S_OK)
}

/// `SetFileTypes(this, count, COMDLG_FILTERSPEC *)` as name/pattern pairs.
fn read_filter_specs(ctx: &mut HandlerContext<'_>, count: u64) -> Result<Vec<String>> {
    let specs = ctx_arg(ctx, 2)?;
    let mut texts = Vec::new();
    if specs == 0 {
        return Ok(texts);
    }
    // A `UINT`, capped: a real dialog has a handful of types.
    for field in 0..(count & u64::from(u32::MAX)).min(256).saturating_mul(2) {
        let at = specs.saturating_add(field.saturating_mul(8));
        let address = read_u64(&mut *ctx.engine, at)?;
        texts.push(read_text(ctx, address)?);
    }
    Ok(texts)
}

/// `IModalWindow::Show`, in the two entries of a native panel.
fn show(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    if let Some(pending) = ctx.state.window_state().pending_native_file_dialog.take() {
        return finish_show(ctx, this, pending);
    }
    let has_bridge = ctx
        .state
        .try_present()
        .is_some_and(|present| present.file_dialog_bridge.is_some());
    if !has_bridge {
        tracing::info!("IFileDialog::Show without a host panel bridge (cancelled)");
        return ctx.finish(E_CANCELLED);
    }
    let initial_host_dir = crate::vfs::guest_path_to_host(&ctx.state.file_io.volumes, r"C:\")
        .map(|mapping| mapping.host);
    let Some(dialog) = ctx.state.item_dialogs().dialog(this) else {
        return ctx.finish(E_UNEXPECTED);
    };
    dialog.picked.clear();
    let save = dialog.save;
    // One filter that accepts everything makes the others a mere choice, which
    // the native panel does not offer: it would grey out all other files.
    let accepts_all = dialog
        .filters
        .chunks(2)
        .filter_map(|pair| pair.get(1))
        .any(|patterns| {
            patterns
                .split(';')
                .any(|it| matches!(it.trim(), "*" | "*.*"))
        });
    let name = dialog
        .file_name
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default();
    let request = FileDialogRequest {
        // Only a first hint: macOS reopens a panel where the user last was.
        initial_host_dir,
        default_file_name: (save && !name.is_empty()).then(|| name.to_owned()),
        title: dialog.title.clone(),
        is_save: save,
        pick_folders: !save && dialog.options & FOS_PICKFOLDERS != 0,
        allow_multiple: !save && dialog.options & FOS_ALLOWMULTISELECT != 0,
        filters: if accepts_all {
            Vec::new()
        } else {
            parse_ofn_filter(&dialog.filters)
        },
    };
    let frame = NativePanelCtx::new(ctx.state, ctx.engine, panel_kind(save)).open()?;
    ctx.state.window_state().pending_native_file_dialog = Some(PendingNativeFileDialog {
        ofn_ptr: this,
        unicode: true,
        save,
        pick: None,
        frame: Some(frame),
    });
    Err(WinApiControlSignal::FileDialogBridgeRequested { request }.into())
}

const fn panel_kind(save: bool) -> NativePanelKind {
    if save {
        NativePanelKind::FileSave
    } else {
        NativePanelKind::FileOpen
    }
}

/// The second entry of [`show`]: keep the pick and answer the `HRESULT`.
fn finish_show(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    pending: PendingNativeFileDialog,
) -> Result<WinApiHandlerResult> {
    let answer = match &pending.pick {
        Some(pick) if !pick.host_paths.is_empty() => {
            let folder = pick
                .host_paths
                .first()
                .filter(|path| !pending.save && path.is_dir());
            let paths = match folder {
                Some(folder) => guest_folder(ctx.state, folder).map(|path| vec![path]),
                None => guest_paths_for_pick(ctx.state, pick, pending.save),
            };
            let is_folder = folder.is_some();
            match (paths, ctx.state.item_dialogs().dialog(this)) {
                (Some(paths), Some(dialog)) => {
                    dialog.picked = paths
                        .into_iter()
                        .map(|path| Item {
                            path: if pending.save {
                                apply_default_extension(&path, Some(&dialog.default_extension))
                            } else {
                                path
                            },
                            is_folder,
                        })
                        .collect();
                    S_OK
                }
                _ => {
                    tracing::warn!("file dialog pick is outside every guest volume; refused");
                    E_FAIL
                }
            }
        }
        _ => E_CANCELLED,
    };
    // The listener hears of the pick while the dialog is still up. Qt takes the
    // files there and never asks for them after `Show`.
    if answer == S_OK
        && let Some(dialog) = ctx.state.item_dialogs().dialog(this)
        && dialog.events != 0
    {
        dialog.closing = pending.frame;
        let events = dialog.events;
        return call_events(
            ctx,
            events,
            EVENTS_ON_FILE_OK,
            this,
            OuterReturn::FileOk(this),
        );
    }
    let signal = NativePanelCtx::new(ctx.state, ctx.engine, panel_kind(pending.save))
        .finish(pending.frame, ModalResult::Ok(answer))?;
    if let Some(signal) = signal {
        return Err(signal.into());
    }
    ctx.finish(answer)
}

/// What `Show` returns once `OnFileOk` answered `verdict`.
///
/// Anything but `S_OK` refuses the pick. Windows then keeps the dialog open; the
/// native panel is gone by now, so that reads as a cancel.
#[must_use]
pub fn show_result(verdict: u64) -> u64 {
    if verdict & u64::from(u32::MAX) == S_OK {
        S_OK
    } else {
        E_CANCELLED
    }
}

/// Close the panel of the dialog `this` after its `OnFileOk` answered `verdict`:
/// the message the reactivated owner is owed, if any.
pub(crate) fn file_ok_answered(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
    this: u64,
    verdict: u64,
) -> Result<Option<GuestCallbackRequest>> {
    let Some(dialog) = state.item_dialogs().dialog(this) else {
        return Ok(None);
    };
    let frame = dialog.closing.take();
    let kind = panel_kind(dialog.save);
    let answer = show_result(verdict);
    let signal = NativePanelCtx::new(state, engine, kind).finish(frame, ModalResult::Ok(answer))?;
    Ok(match signal {
        Some(WinApiControlSignal::GuestCallbackRequested { request }) => Some(request),
        _ => None,
    })
}

/// Vtable slots of the guest's `IFileDialogEvents`.
const EVENTS_ADD_REF: u64 = 1;
const EVENTS_RELEASE: u64 = 2;
const EVENTS_ON_FILE_OK: u64 = 3;

/// Call a method of the guest's listener with one argument; the API the guest is
/// in then returns `outer_return`.
fn call_events(
    ctx: &mut HandlerContext<'_>,
    events: u64,
    slot: u64,
    argument: u64,
    outer_return: OuterReturn,
) -> Result<WinApiHandlerResult> {
    let vtable = read_u64(&mut *ctx.engine, events)?;
    let method = read_u64(&mut *ctx.engine, vtable.saturating_add(slot * 8))?;
    // The enumeration bridge, for its 64-bit second argument. No enumeration
    // has the id 0, so it calls once.
    Err(WinApiControlSignal::EnumerationCallbackRequested {
        request: GuestCallbackRequest {
            callback_address: method,
            window_handle: events,
            word_parameter: argument,
            message: 0,
            long_parameter: 0,
            unicode: true,
            outer_return,
        },
        enumeration_id: 0,
    }
    .into())
}

/// The guest path of a picked folder.
///
/// A folder outside the bottle becomes drive `D:` when that drive is free: the
/// user has just named it in the host's own panel, which is the same grant as
/// `--drive-d`. A second outside folder has no drive left, so it is refused.
fn guest_folder(state: &mut WinApiState, folder: &std::path::Path) -> Option<String> {
    if let Some(path) = crate::vfs::host_path_to_guest(&state.file_io.volumes, folder) {
        return Some(path);
    }
    if state.file_io.volumes.has_drive_d() {
        return None;
    }
    state.set_drive_d_root(Some(folder.to_path_buf()));
    tracing::info!("picked folder mounted as guest drive D:");
    crate::vfs::host_path_to_guest(&state.file_io.volumes, folder)
}

/// `IShellItem`.
fn dispatch_item(ctx: &mut HandlerContext<'_>, this: u64, slot: u8) -> Result<WinApiHandlerResult> {
    let item = match ctx.state.item_dialogs().objects.get(&this) {
        Some((_, Object::Item(item))) => item.clone(),
        _ => return ctx.finish(E_UNEXPECTED),
    };
    match slot {
        // GetDisplayName(this, SIGDN, out): the forms relative to the parent
        // are the bare name, the others the full path.
        5 => {
            let out = ctx_arg(ctx, 2)?;
            let name = match ctx_arg(ctx, 1)? & u64::from(u32::MAX) {
                0 | 0x8001_8001 | 0x8003_1001 | 0x8008_0001 | 0x8009_4001 => {
                    item.path.rsplit('\\').next().unwrap_or_default()
                }
                _ => item.path.as_str(),
            };
            hand_out_text(ctx, out, name)
        }
        // GetAttributes(this, mask, out).
        6 => {
            let mask = (ctx_arg(ctx, 1)? & u64::from(u32::MAX)) as u32;
            let out = ctx_arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let folder = if item.is_folder { SFGAO_FOLDER } else { 0 };
            let set = mask & (SFGAO_FILESYSTEM | folder);
            write_u32(&mut *ctx.engine, out, set)?;
            ctx.finish(if set == mask { S_OK } else { S_FALSE })
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IShellItemArray`.
fn dispatch_item_array(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let items = match ctx.state.item_dialogs().objects.get(&this) {
        Some((_, Object::Items(items))) => items.clone(),
        _ => return ctx.finish(E_UNEXPECTED),
    };
    let argument = ctx_arg(ctx, 1)?;
    match slot {
        // GetCount(this, out).
        7 => {
            if argument == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u32(
                &mut *ctx.engine,
                argument,
                u32::try_from(items.len()).unwrap_or(u32::MAX),
            )?;
            ctx.finish(S_OK)
        }
        // GetItemAt(this, index, out).
        8 => {
            let out = ctx_arg(ctx, 2)?;
            let index = usize::try_from(argument & u64::from(u32::MAX)).unwrap_or(usize::MAX);
            match items.into_iter().nth(index) {
                Some(item) => hand_out(ctx, out, Object::Item(item)),
                None => ctx.finish(E_INVALIDARG),
            }
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}
