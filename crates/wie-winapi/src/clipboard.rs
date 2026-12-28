//! USER32 classic clipboard + the guest-side clipboard data store.
//!
//! The data lives in [`ClipboardStore`], one per process, and is shared with the
//! Mac's clipboard through [`host`].

pub mod host;

use anyhow::Result;
use wie_cpu::CpuEngine;

use foldhash::HashMap;
use foldhash::HashMapExt;

use crate::HandlerContext;
use crate::WinApiHandlerResult;
use crate::handles::Hwnd;
use crate::state::WinApiState;
use crate::user32::WinMsg;
use crate::win64_args::{ArgReg, read_arg};
use host::{ClipItem, ClipKind};

/// `CF_TEXT` — plain ANSI text (winuser.h). The edit-control clipboard
/// contract (`WM_COPY` → `WM_PASTE`) and the OLE round-trip micro both use it.
pub const CF_TEXT: u32 = 1;
/// `CF_OEMTEXT` — text in the console's code page.
const CF_OEMTEXT: u32 = 7;
/// `CF_DIB` — a packed device-independent bitmap.
const CF_DIB: u32 = 8;
/// `CF_HDROP` — a list of files.
const CF_HDROP: u32 = 15;
/// `CF_DIBV5` — [`CF_DIB`] with the longer header.
const CF_DIBV5: u32 = 17;
/// `CF_UNICODETEXT` — UTF-16LE text (winuser.h).
pub const CF_UNICODETEXT: u32 = 13;
/// The registered format every browser and word processor uses.
const HTML_FORMAT: &str = "HTML Format";
/// First registered-format id (`RegisterClipboardFormat` hands out 0xC000+).
const FIRST_REGISTERED_FORMAT: u16 = 0xC000;

/// `ERROR_ACCESS_DENIED` — OpenClipboard/SetClipboardData & friends fail with
/// this when the clipboard is not open.
const ERROR_ACCESS_DENIED: u32 = 5;
/// `ERROR_OUTOFMEMORY` — GetClipboardData allocation failure.
const ERROR_OUTOFMEMORY: u32 = 8;

/// Cap for reading an HGLOBAL payload that is not a live heap block: a static
/// guest buffer has no size.
const HGLOBAL_READ_CAP: u64 = 64 * 1024;

/// The process clipboard: registered-format registry, the data by format and who
/// has it open.
#[derive(Debug, Clone)]
pub struct ClipboardStore {
    /// Registered format names (ASCII-lowercased) → registered id.
    registry: HashMap<String, u16>,
    /// Registered id → name as it was first registered, for
    /// `GetClipboardFormatNameA/W` (Windows hands the name back with its
    /// original casing; the lookup index above is case-folded).
    names: HashMap<u16, String>,
    /// Next registered-format id to hand out (0xC000..=0xFFFF).
    next_registered_id: u16,
    /// Clipboard payloads: format → bytes (CF_TEXT/CF_UNICODETEXT include the
    /// NUL terminator, matching what Windows HGLOBALs carry).
    formats: HashMap<u32, Vec<u8>>,
    /// Whether the clipboard is currently open (OpenClipboard … CloseClipboard).
    open: bool,
    /// The window that opened the clipboard (`OpenClipboard(hwnd)`).
    opener: u64,
    /// The window that emptied it last: it renders the promised formats.
    owner: u64,
    /// Formats the guest promised (`SetClipboardData` without data).
    promised: Vec<u32>,
    /// Formats the Mac's clipboard has and nobody has read yet.
    offered: Vec<(u32, ClipKind)>,
    /// The Mac's change count this content belongs to.
    host_count: Option<i64>,
    /// The guest changed the content since it last went to the Mac.
    changed: bool,
    /// `GetClipboardSequenceNumber`.
    sequence: u32,
    /// Windows that asked for `WM_CLIPBOARDUPDATE`.
    listeners: Vec<u64>,
}

impl Default for ClipboardStore {
    fn default() -> Self {
        Self {
            registry: HashMap::new(),
            names: HashMap::new(),
            next_registered_id: FIRST_REGISTERED_FORMAT,
            formats: HashMap::new(),
            open: false,
            opener: 0,
            owner: 0,
            promised: Vec::new(),
            offered: Vec::new(),
            host_count: None,
            changed: false,
            sequence: 1,
            listeners: Vec::new(),
        }
    }
}

impl ClipboardStore {
    /// Register (or re-lookup) `name` → id, case-insensitively, starting at
    /// `0xC000` (the standard registered-format range). Returns 0 when the
    /// id space is exhausted.
    #[must_use]
    pub fn register_format(&mut self, name: &str) -> u16 {
        let key = name.to_ascii_lowercase();
        if let Some(&id) = self.registry.get(&key) {
            return id;
        }
        let id = self.next_registered_id;
        if id > u16::MAX.saturating_sub(1) {
            return 0;
        }
        self.next_registered_id = id.saturating_add(1);
        self.registry.insert(key, id);
        self.names.insert(id, name.to_owned());
        id
    }

    /// The registered id for `name`, if it was registered before.
    #[must_use]
    pub fn registered_format_id(&self, name: &str) -> Option<u16> {
        self.registry.get(&name.to_ascii_lowercase()).copied()
    }

    /// The name behind a registered id, in its original casing.
    ///
    /// `None` for a predefined (`CF_*`) id and for one that was never
    /// registered; `GetClipboardFormatNameA/W` reports both as a failure (0).
    #[must_use]
    pub fn registered_format_name(&self, id: u16) -> Option<&str> {
        self.names.get(&id).map(String::as_str)
    }

    /// Open the clipboard with `hwnd` as owner. Fails (leaves it closed) when
    /// already open — OpenClipboard-while-open → FALSE + ERROR_ACCESS_DENIED.
    #[must_use]
    pub fn open_with(&mut self, hwnd: u64) -> bool {
        if self.open {
            return false;
        }
        self.open = true;
        self.opener = hwnd;
        true
    }

    /// Close the clipboard. Fails when it was not open.
    #[must_use]
    pub fn close(&mut self) -> bool {
        if !self.open {
            return false;
        }
        self.open = false;
        self.opener = 0;
        true
    }

    /// Whether the clipboard is currently open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Store `bytes` under `format` (replacing any previous payload).
    pub fn set_data(&mut self, format: u32, bytes: Vec<u8>) {
        self.promised.retain(|&promised| promised != format);
        self.formats.insert(format, bytes);
        self.touch();
    }

    fn touch(&mut self) {
        self.changed = true;
        self.sequence = self.sequence.wrapping_add(1);
    }

    /// The payload stored under `format`, if any.
    #[must_use]
    pub fn data(&self, format: u32) -> Option<&[u8]> {
        self.formats.get(&format).map(Vec::as_slice)
    }

    /// Whether `format` can be had, read or not. Text in any encoding counts for
    /// the others, as Windows converts between them.
    #[must_use]
    pub fn has_format(&self, format: u32) -> bool {
        let held = |format: u32| {
            self.formats.contains_key(&format)
                || self.promised.contains(&format)
                || self.offered.iter().any(|&(offered, _)| offered == format)
        };
        held(format) || (is_text(format) && TEXT_FORMATS.into_iter().any(held))
    }

    /// `EmptyClipboard`: clear every payload; the format-name registry keeps
    /// its ids.
    pub fn clear_data(&mut self) {
        self.formats.clear();
        self.promised.clear();
        self.offered.clear();
        self.touch();
    }

    /// The format that follows `format` in `EnumClipboardFormats` (0 = start);
    /// 0 at the end.
    #[must_use]
    pub fn next_format(&self, format: u32) -> u32 {
        let held = self.formats.keys().chain(&self.promised).copied();
        held.chain(self.offered.iter().map(|&(offered, _)| offered))
            .chain(TEXT_FORMATS)
            .filter(|&next| next > format && self.has_format(next))
            .min()
            .unwrap_or(0)
    }

    /// The text, from whichever text format is there.
    #[must_use]
    pub fn text(&self) -> Option<String> {
        if let Some(bytes) = self.data(CF_UNICODETEXT) {
            let units = bytes.as_chunks::<2>().0.iter();
            let units: Vec<u16> = units
                .map(|pair| u16::from_le_bytes(*pair))
                .take_while(|&unit| unit != 0)
                .collect();
            return Some(String::from_utf16_lossy(&units));
        }
        let bytes = self.data(CF_TEXT).or_else(|| self.data(CF_OEMTEXT))?;
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        Some(crate::guest_string::decode_ansi_lossy(
            bytes.get(..end).unwrap_or_default(),
        ))
    }
}

const TEXT_FORMATS: [u32; 3] = [CF_TEXT, CF_OEMTEXT, CF_UNICODETEXT];

fn is_text(format: u32) -> bool {
    TEXT_FORMATS.contains(&format)
}

fn unicode_text(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// Take note of what other programs of the Mac copied. Not while the guest has
/// the clipboard open: it may be half way through writing to it.
pub(crate) fn follow_host(state: &mut WinApiState) {
    let Some(host) = host::host() else {
        return;
    };
    let store = state.clipboard();
    let count = host.change_count();
    if store.open || store.host_count == Some(count) {
        return;
    }
    store.clear_data();
    store.owner = 0;
    store.host_count = Some(count);
    store.changed = false;
    for kind in host.kinds() {
        let format = match kind {
            ClipKind::Text => CF_UNICODETEXT,
            ClipKind::Html => u32::from(store.register_format(HTML_FORMAT)),
            ClipKind::Image => CF_DIB,
            ClipKind::Files => CF_HDROP,
        };
        store.offered.push((format, kind));
    }
    tell_listeners(state);
}

/// The guest finished changing the clipboard: the Mac gets what it can hold.
fn share(state: &mut WinApiState) {
    if !std::mem::take(&mut state.clipboard().changed) {
        return;
    }
    if let Some(host) = host::host() {
        let items = shared_items(state);
        state.clipboard().host_count = Some(host.write(items));
    }
    tell_listeners(state);
}

fn shared_items(state: &mut WinApiState) -> Vec<ClipItem> {
    let volumes = state.volumes().clone();
    let store = state.clipboard();
    let html = store.registered_format_id(HTML_FORMAT).map(u32::from);
    let html = html.and_then(|format| host::from_cf_html(store.data(format)?));
    let image = store.data(CF_DIB).or_else(|| store.data(CF_DIBV5));
    let files = store.data(CF_HDROP).map(|block| {
        let files = crate::user32::files_of_drop(block).into_iter();
        files
            .filter_map(|file| crate::vfs::volume::guest_path_to_host(&volumes, &file))
            .map(|map| map.host)
            .collect::<Vec<_>>()
    });
    [
        store.text().map(|text| ClipItem::Text(host::to_lf(&text))),
        html.map(ClipItem::Html),
        image.map(|dib| ClipItem::Image(dib.to_vec())),
        files.filter(|files| !files.is_empty()).map(ClipItem::Files),
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn tell_listeners(state: &mut WinApiState) {
    for window in state.clipboard().listeners.clone() {
        let message = WinMsg::WM_CLIPBOARDUPDATE.as_u32();
        // A listener that is gone is not told.
        drop(state.post_message(Hwnd::from(window), message, 0, 0));
    }
}

/// `WM_COPY` in an edit control.
pub(crate) fn copy_text(state: &mut WinApiState, text: &str) {
    let store = state.clipboard();
    store.clear_data();
    store.set_data(CF_UNICODETEXT, unicode_text(&host::to_crlf(text)));
    share(state);
}

/// `WM_PASTE` in an edit control: the text with `\n` line ends.
pub(crate) fn text_to_paste(state: &mut WinApiState) -> Option<String> {
    follow_host(state);
    drop(clipboard_format_bytes(state, CF_UNICODETEXT)?);
    state.clipboard().text().map(|text| host::to_lf(&text))
}

/// Whether there is text to paste.
pub(crate) fn has_text(state: &mut WinApiState) -> bool {
    follow_host(state);
    state.clipboard().has_format(CF_UNICODETEXT)
}

/// Handles `USER32.dll!IsClipboardFormatAvailable`.
pub fn handle_is_clipboard_format_available(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let format = read_format(ctx, "IsClipboardFormatAvailable")?;
    let available = has_format(ctx.state, format);
    ctx.finish(u64::from(available))
}

/// Whether the clipboard, the Mac's included, has `format`.
pub(crate) fn has_format(state: &mut crate::WinApiState, format: u32) -> bool {
    follow_host(state);
    state.clipboard().has_format(format)
}

fn read_format(ctx: &mut HandlerContext<'_>, api_name: &str) -> Result<u32> {
    let format = read_arg(ctx.engine, ArgReg::Rcx, api_name)?;
    Ok(u32::try_from(format & 0xffff_ffff).unwrap_or(0))
}

/// Handles `USER32.dll!CountClipboardFormats`.
pub fn handle_count_clipboard_formats(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    follow_host(ctx.state);
    let store = ctx.state.clipboard();
    let formats = std::iter::successors(Some(store.next_format(0)), |&format| {
        Some(store.next_format(format))
    });
    let count = formats.take_while(|&format| format != 0).count();
    ctx.finish(u64::try_from(count).unwrap_or(0))
}

/// Handles `USER32.dll!GetClipboardSequenceNumber`.
pub fn handle_get_clipboard_sequence_number(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    follow_host(ctx.state);
    let sequence = ctx.state.clipboard().sequence;
    ctx.finish(u64::from(sequence))
}

/// Handles `USER32.dll!GetClipboardOwner`: 0 when the content is the Mac's.
pub fn handle_get_clipboard_owner(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    follow_host(ctx.state);
    let owner = ctx.state.clipboard().owner;
    ctx.finish(owner)
}

/// Handles `USER32.dll!GetOpenClipboardWindow`.
pub fn handle_get_open_clipboard_window(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let opener = ctx.state.clipboard().opener;
    ctx.finish(opener)
}

/// Handles `USER32.dll!AddClipboardFormatListener`.
pub fn handle_add_clipboard_format_listener(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let window = read_arg(ctx.engine, ArgReg::Rcx, "AddClipboardFormatListener")?;
    let listeners = &mut ctx.state.clipboard().listeners;
    if !listeners.contains(&window) {
        listeners.push(window);
    }
    ctx.finish(1)
}

/// Handles `USER32.dll!RemoveClipboardFormatListener`.
pub fn handle_remove_clipboard_format_listener(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let window = read_arg(ctx.engine, ArgReg::Rcx, "RemoveClipboardFormatListener")?;
    ctx.state.clipboard().listeners.retain(|&it| it != window);
    ctx.finish(1)
}

/// Handles `USER32.dll!RegisterClipboardFormatW`.
///
/// Win64 ABI: `rcx` = `LPCWSTR lpszFormat`. Returns the 0xC000+ id (0 on
/// failure — NULL/empty name).
pub fn handle_register_clipboard_format_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let name_va = read_arg(engine, ArgReg::Rcx, "RegisterClipboardFormatW")?;
    let name = crate::guest_string::read_utf16_lossy(engine, name_va, 256)?;
    let id = register_format_name(ctx, &name);
    ctx.finish(u64::from(id))
}

/// Handles `USER32.dll!RegisterClipboardFormatA`.
///
/// Win64 ABI: `rcx` = `LPCSTR lpszFormat`. The A-path decode is UTF-8-first
/// with a Windows-1252 fallback (mingw literals are UTF-8).
pub fn handle_register_clipboard_format_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let name_va = read_arg(engine, ArgReg::Rcx, "RegisterClipboardFormatA")?;
    let name = crate::guest_string::read_ansi_lossy(engine, name_va, 256)?;
    let id = register_format_name(ctx, &name);
    ctx.finish(u64::from(id))
}

/// Register `name` unless it is empty (Windows returns 0 for a NULL/empty
/// format name).
fn register_format_name(ctx: &mut HandlerContext<'_>, name: &str) -> u16 {
    if name.is_empty() {
        return 0;
    }
    ctx.state.clipboard().register_format(name)
}

/// `GetClipboardFormatNameA/W` argument decode + name lookup.
///
/// Win64 ABI: `rcx` = `UINT format`, `rdx` = the name buffer, `r8` = the buffer
/// size (UTF-16 units for W, bytes for A). Returns the name, the buffer VA and
/// that size, or `None` for a NULL buffer, a zero size, a predefined (`CF_*`)
/// format or an id nobody registered — all of which the caller answers with 0.
fn clipboard_format_name(
    ctx: &mut HandlerContext<'_>,
    function: &str,
) -> Result<Option<(String, u64, u64)>> {
    let engine = &mut *ctx.engine;
    let format = read_arg(engine, ArgReg::Rcx, function)?;
    let buffer_va = read_arg(engine, ArgReg::Rdx, function)?;
    let capacity = read_arg(engine, ArgReg::R8, function)?;
    let id = u16::try_from(format & 0xffff).unwrap_or(0);

    let name = if buffer_va == 0 || capacity == 0 {
        None
    } else {
        ctx.state
            .clipboard()
            .registered_format_name(id)
            .map(str::to_owned)
    };
    Ok(name.map(|name| (name, buffer_va, capacity)))
}

/// Handles `USER32.dll!GetClipboardFormatNameW`.
///
/// Returns the number of characters copied, excluding the NUL terminator. A
/// buffer that is too small truncates the name, which is what Windows
/// documents for this call.
pub fn handle_get_clipboard_format_name_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let Some((name, buffer_va, capacity)) = clipboard_format_name(ctx, "GetClipboardFormatNameW")?
    else {
        return ctx.finish(0);
    };
    let max_characters = usize::try_from(capacity).unwrap_or(usize::MAX);
    let copied =
        crate::guest_string::write_utf16_c_string(ctx.engine, buffer_va, max_characters, &name)?;
    ctx.finish(u64::try_from(copied).unwrap_or(0))
}

/// Handles `USER32.dll!GetClipboardFormatNameA`.
///
/// The A-path write is CP1252 (see [`crate::guest_string::write_ansi_c_string`]);
/// the returned count is bytes written, excluding the NUL.
pub fn handle_get_clipboard_format_name_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let Some((name, buffer_va, capacity)) = clipboard_format_name(ctx, "GetClipboardFormatNameA")?
    else {
        return ctx.finish(0);
    };
    let max_characters = usize::try_from(capacity).unwrap_or(usize::MAX);
    let copied =
        crate::guest_string::write_ansi_c_string(ctx.engine, buffer_va, max_characters, &name)?;
    ctx.finish(u64::try_from(copied).unwrap_or(0))
}

/// Handles `USER32.dll!OpenClipboard`.
///
/// Win64 ABI: `rcx` = `HWND hwndNewOwner`. Returns TRUE, or FALSE with
/// `ERROR_ACCESS_DENIED` when the clipboard is already open (honest, per the
/// documented contract).
pub fn handle_open_clipboard(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let hwnd = read_arg(engine, ArgReg::Rcx, "OpenClipboard")?;
    follow_host(ctx.state);
    let opened = ctx.state.clipboard().open_with(hwnd);
    if !opened {
        ctx.state.process.last_error = ERROR_ACCESS_DENIED;
    }
    ctx.finish(u64::from(opened))
}

/// Handles `USER32.dll!CloseClipboard`.
///
/// Returns TRUE; FALSE + `ERROR_ACCESS_DENIED` when the clipboard was not open.
/// What the guest promised for the Mac's clipboard is rendered first: another
/// program may ask for it when the guest is gone.
pub fn handle_close_clipboard(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let store = ctx.state.clipboard();
    if store.changed && host::host().is_some() {
        let html = store.registered_format_id(HTML_FORMAT).map(u32::from);
        let wanted = [Some(CF_UNICODETEXT), html, Some(CF_DIB), Some(CF_HDROP)];
        for format in wanted.into_iter().flatten() {
            render_promised(ctx, format)?;
        }
    }
    let closed = ctx.state.clipboard().close();
    if closed {
        share(ctx.state);
    }
    if !closed {
        ctx.state.process.last_error = ERROR_ACCESS_DENIED;
    }
    ctx.finish(u64::from(closed))
}

/// Handles `USER32.dll!EmptyClipboard`.
///
/// Clears every stored payload (registered format names keep their ids) and
/// makes the window that opened the clipboard its owner. FALSE +
/// `ERROR_ACCESS_DENIED` when not open.
pub fn handle_empty_clipboard(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let open = ctx.state.clipboard().is_open();
    if !open {
        ctx.state.process.last_error = ERROR_ACCESS_DENIED;
        return ctx.finish(0);
    }
    let store = ctx.state.clipboard();
    store.clear_data();
    store.owner = store.opener;
    ctx.finish(1)
}

/// Have the clipboard's owner put a format there that it promised.
///
/// # Errors
///
/// The request to send it `WM_RENDERFORMAT`: the API call starts over after it.
fn render_promised(ctx: &mut HandlerContext<'_>, format: u32) -> Result<()> {
    let store = ctx.state.clipboard();
    let Some(at) = store.promised.iter().position(|&it| it == format) else {
        return Ok(());
    };
    // Asked for once: an owner that does not answer has broken its promise.
    let _ = store.promised.swap_remove(at);
    let owner = store.owner;
    let message = WinMsg::WM_RENDERFORMAT.as_u32();
    let parameters = (u64::from(format), 0);
    match crate::user32::call_window_then_again(ctx.engine, ctx.state, owner, message, parameters)?
    {
        Some(request) => Err(crate::WinApiControlSignal::GuestCallbackRequested { request }.into()),
        None => Ok(()),
    }
}

/// Handles `USER32.dll!SetClipboardData`.
///
/// Win64 ABI: `rcx` = `UINT uFormat`, `rdx` = `HANDLE hMem`. Reads the payload
/// from the guest heap block (or, for text formats, a NUL-scanned static
/// buffer), stores it under `uFormat`, and returns `hMem` — NULL with
/// `ERROR_ACCESS_DENIED` when the clipboard is not open. Without `hMem` the
/// window promises the format, and renders it when it is asked for.
pub fn handle_set_clipboard_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let format = read_arg(engine, ArgReg::Rcx, "SetClipboardData")?;
    let hmem = read_arg(engine, ArgReg::Rdx, "SetClipboardData")?;
    let format = u32::try_from(format & 0xffff_ffff).unwrap_or(0);

    let open = ctx.state.clipboard().is_open();
    if !open {
        ctx.state.process.last_error = ERROR_ACCESS_DENIED;
        return ctx.finish(0);
    }
    if hmem == 0 {
        let store = ctx.state.clipboard();
        if !store.promised.contains(&format) {
            store.promised.push(format);
        }
        store.touch();
        return ctx.finish(0);
    }
    let bytes = read_hglobal_bytes(engine, ctx.state, hmem, format);
    ctx.state.clipboard().set_data(format, bytes);
    ctx.finish(hmem)
}

/// Handles `USER32.dll!GetClipboardData`.
///
/// Win64 ABI: `rcx` = `UINT uFormat`. Allocates a guest heap block holding the
/// stored bytes and returns its VA (the HGLOBAL), or NULL when the format is
/// absent / the clipboard is not open (`ERROR_ACCESS_DENIED`).
pub fn handle_get_clipboard_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let format = read_format(ctx, "GetClipboardData")?;

    let open = ctx.state.clipboard().is_open();
    if !open {
        ctx.state.process.last_error = ERROR_ACCESS_DENIED;
        return ctx.finish(0);
    }
    render_promised(ctx, format)?;
    if is_text(format) {
        for other in TEXT_FORMATS {
            render_promised(ctx, other)?;
        }
    }
    let Some(bytes) = clipboard_format_bytes(ctx.state, format) else {
        return ctx.finish(0);
    };
    let va = crate::guest_heap::alloc_bytes(ctx.engine, ctx.state, &bytes)?;
    if va == 0 {
        ctx.state.process.last_error = ERROR_OUTOFMEMORY;
    }
    ctx.finish(va)
}

/// Handles `USER32.dll!EnumClipboardFormats`.
///
/// Win64 ABI: `rcx` = the previous format (0 starts the enumeration). Returns
/// the next stored format id, or 0 at the end. FALSE (0) + `ERROR_ACCESS_DENIED`
/// when the clipboard is not open.
pub fn handle_enum_clipboard_formats(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let format = read_arg(engine, ArgReg::Rcx, "EnumClipboardFormats")?;
    let format = u32::try_from(format & 0xffff_ffff).unwrap_or(0);

    let open = ctx.state.clipboard().is_open();
    if !open {
        ctx.state.process.last_error = ERROR_ACCESS_DENIED;
        return ctx.finish(0);
    }
    let next = ctx.state.clipboard().next_format(format);
    ctx.finish(u64::from(next))
}

/// The clipboard functions of `user32.dll` by name.
pub(crate) fn soft_handler(name: &str) -> Option<crate::soft_dispatch::SoftHandler> {
    let handler: crate::soft_dispatch::SoftHandler = match name.to_ascii_lowercase().as_str() {
        "registerclipboardformatw" => handle_register_clipboard_format_w,

        "registerclipboardformata" => handle_register_clipboard_format_a,

        "getclipboardformatnamew" => handle_get_clipboard_format_name_w,

        "getclipboardformatnamea" => handle_get_clipboard_format_name_a,

        "openclipboard" => handle_open_clipboard,

        "closeclipboard" => handle_close_clipboard,

        "emptyclipboard" => handle_empty_clipboard,

        "setclipboarddata" => handle_set_clipboard_data,

        "getclipboarddata" => handle_get_clipboard_data,

        "countclipboardformats" => handle_count_clipboard_formats,

        "getclipboardsequencenumber" => handle_get_clipboard_sequence_number,

        "getclipboardowner" => handle_get_clipboard_owner,

        "getopenclipboardwindow" => handle_get_open_clipboard_window,

        "addclipboardformatlistener" => handle_add_clipboard_format_listener,

        "removeclipboardformatlistener" => handle_remove_clipboard_format_listener,

        "enumclipboardformats" => handle_enum_clipboard_formats,

        _ => return None,
    };
    Some(handler)
}

/// The bytes behind an `HGLOBAL`, which is a pointer to a block of the process
/// heap or, for a careless guest, to a static buffer. Text ends at its NUL.
fn read_hglobal_bytes(
    engine: &mut dyn CpuEngine,
    state: &WinApiState,
    hglobal: u64,
    format: u32,
) -> Vec<u8> {
    const PAGE: u64 = 0x1000;
    let size = state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .size_of(hglobal)
        .unwrap_or(HGLOBAL_READ_CAP);
    let end = hglobal.saturating_add(size);
    let mut bytes = Vec::new();
    let mut at = hglobal;
    // Page by page, as only part of a static buffer's surroundings is mapped.
    while at < end {
        let next = end.min((at | (PAGE - 1)).saturating_add(1));
        let mut page = vec![0_u8; usize::try_from(next.saturating_sub(at)).unwrap_or(0)];
        if engine.mem_read(at, &mut page).is_err() {
            break;
        }
        bytes.extend_from_slice(&page);
        at = next;
    }
    let text = match format {
        CF_UNICODETEXT => {
            let units = bytes.as_chunks::<2>().0;
            let end = units.iter().position(|unit| *unit == [0, 0]);
            end.map(|end| end.saturating_add(1).saturating_mul(2))
        }
        CF_TEXT | CF_OEMTEXT => {
            let end = bytes.iter().position(|&byte| byte == 0);
            end.map(|end| end.saturating_add(1))
        }
        _ => None,
    };
    bytes.truncate(text.unwrap_or(bytes.len()));
    bytes
}

/// The bytes of `format`, read from the Mac's clipboard or converted from another
/// text format when that is where they are.
fn clipboard_format_bytes(state: &mut WinApiState, format: u32) -> Option<Vec<u8>> {
    let wanted = if is_text(format) && state.clipboard().data(format).is_none() {
        CF_UNICODETEXT
    } else {
        format
    };
    let offered = &mut state.clipboard().offered;
    if let Some(at) = offered.iter().position(|&(it, _)| it == wanted) {
        let (_, kind) = offered.swap_remove(at);
        let bytes = host::host()
            .and_then(|host| host.read(kind))
            .and_then(|item| guest_bytes(state, item));
        if let Some(bytes) = bytes {
            drop(state.clipboard().formats.insert(wanted, bytes));
        }
    }
    let store = state.clipboard();
    if let Some(bytes) = store.data(format) {
        return Some(bytes.to_vec());
    }
    match format {
        CF_UNICODETEXT => Some(unicode_text(&store.text()?)),
        CF_TEXT | CF_OEMTEXT => {
            let mut bytes = crate::guest_string::encode_cp1252(&store.text()?);
            bytes.push(0);
            Some(bytes)
        }
        _ => None,
    }
}

/// What the Mac had, as the block Windows programs expect.
fn guest_bytes(state: &WinApiState, item: ClipItem) -> Option<Vec<u8>> {
    match item {
        ClipItem::Text(text) => Some(unicode_text(&host::to_crlf(&text))),
        ClipItem::Html(html) => Some(host::to_cf_html(&html)),
        ClipItem::Image(dib) => Some(dib),
        ClipItem::Files(paths) => {
            let volumes = state.volumes();
            let paths = paths.iter();
            let files: Vec<String> = paths
                .filter_map(|path| crate::vfs::volume::host_path_to_guest(volumes, path))
                .collect();
            (!files.is_empty()).then(|| crate::user32::drop_block(&files, (0, 0)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Any text format answers for the others; a promise counts as held.
    #[test]
    fn text_is_offered_in_every_encoding() {
        let mut store = ClipboardStore::default();
        assert_eq!(store.next_format(0), 0);
        store.set_data(CF_TEXT, b"caf\xE9\0".to_vec());
        store.promised.push(CF_DIB);
        assert_eq!(store.next_format(0), CF_TEXT);
        assert_eq!(store.next_format(CF_TEXT), CF_OEMTEXT);
        assert_eq!(store.next_format(CF_OEMTEXT), CF_DIB);
        assert_eq!(store.next_format(CF_DIB), CF_UNICODETEXT);
        assert_eq!(store.next_format(CF_UNICODETEXT), 0);
        assert_eq!(store.text().as_deref(), Some("café"));
        store.set_data(CF_UNICODETEXT, unicode_text("日本"));
        assert_eq!(store.text().as_deref(), Some("日本"));
    }
}
