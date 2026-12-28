//! The `ADVAPI32.dll` security surface: SIDs, ACLs, security descriptors and the
//! token / impersonation calls.
//!
//! Chromium delay-loads the whole library, and its delay-load failure hook
//! raises `VcppException(ERROR_PROC_NOT_FOUND)` on the first export it cannot
//! resolve — so every name here has to exist, even where the answer is fixed.
//! The SID and ACL calls are real: the bytes they hand back are the layouts a
//! caller walks (`IsValidSid`, `GetAce`, `ConvertSidToStringSidW`), and the
//! round trip is what keeps a sandbox probe or an installer from reading a
//! descriptor it cannot parse.
//!
//! Nothing is *enforced*. The process is one non-elevated interactive user, and
//! every descriptor handed out carries a NULL DACL — "allow everyone
//! everything", the one answer that cannot break a caller.
//!
//! Buffers a caller frees with `LocalFree` come from
//! [`allocate_fake_heap_block`], the same guest-heap allocator kernel32's
//! `LocalAlloc` uses and `LocalFree` frees.

use anyhow::{Context, Result};

use crate::guest_memory::{
    read_bytes, read_u32, read_u64, write_u32 as write_guest_u32, write_u64 as write_guest_u64,
};
use crate::kernel32::{allocate_fake_heap_block, low_u32};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

use super::{
    EMPTY_SD_BYTES, EXPLICIT_ACCESS_W_BYTES, FAKE_PROCESS_TOKEN, FAKE_THREAD_TOKEN, SD_CONTROL,
    SD_DACL, SD_GROUP, SD_OWNER, SD_SACL, SE_SELF_RELATIVE, SID_HEADER_BYTES,
    SID_MAX_SUB_AUTHORITIES, TOKEN_GROUP_SIDS, TRUSTEE_IS_UNKNOWN, return_bool, return_status,
    sd_section, sid_sub_authority_count,
};

const ERROR_SUCCESS: u64 = 0;
/// `ERROR_INVALID_HANDLE` — the handle names no object this session holds.
const ERROR_INVALID_HANDLE: u64 = 6;
const ERROR_NOT_ENOUGH_MEMORY: u64 = 8;
const ERROR_INVALID_PARAMETER: u64 = 87;
const ERROR_INSUFFICIENT_BUFFER: u64 = 122;
/// `ERROR_NO_TOKEN` — the thread is not impersonating.
const ERROR_NO_TOKEN: u32 = 1008;
/// `ERROR_INVALID_SID` — the text is not a SID.
const ERROR_INVALID_SID: u32 = 1337;
/// `ERROR_ALLOTTED_SPACE_EXCEEDED` — the ACL has no room for another ACE.
const ERROR_ALLOTTED_SPACE_EXCEEDED: u64 = 1344;

/// `SID_REVISION` — the only revision Windows defines.
const SID_REVISION: u8 = 1;
/// `AllocateAndInitializeSid` takes exactly eight sub-authority slots, which is
/// narrower than `SID_MAX_SUB_AUTHORITIES`.
const SID_ARGUMENT_SLOTS: u8 = 8;
/// `SE_DACL_PRESENT`: the descriptor's DACL field is meaningful.
const SE_DACL_PRESENT: u16 = 0x0004;

/// The ACL header is its total size and its ACE count around the revision.
const ACL_HEADER_BYTES: u64 = 8;
const ACL_COUNT_OFFSET: u64 = 4;
/// An ACE header is `AceType`, `AceFlags`, `AceSize`, then the access mask.
const ACE_HEADER_BYTES: u64 = 8;
const ACE_SIZE_OFFSET: usize = 2;
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;
/// `SYSTEM_MANDATORY_LABEL_ACE_TYPE`.
const SYSTEM_MANDATORY_LABEL_ACE_TYPE: u8 = 0x11;

/// `TRUSTEE_IS_NAME` — the trustee's `ptstrName` holds an account name.
const TRUSTEE_IS_NAME: u32 = 1;

/// The `GENERIC_*` bits `MapGenericMask` translates into object rights.
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const GENERIC_EXECUTE: u32 = 0x2000_0000;
const GENERIC_ALL: u32 = 0x1000_0000;
const GENERIC_BITS: u32 = GENERIC_READ | GENERIC_WRITE | GENERIC_EXECUTE | GENERIC_ALL;

/// `S-1-5-21-0-0-0-1000`: the non-elevated interactive user. Revision 1, NT
/// authority 5, then the four domain words and the RID.
const USER_SID: [u8; 28] = [
    1, 5, 0, 0, 0, 0, 0, 5, //
    21, 0, 0, 0, //
    0, 0, 0, 0, //
    0, 0, 0, 0, //
    0, 0, 0, 0, //
    0xE8, 0x03, 0, 0,
];

/// [`USER_SID`] as text, the name of the user's key under `HKEY_USERS`.
pub(crate) const USER_SID_TEXT: &str = "S-1-5-21-0-0-0-1000";

/// A `SID` string taken apart: the 6-byte authority and the sub-authorities.
struct ParsedSid {
    authority: [u8; 6],
    sub_authorities: Vec<u32>,
}

/// Read a whole `SID` (`8 + 4 * SubAuthorityCount` bytes).
///
/// `None` when the pointer is not a SID this emulator can read; every caller
/// turns that into the FALSE/no-answer the real API gives for a bad pointer.
pub(super) fn read_sid(engine: &mut dyn wie_cpu::CpuEngine, sid: u64) -> Option<Vec<u8>> {
    let count = sid_sub_authority_count(engine, sid)?;
    if count > SID_MAX_SUB_AUTHORITIES {
        return None;
    }
    let length = SID_HEADER_BYTES.checked_add(4 * u64::from(count))?;
    let mut bytes = vec![0_u8; usize::try_from(length).ok()?];
    read_bytes(engine, sid, &mut bytes).ok()?;
    Some(bytes)
}

/// Lay out a `SID`: revision, count, the 6-byte authority, then the
/// sub-authorities little-endian.
fn build_sid(authority: &[u8; 6], sub_authorities: &[u32]) -> Vec<u8> {
    let mut sid = Vec::with_capacity(8 + 4 * sub_authorities.len());
    sid.push(SID_REVISION);
    sid.push(u8::try_from(sub_authorities.len()).unwrap_or(0));
    sid.extend_from_slice(authority);
    for sub_authority in sub_authorities {
        sid.extend_from_slice(&sub_authority.to_le_bytes());
    }
    sid
}

/// Copy `bytes` into a fresh guest-heap block; 0 on allocation failure.
pub(super) fn store_block(
    engine: &mut dyn wie_cpu::CpuEngine,
    heap: &std::sync::Arc<std::sync::Mutex<crate::GuestHeap>>,
    bytes: &[u8],
) -> u64 {
    let block = allocate_fake_heap_block(engine, heap, u64::try_from(bytes.len()).unwrap_or(0));
    if block == 0 || engine.mem_write(block, bytes).is_err() {
        return 0;
    }
    block
}

/// Parse `S-1-5-32-545` (or one of the well-known aliases) into a [`ParsedSid`].
///
/// `None` for anything the grammar does not accept, which the caller reports as
/// `ERROR_INVALID_SID`. The aliases are the ones `sddl.h` documents and a
/// desktop application actually reaches for.
fn parse_sid_text(text: &str) -> Option<ParsedSid> {
    const ALIASES: [(&str, &str); 6] = [
        ("WD", "S-1-1-0"),
        ("BU", "S-1-5-32-545"),
        ("BA", "S-1-5-32-544"),
        ("SY", "S-1-5-18"),
        ("AU", "S-1-5-11"),
        ("AC", "S-1-15-2-1"),
    ];

    let text = text.trim();
    let upper = text.to_ascii_uppercase();
    let text = ALIASES
        .iter()
        .find(|(alias, _)| *alias == upper)
        .map_or(text, |(_, sid)| *sid);

    let mut fields = text.split('-');
    if !fields
        .next()
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("S"))
    {
        return None;
    }
    // The revision is part of the grammar but not of the layout: every SID
    // Windows writes is revision 1, which is what `build_sid` emits.
    let _revision = fields.next()?.parse::<u8>().ok()?;
    let authority_text = fields.next()?;
    let authority = match authority_text
        .strip_prefix("0x")
        .or_else(|| authority_text.strip_prefix("0X"))
    {
        Some(hex) => u64::from_str_radix(hex, 16).ok()?,
        None => authority_text.parse::<u64>().ok()?,
    };
    if authority > 0xffff_ffff_ffff {
        return None;
    }
    let authority_bytes = authority.to_be_bytes();
    let mut identifier_authority = [0_u8; 6];
    for (slot, byte) in identifier_authority
        .iter_mut()
        .zip(authority_bytes.get(2..8).unwrap_or_default())
    {
        *slot = *byte;
    }

    let mut sub_authorities = Vec::new();
    for field in fields {
        sub_authorities.push(field.parse::<u32>().ok()?);
    }
    if sub_authorities.len() > usize::from(SID_MAX_SUB_AUTHORITIES) {
        return None;
    }
    Some(ParsedSid {
        authority: identifier_authority,
        sub_authorities,
    })
}

/// `BOOL AllocateAndInitializeSid(PSID_IDENTIFIER_AUTHORITY, BYTE, DWORD x8,
/// PSID *)`.
///
/// Eleven arguments: the authority pointer, the count, the eight sub-authority
/// slots (which spill to the stack from `sa2` on), and the out-pointer in the
/// last stack slot. Only the slots the caller's count names are read — the rest
/// hold whatever was left there.
pub(crate) fn handle_allocate_and_initialize_sid(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let authority_va = arg(engine, 0).context("AllocateAndInitializeSid authority")?;
    let count = u8::try_from(arg(engine, 1).context("AllocateAndInitializeSid count")? & 0xff)
        .unwrap_or(u8::MAX);
    let sid_out = arg(engine, 10).context("AllocateAndInitializeSid pSid")?;

    if authority_va == 0 || sid_out == 0 || count > SID_ARGUMENT_SLOTS {
        return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    }

    let mut sub_authorities: Vec<u32> = Vec::with_capacity(usize::from(count));
    for index in 0..usize::from(count) {
        let raw = arg(engine, 2 + index).context("AllocateAndInitializeSid sub-authority")?;
        sub_authorities.push(low_u32(raw, "AllocateAndInitializeSid sub-authority")?);
    }
    let mut authority = [0_u8; 6];
    read_bytes(engine, authority_va, &mut authority)
        .context("failed to read AllocateAndInitializeSid authority bytes")?;

    let sid = store_block(engine, &ctx.heap, &build_sid(&authority, &sub_authorities));
    if sid == 0 {
        return fail_bool(engine, &mut *ctx.state, ERROR_NOT_ENOUGH_MEMORY);
    }
    write_guest_u64(engine, sid_out, sid)?;
    return_bool(engine, true)
}

/// `PVOID FreeSid(PSID)` — the guest heap has no free, and Windows returns NULL
/// from this call on success, so the whole answer is a constant.
pub(crate) fn handle_free_sid(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _sid = engine
        .read_rcx()
        .context("failed to read RCX for FreeSid")?;
    return_value(engine, 0)
}

/// `BOOL EqualSid(PSID, PSID)` — the byte comparison of two whole SIDs.
pub(crate) fn handle_equal_sid(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let left = arg(engine, 0).context("failed to read EqualSid first SID")?;
    let right = arg(engine, 1).context("failed to read EqualSid second SID")?;
    let equal = match (read_sid(engine, left), read_sid(engine, right)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    };
    return_bool(engine, equal)
}

/// The text of a SID: `S-` revision `-` authority, then one `-` and one decimal
/// per sub-authority.
fn sid_text(sid: &[u8]) -> String {
    let revision = sid.first().copied().unwrap_or(SID_REVISION);
    let mut authority: u64 = 0;
    for byte in sid.get(2..8).unwrap_or_default() {
        authority = (authority << 8) | u64::from(*byte);
    }
    // Windows prints the 48-bit authority in decimal while it fits in 32 bits
    // and in hex past that, and callers do compare the resulting text.
    let authority_text = if authority > u64::from(u32::MAX) {
        format!("0x{authority:x}")
    } else {
        format!("{authority}")
    };
    let mut text = format!("S-{revision}-{authority_text}");
    for chunk in sid.get(8..).unwrap_or_default().as_chunks::<4>().0 {
        let mut word = [0_u8; 4];
        word.copy_from_slice(chunk);
        text.push_str(&format!("-{}", u32::from_le_bytes(word)));
    }
    text
}

/// `BOOL ConvertSidToStringSidW(PSID, LPWSTR *)`.
///
/// The text is `S-` revision `-` authority, then one `-` and one decimal per
/// sub-authority. Windows prints the 48-bit authority in decimal while it fits
/// in 32 bits and in hex otherwise, and callers do compare the string.
pub(crate) fn handle_convert_sid_to_string_sid<const WIDE: bool>(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let sid_va = arg(engine, 0).context("ConvertSidToStringSidW SID")?;
    let out_va = arg(engine, 1).context("ConvertSidToStringSidW out")?;
    if out_va == 0 {
        return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    }
    let Some(sid) = read_sid(engine, sid_va) else {
        return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    };

    let text = sid_text(&sid);
    let units = text.encode_utf16().chain([0]);
    let bytes: Vec<u8> = match WIDE {
        true => units.flat_map(u16::to_le_bytes).collect(),
        false => text.bytes().chain([0]).collect(),
    };
    let block = store_block(engine, &ctx.heap, &bytes);
    if block == 0 {
        return fail_bool(engine, &mut *ctx.state, ERROR_NOT_ENOUGH_MEMORY);
    }
    write_guest_u64(engine, out_va, block)?;
    return_bool(engine, true)
}

/// `BOOL ConvertStringSidToSidW(LPCWSTR, PSID *)`.
///
/// Accepts the `S-R-A-s...` grammar and the well-known aliases; anything else is
/// `ERROR_INVALID_SID`, which is what lets a caller tell "you gave me garbage"
/// from "the emulator missed a case".
pub(crate) fn handle_convert_string_sid_to_sid_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let text_va = arg(engine, 0).context("ConvertStringSidToSidW text")?;
    let out_va = arg(engine, 1).context("ConvertStringSidToSidW out")?;
    if text_va == 0 || out_va == 0 {
        return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    }
    let text = super::read_optional_utf16_string(engine, text_va)?;
    let Some(parsed) = parse_sid_text(&text) else {
        ctx.state.process.last_error = ERROR_INVALID_SID;
        return return_bool(engine, false);
    };
    let sid = store_block(
        engine,
        &ctx.heap,
        &build_sid(&parsed.authority, &parsed.sub_authorities),
    );
    if sid == 0 {
        return fail_bool(engine, &mut *ctx.state, ERROR_NOT_ENOUGH_MEMORY);
    }
    write_guest_u64(engine, out_va, sid)?;
    return_bool(engine, true)
}

/// The SID of a `WELL_KNOWN_SID_TYPE`, for those that name no domain.
fn well_known_sid(kind: u32) -> Option<Vec<u8>> {
    const NT: u8 = 5;
    const MANDATORY_LABEL: u8 = 16;
    const BUILTIN: u32 = 32;
    let (authority, sub_authorities): (u8, &[u32]) = match kind {
        // Null, World, Local, then the four "creator" ones.
        0 => (0, &[0]),
        1 => (1, &[0]),
        2 => (2, &[0]),
        3..=6 => (3, &[kind - 3]),
        7 => (NT, &[]),
        // Dialup, Network, Batch, Interactive; there is no S-1-5-5 among them.
        8..=11 => (NT, &[kind - 7]),
        // Service up to RemoteLogonId.
        12..=20 => (NT, &[kind - 6]),
        // LocalSystem, LocalService, NetworkService.
        22..=24 => (NT, &[kind - 4]),
        25 => (NT, &[BUILTIN]),
        // Administrators up to Replicator, then the three after a gap.
        26..=34 => (NT, &[BUILTIN, kind + 518]),
        35..=37 => (NT, &[BUILTIN, kind + 519]),
        // Untrusted, Low, Medium, High, System.
        65..=69 => (MANDATORY_LABEL, &[(kind - 65) * 0x1000]),
        _ => return None,
    };
    Some(build_sid(&[0, 0, 0, 0, 0, authority], sub_authorities))
}

/// `BOOL IsWellKnownSid(PSID sid, WELL_KNOWN_SID_TYPE type)`.
pub(crate) fn handle_is_well_known_sid(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let sid = arg(&mut *ctx.engine, 0)?;
    let kind = u32::try_from(arg(&mut *ctx.engine, 1)? & 0xffff_ffff)?;
    let sid = read_sid(&mut *ctx.engine, sid);
    ctx.finish(u64::from(sid.is_some() && sid == well_known_sid(kind)))
}

/// `BOOL CreateWellKnownSid(WELL_KNOWN_SID_TYPE type, PSID domain, PSID sid,
/// DWORD *size)`.
pub(crate) fn handle_create_well_known_sid(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let kind = low_u32(arg(ctx.engine, 0)?, "CreateWellKnownSid type")?;
    let sid_va = arg(ctx.engine, 2).context("CreateWellKnownSid SID")?;
    let size_va = arg(ctx.engine, 3).context("CreateWellKnownSid size")?;
    let Some(sid) = well_known_sid(kind).filter(|_sid| size_va != 0) else {
        return fail_bool(ctx.engine, ctx.state, ERROR_INVALID_PARAMETER);
    };
    let needed = u32::try_from(sid.len())?;
    let given = read_u32(ctx.engine, size_va)?;
    write_guest_u32(ctx.engine, size_va, needed)?;
    if sid_va == 0 || given < needed {
        return fail_bool(ctx.engine, ctx.state, ERROR_INSUFFICIENT_BUFFER);
    }
    ctx.engine
        .mem_write(sid_va, &sid)
        .context("failed to write the well-known SID")?;
    return_bool(ctx.engine, true)
}

/// A `SAFER_LEVEL_HANDLE`: any non-null value, only the two calls below take it
/// back.
const SAFER_FULLY_TRUSTED: u64 = 0x6A00_0002;

/// `BOOL SaferIdentifyLevel(DWORD count, PSAFER_CODE_PROPERTIES properties,
/// SAFER_LEVEL_HANDLE *level, LPVOID reserved)`: no software restriction policy
/// is set, so every file is fully trusted.
pub(crate) fn handle_safer_identify_level(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let level_va = arg(ctx.engine, 2).context("SaferIdentifyLevel level")?;
    if level_va == 0 {
        return fail_bool(ctx.engine, ctx.state, ERROR_INVALID_PARAMETER);
    }
    write_guest_u64(ctx.engine, level_va, SAFER_FULLY_TRUSTED)?;
    return_bool(ctx.engine, true)
}

/// `BOOL SaferComputeTokenFromLevel(SAFER_LEVEL_HANDLE level, HANDLE in_token,
/// PHANDLE out_token, DWORD flags, LPVOID reserved)`: full trust takes no right
/// away, so the token stays the one it was.
pub(crate) fn handle_safer_compute_token(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// The caller wants NULL when the new token would equal the old one.
    const SAFER_TOKEN_NULL_IF_EQUAL: u64 = 1;
    let in_token = arg(ctx.engine, 1).context("SaferComputeTokenFromLevel token")?;
    let out_va = arg(ctx.engine, 2).context("SaferComputeTokenFromLevel out")?;
    let flags = arg(ctx.engine, 3).context("SaferComputeTokenFromLevel flags")?;
    let token = match in_token {
        _ if flags & SAFER_TOKEN_NULL_IF_EQUAL != 0 => 0,
        0 => FAKE_PROCESS_TOKEN,
        token => token,
    };
    if out_va != 0 {
        write_guest_u64(ctx.engine, out_va, token)?;
    }
    return_bool(ctx.engine, true)
}

/// `BOOL CheckTokenMembership(HANDLE, PSID, PBOOL)`.
///
/// The answer is membership in the groups
/// [`handle_get_token_information`](super::handle_get_token_information) reports
/// for `TokenGroups`: Everyone, `BUILTIN\Users`, Authenticated Users and the
/// logon SID. A NULL token means the process token, as on Windows.
pub(crate) fn handle_check_token_membership(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _token = arg(engine, 0).context("CheckTokenMembership token")?;
    let sid_va = arg(engine, 1).context("CheckTokenMembership SID")?;
    let member_va = arg(engine, 2).context("CheckTokenMembership out")?;
    if member_va == 0 {
        return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    }
    let member = read_sid(engine, sid_va).is_some_and(|sid| {
        TOKEN_GROUP_SIDS
            .iter()
            .any(|(group, _attributes)| *group == sid.as_slice())
    });
    write_guest_u32(engine, member_va, u32::from(member))?;
    return_bool(engine, true)
}

/// The fields of an ACL header this module walks, plus where the ACEs end.
struct AclLayout {
    revision: u8,
    size: u64,
    count: u16,
    /// Offset of the first free byte after the last ACE.
    ace_end: u64,
}

/// Read an ACL header and walk every ACE it claims, so a truncated or lying ACL
/// yields `None` rather than a walk off the end of the caller's buffer.
fn read_acl_layout(engine: &mut dyn wie_cpu::CpuEngine, acl: u64) -> Option<AclLayout> {
    if acl == 0 {
        return None;
    }
    let mut header = [0_u8; ACL_HEADER_BYTES as usize];
    read_bytes(engine, acl, &mut header).ok()?;
    let size = u64::from(u16::from_le_bytes([header[2], header[3]]));
    let count = u16::from_le_bytes([header[4], header[5]]);
    if size < ACL_HEADER_BYTES {
        return None;
    }
    let mut caret = ACL_HEADER_BYTES;
    for _ in 0..count {
        if caret.checked_add(4)? > size {
            return None;
        }
        let mut ace = [0_u8; 4];
        read_bytes(engine, acl.checked_add(caret)?, &mut ace).ok()?;
        let ace_size = u64::from(u16::from_le_bytes([ace[ACE_SIZE_OFFSET], ace[3]]));
        // An ACE shorter than its own header is a corrupt list.
        if ace_size < ACE_HEADER_BYTES || caret.checked_add(ace_size)? > size {
            return None;
        }
        caret = caret.checked_add(ace_size)?;
    }
    Some(AclLayout {
        revision: header[0],
        size,
        count,
        ace_end: caret,
    })
}

/// `BOOL InitializeAcl(PACL, DWORD, DWORD)` — the header, with no ACEs.
pub(crate) fn handle_initialize_acl(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let acl_va = arg(engine, 0).context("InitializeAcl ACL")?;
    let length = low_u32(
        arg(engine, 1).context("InitializeAcl length")?,
        "InitializeAcl length",
    )?;
    let revision = low_u32(
        arg(engine, 2).context("InitializeAcl revision")?,
        "InitializeAcl revision",
    )?;
    if acl_va == 0 {
        return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    }
    if u64::from(length) < ACL_HEADER_BYTES {
        return fail_bool(engine, &mut *ctx.state, ERROR_INSUFFICIENT_BUFFER);
    }

    let mut header = [0_u8; ACL_HEADER_BYTES as usize];
    header[0] = u8::try_from(revision).unwrap_or(0);
    header[2..4].copy_from_slice(&u16::try_from(length).unwrap_or(u16::MAX).to_le_bytes());
    engine
        .mem_write(acl_va, &header)
        .context("failed to write InitializeAcl header")?;
    return_bool(engine, true)
}

/// `BOOL IsValidAcl(PACL)` — revision 2..=4 and an ACE list that fits.
pub(crate) fn handle_is_valid_acl(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let acl_va = arg(engine, 0).context("IsValidAcl ACL")?;
    let valid = read_acl_layout(engine, acl_va).is_some_and(|layout| {
        (2..=4).contains(&layout.revision) && layout.size >= ACL_HEADER_BYTES
    });
    return_bool(engine, valid)
}

/// `BOOL GetAce(PACL, DWORD, LPVOID *)` — the address of the `index`-th ACE.
pub(crate) fn handle_get_ace(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let acl_va = arg(engine, 0).context("GetAce ACL")?;
    let index = arg(engine, 1).context("GetAce index")?;
    let out_va = arg(engine, 2).context("GetAce out")?;
    if acl_va == 0 || out_va == 0 {
        return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    }
    let Some(layout) = read_acl_layout(engine, acl_va) else {
        return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    };
    if index >= u64::from(layout.count) {
        return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    }

    let mut caret = ACL_HEADER_BYTES;
    for current in 0..layout.count {
        let mut header = [0_u8; 4];
        read_bytes(engine, acl_va.saturating_add(caret), &mut header)
            .context("failed to read GetAce ACE header")?;
        if u64::from(current) == index {
            let ace_va = acl_va
                .checked_add(caret)
                .context("GetAce address overflow")?;
            write_guest_u64(engine, out_va, ace_va)?;
            return return_bool(engine, true);
        }
        caret = caret.saturating_add(u64::from(u16::from_le_bytes([
            header[ACE_SIZE_OFFSET],
            header[3],
        ])));
    }
    fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER)
}

/// What appending one ACE to an ACL did.
enum AppendOutcome {
    /// The ACE landed; the carried value is the offset just past it.
    Written(u64),
    /// The ACL header or the ACE list it claims is unreadable.
    InvalidAcl,
    /// The ACE list does not fit in `AclSize`.
    NotEnoughRoom,
}

/// Append one ACE of `ace_type`/`mask`/`sid` to the ACL's ACE list.
///
/// The single append path `AddMandatoryAce` and `AddConditionalAce` share; the
/// only difference between them is which type byte and mask the caller supplies.
fn append_ace(
    engine: &mut dyn wie_cpu::CpuEngine,
    acl_va: u64,
    ace_type: u8,
    ace_flags: u32,
    mask: u32,
    sid: &[u8],
) -> Result<AppendOutcome> {
    let Some(layout) = read_acl_layout(engine, acl_va) else {
        return Ok(AppendOutcome::InvalidAcl);
    };
    let ace_size = ACE_HEADER_BYTES
        .checked_add(u64::try_from(sid.len()).unwrap_or(0))
        .context("ACE size overflow")?;
    let end = layout
        .ace_end
        .checked_add(ace_size)
        .context("ACE end offset overflow")?;
    if end > layout.size {
        return Ok(AppendOutcome::NotEnoughRoom);
    }

    let mut bytes = vec![0_u8; usize::try_from(ace_size).unwrap_or(0)];
    bytes[0] = ace_type;
    bytes[1] = u8::try_from(ace_flags).unwrap_or(0);
    bytes[2..4].copy_from_slice(&u16::try_from(ace_size).unwrap_or(u16::MAX).to_le_bytes());
    bytes[4..8].copy_from_slice(&mask.to_le_bytes());
    bytes[ACE_HEADER_BYTES as usize..].copy_from_slice(sid);
    engine
        .mem_write(
            acl_va
                .checked_add(layout.ace_end)
                .context("ACE address overflow")?,
            &bytes,
        )
        .context("failed to write ACE")?;

    write_guest_u32(
        engine,
        acl_va
            .checked_add(ACL_COUNT_OFFSET)
            .context("ACL count address overflow")?,
        u32::from(layout.count.saturating_add(1)),
    )?;
    Ok(AppendOutcome::Written(end))
}

/// `BOOL AddMandatoryAce(PACL, DWORD, DWORD, DWORD, PSID)` — a
/// `SYSTEM_MANDATORY_LABEL_ACE` holding the caller's label SID.
pub(crate) fn handle_add_mandatory_ace(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    add_ace(ctx, SYSTEM_MANDATORY_LABEL_ACE_TYPE, "AddMandatoryAce")
}

/// `BOOL AddAccessAllowedAceEx(PACL, DWORD, DWORD, DWORD, PSID)`.
pub(crate) fn handle_add_access_allowed_ace_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    add_ace(ctx, ACCESS_ALLOWED_ACE_TYPE, "AddAccessAllowedAceEx")
}

/// `BOOL AddAccessDeniedAceEx(PACL, DWORD, DWORD, DWORD, PSID)`.
pub(crate) fn handle_add_access_denied_ace_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    add_ace(ctx, ACCESS_DENIED_ACE_TYPE, "AddAccessDeniedAceEx")
}

/// `BOOL AddAccessAllowedAce(PACL, DWORD, DWORD mask, PSID)` — no flags.
pub(crate) fn handle_add_access_allowed_ace(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let mask = low_u32(arg(ctx.engine, 2)?, "AddAccessAllowedAce mask")?;
    let sid_va = arg(ctx.engine, 3)?;
    add_ace_with(ctx, ACCESS_ALLOWED_ACE_TYPE, 0, mask, sid_va)
}

/// Shared body of the calls that take `(acl, revision, flags, mask, sid)`.
fn add_ace(
    ctx: &mut HandlerContext<'_>,
    ace_type: u8,
    api: &'static str,
) -> Result<WinApiHandlerResult> {
    let ace_flags = low_u32(arg(ctx.engine, 2).context(api)?, api)?;
    let mask = low_u32(arg(ctx.engine, 3).context(api)?, api)?;
    let sid_va = arg(ctx.engine, 4).context(api)?;
    add_ace_with(ctx, ace_type, ace_flags, mask, sid_va)
}

/// Append one ACE to the ACL in the first argument.
fn add_ace_with(
    ctx: &mut HandlerContext<'_>,
    ace_type: u8,
    ace_flags: u32,
    mask: u32,
    sid_va: u64,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let acl_va = arg(engine, 0).context("ACL")?;
    if acl_va == 0 || sid_va == 0 {
        return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    }
    let Some(sid) = read_sid(engine, sid_va) else {
        return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    };
    match append_ace(engine, acl_va, ace_type, ace_flags, mask, &sid)? {
        AppendOutcome::Written(_) => return_bool(engine, true),
        AppendOutcome::InvalidAcl => fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER),
        AppendOutcome::NotEnoughRoom => {
            fail_bool(engine, &mut *ctx.state, ERROR_ALLOTTED_SPACE_EXCEEDED)
        }
    }
}

/// `BOOL AddConditionalAce(PACL, DWORD, DWORD, UCHAR, DWORD, PSID, PWCHAR,
/// PDWORD)` — an ACE of the caller's type carrying the mask and SID.
///
/// The condition string is accepted and dropped: an emulator that enforces no
/// ACLs has nothing to evaluate it against, and the ACE it guards has the
/// ordinary `ACCESS_*_ACE` shape, which is what a caller walks.
pub(crate) fn handle_add_conditional_ace(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let acl_va = arg(engine, 0).context("AddConditionalAce ACL")?;
    let _revision = arg(engine, 1).context("AddConditionalAce revision")?;
    let ace_flags = low_u32(
        arg(engine, 2).context("AddConditionalAce flags")?,
        "AddConditionalAce flags",
    )?;
    let ace_type =
        u8::try_from(arg(engine, 3).context("AddConditionalAce type")? & 0xff).unwrap_or(u8::MAX);
    let mask = low_u32(
        arg(engine, 4).context("AddConditionalAce mask")?,
        "AddConditionalAce mask",
    )?;
    let sid_va = arg(engine, 5).context("AddConditionalAce SID")?;
    let _condition = arg(engine, 6).context("AddConditionalAce condition")?;
    let return_length_va = arg(engine, 7).context("AddConditionalAce return length")?;
    if acl_va == 0 || sid_va == 0 {
        return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    }
    let Some(sid) = read_sid(engine, sid_va) else {
        return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    };
    let outcome = append_ace(engine, acl_va, ace_type, ace_flags, mask, &sid)?;
    match outcome {
        AppendOutcome::Written(end) => {
            if return_length_va != 0 {
                write_guest_u32(
                    engine,
                    return_length_va,
                    u32::try_from(end).unwrap_or(u32::MAX),
                )?;
            }
            return_bool(engine, true)
        }
        AppendOutcome::InvalidAcl => fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER),
        AppendOutcome::NotEnoughRoom => {
            fail_bool(engine, &mut *ctx.state, ERROR_ALLOTTED_SPACE_EXCEEDED)
        }
    }
}

/// Translate a mask through the four values of a `GENERIC_MAPPING`, clearing the
/// generic bits.
///
/// A NULL mapping leaves the mask with those bits cleared and nothing mapped:
/// the caller asked for object rights it never described.
fn map_generic_mask(
    engine: &mut dyn wie_cpu::CpuEngine,
    mask: u32,
    mapping_va: u64,
) -> Result<u32> {
    let mut mapped = mask & !GENERIC_BITS;
    if mapping_va == 0 {
        return Ok(mapped);
    }
    // `GENERIC_MAPPING` is four DWORDs: GenericRead, GenericWrite,
    // GenericExecute, GenericAll.
    let mut mapping = [0_u8; 16];
    read_bytes(engine, mapping_va, &mut mapping).context("failed to read GENERIC_MAPPING")?;
    let specific = |offset: usize| -> u32 {
        let mut word = [0_u8; 4];
        for (slot, byte) in word.iter_mut().zip(
            mapping
                .get(offset..offset.saturating_add(4))
                .unwrap_or_default(),
        ) {
            *slot = *byte;
        }
        u32::from_le_bytes(word)
    };
    if mask & GENERIC_ALL != 0 {
        mapped |= specific(12);
    }
    if mask & GENERIC_READ != 0 {
        mapped |= specific(0);
    }
    if mask & GENERIC_WRITE != 0 {
        mapped |= specific(4);
    }
    if mask & GENERIC_EXECUTE != 0 {
        mapped |= specific(8);
    }
    Ok(mapped)
}

/// `void MapGenericMask(PDWORD, PGENERIC_MAPPING)` — in place, and it returns
/// nothing, so the answer is always 0.
pub(crate) fn handle_map_generic_mask(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let mask_va = arg(engine, 0).context("MapGenericMask mask")?;
    let mapping_va = arg(engine, 1).context("MapGenericMask mapping")?;
    if mask_va == 0 {
        return return_value(engine, 0);
    }
    let mask = read_u32(engine, mask_va).context("failed to read MapGenericMask mask")?;
    let mapped = map_generic_mask(engine, mask, mapping_va)?;
    write_guest_u32(engine, mask_va, mapped)?;
    return_value(engine, 0)
}

/// `void BuildExplicitAccessWithNameW(PEXPLICIT_ACCESS_W, LPWSTR, DWORD,
/// ACCESS_MODE, DWORD)`.
///
/// The x64 layout is three DWORDs, four bytes of padding, then a `TRUSTEE_W`
/// whose `ptstrName` sits at 0x28 — the offsets from `accctrl.h`, and the same
/// 48 bytes `windows-sys`'s `EXPLICIT_ACCESS_W` occupies.
pub(crate) fn handle_build_explicit_access_with_name_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let entry_va = arg(engine, 0).context("BuildExplicitAccessWithNameW entry")?;
    let name_va = arg(engine, 1).context("BuildExplicitAccessWithNameW name")?;
    let permissions = low_u32(
        arg(engine, 2).context("BuildExplicitAccessWithNameW permissions")?,
        "BuildExplicitAccessWithNameW permissions",
    )?;
    let mode = low_u32(
        arg(engine, 3).context("BuildExplicitAccessWithNameW mode")?,
        "BuildExplicitAccessWithNameW mode",
    )?;
    let inheritance = low_u32(
        arg(engine, 4).context("BuildExplicitAccessWithNameW inheritance")?,
        "BuildExplicitAccessWithNameW inheritance",
    )?;
    if entry_va == 0 {
        return return_value(engine, 0);
    }

    // TrusteeForm @0x1C = TRUSTEE_IS_NAME, TrusteeType @0x20 =
    // TRUSTEE_IS_UNKNOWN, ptstrName @0x28. pMultipleTrustee (0x10) and
    // MultipleTrusteeOperation (0x18) stay zero: NO_MULTIPLE_TRUSTEE.
    let mut bytes = [0_u8; EXPLICIT_ACCESS_W_BYTES as usize];
    bytes[0..4].copy_from_slice(&permissions.to_le_bytes());
    bytes[4..8].copy_from_slice(&mode.to_le_bytes());
    bytes[8..12].copy_from_slice(&inheritance.to_le_bytes());
    bytes[28..32].copy_from_slice(&TRUSTEE_IS_NAME.to_le_bytes());
    bytes[32..36].copy_from_slice(&TRUSTEE_IS_UNKNOWN.to_le_bytes());
    bytes[40..48].copy_from_slice(&name_va.to_le_bytes());
    engine
        .mem_write(entry_va, &bytes)
        .context("failed to write EXPLICIT_ACCESS_W")?;
    return_value(engine, 0)
}

/// A self-relative descriptor whose DACL is present and NULL: allow everyone.
fn null_dacl_descriptor(
    engine: &mut dyn wie_cpu::CpuEngine,
    heap: &std::sync::Arc<std::sync::Mutex<crate::GuestHeap>>,
) -> u64 {
    let mut descriptor = [0_u8; EMPTY_SD_BYTES as usize];
    descriptor[0] = 1; // SECURITY_DESCRIPTOR_REVISION
    descriptor[2..4].copy_from_slice(&(SE_SELF_RELATIVE | SE_DACL_PRESENT).to_le_bytes());
    store_block(engine, heap, &descriptor)
}

/// `DWORD BuildSecurityDescriptorW(...)` — `ERROR_SUCCESS` and a descriptor that
/// grants everything.
///
/// WIE stores no ACLs, so the entries the caller asked for are not encoded; a
/// NULL DACL is the answer that keeps every later `AccessCheck` permissive,
/// which is the observable behaviour a single non-elevated user gets.
pub(crate) fn handle_build_security_descriptor_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    for index in 0..7 {
        let _ = arg(engine, index).context("failed to read BuildSecurityDescriptorW argument")?;
    }
    let size_va = arg(engine, 7).context("BuildSecurityDescriptorW size out")?;
    let sd_va = arg(engine, 8).context("BuildSecurityDescriptorW descriptor out")?;
    // Windows fails this call without an out-descriptor: a caller that passed
    // NULL has nowhere to receive the answer.
    if sd_va == 0 {
        return fail_status(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    }

    let sd = null_dacl_descriptor(engine, &ctx.heap);
    if sd == 0 {
        return fail_status(engine, &mut *ctx.state, ERROR_NOT_ENOUGH_MEMORY);
    }
    if size_va != 0 {
        write_guest_u32(engine, size_va, EMPTY_SD_BYTES)?;
    }
    write_guest_u64(engine, sd_va, sd)?;
    return_status(engine, ERROR_SUCCESS)
}

/// `BOOL ConvertStringSecurityDescriptorToSecurityDescriptorW(LPCWSTR, DWORD,
/// PSECURITY_DESCRIPTOR *, PULONG)`.
///
/// The SDDL text is logged and not parsed: the descriptor WIE answers with (a
/// NULL DACL) is the permissive one, and a caller that round-trips it back
/// through the string form sees the allow-all state rather than a parse failure.
pub(crate) fn handle_convert_string_sd_to_sd_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let sddl_va =
        arg(engine, 0).context("ConvertStringSecurityDescriptorToSecurityDescriptorW text")?;
    let _revision =
        arg(engine, 1).context("ConvertStringSecurityDescriptorToSecurityDescriptorW revision")?;
    let sd_va =
        arg(engine, 2).context("ConvertStringSecurityDescriptorToSecurityDescriptorW out")?;
    let size_va = arg(engine, 3)
        .context("ConvertStringSecurityDescriptorToSecurityDescriptorW length out")?;
    let sddl = super::read_optional_utf16_string(engine, sddl_va)
        .context("failed to read the SDDL string")?;
    tracing::debug!(sddl = %sddl, "ConvertStringSecurityDescriptorToSecurityDescriptorW");
    if sd_va == 0 {
        return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    }

    let sd = null_dacl_descriptor(engine, &ctx.heap);
    if sd == 0 {
        return fail_bool(engine, &mut *ctx.state, ERROR_NOT_ENOUGH_MEMORY);
    }
    if size_va != 0 {
        write_guest_u32(engine, size_va, EMPTY_SD_BYTES)?;
    }
    write_guest_u64(engine, sd_va, sd)?;
    return_bool(engine, true)
}

/// `DWORD GetSecurityDescriptorLength(PSECURITY_DESCRIPTOR)`: the header and
/// each part it names, all of which a descriptor lays out in 4-byte steps.
pub(crate) fn handle_get_security_descriptor_length(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let sd = arg(engine, 0).context("GetSecurityDescriptorLength descriptor")?;
    let mut length = u64::from(EMPTY_SD_BYTES);
    for offset in [SD_OWNER, SD_GROUP] {
        let sid = sd_section(engine, sd, offset)?;
        let bytes = read_sid(engine, sid).map_or(0, |sid| sid.len());
        length = length.saturating_add(u64::try_from(bytes)?);
    }
    for offset in [SD_SACL, SD_DACL] {
        let acl = sd_section(engine, sd, offset)?;
        let bytes = read_acl_layout(engine, acl).map_or(0, |acl| acl.size);
        length = length.saturating_add(bytes.next_multiple_of(4));
    }
    return_value(engine, length)
}

/// The access entries of an ACL as SDDL, or `None` for an entry of a kind that
/// is not a plain allow, deny, audit or integrity label.
fn acl_text(engine: &mut dyn wie_cpu::CpuEngine, acl: u64) -> Option<String> {
    const FLAGS: [(u8, &str); 7] = [
        (0x01, "OI"),
        (0x02, "CI"),
        (0x04, "NP"),
        (0x08, "IO"),
        (0x10, "ID"),
        (0x40, "SA"),
        (0x80, "FA"),
    ];
    let layout = read_acl_layout(engine, acl)?;
    let mut text = String::new();
    let mut at = acl.checked_add(ACL_HEADER_BYTES)?;
    for _ in 0..layout.count {
        // Type, flags, size, mask; the SID follows.
        let mut ace = [0_u8; 8];
        read_bytes(engine, at, &mut ace).ok()?;
        let [kind, flags, size_low, size_high, mask @ ..] = ace;
        let kind = match kind {
            0x00 => "A",
            0x01 => "D",
            0x02 => "AU",
            0x11 => "ML",
            _ => return None,
        };
        let sid = read_sid(engine, at.checked_add(8)?)?;
        let flags: String = FLAGS
            .iter()
            .filter(|(bit, _)| flags & bit != 0)
            .map(|(_, name)| *name)
            .collect();
        let mask = u32::from_le_bytes(mask);
        text.push_str(&format!("({kind};{flags};{mask:#x};;;{})", sid_text(&sid)));
        at = at.checked_add(u64::from(u16::from_le_bytes([size_low, size_high])))?;
    }
    Some(text)
}

/// `BOOL ConvertSecurityDescriptorToStringSecurityDescriptorW(
/// PSECURITY_DESCRIPTOR, DWORD, SECURITY_INFORMATION, LPWSTR *, PULONG)`.
pub(crate) fn handle_convert_sd_to_string_sd_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let sd = arg(engine, 0).context("descriptor to text: descriptor")?;
    let parts = arg(engine, 2).context("descriptor to text: parts")?;
    let text_out = arg(engine, 3).context("descriptor to text: text out")?;
    let length_out = arg(engine, 4).context("descriptor to text: length out")?;
    if sd == 0 || text_out == 0 {
        return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    }
    let mut control = [0_u8; 2];
    read_bytes(engine, sd.saturating_add(SD_CONTROL), &mut control)?;
    let control = u16::from_le_bytes(control);

    let mut text = String::new();
    // OWNER_ and GROUP_SECURITY_INFORMATION, then DACL_ and SACL_ with their
    // "present", "protected" and "auto-inherited" control bits.
    for (part, name, offset) in [(1, "O:", SD_OWNER), (2, "G:", SD_GROUP)] {
        let sid = sd_section(engine, sd, offset)?;
        if let Some(sid) = read_sid(engine, sid).filter(|_| parts & part != 0) {
            text.push_str(name);
            text.push_str(&sid_text(&sid));
        }
    }
    for (part, name, offset, present, protected, inherited) in [
        (4, "D:", SD_DACL, SE_DACL_PRESENT, 0x1000, 0x0400),
        (8, "S:", SD_SACL, 0x0010, 0x2000, 0x0800),
    ] {
        if parts & part == 0 || control & present == 0 {
            continue;
        }
        text.push_str(name);
        let acl = sd_section(engine, sd, offset)?;
        if acl == 0 {
            text.push_str("NO_ACCESS_CONTROL");
            continue;
        }
        text.push_str(if control & protected != 0 { "P" } else { "" });
        text.push_str(if control & inherited != 0 { "AI" } else { "" });
        let Some(entries) = acl_text(engine, acl) else {
            return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
        };
        text.push_str(&entries);
    }

    let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let bytes = crate::guest_string::utf16_units_to_le(&units);
    let block = store_block(engine, &ctx.heap, &bytes);
    if block == 0 {
        return fail_bool(engine, &mut *ctx.state, ERROR_NOT_ENOUGH_MEMORY);
    }
    write_guest_u64(engine, text_out, block)?;
    if length_out != 0 {
        write_guest_u32(engine, length_out, u32::try_from(units.len())?)?;
    }
    return_bool(engine, true)
}

/// `DWORD GetNamedSecurityInfoW(LPWSTR, SE_OBJECT_TYPE, SECURITY_INFORMATION,
/// PSID *, PSID *, PACL *, PACL *, PSECURITY_DESCRIPTOR *)`.
///
/// The descriptor carries [`USER_SID`] as owner and group with a NULL DACL. The
/// out-parameters point *into* that block, exactly as Windows does, so a caller
/// frees the descriptor rather than the SIDs it was handed.
pub(crate) fn handle_get_named_security_info_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    for index in 0..3 {
        let _ = arg(engine, index).context("failed to read GetNamedSecurityInfoW argument")?;
    }
    let owner_out = arg(engine, 3).context("GetNamedSecurityInfoW owner out")?;
    let group_out = arg(engine, 4).context("GetNamedSecurityInfoW group out")?;
    let dacl_out = arg(engine, 5).context("GetNamedSecurityInfoW DACL out")?;
    let sacl_out = arg(engine, 6).context("GetNamedSecurityInfoW SACL out")?;
    let sd_out = arg(engine, 7).context("GetNamedSecurityInfoW descriptor out")?;
    // Without somewhere to put the descriptor the call has no answer to give,
    // and allocating one anyway would leak a block nothing can free.
    if sd_out == 0 {
        return fail_status(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    }

    let sid_len = u32::try_from(USER_SID.len()).unwrap_or(0);
    let group_rva = EMPTY_SD_BYTES.saturating_add(sid_len);
    let size = group_rva.saturating_add(sid_len);
    let sd = allocate_fake_heap_block(engine, &ctx.heap, u64::from(size));
    if sd == 0 {
        return fail_status(engine, &mut *ctx.state, ERROR_NOT_ENOUGH_MEMORY);
    }

    let mut bytes = vec![0_u8; usize::try_from(size).unwrap_or(0)];
    bytes[0] = 1; // SECURITY_DESCRIPTOR_REVISION
    bytes[2..4].copy_from_slice(&(SE_SELF_RELATIVE | SE_DACL_PRESENT).to_le_bytes());
    bytes[4..8].copy_from_slice(&EMPTY_SD_BYTES.to_le_bytes());
    bytes[8..12].copy_from_slice(&group_rva.to_le_bytes());
    // The SACL (12) and DACL (16) offsets stay 0: a NULL ACL is an absent one.
    let owner_at = usize::try_from(EMPTY_SD_BYTES).unwrap_or(0);
    let group_at = usize::try_from(group_rva).unwrap_or(0);
    let sid_bytes = usize::try_from(sid_len).unwrap_or(0);
    if let Some(slot) = bytes.get_mut(owner_at..owner_at.saturating_add(sid_bytes)) {
        slot.copy_from_slice(&USER_SID);
    }
    if let Some(slot) = bytes.get_mut(group_at..group_at.saturating_add(sid_bytes)) {
        slot.copy_from_slice(&USER_SID);
    }
    engine
        .mem_write(sd, &bytes)
        .context("failed to write GetNamedSecurityInfoW descriptor")?;

    if owner_out != 0 {
        write_guest_u64(
            engine,
            owner_out,
            sd.saturating_add(u64::from(EMPTY_SD_BYTES)),
        )?;
    }
    if group_out != 0 {
        write_guest_u64(engine, group_out, sd.saturating_add(u64::from(group_rva)))?;
    }
    for out in [dacl_out, sacl_out] {
        if out != 0 {
            write_guest_u64(engine, out, 0)?;
        }
    }
    if sd_out != 0 {
        write_guest_u64(engine, sd_out, sd)?;
    }
    return_status(engine, ERROR_SUCCESS)
}

/// `DWORD SetNamedSecurityInfoW(...)` — accepted.
///
/// Nothing in WIE enforces a security descriptor, so there is no state to
/// record; success is the answer that keeps the caller's own bookkeeping going.
pub(crate) fn handle_set_named_security_info_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    for index in 0..7 {
        let _ = arg(engine, index).context("failed to read SetNamedSecurityInfoW argument")?;
    }
    return_status(engine, ERROR_SUCCESS)
}

/// `DWORD SetSecurityInfo(...)` — accepted, like `SetNamedSecurityInfoW`.
pub(crate) fn handle_set_security_info(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    for index in 0..7 {
        let _ = arg(engine, index).context("failed to read SetSecurityInfo argument")?;
    }
    return_status(engine, ERROR_SUCCESS)
}

/// `BOOL AccessCheck(PSECURITY_DESCRIPTOR, HANDLE, DWORD, PGENERIC_MAPPING,
/// PPRIVILEGE_SET, LPDWORD, LPDWORD, LPBOOL)`.
///
/// Everything is granted: the descriptor has a NULL DACL, so the mapped access
/// mask is exactly what `MapGenericMask` produces from the request.
pub(crate) fn handle_access_check(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let sd = arg(engine, 0).context("AccessCheck descriptor")?;
    let _token = arg(engine, 1).context("AccessCheck token")?;
    let desired = low_u32(
        arg(engine, 2).context("AccessCheck access")?,
        "AccessCheck access",
    )?;
    let mapping_va = arg(engine, 3).context("AccessCheck mapping")?;
    let _privilege_set = arg(engine, 4).context("AccessCheck privilege set")?;
    let privilege_len_va = arg(engine, 5).context("AccessCheck privilege length")?;
    let granted_va = arg(engine, 6).context("AccessCheck granted out")?;
    let status_va = arg(engine, 7).context("AccessCheck status out")?;
    if sd == 0 {
        return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    }

    let granted = map_generic_mask(engine, desired, mapping_va)?;
    if granted_va != 0 {
        write_guest_u32(engine, granted_va, granted)?;
    }
    if status_va != 0 {
        write_guest_u32(engine, status_va, 1)?;
    }
    if privilege_len_va != 0 {
        write_guest_u32(engine, privilege_len_va, 0)?;
    }
    return_bool(engine, true)
}

/// The guest TID a thread handle names.
///
/// `NULL` and `GetCurrentThread()`'s pseudo-handle (`-2`) both mean the calling
/// thread — `SetThreadToken(NULL, …)` is the documented way to impersonate on
/// the current thread. Anything else has to be a live `KernelObject::Thread` in
/// this session's handle table.
fn thread_handle_tid(state: &WinApiState, handle: u64) -> Option<u32> {
    if handle == 0 || handle == u64::MAX - 1 {
        return Some(state.kernel.threads.current_tid());
    }
    state
        .kernel
        .sync
        .thread_by_handle(handle)
        .map(|thread| thread.tid)
}

/// The guest TID `SetThreadToken`'s thread argument names.
///
/// That argument is a `PHANDLE` — a *pointer* to the thread handle, which is
/// what Chromium's broker hands over when it passes a `base::win::ScopedHandle`
/// by address — so the handle is the value read at that guest address. A caller
/// that passes the handle itself (or the pseudo-handle, which no pointer can
/// hold) is answered the same way: the value is resolved directly when the
/// dereference names no thread.
fn set_thread_token_tid(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &WinApiState,
    thread: u64,
) -> Option<u32> {
    if thread == 0 {
        return Some(state.kernel.threads.current_tid());
    }
    if let Ok(handle) = read_u64(engine, thread) {
        if let Some(tid) = thread_handle_tid(state, handle) {
            return Some(tid);
        }
    }
    thread_handle_tid(state, thread)
}

/// Whether the calling thread is impersonating through `token`.
///
/// A handle that is *currently* applied to the thread answers as an
/// impersonation token even when it is the process token: `AccessToken::FromToken`
/// classifies a token by `TokenType` / `ImpersonationLevel`, and a sandbox that
/// applied a token and then asked about that same handle has to see the
/// impersonation it set up.
pub(crate) fn current_thread_impersonates(state: &WinApiState, token: u64) -> bool {
    let tid = state.kernel.threads.current_tid();
    state.kernel.threads.impersonation_token(tid) == Some(token)
}

/// Record `token` (`None` clears) as the calling thread's impersonation token.
fn set_current_thread_impersonation(state: &mut WinApiState, token: Option<u64>) {
    let tid = state.kernel.threads.current_tid();
    state.kernel.threads.set_impersonation_token(tid, token);
}

/// `BOOL OpenThreadToken(HANDLE ThreadHandle, DWORD DesiredAccess,
/// BOOL OpenAsSelf, PHANDLE TokenHandle)`.
///
/// Answers the thread's impersonation token as [`FAKE_THREAD_TOKEN`] — the
/// handle every token API classifies as an impersonation token — and
/// `ERROR_NO_TOKEN` for a thread that runs as itself, which is the documented
/// answer and not a stub failure.
///
/// `DesiredAccess` and `OpenAsSelf` narrow nothing: WIE enforces no access mask,
/// and its one token is readable from any thread.
pub(crate) fn handle_open_thread_token(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (thread, out_va) = {
        let engine = &mut *ctx.engine;
        let thread = arg(engine, 0).context("OpenThreadToken thread")?;
        let _access = arg(engine, 1).context("OpenThreadToken access")?;
        let _open_as_self = arg(engine, 2).context("OpenThreadToken OpenAsSelf")?;
        let out_va = arg(engine, 3).context("OpenThreadToken token out")?;
        (thread, out_va)
    };
    let Some(tid) = thread_handle_tid(ctx.state, thread) else {
        return fail_bool(&mut *ctx.engine, &mut *ctx.state, ERROR_INVALID_HANDLE);
    };
    if ctx.state.kernel.threads.impersonation_token(tid).is_none() {
        ctx.state.process.last_error = ERROR_NO_TOKEN;
        return return_bool(&mut *ctx.engine, false);
    }
    if out_va != 0 {
        write_guest_u64(&mut *ctx.engine, out_va, FAKE_THREAD_TOKEN)?;
    }
    ctx.state.process.last_error = 0;
    return_bool(&mut *ctx.engine, true)
}

/// `BOOL DuplicateTokenEx(...)` — hands out one of the two fake token handles.
///
/// The requested `TokenType` decides which: a caller that duplicates
/// `TokenImpersonation` (what the sandbox broker does before it applies the
/// token to a thread) gets [`FAKE_THREAD_TOKEN`], so the token it queries
/// afterwards reports the impersonation type it asked for. Everything else is
/// the process token, so every token-taking call agrees on one identity.
pub(crate) fn handle_duplicate_token_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// `TokenImpersonation` (winnt.h `TOKEN_TYPE`).
    const TOKEN_IMPERSONATION: u64 = 2;

    let engine = &mut *ctx.engine;
    for index in 0..4 {
        let _ = arg(engine, index).context("failed to read DuplicateTokenEx argument")?;
    }
    let token_type = arg(engine, 4).context("DuplicateTokenEx token type")?;
    let out_va = arg(engine, 5).context("DuplicateTokenEx new token")?;
    if out_va == 0 {
        return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    }
    let handle = if token_type == TOKEN_IMPERSONATION {
        FAKE_THREAD_TOKEN
    } else {
        FAKE_PROCESS_TOKEN
    };
    write_guest_u64(engine, out_va, handle)?;
    return_bool(engine, true)
}

/// `BOOL DuplicateToken(existing, level, PHANDLE new)` — always yields an
/// impersonation token, so it hands back the fake thread token.
pub(crate) fn handle_duplicate_token(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let out_va = arg(engine, 2).context("DuplicateToken new token")?;
    if out_va == 0 {
        return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    }
    write_guest_u64(engine, out_va, FAKE_THREAD_TOKEN)?;
    return_bool(engine, true)
}

/// `BOOL CreateRestrictedToken(...)` — same handle, no restrictions applied.
pub(crate) fn handle_create_restricted_token(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    for index in 0..8 {
        let _ = arg(engine, index).context("failed to read CreateRestrictedToken argument")?;
    }
    let out_va = arg(engine, 8).context("CreateRestrictedToken new token")?;
    if out_va == 0 {
        return fail_bool(engine, &mut *ctx.state, ERROR_INVALID_PARAMETER);
    }
    write_guest_u64(engine, out_va, FAKE_PROCESS_TOKEN)?;
    return_bool(engine, true)
}

/// `BOOL SetTokenInformation(...)` — the fake token has nothing to configure.
pub(crate) fn handle_set_token_information(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    for index in 0..5 {
        let _ = arg(engine, index).context("failed to read SetTokenInformation argument")?;
    }
    return_bool(engine, true)
}

/// `BOOL SetThreadToken(PHANDLE Thread, HANDLE Token)`.
///
/// Records the token on that thread (Windows keeps it in the TEB) or clears it
/// for `Token == NULL`; `OpenThreadToken` reads the slot back. A thread handle
/// this session does not hold is `ERROR_INVALID_HANDLE`, the documented answer
/// for a bogus handle.
pub(crate) fn handle_set_thread_token(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (thread, token) = {
        let engine = &mut *ctx.engine;
        let thread = arg(engine, 0).context("SetThreadToken thread")?;
        let token = arg(engine, 1).context("SetThreadToken token")?;
        (thread, token)
    };
    let resolved = set_thread_token_tid(&mut *ctx.engine, ctx.state, thread);
    let Some(tid) = resolved else {
        return fail_bool(&mut *ctx.engine, &mut *ctx.state, ERROR_INVALID_HANDLE);
    };
    // The recorded value is only ever consulted as "impersonating through this
    // handle", never dereferenced, so whatever token handle the caller holds is
    // the right thing to remember.
    ctx.state
        .kernel
        .threads
        .set_impersonation_token(tid, (token != 0).then_some(token));
    ctx.state.process.last_error = 0;
    return_bool(&mut *ctx.engine, true)
}

/// `BOOL RevertToSelf()` — the calling thread stops impersonating.
pub(crate) fn handle_revert_to_self(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    set_current_thread_impersonation(&mut *ctx.state, None);
    ctx.state.process.last_error = 0;
    return_bool(&mut *ctx.engine, true)
}

/// `BOOL ImpersonateLoggedOnUser(HANDLE Token)` — the calling thread starts
/// impersonating `Token`, exactly as `SetThreadToken(NULL, Token)` would.
pub(crate) fn handle_impersonate_logged_on_user(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let token = arg(&mut *ctx.engine, 0).context("ImpersonateLoggedOnUser token")?;
    if token == 0 {
        return fail_bool(&mut *ctx.engine, &mut *ctx.state, ERROR_INVALID_HANDLE);
    }
    set_current_thread_impersonation(&mut *ctx.state, Some(token));
    ctx.state.process.last_error = 0;
    return_bool(&mut *ctx.engine, true)
}

/// `BOOL ImpersonateSelf(SECURITY_IMPERSONATION_LEVEL)` — the calling thread
/// impersonates its own process, at [`FAKE_THREAD_TOKEN`] because the token it
/// gets back has to classify as an impersonation token.
///
/// The level argument narrows nothing: WIE's token is the same whatever level is
/// asked for.
pub(crate) fn handle_impersonate_self(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _level = arg(&mut *ctx.engine, 0).context("ImpersonateSelf level")?;
    set_current_thread_impersonation(&mut *ctx.state, Some(FAKE_THREAD_TOKEN));
    ctx.state.process.last_error = 0;
    return_bool(&mut *ctx.engine, true)
}

/// `BOOL ImpersonateAnonymousToken(HANDLE Thread)` — that thread starts
/// impersonating an anonymous token, i.e. the same slot `SetThreadToken` writes.
pub(crate) fn handle_impersonate_anonymous_token(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let thread = arg(&mut *ctx.engine, 0).context("ImpersonateAnonymousToken thread")?;
    let Some(tid) = thread_handle_tid(ctx.state, thread) else {
        return fail_bool(&mut *ctx.engine, &mut *ctx.state, ERROR_INVALID_HANDLE);
    };
    ctx.state
        .kernel
        .threads
        .set_impersonation_token(tid, Some(FAKE_THREAD_TOKEN));
    ctx.state.process.last_error = 0;
    return_bool(&mut *ctx.engine, true)
}

/// `BOOL ImpersonateNamedPipeClient(HANDLE)` — accepted.
pub(crate) fn handle_impersonate_named_pipe_client(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _pipe = arg(engine, 0).context("ImpersonateNamedPipeClient pipe")?;
    return_bool(engine, true)
}

/// `BOOL CreateProcessAsUserW(HANDLE hToken, ... CreateProcessW's ten)`.
///
/// Forwarded to the `CreateProcessW` body with the token dropped. One argument
/// sits in front of `CreateProcessW`'s registers, so every later argument is
/// read one slot up from where that handler reads it.
pub(crate) fn handle_create_process_as_user_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (
        app_name_va,
        command_line_va,
        inherit_handles,
        creation_flags,
        environment_va,
        current_directory_va,
        startup_info_va,
        process_information_va,
    ) = {
        let engine = &mut *ctx.engine;
        let _token = arg(engine, 0).context("CreateProcessAsUserW token")?;
        let app_name_va = arg(engine, 1).context("CreateProcessAsUserW application name")?;
        let command_line_va = arg(engine, 2).context("CreateProcessAsUserW command line")?;
        let _process_attributes =
            arg(engine, 3).context("CreateProcessAsUserW process attributes")?;
        let _thread_attributes =
            arg(engine, 4).context("CreateProcessAsUserW thread attributes")?;
        let inherit_handles = arg(engine, 5).context("CreateProcessAsUserW inherit handles")? != 0;
        let creation_flags = arg(engine, 6).context("CreateProcessAsUserW creation flags")?;
        let environment_va = arg(engine, 7).context("CreateProcessAsUserW environment")?;
        let current_directory_va = arg(engine, 8).context("CreateProcessAsUserW directory")?;
        let startup_info_va = arg(engine, 9).unwrap_or(0);
        let process_information_va = arg(engine, 10).context("CreateProcessAsUserW information")?;
        (
            app_name_va,
            command_line_va,
            inherit_handles,
            creation_flags,
            environment_va,
            current_directory_va,
            startup_info_va,
            process_information_va,
        )
    };

    // The extended `STARTUPINFOEXW` handle list is a `CreateProcessW` feature of
    // this surface, not of `CreateProcessAsUserW`'s token switch: the sandbox's
    // lowbox launches go through the plain entry point.
    crate::kernel32::process_thread::create_process(
        ctx,
        true,
        app_name_va,
        command_line_va,
        environment_va,
        current_directory_va,
        process_information_va,
        "CreateProcessAsUserW",
        inherit_handles,
        // `CREATE_SUSPENDED` included: the sandbox's lowbox launch path creates
        // the child suspended and resumes it after the token and job are in
        // place.
        creation_flags,
        startup_info_va,
        None,
    )
}

/// FALSE with `status` in the process last-error slot.
///
/// The last error is written through the state field rather than
/// `ctx.last_error()` because the caller already holds the engine borrow that
/// capability would need.
fn fail_bool(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    status: u64,
) -> Result<WinApiHandlerResult> {
    state.process.last_error = u32::try_from(status).unwrap_or(u32::MAX);
    return_bool(engine, false)
}

/// `ERROR_*` status with `status` in the process last-error slot.
fn fail_status(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    status: u64,
) -> Result<WinApiHandlerResult> {
    state.process.last_error = u32::try_from(status).unwrap_or(u32::MAX);
    return_status(engine, status)
}

/// Return `value` from a handler whose API returns nothing — the value is the
/// ABI's undefined `RAX`, and 0 is what a caller that ignores it expects.
fn return_value(engine: &mut dyn wie_cpu::CpuEngine, value: u64) -> Result<WinApiHandlerResult> {
    let return_address = engine
        .return_from_win64_api(value)
        .context("failed to return from an ADVAPI32 void call")?;
    Ok(WinApiHandlerResult {
        return_address,
        return_value: value,
    })
}
