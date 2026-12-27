//! Handles `MAPI32.dll` — the Messaging API: Simple MAPI plus the extended
//! entry points a program probes before deciding whether a mail client is
//! installed. No profile store, no `winemapi`, no Wine `unixlib` call.
//!
//! # The shape of a send
//!
//! There is no mail transport here. `MAPISendMail` / `MAPISendMailW` read the
//! guest's `MapiMessage` (subject, note text, recipients, attachments), keep the
//! parts a URL can carry, and hand the host mail client a `mailto:` URL:
//!
//! ```text
//! mailto:alice@example.com,bob@example.com?cc=carol@example.com
//!        &subject=Hello%20there&body=Line%20one%0D%0ALine%20two
//! ```
//!
//! Encoding is RFC 6068 §3 (and §3.1 for the `to` addr-specs): unreserved
//! characters stay literal, an addr-spec also keeps `@`, and every other byte —
//! including the `,`, `&` and `=` that would otherwise become URL syntax — is
//! `%XX` uppercase hex. A guest subject of `Hi & bye` therefore arrives as a
//! subject, never as an extra query parameter.
//!
//! `mailto:` has no attachment parameter, so attachments are parsed and
//! validated but do not enter the URL. `MAPISendDocuments`, whose whole payload
//! *is* attachments, puts the file paths it was given in the note text so the
//! human on the other end can attach them.
//!
//! # Host interaction, and its off switch
//!
//! [`mail_delivery`] answers [`MailDelivery::Host`] on a real run and
//! [`MailDelivery::Capture`] under `cfg!(test)` or `WIE_MAIL=capture`, and the
//! composed URL is recorded in [`MapiState`] either way. In `Host` mode one
//! `/usr/bin/open` runs with the URL as a **single** [`std::process::Command`]
//! argument: no shell and no string interpolation, so nothing a guest writes into
//! a subject, body or recipient can become a command.
//!
//! # The read side is honestly empty
//!
//! There is no `.pst`/`.ost` behind this module, so the store-side calls report
//! it rather than inventing messages: `MAPIFindNext` is `MAPI_E_NO_MESSAGES`;
//! `MAPIReadMail`, `MAPISaveMail` and `MAPIDeleteMail` are
//! `MAPI_E_INVALID_MESSAGE` (the id they were handed names nothing);
//! `MAPIAddress` and `MAPIDetails` are `MAPI_E_NOT_SUPPORTED` (both are
//! address-book dialogs, and there is no address book). `MAPIResolveName`
//! resolves a name to itself with `ulRecipClass = MAPI_TO`: with no directory to
//! consult, echoing the literal address is the only answer that does not lie
//! about what was found.
//!
//! # The extended surface
//!
//! `MAPIInitialize` / `MAPIUninitialize` succeed; `MAPIAllocateBuffer`,
//! `MAPIAllocateMore` and `MAPIFreeBuffer` allocate and free from the guest heap.
//! `MAPILogonEx` and `MAPIAdminProfiles` are *profile* verbs and answer
//! `MAPI_E_NOT_FOUND` (`0x8004010F`) — there is no profile store, and a program
//! that reaches for one has left the supported surface. Simple MAPI's
//! `MAPILogon` deliberately does not follow them: it hands out a session for any
//! profile name, because a guest that only wants to send mail should not be
//! blocked by a subsystem this module does not implement.

use std::fmt::Write as _;
use std::sync::PoisonError;

use anyhow::Result;
use foldhash::HashSet;
use wie_cpu::CpuEngine;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

use crate::guest_memory::{read_typed_copy, write_bytes, write_typed_copy, write_u64};
use crate::guest_string::{encode_cp1252, read_arg_string};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

#[cfg(test)]
mod tests;

// ── Simple MAPI codes (mapi.h) ───────────────────────────────────────────────

/// `SUCCESS_SUCCESS` — what every Simple MAPI call returns on success.
const SUCCESS_SUCCESS: u32 = 0;
/// `MAPI_E_FAILURE` — the generic failure, used where Simple MAPI has no
/// narrower code (a NULL out-pointer, a send the host refused).
const MAPI_E_FAILURE: u32 = 2;
/// `MAPI_E_TOO_MANY_SESSIONS`.
const MAPI_E_TOO_MANY_SESSIONS: u32 = 8;
/// `MAPI_E_TOO_MANY_FILES`.
const MAPI_E_TOO_MANY_FILES: u32 = 9;
/// `MAPI_E_TOO_MANY_RECIPIENTS`.
const MAPI_E_TOO_MANY_RECIPIENTS: u32 = 10;
/// `MAPI_E_UNKNOWN_RECIPIENT`.
const MAPI_E_UNKNOWN_RECIPIENT: u32 = 14;
/// `MAPI_E_BAD_RECIPTYPE` — an `ulRecipClass` outside `MAPI_ORIG..=MAPI_BCC`.
const MAPI_E_BAD_RECIPTYPE: u32 = 15;
/// `MAPI_E_NO_MESSAGES`.
const MAPI_E_NO_MESSAGES: u32 = 16;
/// `MAPI_E_INVALID_MESSAGE` — a NULL/unreadable `MapiMessage`, or a message id
/// the (empty) store does not know.
const MAPI_E_INVALID_MESSAGE: u32 = 17;
/// `MAPI_E_INVALID_SESSION`.
const MAPI_E_INVALID_SESSION: u32 = 19;
/// `MAPI_E_INVALID_RECIPS` — a recipient count with no recipient array.
const MAPI_E_INVALID_RECIPS: u32 = 25;
/// `MAPI_E_NOT_SUPPORTED` — the address-book dialogs, which have no address book.
const MAPI_E_NOT_SUPPORTED: u32 = 26;

// ── Extended MAPI codes (mapiutil.h) ─────────────────────────────────────────

/// `S_OK` — the extended surface shares the zero-success convention.
const S_OK: u64 = 0;
/// `MAPI_E_NOT_FOUND` (`MAKE_MAPI_E(0xF)`): no profile, no such entry.
const MAPI_E_NOT_FOUND: u64 = 0x8004_010F;
/// `MAPI_E_INVALID_PARAMETER`.
const MAPI_E_INVALID_PARAMETER: u64 = 0x8007_0057;
/// `MAPI_E_NOT_ENOUGH_MEMORY`.
const MAPI_E_NOT_ENOUGH_MEMORY: u64 = 0x8007_000E;

/// `MAPI_ORIG` — the message's own entry, never a send target.
const MAPI_ORIG: u32 = 0;
/// `MAPI_TO`.
const MAPI_TO: u32 = 1;
/// `MAPI_CC`.
const MAPI_CC: u32 = 2;
/// `MAPI_BCC`.
const MAPI_BCC: u32 = 3;

/// Open sessions before `MAPILogon` reports `MAPI_E_TOO_MANY_SESSIONS`.
///
/// Ten is the documented Windows limit; the cap exists so a guest that logs on
/// in a loop (or never logs off) cannot grow the table without bound.
const MAX_SESSIONS: usize = 10;
/// The first session handle. Handles count up from here; 0 is never one, because
/// `lhSession = 0` already means "use the implicit session".
const FIRST_SESSION_HANDLE: u64 = 0x4D41_5001;

/// Most recipients one message may name (`MAPI_E_TOO_MANY_RECIPIENTS` beyond).
const MAX_RECIPIENTS: u32 = 100;
/// Most attachments one message may carry (`MAPI_E_TOO_MANY_FILES` beyond).
const MAX_ATTACHMENTS: usize = 32;
/// Longest subject the URL carries, in characters.
const MAX_SUBJECT_CHARS: usize = 256;
/// Longest note text the URL carries, in characters.
///
/// A `mailto:` body travels as one `argv` entry for `open`, not as a message
/// payload, so it is clamped rather than handed over whole — and the clamped text
/// says so in the body (see [`clamp`]).
const MAX_NOTE_CHARS: usize = 4096;
/// Most composed URLs kept in [`MapiState`] for inspection.
const MAX_RECORDED: usize = 8;

// ── Guest layouts ───────────────────────────────────────────────────────────

/// Win64 `MapiRecipDesc` (mapi.h): `ULONG ulReserved` @0, `ULONG ulRecipClass`
/// @4, `LPSTR lpszName` @8, `LPSTR lpszAddress` @16, `ULONG ulEIDSize` @24,
/// [pad @28], `LPVOID lpEntryID` @32 — 40 bytes, align 8.
///
/// The `_pad` field follows the `IntoBytes` explicit-padding rule; nothing writes
/// this struct with a guest-supplied pad byte, so zero is right.
#[derive(Debug, Clone, Copy, KnownLayout, Immutable, FromBytes, IntoBytes)]
#[repr(C)]
struct MapiRecipDesc {
    ul_reserved: u32,
    ul_recip_class: u32,
    lpsz_name: u64,
    lpsz_address: u64,
    ul_eid_size: u32,
    _pad: [u8; 4],
    lp_entry_id: u64,
}

/// Win64 `MapiFileDesc` (mapi.h): `ULONG ulReserved` @0, `ULONG flFlags` @4,
/// `ULONG nPosition` @8, [pad @12], `LPSTR lpszPathName` @16,
/// `LPSTR lpszFileName` @24, `LPVOID lpFileType` @32 — 40 bytes, align 8.
#[derive(Debug, Clone, Copy, KnownLayout, Immutable, FromBytes, IntoBytes)]
#[repr(C)]
struct MapiFileDesc {
    ul_reserved: u32,
    fl_flags: u32,
    n_position: u32,
    _pad: [u8; 4],
    lpsz_path_name: u64,
    lpsz_file_name: u64,
    lp_file_type: u64,
}

/// Win64 `MapiMessage` (mapi.h): `ULONG ulReserved` @0, [pad @4], `LPSTR
/// lpszSubject` @8, `LPSTR lpszNoteText` @16, `LPSTR lpszMessageType` @24,
/// `LPSTR lpszDateReceived` @32, `LPSTR lpszConversationID` @40, `FLAGS flFlags`
/// @48, [pad @52], `lpMapiRecipDesc lpOriginator` @56, `ULONG nRecipCount` @64,
/// [pad @68], `lpMapiRecipDesc lpRecips` @72, `ULONG nFileCount` @80, [pad @84],
/// `lpMapiFileDesc lpFiles` @88 — 96 bytes, align 8.
///
/// `MapiMessageW` has the identical layout: the two differ only in the string
/// type every `LPSTR` above points at, which the `wide` flag selects when the
/// pointers are followed.
#[derive(Debug, Clone, Copy, KnownLayout, Immutable, FromBytes, IntoBytes)]
#[repr(C)]
struct MapiMessage {
    ul_reserved: u32,
    _pad: [u8; 4],
    lpsz_subject: u64,
    lpsz_note_text: u64,
    lpsz_message_type: u64,
    lpsz_date_received: u64,
    lpsz_conversation_id: u64,
    fl_flags: u32,
    _pad2: [u8; 4],
    lp_originator: u64,
    n_recip_count: u32,
    _pad3: [u8; 4],
    lp_recips: u64,
    n_file_count: u32,
    _pad4: [u8; 4],
    lp_files: u64,
}

/// Compile-time layout checks: the mingw-w64 `mapi.h` contract these handlers
/// read through. An offset that drifts here silently mis-parses every message, so
/// each one is asserted rather than trusted.
const _: () = {
    assert!(
        core::mem::size_of::<MapiRecipDesc>() == 40,
        "MapiRecipDesc size"
    );
    assert!(core::mem::offset_of!(MapiRecipDesc, ul_recip_class) == 4);
    assert!(core::mem::offset_of!(MapiRecipDesc, lpsz_name) == 8);
    assert!(core::mem::offset_of!(MapiRecipDesc, lpsz_address) == 16);
    assert!(core::mem::offset_of!(MapiRecipDesc, ul_eid_size) == 24);
    assert!(core::mem::offset_of!(MapiRecipDesc, lp_entry_id) == 32);

    assert!(
        core::mem::size_of::<MapiFileDesc>() == 40,
        "MapiFileDesc size"
    );
    assert!(core::mem::offset_of!(MapiFileDesc, n_position) == 8);
    assert!(core::mem::offset_of!(MapiFileDesc, lpsz_path_name) == 16);
    assert!(core::mem::offset_of!(MapiFileDesc, lpsz_file_name) == 24);
    assert!(core::mem::offset_of!(MapiFileDesc, lp_file_type) == 32);

    assert!(
        core::mem::size_of::<MapiMessage>() == 96,
        "MapiMessage size"
    );
    assert!(core::mem::offset_of!(MapiMessage, lpsz_subject) == 8);
    assert!(core::mem::offset_of!(MapiMessage, lpsz_note_text) == 16);
    assert!(core::mem::offset_of!(MapiMessage, lpsz_message_type) == 24);
    assert!(core::mem::offset_of!(MapiMessage, lpsz_conversation_id) == 40);
    assert!(core::mem::offset_of!(MapiMessage, fl_flags) == 48);
    assert!(core::mem::offset_of!(MapiMessage, lp_originator) == 56);
    assert!(core::mem::offset_of!(MapiMessage, n_recip_count) == 64);
    assert!(core::mem::offset_of!(MapiMessage, lp_recips) == 72);
    assert!(core::mem::offset_of!(MapiMessage, n_file_count) == 80);
    assert!(core::mem::offset_of!(MapiMessage, lp_files) == 88);
};

// ── Session state ───────────────────────────────────────────────────────────

/// Simple MAPI sessions, and the `mailto:` URLs this session has composed.
///
/// Both are bounded: [`MAX_SESSIONS`] logons and [`MAX_RECORDED`] URLs. The URL
/// history is what `trace` shows when a guest's mail silently went nowhere, and
/// what the tests read instead of launching a mail client.
#[derive(Debug, Default)]
pub struct MapiState {
    next_session: u64,
    sessions: HashSet<u64>,
    delivered: Vec<String>,
    dropped: u64,
}

impl MapiState {
    /// Open a session and return its handle, or `None` when the table is full.
    fn open_session(&mut self) -> Option<u64> {
        if self.sessions.len() >= MAX_SESSIONS {
            return None;
        }
        if self.next_session == 0 {
            self.next_session = FIRST_SESSION_HANDLE;
        }
        let handle = self.next_session;
        self.next_session = self.next_session.saturating_add(1);
        self.sessions.insert(handle);
        Some(handle)
    }

    /// Retire `handle`; reports whether it was open.
    fn close_session(&mut self, handle: u64) -> bool {
        self.sessions.remove(&handle)
    }

    /// Whether `handle` names an open session.
    fn is_open(&self, handle: u64) -> bool {
        self.sessions.contains(&handle)
    }

    /// Number of open sessions.
    #[must_use]
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// Remember one composed URL, dropping the oldest past [`MAX_RECORDED`].
    fn record_delivered(&mut self, url: String) {
        if self.delivered.len() >= MAX_RECORDED {
            self.delivered.remove(0);
            self.dropped = self.dropped.saturating_add(1);
        }
        self.delivered.push(url);
    }

    /// The most recently composed `mailto:` URL.
    #[must_use]
    pub fn last_delivered(&self) -> Option<&str> {
        self.delivered.last().map(String::as_str)
    }

    /// How many composed URLs have fallen out of the history.
    #[must_use]
    pub fn dropped_urls(&self) -> u64 {
        self.dropped
    }
}

// ── The composed request ────────────────────────────────────────────────────

/// One recipient, in host terms.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Recipient {
    /// `MAPI_TO` / `MAPI_CC` / `MAPI_BCC` — a parsed `ulRecipClass`.
    class: u32,
    /// The addr-spec: `lpszAddress` when the guest set one, else `lpszName`.
    address: String,
}

/// One attachment, in host terms.
///
/// Carried for validation and the trace log only: a `mailto:` URL cannot express
/// an attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Attachment {
    /// `lpszPathName` — the full guest path of the file.
    path: String,
    /// `lpszFileName` — the display name, when the guest set one.
    file_name: String,
}

/// A `MapiMessage`/`MapiMessageW` reduced to what a `mailto:` URL can carry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ComposeRequest {
    subject: String,
    note_text: String,
    recipients: Vec<Recipient>,
    attachments: Vec<Attachment>,
}

// ── Delivery ────────────────────────────────────────────────────────────────

/// How a composed `mailto:` URL leaves the emulator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MailDelivery {
    /// Record it and start nothing: `cfg!(test)`, or `WIE_MAIL=capture`.
    Capture,
    /// Hand it to the host mail client through `/usr/bin/open`.
    Host,
}

impl MailDelivery {
    /// The mode a `WIE_MAIL`-shaped setting selects.
    ///
    /// `capture` / `none` / `null` / `0` / `off` suppress the launch; anything
    /// else, including unset, launches. A test build always captures: the census
    /// sweep dispatches every export, and a launch per probe would open windows on
    /// the developer's desktop.
    fn from_setting(setting: Option<&str>, under_test: bool) -> Self {
        if under_test {
            return Self::Capture;
        }
        match setting
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("capture" | "none" | "null" | "0" | "off") => Self::Capture,
            _ => Self::Host,
        }
    }
}

/// The delivery mode for this call, from `WIE_MAIL` and the build profile.
///
/// The name is spelled at the read site rather than behind a constant because
/// `crates/wie-runtime/tests/runbook_knobs.rs` extracts live knobs from
/// `env::var` call sites: an indirection would let the knob escape the
/// RUNBOOK-table check.
fn mail_delivery() -> MailDelivery {
    MailDelivery::from_setting(std::env::var("WIE_MAIL").ok().as_deref(), cfg!(test))
}

/// Whether `WIE_MAIL` keeps everything a guest opens off the host.
pub(crate) fn opens_nothing_on_host() -> bool {
    mail_delivery() == MailDelivery::Capture
}

/// Hand `url` to the host program that opens it, as one argument and nothing else.
///
/// `/usr/bin/open` is macOS's Launch Services shim, the only host WIE runs on; on
/// any other host the spawn fails and the send reports `MAPI_E_FAILURE`. There is
/// no shell on this path, so a guest string can never be read as a command: the
/// URL is `argv[1]`.
fn launch_url(url: &str) -> bool {
    std::process::Command::new("/usr/bin/open")
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Open a web or mail address with the Mac's own programs. Any other scheme is
/// refused: a file or a custom scheme could start something on the host.
pub(crate) fn open_address(url: &str) -> bool {
    let scheme = url.split_once(':').map(|(scheme, _)| scheme);
    let allowed = ["http", "https", "mailto"];
    if !scheme.is_some_and(|scheme| allowed.iter().any(|name| scheme.eq_ignore_ascii_case(name))) {
        return false;
    }
    tracing::info!(target: "wiegui", url, "open address on the host");
    if mail_delivery() == MailDelivery::Host {
        let url = url.to_owned();
        // Off this thread, which holds the state every guest thread needs.
        std::thread::spawn(move || launch_url(&url));
    }
    true
}

// ── Percent-encoding and composition (pure: testable without a guest) ───────

/// RFC 6068 §3 percent-encoding.
///
/// Unreserved characters (`ALPHA` / `DIGIT` / `-` / `.` / `_` / `~`) stay
/// literal. `keep_at` selects the addr-spec form of §3.1, where `@` is literal
/// too; everything else — a space, and the `,`, `&`, `=` and `#` that are URL
/// syntax — becomes `%XX` with uppercase hex. Bytes outside ASCII are encoded from
/// their UTF-8 form, which is what a client decodes back.
fn percent_encode(text: &str, keep_at: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if is_unreserved(byte, keep_at) {
            out.push(char::from(byte));
        } else {
            // Writing into a `String` cannot fail, so the result is dropped.
            write!(&mut out, "%{byte:02X}").ok();
        }
    }
    out
}

/// Whether `byte` is unreserved under [`percent_encode`]'s two forms.
fn is_unreserved(byte: u8, keep_at: bool) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(byte, b'-' | b'.' | b'_' | b'~')
        || (keep_at && byte == b'@')
}

/// Clamp `text` to `limit` characters, saying so in place when anything was cut.
///
/// A truncated `mailto:` body is a lie about the message; a body that says it was
/// truncated is not, and the alternative — a megabyte `argv` entry — fails inside
/// the mail client with nothing to point at.
fn clamp(text: &str, limit: usize) -> String {
    if text.chars().nth(limit).is_none() {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push_str("\r\n[truncated by WIE]");
    out
}

/// The `to` / `cc` / `bcc` list for one recipient class, comma-separated.
fn address_list(recipients: &[Recipient], class: u32) -> String {
    let mut out = String::new();
    for recipient in recipients.iter().filter(|r| r.class == class) {
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(&percent_encode(&recipient.address, true));
    }
    out
}

/// Append one `&name=value` header field to `query`.
fn push_hfield(query: &mut String, name: &str, value: &str) {
    if !query.is_empty() {
        query.push('&');
    }
    query.push_str(name);
    query.push('=');
    query.push_str(value);
}

/// Build the `mailto:` URL for `request`.
///
/// Field order is fixed (`cc`, `bcc`, `subject`, `body`) so the same message
/// always composes the same URL — which is what the tests pin, and what makes a
/// diff in the trace log readable.
fn compose_mailto(request: &ComposeRequest) -> String {
    let mut url = String::from("mailto:");
    url.push_str(&address_list(&request.recipients, MAPI_TO));

    let mut query = String::new();
    for (field, class) in [("cc", MAPI_CC), ("bcc", MAPI_BCC)] {
        let list = address_list(&request.recipients, class);
        if !list.is_empty() {
            push_hfield(&mut query, field, &list);
        }
    }
    let subject = clamp(&request.subject, MAX_SUBJECT_CHARS);
    if !subject.is_empty() {
        push_hfield(&mut query, "subject", &percent_encode(&subject, false));
    }
    let body = clamp(&request.note_text, MAX_NOTE_CHARS);
    if !body.is_empty() {
        push_hfield(&mut query, "body", &percent_encode(&body, false));
    }
    if !query.is_empty() {
        url.push('?');
        url.push_str(&query);
    }
    url
}

// ── Parsing the guest's message ─────────────────────────────────────────────

/// Read a NUL-terminated guest string: `""` for a NULL pointer, `Err` when the
/// pointer names memory that cannot be read.
fn guest_string(
    engine: &mut dyn CpuEngine,
    string_va: u64,
    wide: bool,
) -> std::result::Result<String, u32> {
    if string_va == 0 {
        return Ok(String::new());
    }
    read_arg_string(engine, string_va, wide).map_err(|_| MAPI_E_INVALID_MESSAGE)
}

/// Read the `MapiRecipDesc` array into host recipients.
///
/// `MAPI_ORIG` is dropped (the originator is not a send target), and an entry
/// whose every string is empty is skipped: it names nobody to send to.
fn read_recipients(
    engine: &mut dyn CpuEngine,
    count: u32,
    array_va: u64,
    wide: bool,
) -> std::result::Result<Vec<Recipient>, u32> {
    if count > MAX_RECIPIENTS {
        return Err(MAPI_E_TOO_MANY_RECIPIENTS);
    }
    if count > 0 && array_va == 0 {
        return Err(MAPI_E_INVALID_RECIPS);
    }
    let stride = u64::try_from(core::mem::size_of::<MapiRecipDesc>()).unwrap_or(40);
    let mut out = Vec::new();
    for index in 0..u64::from(count) {
        let at = array_va.saturating_add(stride.saturating_mul(index));
        let raw =
            read_typed_copy::<MapiRecipDesc>(engine, at).map_err(|_| MAPI_E_INVALID_RECIPS)?;
        if raw.ul_recip_class == MAPI_ORIG {
            continue;
        }
        if !(MAPI_TO..=MAPI_BCC).contains(&raw.ul_recip_class) {
            return Err(MAPI_E_BAD_RECIPTYPE);
        }
        let address = guest_string(engine, raw.lpsz_address, wide)?;
        let name = guest_string(engine, raw.lpsz_name, wide)?;
        // `lpszAddress` is the addr-spec; a guest that filled only `lpszName` (a
        // display name, or a plain address typed into a field) means the same
        // thing by it.
        let resolved = if address.trim().is_empty() {
            name.trim()
        } else {
            address.trim()
        };
        if resolved.is_empty() {
            continue;
        }
        out.push(Recipient {
            class: raw.ul_recip_class,
            address: resolved.to_owned(),
        });
    }
    Ok(out)
}

/// Read the `MapiFileDesc` array into host attachments.
fn read_attachments(
    engine: &mut dyn CpuEngine,
    count: u32,
    array_va: u64,
    wide: bool,
) -> std::result::Result<Vec<Attachment>, u32> {
    if usize::try_from(count).unwrap_or(usize::MAX) > MAX_ATTACHMENTS {
        return Err(MAPI_E_TOO_MANY_FILES);
    }
    if count > 0 && array_va == 0 {
        return Err(MAPI_E_INVALID_MESSAGE);
    }
    let stride = u64::try_from(core::mem::size_of::<MapiFileDesc>()).unwrap_or(40);
    let mut out = Vec::new();
    for index in 0..u64::from(count) {
        let at = array_va.saturating_add(stride.saturating_mul(index));
        let raw =
            read_typed_copy::<MapiFileDesc>(engine, at).map_err(|_| MAPI_E_INVALID_MESSAGE)?;
        let path = guest_string(engine, raw.lpsz_path_name, wide)?;
        let file_name = guest_string(engine, raw.lpsz_file_name, wide)?;
        if path.is_empty() && file_name.is_empty() {
            continue;
        }
        out.push(Attachment { path, file_name });
    }
    Ok(out)
}

/// Read one `MapiMessage`/`MapiMessageW` and reduce it to a [`ComposeRequest`].
///
/// `Err` carries the Simple MAPI code the handler reports, so a guest that hands
/// over a NULL message, a bad recipient class or an unreadable array gets the code
/// Windows would give it instead of a generic failure.
fn read_message(
    engine: &mut dyn CpuEngine,
    message_va: u64,
    wide: bool,
) -> std::result::Result<ComposeRequest, u32> {
    if message_va == 0 {
        return Err(MAPI_E_INVALID_MESSAGE);
    }
    let raw =
        read_typed_copy::<MapiMessage>(engine, message_va).map_err(|_| MAPI_E_INVALID_MESSAGE)?;
    Ok(ComposeRequest {
        subject: guest_string(engine, raw.lpsz_subject, wide)?,
        note_text: guest_string(engine, raw.lpsz_note_text, wide)?,
        recipients: read_recipients(engine, raw.n_recip_count, raw.lp_recips, wide)?,
        attachments: read_attachments(engine, raw.n_file_count, raw.lp_files, wide)?,
    })
}

/// Split a `MAPISendDocuments` list on `delim`, trimming and dropping empties.
///
/// Real MAPI takes one character as the delimiter, and the same character
/// separates both the path list and the display-name list.
fn split_delimited(text: &str, delim: char) -> Vec<String> {
    text.split(delim)
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

// ── Guest heap helpers ──────────────────────────────────────────────────────

/// Allocate `size` bytes of guest heap. 0 means the heap is exhausted.
fn alloc_guest(ctx: &mut HandlerContext<'_>, size: u64) -> u64 {
    ctx.heap
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .alloc_coherent(&mut *ctx.engine, size)
}

/// Free a guest-heap block; reports whether it was live.
fn free_guest(ctx: &mut HandlerContext<'_>, address: u64) -> bool {
    ctx.heap
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .free_coherent(&mut *ctx.engine, address)
}

// ── Delivery tail shared by the send handlers ───────────────────────────────

/// Record `url` and hand it to the host, returning the handler's MAPI code.
fn deliver(ctx: &mut HandlerContext<'_>, url: &str) -> Result<WinApiHandlerResult> {
    let mode = mail_delivery();
    let sessions = {
        let state = ctx.state.mapi();
        state.record_delivered(url.to_owned());
        state.session_count()
    };
    tracing::info!(url = %url, ?mode, sessions, "MAPI: composed a mailto URL");
    let code = match mode {
        MailDelivery::Capture => SUCCESS_SUCCESS,
        MailDelivery::Host => {
            if launch_url(url) {
                SUCCESS_SUCCESS
            } else {
                MAPI_E_FAILURE
            }
        }
    };
    ctx.finish(u64::from(code))
}

/// Validate the session a Simple MAPI call names.
///
/// `lhSession = 0` is legal and means "the implicit session" — an application may
/// call `MAPISendMail` without ever logging on — so only a *nonzero* handle is
/// checked against the table.
fn session_is_valid(ctx: &mut HandlerContext<'_>, session: u64) -> bool {
    session == 0 || ctx.state.mapi().is_open(session)
}

// ── Simple MAPI: send ───────────────────────────────────────────────────────

/// `ULONG MAPISendMail(LHANDLE lhSession, ULONG_PTR ulUIParam,
///                     lpMapiMessage lpMessage, FLAGS flFlags, ULONG ulReserved)`
fn handle_send_mail_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let session = ctx.engine.read_rcx()?;
    let message = ctx.engine.read_r8()?;
    send_mail(ctx, session, message, false)
}

/// `ULONG MAPISendMailW(...)` — the wide `MapiMessageW` form of
/// [`handle_send_mail_a`]; the layout is identical, only the strings differ.
fn handle_send_mail_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let session = ctx.engine.read_rcx()?;
    let message = ctx.engine.read_r8()?;
    send_mail(ctx, session, message, true)
}

/// The shared body of the two send handlers.
fn send_mail(
    ctx: &mut HandlerContext<'_>,
    session: u64,
    message_va: u64,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    if !session_is_valid(ctx, session) {
        return ctx.finish(u64::from(MAPI_E_INVALID_SESSION));
    }
    let request = match read_message(&mut *ctx.engine, message_va, wide) {
        Ok(request) => request,
        Err(code) => return ctx.finish(u64::from(code)),
    };
    for attachment in &request.attachments {
        // A `mailto:` URL cannot carry a file; the trace is where the guest's
        // attachment list stays visible.
        tracing::debug!(
            path = %attachment.path,
            name = %attachment.file_name,
            "MAPI: attachment is not expressible in a mailto URL"
        );
    }
    let url = compose_mailto(&request);
    deliver(ctx, &url)
}

/// `ULONG MAPISendDocuments(ULONG_PTR ulUIParam, LPSTR lpszDelimChar,
///                          LPSTR lpszFilePaths, LPSTR lpszFileNames,
///                          ULONG ulReserved)`
///
/// The document-send form has no recipients and no subject of its own: it sends a
/// set of files to a recipient the user picks. With no mail client to pick one,
/// the paths go into the note text (a `mailto:` URL cannot attach them) and the
/// display names become the subject.
fn handle_send_documents(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let delim_ptr = ctx.engine.read_rdx()?;
    let paths_ptr = ctx.engine.read_r8()?;
    let names_ptr = ctx.engine.read_r9()?;

    let delim = match guest_string(&mut *ctx.engine, delim_ptr, false) {
        Ok(text) => text.chars().next().unwrap_or(';'),
        Err(code) => return ctx.finish(u64::from(code)),
    };
    let paths = match guest_string(&mut *ctx.engine, paths_ptr, false) {
        Ok(text) => split_delimited(&text, delim),
        Err(code) => return ctx.finish(u64::from(code)),
    };
    let names = match guest_string(&mut *ctx.engine, names_ptr, false) {
        Ok(text) => split_delimited(&text, delim),
        Err(code) => return ctx.finish(u64::from(code)),
    };
    if paths.is_empty() {
        // Nothing to send: a send with no document is not a message.
        return ctx.finish(u64::from(MAPI_E_FAILURE));
    }
    if paths.len() > MAX_ATTACHMENTS {
        return ctx.finish(u64::from(MAPI_E_TOO_MANY_FILES));
    }

    // A display name is optional per file, so a short `lpszFileNames` list covers
    // only the first files; the rest fall back to the path's own file name.
    let attachments: Vec<Attachment> = paths
        .iter()
        .enumerate()
        .map(|(index, path)| Attachment {
            path: path.clone(),
            file_name: names
                .get(index)
                .cloned()
                .unwrap_or_else(|| path.rsplit(['\\', '/']).next().unwrap_or(path).to_owned()),
        })
        .collect();
    let subject = attachments
        .iter()
        .map(|attachment| attachment.file_name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let request = ComposeRequest {
        subject,
        note_text: paths.join("\r\n"),
        recipients: Vec::new(),
        attachments,
    };
    let url = compose_mailto(&request);
    deliver(ctx, &url)
}

// ── Simple MAPI: session ────────────────────────────────────────────────────

/// `ULONG MAPILogon(ULONG_PTR ulUIParam, LPSTR lpszProfileName,
///                  LPSTR lpszPassword, FLAGS flFlags, ULONG ulReserved,
///                  LPLHANDLE lplhSession)`
///
/// Succeeds with a fresh session handle whatever profile the caller names. WIE
/// has no profile store; refusing here would only make a guest that wants to send
/// mail fail earlier, and there is nothing behind the handle to be wrong.
fn handle_logon(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    // Argument 5 (`lplhSession`) is the first stack argument.
    let session_out = arg(&mut *ctx.engine, 5)?;
    if session_out == 0 {
        return ctx.finish(u64::from(MAPI_E_FAILURE));
    }
    let Some(handle) = ctx.state.mapi().open_session() else {
        return ctx.finish(u64::from(MAPI_E_TOO_MANY_SESSIONS));
    };
    write_u64(&mut *ctx.engine, session_out, handle)?;
    ctx.finish(u64::from(SUCCESS_SUCCESS))
}

/// `ULONG MAPILogoff(LHANDLE lhSession, ULONG_PTR ulUIParam, FLAGS flFlags,
///                   ULONG ulReserved)`
fn handle_logoff(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let session = ctx.engine.read_rcx()?;
    let closed = ctx.state.mapi().close_session(session);
    ctx.finish(u64::from(if closed {
        SUCCESS_SUCCESS
    } else {
        MAPI_E_INVALID_SESSION
    }))
}

// ── Simple MAPI: the (absent) message store ─────────────────────────────────

/// `ULONG MAPIFindNext(LHANDLE, ULONG_PTR, LPSTR, LPSTR, FLAGS, ULONG, LPSTR)`
fn handle_find_next(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let session = ctx.engine.read_rcx()?;
    if !session_is_valid(ctx, session) {
        return ctx.finish(u64::from(MAPI_E_INVALID_SESSION));
    }
    ctx.finish(u64::from(MAPI_E_NO_MESSAGES))
}

/// `ULONG MAPIReadMail(LHANDLE, ULONG_PTR, LPSTR lpszMessageID, FLAGS, ULONG,
///                     lpMapiMessage *lppMessage)`
fn handle_read_mail(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let session = ctx.engine.read_rcx()?;
    if !session_is_valid(ctx, session) {
        return ctx.finish(u64::from(MAPI_E_INVALID_SESSION));
    }
    // No message was ever stored, so no id names one; the out-pointer is left
    // alone rather than filled with a fabricated message.
    ctx.finish(u64::from(MAPI_E_INVALID_MESSAGE))
}

/// `ULONG MAPISaveMail(LHANDLE, ULONG_PTR, lpMapiMessage, FLAGS, ULONG,
///                     LPSTR lpszMessageID)`
fn handle_save_mail(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let session = ctx.engine.read_rcx()?;
    if !session_is_valid(ctx, session) {
        return ctx.finish(u64::from(MAPI_E_INVALID_SESSION));
    }
    ctx.finish(u64::from(MAPI_E_INVALID_MESSAGE))
}

/// `ULONG MAPIDeleteMail(LHANDLE, ULONG_PTR, LPSTR lpszMessageID, FLAGS, ULONG)`
fn handle_delete_mail(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let session = ctx.engine.read_rcx()?;
    if !session_is_valid(ctx, session) {
        return ctx.finish(u64::from(MAPI_E_INVALID_SESSION));
    }
    ctx.finish(u64::from(MAPI_E_INVALID_MESSAGE))
}

// ── Simple MAPI: address book ───────────────────────────────────────────────

/// `ULONG MAPIResolveName(LHANDLE, ULONG_PTR, LPSTR lpszName, FLAGS, ULONG,
///                        lpMapiRecipDesc *lppRecip)`
///
/// Resolves the name to itself. With no directory there is nothing to look up,
/// and echoing the literal name as a `MAPI_TO` recipient is the answer that
/// neither invents an address nor refuses one the caller already typed.
fn handle_resolve_name(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let session = ctx.engine.read_rcx()?;
    let name_va = ctx.engine.read_r8()?;
    let recip_out = arg(&mut *ctx.engine, 5)?;
    if !session_is_valid(ctx, session) {
        return ctx.finish(u64::from(MAPI_E_INVALID_SESSION));
    }
    if recip_out == 0 {
        return ctx.finish(u64::from(MAPI_E_FAILURE));
    }
    let Ok(name) = guest_string(&mut *ctx.engine, name_va, false) else {
        return ctx.finish(u64::from(MAPI_E_INVALID_MESSAGE));
    };
    let name = name.trim().to_owned();
    if name.is_empty() {
        return ctx.finish(u64::from(MAPI_E_UNKNOWN_RECIPIENT));
    }
    let resolved = write_resolved_recipient(ctx, &name);
    if resolved == 0 {
        return ctx.finish(u64::from(MAPI_E_FAILURE));
    }
    write_u64(&mut *ctx.engine, recip_out, resolved)?;
    ctx.finish(u64::from(SUCCESS_SUCCESS))
}

/// Allocate one `MapiRecipDesc` plus its name and address strings, returning the
/// descriptor's guest address (0 on heap exhaustion).
///
/// Three blocks, not one: a guest that frees any one of them with
/// `MAPIFreeBuffer` frees exactly that block, and an interior pointer it should
/// not have freed is simply not live, so a confused guest cannot corrupt the heap.
fn write_resolved_recipient(ctx: &mut HandlerContext<'_>, name: &str) -> u64 {
    let mut bytes = encode_cp1252(name);
    bytes.push(0);
    let string_size = u64::try_from(bytes.len()).unwrap_or(0);
    let desc_size = u64::try_from(core::mem::size_of::<MapiRecipDesc>()).unwrap_or(40);

    let desc_va = alloc_guest(ctx, desc_size);
    if desc_va == 0 {
        return 0;
    }
    let name_va = alloc_guest(ctx, string_size);
    let address_va = alloc_guest(ctx, string_size);
    if name_va == 0 || address_va == 0 {
        free_guest(ctx, desc_va);
        free_guest(ctx, name_va);
        free_guest(ctx, address_va);
        return 0;
    }
    let descriptor = MapiRecipDesc {
        ul_reserved: 0,
        ul_recip_class: MAPI_TO,
        lpsz_name: name_va,
        lpsz_address: address_va,
        ul_eid_size: 0,
        _pad: [0; 4],
        lp_entry_id: 0,
    };
    let written = write_typed_copy(&mut *ctx.engine, desc_va, descriptor)
        .and_then(|()| write_bytes(&mut *ctx.engine, name_va, &bytes))
        .and_then(|()| write_bytes(&mut *ctx.engine, address_va, &bytes));
    if written.is_err() {
        free_guest(ctx, desc_va);
        free_guest(ctx, name_va);
        free_guest(ctx, address_va);
        return 0;
    }
    desc_va
}

/// `ULONG MAPIAddress(LHANDLE, ULONG_PTR, LPSTR, ULONG, LPSTR, ULONG,
///                    lpMapiRecipDesc, FLAGS, ULONG, LPULONG, lpMapiRecipDesc *)`
fn handle_address(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let session = ctx.engine.read_rcx()?;
    if !session_is_valid(ctx, session) {
        return ctx.finish(u64::from(MAPI_E_INVALID_SESSION));
    }
    ctx.finish(u64::from(MAPI_E_NOT_SUPPORTED))
}

/// `ULONG MAPIDetails(LHANDLE, ULONG_PTR, lpMapiRecipDesc, FLAGS, ULONG)`
fn handle_details(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let session = ctx.engine.read_rcx()?;
    if !session_is_valid(ctx, session) {
        return ctx.finish(u64::from(MAPI_E_INVALID_SESSION));
    }
    ctx.finish(u64::from(MAPI_E_NOT_SUPPORTED))
}

// ── Extended MAPI ───────────────────────────────────────────────────────────

/// `HRESULT MAPIInitialize(LPVOID lpMapiInit)`
///
/// Nothing to initialize: the session table is a lazily created state slot and
/// the heap belongs to the session. The `MAPIINIT` version the caller may pass is
/// deliberately not checked — refusing a newer struct would only fail a program
/// whose next call this module answers anyway.
fn handle_initialize(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(S_OK)
}

/// `void MAPIUninitialize(void)` — nothing survives [`handle_initialize`].
fn handle_uninitialize(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(S_OK)
}

/// `HRESULT MAPILogonEx(ULONG_PTR ulUIParam, LPTSTR lpszProfileName,
///                      LPTSTR lpszPassword, FLAGS flFlags,
///                      LPMAPISESSION FAR *lppSession)`
///
/// `MAPI_E_NOT_FOUND`, always. This is the *profile* logon: it names a profile
/// and asks for the message service behind it, and there is no profile store
/// (`MAPIAdminProfiles` reports the same absence). Simple MAPI's `MAPILogon` is
/// the supported path — see the module docs for why the two differ.
fn handle_logon_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let session_out = arg(&mut *ctx.engine, 4)?;
    if session_out != 0 {
        // A failed logon must not leave a stale pointer for the caller to
        // release; real MAPI writes NULL here too.
        write_u64(&mut *ctx.engine, session_out, 0)?;
    }
    ctx.finish(MAPI_E_NOT_FOUND)
}

/// `HRESULT MAPIAdminProfiles(ULONG ulFlags, LPPROFADMIN FAR *lppProfAdmin)`
fn handle_admin_profiles(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let admin_out = ctx.engine.read_rdx()?;
    if admin_out != 0 {
        write_u64(&mut *ctx.engine, admin_out, 0)?;
    }
    ctx.finish(MAPI_E_NOT_FOUND)
}

/// `SCODE MAPIAllocateBuffer(ULONG cbSize, LPVOID FAR *lppBuffer)`
fn handle_allocate_buffer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let size = crate::kernel32::low_u32(ctx.engine.read_rcx()?, "MAPIAllocateBuffer")?;
    let buffer_out = ctx.engine.read_rdx()?;
    allocate(ctx, size, buffer_out)
}

/// `SCODE MAPIAllocateMore(ULONG cbSize, LPVOID lpObject, LPVOID FAR *lppBuffer)`
///
/// Allocates an independent block rather than a continuation of `lpObject`'s. The
/// visible contract — "a buffer `MAPIFreeBuffer` releases" — holds either way, and
/// real MAPI's rule that only the head of a chain may be freed is widened, not
/// narrowed: freeing any of these is accepted.
fn handle_allocate_more(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let size = crate::kernel32::low_u32(ctx.engine.read_rcx()?, "MAPIAllocateMore")?;
    let buffer_out = ctx.engine.read_r8()?;
    allocate(ctx, size, buffer_out)
}

/// The shared body of the two allocation entry points.
fn allocate(
    ctx: &mut HandlerContext<'_>,
    size: u32,
    buffer_out: u64,
) -> Result<WinApiHandlerResult> {
    if buffer_out == 0 {
        return ctx.finish(MAPI_E_INVALID_PARAMETER);
    }
    // A zero-byte request still gets a unique, releasable block: the guest heap
    // has no zero-size allocation, and returning NULL would read as failure.
    let address = alloc_guest(ctx, u64::from(size).max(1));
    if address == 0 {
        write_u64(&mut *ctx.engine, buffer_out, 0)?;
        return ctx.finish(MAPI_E_NOT_ENOUGH_MEMORY);
    }
    write_u64(&mut *ctx.engine, buffer_out, address)?;
    ctx.finish(S_OK)
}

/// `SCODE MAPIFreeBuffer(LPVOID lpBuffer)`
///
/// `S_OK` for any pointer, including NULL: the simple-MAPI declaration of this
/// export is `ULONG MAPIFreeBuffer(LPVOID)`, whose success code is the same zero,
/// so one handler serves both. A pointer this heap never handed out is not freed —
/// that is the only safe reading of a guest that frees something else.
fn handle_free_buffer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let buffer = ctx.engine.read_rcx()?;
    if buffer != 0 && !free_guest(ctx, buffer) {
        tracing::debug!(address = %format_args!("{buffer:#x}"), "MAPIFreeBuffer: not live");
    }
    ctx.finish(S_OK)
}

// ── Dispatch ────────────────────────────────────────────────────────────────

crate::soft_dispatch::soft_exports! {
    ("mapiaddress", handle_address),
    ("mapiallocatebuffer", handle_allocate_buffer),
    ("mapiallocatemore", handle_allocate_more),
    ("mapiadminprofiles", handle_admin_profiles),
    ("mapideletemail", handle_delete_mail),
    ("mapidetails", handle_details),
    ("mapifindnext", handle_find_next),
    ("mapifreebuffer", handle_free_buffer),
    ("mapiinitialize", handle_initialize),
    ("mapilogoff", handle_logoff),
    ("mapilogon", handle_logon),
    ("mapilogonex", handle_logon_ex),
    ("mapireadmail", handle_read_mail),
    ("mapiresolvename", handle_resolve_name),
    ("mapisavemail", handle_save_mail),
    ("mapisenddocuments", handle_send_documents),
    ("mapisendmail", handle_send_mail_a),
    ("mapisendmailw", handle_send_mail_w),
    ("mapiuninitialize", handle_uninitialize),
}

/// Dispatch a `MAPI32.dll` export by name (case-insensitive).
#[cfg(test)]
pub fn dispatch_mapi32(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}
