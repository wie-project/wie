//! DDEML — the Dynamic Data Exchange Management Library surface
//! (`user32.dll!Dde*`).
//!
//! The HTML/help stack (`mshtml`, `ieframe`, `shdocvw`, `hhctrl`) imports this
//! surface unconditionally at load time: a missing export fails the DLL load
//! even when the guest never sends a single DDE message. So the tier here is
//! the full management API — instance, string handles, data handles,
//! conversations, services, last error — backed by real state, because a
//! handle table that forgets what it handed out turns every later
//! `DdeQueryString` into a guess.
//!
//! # What is modelled, and what is not
//!
//! WIE emulates ONE process, and DDEML's transport is exactly what a second
//! process would provide. The handle tier is therefore real (handles are
//! allocated, validated, and resolved back to their text/payload), and the
//! transport tier is honest about its limit:
//!
//! * `DdeConnect` answers a registered in-process service (`DdeNameService`)
//!   with a conversation, and refuses a service nobody registered with
//!   [`DMLERR_NO_CONV_ESTABLISHED`] — which is what the guest gets on a real
//!   Windows box when the target app is not running.
//! * `DdeClientTransaction` has no partner conversation to execute or request
//!   against, so it reports [`DMLERR_NOTPROCESSED`] and returns no data. That
//!   is the DDEML answer for "the server did not process the transaction", and
//!   every shipped consumer falls back the same way it would on a box with no
//!   server registered.
//!
//! One instance per process: [`DdeState`] carries the single instance id
//! `DdeInitialize` handed out. A second `DdeInitialize` (the same process
//! initialising twice is a bug in the guest, not a documented use) re-arms the
//! callback and returns the same id, so no handle table is ever orphaned.

use super::{
    Context, HandlerContext, Result, WinApiHandlerResult, WinApiState, write_guest_ansi_c_string,
    write_guest_u32, write_guest_utf16_c_string,
};
use crate::guest_string::{read_ansi_lossy, read_utf16_lossy};
use crate::win64_args::{ArgReg, arg, read_arg};

/// `DMLERR_NO_ERROR` — the success code `DdeInitialize` returns.
pub(crate) const DMLERR_NO_ERROR: u32 = 0x0000;
/// `DMLERR_DLL_NOT_INITIALIZED` — a call before any `DdeInitialize`.
pub(crate) const DMLERR_DLL_NOT_INITIALIZED: u32 = 0x4003;
/// `DMLERR_INVALIDPARAMETER` — a bad instance id, handle or out pointer.
pub(crate) const DMLERR_INVALIDPARAMETER: u32 = 0x4005;
/// `DMLERR_NOTPROCESSED` — no conversation processed the transaction.
pub(crate) const DMLERR_NOTPROCESSED: u32 = 0x4008;
/// `DMLERR_NO_CONV_ESTABLISHED` — the service/topic pair has no server.
pub(crate) const DMLERR_NO_CONV_ESTABLISHED: u32 = 0x4009;

/// `DNS_REGISTER` — `DdeNameService` publishes the service name.
const DNS_REGISTER: u32 = 0x0001;
/// `DNS_UNREGISTER` — `DdeNameService` withdraws the service name.
const DNS_UNREGISTER: u32 = 0x0002;

/// The `HDDEDATA` value a successful `DdeNameService` hands back.
///
/// DDEML only promises "nonzero"; Wine answers `(HDDEDATA)1` and no caller
/// inspects it, so the constant names the convention instead of hiding it.
const SERVICE_REGISTERED: u64 = 1;

/// Largest payload `DdeCreateDataHandle` will copy out of the guest.
///
/// DDE moves clipboard-sized data; the cap keeps a corrupt `cbData` from
/// turning into a host allocation (and matches the size beyond which a real
/// DDE transaction cannot be packed into one message anyway).
const MAX_DATA_HANDLE_BYTES: usize = 0x0040_0000;

/// One `HSZ`: a DDEML string handle and the text it was created from.
#[derive(Debug, Clone)]
pub struct DdeString {
    /// Handle value returned to the guest.
    pub handle: u32,
    /// The string the handle was created from.
    pub text: String,
}

/// One `HDDEDATA`: a data handle with its payload and clipboard format.
#[derive(Debug, Clone)]
pub struct DdeData {
    /// Handle value returned to the guest.
    pub handle: u32,
    /// `wFmt` the payload was created with (`CF_TEXT`, a registered format, …).
    pub format: u32,
    /// The bytes themselves, as `DdeCreateDataHandle` received them.
    pub bytes: Vec<u8>,
}

/// One `HCONV`: an established service/topic conversation.
#[derive(Debug, Clone)]
pub struct DdeConversation {
    /// Handle value returned to the guest.
    pub handle: u32,
    /// Service name the conversation was opened against.
    pub service: String,
    /// Topic name the conversation was opened against ("" when unspecified).
    pub topic: String,
}

/// The DDEML handle tables and last error, one per process.
#[derive(Debug, Default)]
pub struct DdeState {
    /// Instance id `DdeInitialize` handed out; `None` until the first call.
    instance: Option<u32>,
    /// `PFNCALLBACK` the guest registered. Stored so the value survives a
    /// second `DdeInitialize`; no transaction ever reaches it (see the module
    /// doc: there is no partner conversation to deliver one).
    callback: u64,
    /// Service name published through `DdeNameService` (`DNS_REGISTER`).
    service: Option<String>,
    /// Live `HSZ` handles.
    strings: Vec<DdeString>,
    /// Live `HDDEDATA` handles.
    data: Vec<DdeData>,
    /// Live `HCONV` handles.
    conversations: Vec<DdeConversation>,
    /// Next handle value for every handle kind. One counter keeps the kinds
    /// from ever handing out the same number, which makes a wrong-kind handle
    /// a lookup miss instead of a silent alias.
    next_handle: u32,
    /// `DdeGetLastError`'s slot, set by the handler that failed.
    last_error: u32,
}

impl DdeState {
    /// Whether `DdeInitialize` has run.
    #[must_use]
    pub fn is_initialized(&self) -> bool {
        self.instance.is_some()
    }

    /// The active DDEML instance id, if any.
    #[must_use]
    pub fn instance(&self) -> Option<u32> {
        self.instance
    }

    /// The callback proc registered at `DdeInitialize`.
    #[must_use]
    pub fn callback(&self) -> u64 {
        self.callback
    }

    /// The published service name, if a server registered one.
    #[must_use]
    pub fn service(&self) -> Option<&str> {
        self.service.as_deref()
    }

    /// Record `error` for the next `DdeGetLastError`.
    pub fn set_error(&mut self, error: u32) {
        self.last_error = error;
    }

    /// `DdeGetLastError`: read the error and reset the slot to
    /// `DMLERR_NO_ERROR` (documented DDEML behaviour — the code is consumed,
    /// not merely reported).
    pub fn take_last_error(&mut self) -> u32 {
        std::mem::replace(&mut self.last_error, DMLERR_NO_ERROR)
    }

    /// Allocate the instance id for `DdeInitialize` (idempotent per process —
    /// see the module doc) and arm `callback`.
    pub fn initialize(&mut self, callback: u64) -> u32 {
        self.callback = callback;
        let id = match self.instance {
            Some(id) => id,
            None => {
                let id = self.allocate_handle();
                self.instance = Some(id);
                id
            }
        };
        self.last_error = DMLERR_NO_ERROR;
        id
    }

    /// Tear the instance down (`DdeUninitialize`): every handle it handed out
    /// dies with it. Returns `false` when `id` is not the live instance.
    pub fn uninitialize(&mut self, id: u32) -> bool {
        if self.instance != Some(id) {
            return false;
        }
        self.instance = None;
        self.callback = 0;
        self.service = None;
        self.strings.clear();
        self.data.clear();
        self.conversations.clear();
        self.last_error = DMLERR_NO_ERROR;
        true
    }

    /// `DdeCreateStringHandleA/W`: intern `text` and return its handle.
    pub fn create_string(&mut self, text: String) -> u32 {
        let handle = self.allocate_handle();
        self.strings.push(DdeString { handle, text });
        handle
    }

    /// `DdeFreeStringHandle`: drop the handle. `false` when it is not live.
    pub fn free_string(&mut self, handle: u32) -> bool {
        let before = self.strings.len();
        self.strings.retain(|string| string.handle != handle);
        self.strings.len() != before
    }

    /// Text behind a string handle, `None` when it is not live.
    #[must_use]
    pub fn string(&self, handle: u32) -> Option<&str> {
        self.strings
            .iter()
            .find(|string| string.handle == handle)
            .map(|string| string.text.as_str())
    }

    /// `DdeCmpStringHandles`: -1, 0 or 1 for the two handles' text, compared
    /// case-insensitively (DDEML string handles are interned atoms, not byte
    /// strings). `None` when either handle is not live.
    #[must_use]
    pub fn compare(&self, left: u32, right: u32) -> Option<i32> {
        let left = self.string(left)?.to_lowercase();
        let right = self.string(right)?.to_lowercase();
        Some(match left.cmp(&right) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        })
    }

    /// `DdeNameService`: publish (`DNS_REGISTER`) or withdraw
    /// (`DNS_UNREGISTER`) the service name. Returns whether the state changed.
    pub fn name_service(&mut self, name: Option<String>, command: u32) -> bool {
        if command & DNS_UNREGISTER != 0 {
            let before = self.service.take();
            return before.is_some();
        }
        if command & DNS_REGISTER == 0 {
            return false;
        }
        self.service = name;
        true
    }

    /// `DdeConnect`: open a conversation against the registered service.
    ///
    /// Returns 0 when the requested service is not the one this process
    /// registered — nobody else exists in the emulated process, so the guest
    /// gets the same answer as on a box where the server is not running.
    pub fn connect(&mut self, service: &str, topic: &str) -> u32 {
        let matches_registered = self
            .service
            .as_deref()
            .is_some_and(|registered| registered.eq_ignore_ascii_case(service));
        if !matches_registered {
            self.last_error = DMLERR_NO_CONV_ESTABLISHED;
            return 0;
        }
        let handle = self.allocate_handle();
        self.conversations.push(DdeConversation {
            handle,
            service: service.to_owned(),
            topic: topic.to_owned(),
        });
        handle
    }

    /// `DdeDisconnect`: close a conversation. `false` when it is not live.
    pub fn disconnect(&mut self, handle: u32) -> bool {
        let before = self.conversations.len();
        self.conversations
            .retain(|conversation| conversation.handle != handle);
        self.conversations.len() != before
    }

    /// A live conversation, `None` when the handle was never handed out.
    #[must_use]
    pub fn conversation(&self, handle: u32) -> Option<&DdeConversation> {
        self.conversations
            .iter()
            .find(|conversation| conversation.handle == handle)
    }

    /// `DdeCreateDataHandle`: store `bytes` under a new handle.
    pub fn create_data(&mut self, bytes: Vec<u8>, format: u32) -> u32 {
        let handle = self.allocate_handle();
        self.data.push(DdeData {
            handle,
            format,
            bytes,
        });
        handle
    }

    /// `DdeFreeDataHandle`: drop the handle. `false` when it is not live.
    pub fn free_data(&mut self, handle: u32) -> bool {
        let before = self.data.len();
        self.data.retain(|data| data.handle != handle);
        self.data.len() != before
    }

    /// The data behind a handle, `None` when it is not live.
    #[must_use]
    pub fn data(&self, handle: u32) -> Option<&DdeData> {
        self.data.iter().find(|data| data.handle == handle)
    }

    /// Take the next handle value. Handles start at 1, so 0 stays the failure
    /// value every one of these APIs returns.
    fn allocate_handle(&mut self) -> u32 {
        self.next_handle = self.next_handle.wrapping_add(1).max(1);
        self.next_handle
    }
}

/// The DDEML error a call with this `idInst` must report, if any.
///
/// Shared by every handler that takes an instance id, so the "not initialized"
/// vs "wrong instance" split is written once: both leave the handle tables
/// untouched and record the error the guest reads back with
/// `DdeGetLastError`. The `u32` is the DMLERR code, NOT the handler's return
/// value — only `DdeInitialize`/`DdeGetLastError` answer with an error code,
/// the rest answer 0 for every failure.
fn instance_error(state: &mut WinApiState, id_inst: u32) -> Option<u32> {
    let dde = state.dde();
    if !dde.is_initialized() {
        dde.set_error(DMLERR_DLL_NOT_INITIALIZED);
        return Some(DMLERR_DLL_NOT_INITIALIZED);
    }
    if dde.instance() != Some(id_inst) {
        dde.set_error(DMLERR_INVALIDPARAMETER);
        return Some(DMLERR_INVALIDPARAMETER);
    }
    None
}

/// One `DdeInitializeA`/`W` body: the callback and command filters go into the
/// instance, the id comes back through `pidInst`.
fn handle_initialize_impl(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let instance_va = read_arg(engine, ArgReg::Rcx, api_name)?;

    let callback = read_arg(engine, ArgReg::Rdx, api_name)?;

    // `afCmd` (CBF_* filters) and `ulRes` (must be 0) are accepted and not
    // stored: nothing in this process delivers a callback, so a filter set has
    // nothing to filter. See the module doc.
    let _command = read_arg(engine, ArgReg::R8, api_name)?;

    let _reserved = read_arg(engine, ArgReg::R9, api_name)?;

    if instance_va == 0 {
        // The instance id has nowhere to go, so the call is rejected before
        // any state is armed — a silent success would hand the guest an
        // instance id it never received.
        ctx.state.dde().set_error(DMLERR_INVALIDPARAMETER);
        return ctx.finish(u64::from(DMLERR_INVALIDPARAMETER));
    }

    let instance = ctx.state.dde().initialize(callback);

    write_guest_u32(engine, instance_va, instance)
        .with_context(|| format!("failed to write {api_name} pidInst"))?;

    ctx.finish(u64::from(DMLERR_NO_ERROR))
}

/// Handles `USER32.dll!DdeInitializeA`.
pub fn handle_initialize_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_initialize_impl(ctx, "DdeInitializeA")
}

/// Handles `USER32.dll!DdeInitializeW`.
pub fn handle_initialize_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_initialize_impl(ctx, "DdeInitializeW")
}

/// Handles `USER32.dll!DdeUninitialize`.
pub fn handle_uninitialize(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let id_inst = read_arg(engine, ArgReg::Rcx, "DdeUninitialize")?;

    let id_inst = u32::try_from(id_inst & u64::from(u32::MAX))
        .context("DdeUninitialize idInst does not fit u32")?;

    let uninitialized = ctx.state.dde().uninitialize(id_inst);
    if !uninitialized {
        ctx.state.dde().set_error(DMLERR_INVALIDPARAMETER);
    }

    let return_value = u64::from(uninitialized);

    ctx.finish(return_value)
}

/// One `DdeCreateStringHandleA`/`W` body: intern the guest string.
pub fn handle_create_string_handle_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_create_string_handle_impl(ctx, "DdeCreateStringHandleA", false)
}

/// Handles `USER32.dll!DdeCreateStringHandleW`.
pub fn handle_create_string_handle_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_create_string_handle_impl(ctx, "DdeCreateStringHandleW", true)
}

fn handle_create_string_handle_impl(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    unicode: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let id_inst = read_arg(engine, ArgReg::Rcx, api_name)?;

    let string_va = read_arg(engine, ArgReg::Rdx, api_name)?;

    // `iCodePage` selects the ANSI conversion at creation time; the A/W
    // variant already fixed it, and WIE stores the decoded text.
    let _code_page = read_arg(engine, ArgReg::R8, api_name)?;

    let id_inst = u32::try_from(id_inst & u64::from(u32::MAX))
        .with_context(|| format!("{api_name} idInst does not fit u32"))?;

    if instance_error(ctx.state, id_inst).is_some() {
        return ctx.finish(0);
    }

    // A NULL string is the documented short form of the empty string.
    let text = if string_va == 0 {
        String::new()
    } else if unicode {
        read_utf16_lossy(engine, string_va, 1024)
            .with_context(|| format!("failed to read {api_name} string"))?
    } else {
        read_ansi_lossy(engine, string_va, 1024)
            .with_context(|| format!("failed to read {api_name} string"))?
    };

    let handle = ctx.state.dde().create_string(text);

    ctx.finish(u64::from(handle))
}

/// Handles `USER32.dll!DdeFreeStringHandle`.
pub fn handle_free_string_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let id_inst = read_arg(engine, ArgReg::Rcx, "DdeFreeStringHandle")?;

    let string_handle = read_arg(engine, ArgReg::Rdx, "DdeFreeStringHandle")?;

    let id_inst = u32::try_from(id_inst & u64::from(u32::MAX))
        .context("DdeFreeStringHandle idInst does not fit u32")?;

    let string_handle = u32::try_from(string_handle & u64::from(u32::MAX))
        .context("DdeFreeStringHandle hsz does not fit u32")?;

    if instance_error(ctx.state, id_inst).is_some() {
        return ctx.finish(0);
    }

    let freed = ctx.state.dde().free_string(string_handle);
    if !freed {
        ctx.state.dde().set_error(DMLERR_INVALIDPARAMETER);
    }

    let return_value = u64::from(freed);

    ctx.finish(return_value)
}

/// Handles `USER32.dll!DdeQueryStringA`.
pub fn handle_query_string_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_query_string_impl(ctx, "DdeQueryStringA", false)
}

/// Handles `USER32.dll!DdeQueryStringW`.
pub fn handle_query_string_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_query_string_impl(ctx, "DdeQueryStringW", true)
}

fn handle_query_string_impl(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    unicode: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let id_inst = read_arg(engine, ArgReg::Rcx, api_name)?;

    let string_handle = read_arg(engine, ArgReg::Rdx, api_name)?;

    let buffer_va = read_arg(engine, ArgReg::R8, api_name)?;

    let max_characters = read_arg(engine, ArgReg::R9, api_name)?;

    // The fifth argument spills to the stack.
    let _code_page = arg(engine, 4)?;

    let id_inst = u32::try_from(id_inst & u64::from(u32::MAX))
        .with_context(|| format!("{api_name} idInst does not fit u32"))?;

    let string_handle = u32::try_from(string_handle & u64::from(u32::MAX))
        .with_context(|| format!("{api_name} hsz does not fit u32"))?;

    if instance_error(ctx.state, id_inst).is_some() {
        return ctx.finish(0);
    }

    let Some(text) = ctx.state.dde().string(string_handle).map(str::to_owned) else {
        ctx.state.dde().set_error(DMLERR_INVALIDPARAMETER);
        return ctx.finish(0);
    };

    // NULL buffer / zero capacity is the documented "how long is it?" form.
    if buffer_va == 0 || max_characters == 0 {
        let length = u64::try_from(if unicode {
            text.encode_utf16().count()
        } else {
            text.len()
        })
        .context("DdeQueryString length does not fit u64")?;
        return ctx.finish(length);
    }

    let capacity = usize::try_from(max_characters).unwrap_or(usize::MAX);
    let copied = if unicode {
        write_guest_utf16_c_string(engine, buffer_va, capacity, &text)
    } else {
        write_guest_ansi_c_string(engine, buffer_va, capacity, &text)
    }
    .with_context(|| format!("failed to write {api_name} buffer"))?;

    let return_value = u64::try_from(copied).context("DdeQueryString length does not fit u64")?;

    ctx.finish(return_value)
}

/// Handles `USER32.dll!DdeCmpStringHandles` — -1, 0 or 1 (the `int` return is
/// the zero-extended 32-bit value in `RAX`, like every other `int` handler).
pub fn handle_cmp_string_handles(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let left = read_arg(engine, ArgReg::Rcx, "DdeCmpStringHandles")?;

    let right = read_arg(engine, ArgReg::Rdx, "DdeCmpStringHandles")?;

    let left = u32::try_from(left & u64::from(u32::MAX))
        .context("DdeCmpStringHandles hsz1 does not fit u32")?;

    let right = u32::try_from(right & u64::from(u32::MAX))
        .context("DdeCmpStringHandles hsz2 does not fit u32")?;

    let Some(ordered) = ctx.state.dde().compare(left, right) else {
        // A handle that is not live has no text to order, so it is reported
        // like every other bad handle: error recorded, 0 returned.
        ctx.state.dde().set_error(DMLERR_INVALIDPARAMETER);
        return ctx.finish(0);
    };

    // -1 must arrive as 0xFFFF_FFFF: the guest compares the `int` return.
    let return_value = u64::from(u32::from_ne_bytes(ordered.to_ne_bytes()));

    ctx.finish(return_value)
}

/// Handles `USER32.dll!DdeConnect`.
pub fn handle_connect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let id_inst = read_arg(engine, ArgReg::Rcx, "DdeConnect")?;

    let service_handle = read_arg(engine, ArgReg::Rdx, "DdeConnect")?;

    let topic_handle = read_arg(engine, ArgReg::R8, "DdeConnect")?;

    // `pCC` (CONVCONTEXT overrides) has no partner to hand it to.
    let _context_va = read_arg(engine, ArgReg::R9, "DdeConnect")?;

    let id_inst = u32::try_from(id_inst & u64::from(u32::MAX))
        .context("DdeConnect idInst does not fit u32")?;

    let service_handle = u32::try_from(service_handle & u64::from(u32::MAX))
        .context("DdeConnect hszService does not fit u32")?;

    let topic_handle = u32::try_from(topic_handle & u64::from(u32::MAX))
        .context("DdeConnect hszTopic does not fit u32")?;

    if instance_error(ctx.state, id_inst).is_some() {
        return ctx.finish(0);
    }

    let dde = ctx.state.dde();
    let Some(service) = dde.string(service_handle).map(str::to_owned) else {
        dde.set_error(DMLERR_INVALIDPARAMETER);
        return ctx.finish(0);
    };
    // A topic handle of 0 means "any topic" (`XTYP_CONNECT` with no topic);
    // anything else must also be live.
    let topic = if topic_handle == 0 {
        String::new()
    } else {
        let Some(topic) = dde.string(topic_handle).map(str::to_owned) else {
            dde.set_error(DMLERR_INVALIDPARAMETER);
            return ctx.finish(0);
        };
        topic
    };

    let handle = dde.connect(&service, &topic);

    ctx.finish(u64::from(handle))
}

/// Handles `USER32.dll!DdeDisconnect`.
pub fn handle_disconnect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let conversation = read_arg(engine, ArgReg::Rcx, "DdeDisconnect")?;

    let conversation = u32::try_from(conversation & u64::from(u32::MAX))
        .context("DdeDisconnect hConv does not fit u32")?;

    let disconnected = ctx.state.dde().disconnect(conversation);
    if !disconnected {
        ctx.state.dde().set_error(DMLERR_INVALIDPARAMETER);
    }

    let return_value = u64::from(disconnected);

    ctx.finish(return_value)
}

/// Handles `USER32.dll!DdeClientTransaction` — no data, [`DMLERR_NOTPROCESSED`].
///
/// `pData`/`cbData`/`hszItem`/`wFmt`/`wType`/`dwTimeout` describe a request the
/// guest wants a SERVER to execute; the only server in this process is the one
/// whose callback would have to run guest code, which no DDEML consumer in the
/// supported app set drives (see the module doc). Return 0 — "the transaction
/// produced no data handle" — and record the documented error.
pub fn handle_client_transaction(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _data_va = read_arg(engine, ArgReg::Rcx, "DdeClientTransaction")?;

    let _data_length = read_arg(engine, ArgReg::Rdx, "DdeClientTransaction")?;

    let conversation = read_arg(engine, ArgReg::R8, "DdeClientTransaction")?;

    let _item_handle = read_arg(engine, ArgReg::R9, "DdeClientTransaction")?;

    // wFmt, wType, dwTimeout, pdwResult spill to the stack.
    let _format = arg(engine, 4)?;

    let _transaction_type = arg(engine, 5)?;

    let _timeout = arg(engine, 6)?;

    let result_va = arg(engine, 7)?;

    let conversation = u32::try_from(conversation & u64::from(u32::MAX))
        .context("DdeClientTransaction hConv does not fit u32")?;

    let known = ctx.state.dde().conversation(conversation).is_some();
    ctx.state.dde().set_error(if known {
        DMLERR_NOTPROCESSED
    } else {
        DMLERR_INVALIDPARAMETER
    });

    if result_va != 0 {
        // `pdwResult` reports the transaction's own result flags; a transaction
        // that was not processed reports 0.
        write_guest_u32(engine, result_va, 0)
            .context("failed to write DdeClientTransaction pdwResult")?;
    }

    ctx.finish(0)
}

/// Handles `USER32.dll!DdeNameService`.
pub fn handle_name_service(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let id_inst = read_arg(engine, ArgReg::Rcx, "DdeNameService")?;

    let name_handle = read_arg(engine, ArgReg::Rdx, "DdeNameService")?;

    // `hsz2` names the service context for the registered item; WIE's service
    // registration is process-wide, so it carries no item context.
    let _item_handle = read_arg(engine, ArgReg::R8, "DdeNameService")?;

    let command = read_arg(engine, ArgReg::R9, "DdeNameService")?;

    let id_inst = u32::try_from(id_inst & u64::from(u32::MAX))
        .context("DdeNameService idInst does not fit u32")?;

    let name_handle = u32::try_from(name_handle & u64::from(u32::MAX))
        .context("DdeNameService hsz1 does not fit u32")?;

    let command = u32::try_from(command & u64::from(u32::MAX))
        .context("DdeNameService afCmd does not fit u32")?;

    if instance_error(ctx.state, id_inst).is_some() {
        return ctx.finish(0);
    }

    let dde = ctx.state.dde();
    let name = if command & DNS_REGISTER != 0 {
        let Some(name) = dde.string(name_handle).map(str::to_owned) else {
            dde.set_error(DMLERR_INVALIDPARAMETER);
            return ctx.finish(0);
        };
        Some(name)
    } else {
        None
    };

    let changed = dde.name_service(name, command);
    if !changed {
        dde.set_error(DMLERR_INVALIDPARAMETER);
        return ctx.finish(0);
    }

    ctx.finish(SERVICE_REGISTERED)
}

/// Handles `USER32.dll!DdeCreateDataHandle`.
pub fn handle_create_data_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let id_inst = read_arg(engine, ArgReg::Rcx, "DdeCreateDataHandle")?;

    let source_va = read_arg(engine, ArgReg::Rdx, "DdeCreateDataHandle")?;

    let length = read_arg(engine, ArgReg::R8, "DdeCreateDataHandle")?;

    let offset = read_arg(engine, ArgReg::R9, "DdeCreateDataHandle")?;

    // hszItem, wFmt and afCmd spill to the stack.
    let _item_handle = arg(engine, 4)?;

    let format = arg(engine, 5)?;

    let _flags = arg(engine, 6)?;

    let id_inst = u32::try_from(id_inst & u64::from(u32::MAX))
        .context("DdeCreateDataHandle idInst does not fit u32")?;

    let format = u32::try_from(format & u64::from(u32::MAX))
        .context("DdeCreateDataHandle wFmt does not fit u32")?;

    if instance_error(ctx.state, id_inst).is_some() {
        return ctx.finish(0);
    }

    let length = usize::try_from(length).unwrap_or(usize::MAX);
    let offset = usize::try_from(offset).unwrap_or(usize::MAX);
    if length > MAX_DATA_HANDLE_BYTES {
        // A guest-sized `cb` must not become a host allocation: DDE payloads
        // are clipboard-sized (well under this cap), so anything larger is a
        // corrupt argument, not a real transfer.
        ctx.state.dde().set_error(DMLERR_INVALIDPARAMETER);
        return ctx.finish(0);
    }
    let bytes = if source_va == 0 || length == 0 {
        // `cb == 0` with a NULL source is the documented "empty payload" form.
        Vec::new()
    } else {
        let mut buffer = vec![0_u8; length];
        let source = source_va.saturating_add(u64::try_from(offset).unwrap_or(0));
        engine
            .mem_read(source, &mut buffer)
            .context("failed to read DdeCreateDataHandle source")?;
        buffer
    };

    let handle = ctx.state.dde().create_data(bytes, format);

    ctx.finish(u64::from(handle))
}

/// Handles `USER32.dll!DdeFreeDataHandle`.
pub fn handle_free_data_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let data_handle = read_arg(engine, ArgReg::Rcx, "DdeFreeDataHandle")?;

    let data_handle = u32::try_from(data_handle & u64::from(u32::MAX))
        .context("DdeFreeDataHandle hData does not fit u32")?;

    let freed = ctx.state.dde().free_data(data_handle);
    if !freed {
        ctx.state.dde().set_error(DMLERR_INVALIDPARAMETER);
    }

    let return_value = u64::from(freed);

    ctx.finish(return_value)
}

/// Handles `USER32.dll!DdeGetLastError` — reads and RESETS the slot.
pub fn handle_get_last_error(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let id_inst = read_arg(engine, ArgReg::Rcx, "DdeGetLastError")?;

    let id_inst = u32::try_from(id_inst & u64::from(u32::MAX))
        .context("DdeGetLastError idInst does not fit u32")?;

    // The one API whose failure return IS the error code (the handler *is* the
    // error channel), unlike every other DDE call that answers 0.
    if let Some(error) = instance_error(ctx.state, id_inst) {
        return ctx.finish(u64::from(error));
    }

    let error = ctx.state.dde().take_last_error();

    ctx.finish(u64::from(error))
}

/// Soft dispatch for the `DDEML` exports (`DispatchDde*` names live here so
/// `user32/mod.rs` stays a table of arms).
pub(crate) fn soft_handler(name: &str) -> Option<crate::soft_dispatch::SoftHandler> {
    let handler: crate::soft_dispatch::SoftHandler = match name.to_ascii_lowercase().as_str() {
        "ddeclienttransaction" => handle_client_transaction,

        "ddecmpstringhandles" => handle_cmp_string_handles,

        "ddeconnect" => handle_connect,

        "ddecreatedatahandle" => handle_create_data_handle,

        "ddecreatestringhandlea" => handle_create_string_handle_a,

        "ddecreatestringhandlew" => handle_create_string_handle_w,

        "ddedisconnect" => handle_disconnect,

        "ddefreedatahandle" => handle_free_data_handle,

        "ddefreestringhandle" => handle_free_string_handle,

        "ddegetlasterror" => handle_get_last_error,

        "ddeinitializea" => handle_initialize_a,

        "ddeinitializew" => handle_initialize_w,

        "ddenameservice" => handle_name_service,

        "ddequerystringa" => handle_query_string_a,

        "ddequerystringw" => handle_query_string_w,

        "ddeuninitialize" => handle_uninitialize,

        _ => return None,
    };
    Some(handler)
}

#[cfg(test)]
pub(crate) fn dispatch_dde(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::run(ctx, soft_handler(name))
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use crate::{HandlerContext, WinApiHandlerResult};
    use wie_cpu::{CpuEngine, IcedCpu};

    /// 0x100_0000 + 0x1_0000 - 0x100 (leave room for a dummy return address).
    const STACK_TOP: u64 = 0x100_FF00;
    /// Guest scratch slots, inside the mapped test pages.
    const INSTANCE: u64 = 0x3000;
    const SERVICE: u64 = 0x3100;
    const ITEM: u64 = 0x3200;
    const TOPIC: u64 = 0x3300;
    const BUFFER: u64 = 0x3400;
    const BUFFER_W: u64 = 0x3500;
    const PAYLOAD: u64 = 0x3600;
    const RESULT: u64 = 0x3700;

    fn write_ansi(engine: &mut IcedCpu, address: u64, text: &str) {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        engine
            .mem_write(address, &bytes)
            .expect("write ANSI string");
    }

    fn write_wide(engine: &mut IcedCpu, address: u64, text: &str) {
        let mut bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        bytes.extend_from_slice(&[0, 0]);
        engine
            .mem_write(address, &bytes)
            .expect("write UTF-16 string");
    }

    fn read_ansi(engine: &mut IcedCpu, address: u64, capacity: usize) -> String {
        let mut bytes = vec![0_u8; capacity];
        engine.mem_read(address, &mut bytes).expect("read ANSI");
        let end = bytes.iter().position(|byte| *byte == 0).unwrap_or(0);
        String::from_utf8(bytes[..end].to_vec()).expect("ASCII fixture")
    }

    fn read_wide(engine: &mut IcedCpu, address: u64, capacity: usize) -> String {
        let mut bytes = vec![0_u8; capacity.saturating_mul(2)];
        engine.mem_read(address, &mut bytes).expect("read UTF-16");
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes(*chunk))
            .take_while(|unit| *unit != 0)
            .collect();
        String::from_utf16(&units).expect("UTF-16 fixture")
    }

    fn read_u32(engine: &mut IcedCpu, address: u64) -> u32 {
        let mut bytes = [0_u8; 4];
        engine.mem_read(address, &mut bytes).expect("read u32");
        u32::from_le_bytes(bytes)
    }

    /// Dispatch one handler with the four register arguments and any stack
    /// arguments (index 4 and up) written into the shadow space.
    fn call(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        args: [u64; 4],
        stack_args: &[u64],
        handler: fn(&mut HandlerContext<'_>) -> Result<WinApiHandlerResult>,
    ) -> u64 {
        engine.write_rcx(args[0]).expect("rcx");
        engine.write_rdx(args[1]).expect("rdx");
        engine.write_r8(args[2]).expect("r8");
        engine.write_r9(args[3]).expect("r9");
        for (index, value) in stack_args.iter().enumerate() {
            let slot = STACK_TOP + 0x28 + 8 * u64::try_from(index).expect("stack index");
            engine
                .mem_write(slot, &value.to_le_bytes())
                .expect("write stack argument");
        }
        engine.write_rsp(STACK_TOP).expect("rsp");
        handler(&mut HandlerContext::new(engine, test_environment(), state))
            .expect("DDE handler")
            .return_value
    }

    /// `DdeInitializeA` and the instance id it wrote to [`INSTANCE`].
    fn initialize(engine: &mut IcedCpu, state: &mut WinApiState) -> u32 {
        let error = call(
            engine,
            state,
            [INSTANCE, 0x7000_1234, 0, 0],
            &[],
            handle_initialize_a,
        );
        assert_eq!(error, u64::from(DMLERR_NO_ERROR), "DdeInitializeA succeeds");
        read_u32(engine, INSTANCE)
    }

    /// `DdeCreateStringHandleA` for `text`, written at `scratch` first.
    fn string_handle(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        instance: u32,
        scratch: u64,
        text: &str,
    ) -> u64 {
        write_ansi(engine, scratch, text);
        call(
            engine,
            state,
            [u64::from(instance), scratch, 0, 0],
            &[],
            handle_create_string_handle_a,
        )
    }

    #[test]
    fn initialize_hands_out_an_instance_id() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let instance = initialize(&mut engine, &mut state);
        assert_ne!(instance, 0, "0 is the failure value, never an instance id");
        assert!(state.dde().is_initialized());
        assert_eq!(state.dde().callback(), 0x7000_1234);
    }

    #[test]
    fn initialize_rejects_a_null_pid_inst() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let error = call(
            &mut engine,
            &mut state,
            [0, 0x7000_1234, 0, 0],
            &[],
            handle_initialize_w,
        );
        assert_eq!(error, u64::from(DMLERR_INVALIDPARAMETER));
        assert!(
            !state.dde().is_initialized(),
            "a rejected call must not arm the instance"
        );
    }

    #[test]
    fn calls_before_initialize_report_dll_not_initialized() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_ansi(&mut engine, SERVICE, "WieTest");
        let handle = call(
            &mut engine,
            &mut state,
            [1, SERVICE, 0, 0],
            &[],
            handle_create_string_handle_a,
        );
        assert_eq!(handle, 0);
        let error = call(
            &mut engine,
            &mut state,
            [1, 0, 0, 0],
            &[],
            handle_get_last_error,
        );
        assert_eq!(error, u64::from(DMLERR_DLL_NOT_INITIALIZED));
    }

    #[test]
    fn string_handles_round_trip_through_ansi_and_utf16() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let instance = initialize(&mut engine, &mut state);

        let ansi = string_handle(&mut engine, &mut state, instance, SERVICE, "MyService");
        assert_ne!(ansi, 0);

        write_wide(&mut engine, SERVICE, "WideService");
        let wide = call(
            &mut engine,
            &mut state,
            [u64::from(instance), SERVICE, 0, 0],
            &[],
            handle_create_string_handle_w,
        );
        assert_ne!(wide, 0);
        assert_ne!(ansi, wide, "each handle is its own string");

        let copied = call(
            &mut engine,
            &mut state,
            [u64::from(instance), ansi, BUFFER, 64],
            &[0],
            handle_query_string_a,
        );
        assert_eq!(copied, 9, "the return excludes the terminating NUL");
        assert_eq!(read_ansi(&mut engine, BUFFER, 64), "MyService");

        let copied = call(
            &mut engine,
            &mut state,
            [u64::from(instance), wide, BUFFER_W, 64],
            &[0],
            handle_query_string_w,
        );
        assert_eq!(copied, 11);
        assert_eq!(read_wide(&mut engine, BUFFER_W, 64), "WideService");
    }

    #[test]
    fn query_string_with_no_buffer_reports_the_length() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let instance = initialize(&mut engine, &mut state);
        let handle = string_handle(&mut engine, &mut state, instance, SERVICE, "Topic");

        let length = call(
            &mut engine,
            &mut state,
            [u64::from(instance), handle, 0, 0],
            &[0],
            handle_query_string_a,
        );
        assert_eq!(length, 5, "a NULL buffer asks only for the length");
    }

    #[test]
    fn cmp_string_handles_is_case_insensitive() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let instance = initialize(&mut engine, &mut state);
        let lower = string_handle(&mut engine, &mut state, instance, SERVICE, "topic");
        let upper = string_handle(&mut engine, &mut state, instance, ITEM, "TOPIC");
        let other = string_handle(&mut engine, &mut state, instance, TOPIC, "zopic");

        let equal = call(
            &mut engine,
            &mut state,
            [lower, upper, 0, 0],
            &[],
            handle_cmp_string_handles,
        );
        assert_eq!(equal, 0, "DDEML string handles compare case-insensitively");

        let less = call(
            &mut engine,
            &mut state,
            [lower, other, 0, 0],
            &[],
            handle_cmp_string_handles,
        );
        assert_eq!(less, u64::from(u32::MAX), "-1 arrives as 0xFFFF_FFFF");

        let greater = call(
            &mut engine,
            &mut state,
            [other, lower, 0, 0],
            &[],
            handle_cmp_string_handles,
        );
        assert_eq!(greater, 1);
    }

    #[test]
    fn a_freed_string_handle_is_no_longer_live() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let instance = initialize(&mut engine, &mut state);
        let handle = string_handle(&mut engine, &mut state, instance, SERVICE, "Temp");

        let freed = call(
            &mut engine,
            &mut state,
            [u64::from(instance), handle, 0, 0],
            &[],
            handle_free_string_handle,
        );
        assert_eq!(freed, 1);

        let again = call(
            &mut engine,
            &mut state,
            [u64::from(instance), handle, 0, 0],
            &[],
            handle_free_string_handle,
        );
        assert_eq!(again, 0, "a second free reports the handle as invalid");
        let error = call(
            &mut engine,
            &mut state,
            [u64::from(instance), 0, 0, 0],
            &[],
            handle_get_last_error,
        );
        assert_eq!(error, u64::from(DMLERR_INVALIDPARAMETER));
    }

    #[test]
    fn connect_against_no_registered_service_reports_no_conversation() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let instance = initialize(&mut engine, &mut state);
        let service = string_handle(&mut engine, &mut state, instance, SERVICE, "NoSuchService");
        let topic = string_handle(&mut engine, &mut state, instance, TOPIC, "System");

        let conversation = call(
            &mut engine,
            &mut state,
            [u64::from(instance), service, topic, 0],
            &[],
            handle_connect,
        );
        assert_eq!(conversation, 0, "nobody registered that service");

        let error = call(
            &mut engine,
            &mut state,
            [u64::from(instance), 0, 0, 0],
            &[],
            handle_get_last_error,
        );
        assert_eq!(error, u64::from(DMLERR_NO_CONV_ESTABLISHED));
        let error = call(
            &mut engine,
            &mut state,
            [u64::from(instance), 0, 0, 0],
            &[],
            handle_get_last_error,
        );
        assert_eq!(
            error,
            u64::from(DMLERR_NO_ERROR),
            "DdeGetLastError consumes the error it reports"
        );
    }

    #[test]
    fn a_registered_service_can_be_connected_and_disconnected() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let instance = initialize(&mut engine, &mut state);
        let service = string_handle(&mut engine, &mut state, instance, SERVICE, "WieTest");
        let topic = string_handle(&mut engine, &mut state, instance, TOPIC, "System");

        let registered = call(
            &mut engine,
            &mut state,
            [u64::from(instance), service, 0, u64::from(DNS_REGISTER)],
            &[],
            handle_name_service,
        );
        assert_ne!(registered, 0, "DNS_REGISTER answers a non-zero HDDEDATA");

        let conversation = call(
            &mut engine,
            &mut state,
            [u64::from(instance), service, topic, 0],
            &[],
            handle_connect,
        );
        assert_ne!(conversation, 0);
        let conversation_id =
            u32::try_from(conversation & u64::from(u32::MAX)).expect("conversation id fits u32");
        assert_eq!(
            state
                .dde()
                .conversation(conversation_id)
                .map(|conv| conv.topic.as_str()),
            Some("System"),
            "the conversation remembers the topic it was opened on"
        );

        // No partner executes transactions, so the documented answer is "not
        // processed" plus a zeroed pdwResult.
        let command = string_handle(&mut engine, &mut state, instance, ITEM, "[Open(\"x\")]");
        let data = call(
            &mut engine,
            &mut state,
            [command, 12, conversation, 0],
            &[0, 0, 1000, RESULT],
            handle_client_transaction,
        );
        assert_eq!(data, 0, "a transaction with no server produces no data");
        assert_eq!(read_u32(&mut engine, RESULT), 0);
        let error = call(
            &mut engine,
            &mut state,
            [u64::from(instance), 0, 0, 0],
            &[],
            handle_get_last_error,
        );
        assert_eq!(error, u64::from(DMLERR_NOTPROCESSED));

        let disconnected = call(
            &mut engine,
            &mut state,
            [conversation, 0, 0, 0],
            &[],
            handle_disconnect,
        );
        assert_eq!(disconnected, 1);
        assert!(state.dde().conversation(conversation_id).is_none());
    }

    #[test]
    fn data_handles_copy_their_payload_and_format() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let instance = initialize(&mut engine, &mut state);
        write_ansi(&mut engine, PAYLOAD, "payload");

        let handle = call(
            &mut engine,
            &mut state,
            // cbData = 7, cbOff = 0, then hszItem/wFmt/afCmd on the stack.
            [u64::from(instance), PAYLOAD, 7, 0],
            &[0, 1, 0],
            handle_create_data_handle,
        );
        assert_ne!(handle, 0);
        let data_handle = u32::try_from(handle & u64::from(u32::MAX)).expect("data id fits u32");
        let data = state.dde().data(data_handle).expect("data handle recorded");
        assert_eq!(data.bytes, b"payload");
        assert_eq!(data.format, 1, "CF_TEXT");

        let freed = call(
            &mut engine,
            &mut state,
            [handle, 0, 0, 0],
            &[],
            handle_free_data_handle,
        );
        assert_eq!(freed, 1);
        assert!(state.dde().data(data_handle).is_none());
    }

    #[test]
    fn uninitialize_drops_every_handle() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let instance = initialize(&mut engine, &mut state);
        let handle = string_handle(&mut engine, &mut state, instance, SERVICE, "Gone");

        let uninitialized = call(
            &mut engine,
            &mut state,
            [u64::from(instance), 0, 0, 0],
            &[],
            handle_uninitialize,
        );
        assert_eq!(uninitialized, 1);
        assert!(!state.dde().is_initialized());
        let handle_id = u32::try_from(handle & u64::from(u32::MAX)).expect("hsz fits u32");
        assert!(state.dde().string(handle_id).is_none());
    }

    #[test]
    fn every_censused_dde_name_has_a_dispatch_arm() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let censused = crate::user32::EXPORTS
            .iter()
            .filter(|name| name.starts_with("dde"))
            .count();
        assert_eq!(censused, 16, "the DDEML surface is 16 exports");
        for name in crate::user32::EXPORTS
            .iter()
            .filter(|name| name.starts_with("dde"))
        {
            let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
            let dispatched = dispatch_dde(&mut ctx, name).expect("dispatch_dde");
            assert!(
                dispatched.is_some(),
                "user32!{name} is censused but no DDE arm claims it"
            );
        }
    }
}
