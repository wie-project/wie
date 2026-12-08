//! `WINSCARD.dll` — one reader, one virtual card.
//!
//! The card itself lives in [`crate::ctapi32::icc`], shared with `CT_data`: an
//! APDU sent through `SCardTransmit` and one sent through CT-API reach the same
//! two-file ISO 7816 card. Everything here is the PC/SC bookkeeping around it —
//! contexts, card handles, reader state and the multi-string helpers.

use anyhow::Result;

use crate::ctapi32::icc;
use crate::guest_memory::{read_bytes, read_u32, read_u64, write_bytes, write_u32, write_u64};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

use super::{READER_STATE_SIZE, alloc_zeroed, ansi_multistring, free_block, wide_multistring};

pub(crate) const SCARD_S_SUCCESS: u64 = 0;
pub(crate) const SCARD_E_INVALID_HANDLE: u64 = 0x8010_0003;
pub(crate) const SCARD_E_INVALID_PARAMETER: u64 = 0x8010_0004;
pub(crate) const SCARD_E_INSUFFICIENT_BUFFER: u64 = 0x8010_0008;
pub(crate) const SCARD_E_UNKNOWN_READER: u64 = 0x8010_0009;
pub(crate) const SCARD_E_INVALID_VALUE: u64 = 0x8010_0011;
pub(crate) const SCARD_E_NO_READERS_AVAILABLE: u64 = 0x8010_002E;
const SCARD_AUTOALLOCATE: u32 = 0xFFFF_FFFF;

/// `SCARD_PROTOCOL_T1` — the protocol the virtual card negotiates.
pub(crate) const SCARD_PROTOCOL_T1: u32 = 0x0000_0002;
/// `SCARD_SPECIFIC` — powered, negotiated, ready for APDUs.
const SCARD_SPECIFIC: u32 = 6;
/// `SCARD_RESET_CARD` — a reset disposition.
const SCARD_RESET_CARD: u32 = 1;
/// `SCARD_STATE_PRESENT` — the reader has a card.
const SCARD_STATE_PRESENT: u32 = 0x20;
/// `SCARD_STATE_EMPTY` — the reader has no card.
const SCARD_STATE_EMPTY: u32 = 0x10;
/// `SCARD_STATE_CHANGED` — the caller's `dwCurrentState` was stale.
const SCARD_STATE_CHANGED: u32 = 0x01;
/// `SCARD_STATE_UNAWARE` — the caller asked for the current state.
const SCARD_STATE_UNAWARE: u32 = 0x00;

/// The one reader the PC/SC model publishes.
pub(crate) const READER_NAME: &str = "WIE Virtual Smart Card Reader 0";
/// The reader group it belongs to.
pub(crate) const READER_GROUP: &str = "SCard$DefaultReaders";
/// `SCARD_ATTR_ATR_STRING`.
const SCARD_ATTR_ATR_STRING: u32 = 0x0009_0203;
/// `SCARD_ATTR_VENDOR_NAME`.
const SCARD_ATTR_VENDOR_NAME: u32 = 0x0001_0100;
/// `offsetof(SCARD_READERSTATE, rgbAtr)`.
const READER_STATE_ATR: u64 = 28;
/// `offsetof(SCARD_READERSTATE, dwCurrentState)`.
const READER_STATE_CURRENT: u64 = 16;
/// `offsetof(SCARD_READERSTATE, dwEventState)`.
const READER_STATE_EVENT: u64 = 20;
/// `offsetof(SCARD_READERSTATE, cbAtr)`.
const READER_STATE_CB_ATR: u64 = 24;

/// `LONG SCardEstablishContext(DWORD dwScope, LPCVOID pvReserved1,
/// LPCVOID pvReserved2, LPSCARDCONTEXT phContext)`
pub(super) fn handle_establish_context(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let scope = crate::kernel32::low_u32(ctx.engine.read_rcx()?, "SCardEstablishContext")?;
    let ph_ctx = ctx.engine.read_r9()?;
    if ph_ctx == 0 {
        return ctx.finish(SCARD_E_INVALID_PARAMETER);
    }
    let h = ctx.state.devices().alloc_handle();
    ctx.state.devices().scard_contexts.insert(h, scope);
    write_u64(&mut *ctx.engine, ph_ctx, h)?;
    ctx.finish(SCARD_S_SUCCESS)
}

/// `LONG SCardReleaseContext(SCARDCONTEXT hContext)`
pub(super) fn handle_release_context(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let removed = ctx.state.devices().scard_contexts.remove(&h).is_some();
    if removed {
        ctx.state
            .devices()
            .scard_cards
            .retain(|_, context| *context != h);
    }
    ctx.finish(if removed {
        SCARD_S_SUCCESS
    } else {
        SCARD_E_INVALID_HANDLE
    })
}

/// `LONG SCardIsValidContext(SCARDCONTEXT hContext)`
pub(super) fn handle_is_valid_context(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let valid = ctx.state.devices().scard_contexts.contains_key(&h);
    ctx.finish(if valid {
        SCARD_S_SUCCESS
    } else {
        SCARD_E_INVALID_HANDLE
    })
}

/// `LONG SCardCancel(SCARDCONTEXT hContext)` — there is no blocking call to
/// cancel, so this only validates the context.
pub(super) fn handle_cancel(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_is_valid_context(ctx)
}

/// `LONG SCardFreeMemory(SCARDCONTEXT hContext, LPCVOID pvMem)`
pub(super) fn handle_free_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ptr = ctx.engine.read_rdx()?;
    free_block(ctx, ptr);
    ctx.finish(SCARD_S_SUCCESS)
}

/// `LONG SCardBeginTransaction(SCARDHANDLE hCard)` /
/// `LONG SCardEndTransaction(SCARDHANDLE hCard, DWORD dwDisposition)`
///
/// Access is serialized by the emulator's big lock, so a transaction is accepted
/// for a live card handle and changes nothing else.
pub(super) fn handle_success(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    if !ctx.state.devices().scard_cards.contains_key(&h) {
        return ctx.finish(SCARD_E_INVALID_HANDLE);
    }
    ctx.finish(SCARD_S_SUCCESS)
}

/// Write a `SCARD_AUTOALLOCATE`-aware ANSI multi-string and its length.
fn write_multistring_a(
    ctx: &mut HandlerContext<'_>,
    buf_ptr: u64,
    pcch: u64,
    items: &[&str],
) -> Result<WinApiHandlerResult> {
    if pcch == 0 {
        return ctx.finish(SCARD_E_INVALID_PARAMETER);
    }
    let bytes = ansi_multistring(items);
    let needed = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    let cap = read_u32(&mut *ctx.engine, pcch)?;
    if cap == SCARD_AUTOALLOCATE {
        if buf_ptr == 0 {
            return ctx.finish(SCARD_E_INVALID_PARAMETER);
        }
        let alloc = alloc_zeroed(ctx, u64::from(needed));
        if alloc == 0 {
            return ctx.finish(SCARD_E_INSUFFICIENT_BUFFER);
        }
        write_bytes(&mut *ctx.engine, alloc, &bytes)?;
        write_u64(&mut *ctx.engine, buf_ptr, alloc)?;
        write_u32(&mut *ctx.engine, pcch, needed)?;
        return ctx.finish(SCARD_S_SUCCESS);
    }
    write_u32(&mut *ctx.engine, pcch, needed)?;
    if buf_ptr == 0 {
        return ctx.finish(SCARD_S_SUCCESS);
    }
    if cap < needed {
        return ctx.finish(SCARD_E_INSUFFICIENT_BUFFER);
    }
    write_bytes(&mut *ctx.engine, buf_ptr, &bytes)?;
    ctx.finish(SCARD_S_SUCCESS)
}

/// The UTF-16 twin of [`write_multistring_a`].
fn write_multistring_w(
    ctx: &mut HandlerContext<'_>,
    buf_ptr: u64,
    pcch: u64,
    items: &[&str],
) -> Result<WinApiHandlerResult> {
    if pcch == 0 {
        return ctx.finish(SCARD_E_INVALID_PARAMETER);
    }
    let raw = wide_multistring(items);
    let needed = u32::try_from(raw.len() / 2).unwrap_or(u32::MAX);
    let cap = read_u32(&mut *ctx.engine, pcch)?;
    if cap == SCARD_AUTOALLOCATE {
        if buf_ptr == 0 {
            return ctx.finish(SCARD_E_INVALID_PARAMETER);
        }
        let alloc = alloc_zeroed(ctx, u64::try_from(raw.len()).unwrap_or(0));
        if alloc == 0 {
            return ctx.finish(SCARD_E_INSUFFICIENT_BUFFER);
        }
        write_bytes(&mut *ctx.engine, alloc, &raw)?;
        write_u64(&mut *ctx.engine, buf_ptr, alloc)?;
        write_u32(&mut *ctx.engine, pcch, needed)?;
        return ctx.finish(SCARD_S_SUCCESS);
    }
    write_u32(&mut *ctx.engine, pcch, needed)?;
    if buf_ptr == 0 {
        return ctx.finish(SCARD_S_SUCCESS);
    }
    if cap < needed {
        return ctx.finish(SCARD_E_INSUFFICIENT_BUFFER);
    }
    write_bytes(&mut *ctx.engine, buf_ptr, &raw)?;
    ctx.finish(SCARD_S_SUCCESS)
}

/// `LONG SCardListReadersA(SCARDCONTEXT hContext, LPCSTR mszGroups,
/// LPSTR mszReaders, LPDWORD pcchReaders)`
pub(super) fn handle_list_readers_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    if h != 0 && !ctx.state.devices().scard_contexts.contains_key(&h) {
        return ctx.finish(SCARD_E_INVALID_HANDLE);
    }
    let buf_ptr = ctx.engine.read_r8()?;
    let pcch = ctx.engine.read_r9()?;
    if pcch == 0 {
        return ctx.finish(SCARD_E_NO_READERS_AVAILABLE);
    }
    write_multistring_a(ctx, buf_ptr, pcch, &[READER_NAME])
}

/// `LONG SCardListReadersW(SCARDCONTEXT hContext, LPCWSTR mszGroups,
/// LPWSTR mszReaders, LPDWORD pcchReaders)`
pub(super) fn handle_list_readers_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    if h != 0 && !ctx.state.devices().scard_contexts.contains_key(&h) {
        return ctx.finish(SCARD_E_INVALID_HANDLE);
    }
    let buf_ptr = ctx.engine.read_r8()?;
    let pcch = ctx.engine.read_r9()?;
    if pcch == 0 {
        return ctx.finish(SCARD_E_NO_READERS_AVAILABLE);
    }
    write_multistring_w(ctx, buf_ptr, pcch, &[READER_NAME])
}

/// `LONG SCardListReaderGroupsA(SCARDCONTEXT hContext, LPSTR mszGroups,
/// LPDWORD pcchGroups)`
pub(super) fn handle_list_groups_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let buf_ptr = ctx.engine.read_rdx()?;
    let pcch = ctx.engine.read_r8()?;
    write_multistring_a(ctx, buf_ptr, pcch, &[READER_GROUP])
}

/// `LONG SCardListReaderGroupsW(SCARDCONTEXT hContext, LPWSTR mszGroups,
/// LPDWORD pcchGroups)`
pub(super) fn handle_list_groups_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let buf_ptr = ctx.engine.read_rdx()?;
    let pcch = ctx.engine.read_r8()?;
    write_multistring_w(ctx, buf_ptr, pcch, &[READER_GROUP])
}

/// `LONG SCardListCards(SCARDCONTEXT hContext, LPCBYTE pbAtr, LPCGUID
/// rgquidInterfaces, DWORD cguidInterfaceCount, LPTSTR mszCards,
/// LPDWORD pcchCards)`
///
/// One card in the reader, named after the virtual card it is.
pub(super) fn handle_list_cards(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    if h != 0 && !ctx.state.devices().scard_contexts.contains_key(&h) {
        return ctx.finish(SCARD_E_INVALID_HANDLE);
    }
    let buf_ptr = arg(&mut *ctx.engine, 4)?;
    let pcch = arg(&mut *ctx.engine, 5)?;
    if pcch == 0 {
        return ctx.finish(SCARD_E_INVALID_PARAMETER);
    }
    write_multistring_w(ctx, buf_ptr, pcch, &["WIE Virtual Smart Card"])
}

/// `LONG SCardConnect(SCARDCONTEXT hContext, LPCTSTR szReader, DWORD dwShareMode,
/// DWORD dwPreferredProtocols, LPSCARDHANDLE phCard, LPDWORD pdwActiveProtocol)`
///
/// The reader must be the one this model publishes: a mismatched name is
/// `SCARD_E_UNKNOWN_READER`, which is the answer a caller's recovery path branches
/// on. A successful connect starts the card at its master file.
pub(super) fn handle_connect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let reader_ptr = ctx.engine.read_rdx()?;
    let card_out = arg(&mut *ctx.engine, 4)?;
    let protocol_out = arg(&mut *ctx.engine, 5)?;
    if !ctx.state.devices().scard_contexts.contains_key(&h) {
        return ctx.finish(SCARD_E_INVALID_HANDLE);
    }
    if card_out == 0 || protocol_out == 0 {
        return ctx.finish(SCARD_E_INVALID_PARAMETER);
    }
    let reader = crate::guest_string::read_arg_string(&mut *ctx.engine, reader_ptr, true)?;
    if !reader
        .trim_end_matches('\0')
        .eq_ignore_ascii_case(READER_NAME)
    {
        return ctx.finish(SCARD_E_UNKNOWN_READER);
    }
    ctx.state.ctapi().virtual_card().reset();
    let card_handle = ctx.state.devices().alloc_handle();
    ctx.state.devices().scard_cards.insert(card_handle, h);
    write_u64(&mut *ctx.engine, card_out, card_handle)?;
    write_u32(&mut *ctx.engine, protocol_out, SCARD_PROTOCOL_T1)?;
    ctx.finish(SCARD_S_SUCCESS)
}

/// `LONG SCardReconnect(SCARDHANDLE hCard, DWORD dwShareMode,
/// DWORD dwPreferredProtocols, DWORD dwInitialization, LPDWORD pdwActiveProtocol)`
pub(super) fn handle_reconnect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let initialization = crate::kernel32::low_u32(ctx.engine.read_r9()?, "SCardReconnect")?;
    let protocol_out = arg(&mut *ctx.engine, 4)?;
    if !ctx.state.devices().scard_cards.contains_key(&h) {
        return ctx.finish(SCARD_E_INVALID_HANDLE);
    }
    if initialization == SCARD_RESET_CARD {
        ctx.state.ctapi().virtual_card().reset();
    }
    if protocol_out != 0 {
        write_u32(&mut *ctx.engine, protocol_out, SCARD_PROTOCOL_T1)?;
    }
    ctx.finish(SCARD_S_SUCCESS)
}

/// `LONG SCardDisconnect(SCARDHANDLE hCard, DWORD dwDisposition)`
pub(super) fn handle_disconnect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let disposition = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SCardDisconnect")?;
    let removed = ctx.state.devices().scard_cards.remove(&h).is_some();
    if !removed {
        return ctx.finish(SCARD_E_INVALID_HANDLE);
    }
    if disposition == SCARD_RESET_CARD {
        ctx.state.ctapi().virtual_card().reset();
    }
    ctx.finish(SCARD_S_SUCCESS)
}

/// `LONG SCardStatus(SCARDHANDLE hCard, LPTSTR mszReaderNames,
/// LPDWORD pcchReaderLen, LPDWORD pdwState, LPDWORD pdwProtocol, LPBYTE pbAtr,
/// LPDWORD pcbAtrLen)`
///
/// Reports the reader name, the card state (`SCARD_SPECIFIC` — powered and
/// negotiated), the negotiated protocol and the card's ATR.
pub(super) fn handle_status(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let names_ptr = ctx.engine.read_rdx()?;
    let names_len_ptr = ctx.engine.read_r8()?;
    let state_ptr = ctx.engine.read_r9()?;
    let protocol_ptr = arg(&mut *ctx.engine, 4)?;
    let atr_ptr = arg(&mut *ctx.engine, 5)?;
    let atr_len_ptr = arg(&mut *ctx.engine, 6)?;
    if !ctx.state.devices().scard_cards.contains_key(&h) {
        return ctx.finish(SCARD_E_INVALID_HANDLE);
    }
    if names_len_ptr != 0 {
        let raw = wide_multistring(&[READER_NAME]);
        let needed = u32::try_from(raw.len() / 2).unwrap_or(u32::MAX);
        let cap = read_u32(&mut *ctx.engine, names_len_ptr)?;
        write_u32(&mut *ctx.engine, names_len_ptr, needed)?;
        if names_ptr != 0 {
            if cap < needed {
                return ctx.finish(SCARD_E_INSUFFICIENT_BUFFER);
            }
            write_bytes(&mut *ctx.engine, names_ptr, &raw)?;
        }
    }
    if state_ptr != 0 {
        write_u32(&mut *ctx.engine, state_ptr, SCARD_SPECIFIC)?;
    }
    if protocol_ptr != 0 {
        write_u32(&mut *ctx.engine, protocol_ptr, SCARD_PROTOCOL_T1)?;
    }
    if atr_len_ptr != 0 {
        let atr_len = u32::try_from(icc::ATR.len()).unwrap_or(0);
        let cap = read_u32(&mut *ctx.engine, atr_len_ptr)?;
        write_u32(&mut *ctx.engine, atr_len_ptr, atr_len)?;
        if atr_ptr != 0 {
            if cap < atr_len {
                return ctx.finish(SCARD_E_INSUFFICIENT_BUFFER);
            }
            write_bytes(&mut *ctx.engine, atr_ptr, &icc::ATR)?;
        }
    }
    ctx.finish(SCARD_S_SUCCESS)
}

/// `LONG SCardTransmit(SCARDHANDLE hCard, const SCARD_IO_REQUEST *pioSendPci,
/// LPCBYTE pbSendBuffer, DWORD cbSendLength, SCARD_IO_REQUEST *pioRecvPci,
/// LPBYTE pbRecvBuffer, LPDWORD pcbRecvLength)`
///
/// Runs the command APDU through the virtual card and writes the response plus
/// its two status bytes. `*pcbRecvLength` arrives as the buffer's capacity and
/// leaves as the response's true length.
pub(super) fn handle_transmit(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let send_ptr = ctx.engine.read_r8()?;
    let send_len = crate::kernel32::low_u32(ctx.engine.read_r9()?, "SCardTransmit")?;
    let recv_ptr = arg(&mut *ctx.engine, 5)?;
    let recv_len_ptr = arg(&mut *ctx.engine, 6)?;
    if !ctx.state.devices().scard_cards.contains_key(&h) {
        return ctx.finish(SCARD_E_INVALID_HANDLE);
    }
    if recv_ptr == 0 || recv_len_ptr == 0 {
        return ctx.finish(SCARD_E_INVALID_PARAMETER);
    }
    let mut command = vec![0u8; usize::try_from(send_len).unwrap_or(0)];
    if send_ptr != 0 && !command.is_empty() {
        read_bytes(&mut *ctx.engine, send_ptr, &mut command)?;
    }
    let response = icc::transmit(ctx.state.ctapi().virtual_card(), &command);
    let length = u32::try_from(response.len()).unwrap_or(u32::MAX);
    let cap = read_u32(&mut *ctx.engine, recv_len_ptr)?;
    write_u32(&mut *ctx.engine, recv_len_ptr, length)?;
    if cap < length {
        return ctx.finish(SCARD_E_INSUFFICIENT_BUFFER);
    }
    write_bytes(&mut *ctx.engine, recv_ptr, &response)?;
    ctx.finish(SCARD_S_SUCCESS)
}

/// `LONG SCardGetStatusChange(SCARDCONTEXT hContext, DWORD dwTimeout,
/// LPSCARD_READERSTATE rgReaderStates, DWORD cReaders)`
///
/// Each reader state is answered from the model: the published reader carries a
/// card, so `dwEventState` gets `SCARD_STATE_PRESENT` (plus `SCARD_STATE_CHANGED`
/// when the caller's `dwCurrentState` was `SCARD_STATE_UNAWARE`) and the ATR is
/// written; an unknown reader name gets `SCARD_STATE_EMPTY`.
pub(super) fn handle_get_status_change(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let states_ptr = ctx.engine.read_r8()?;
    let count = crate::kernel32::low_u32(ctx.engine.read_r9()?, "SCardGetStatusChange")?;
    if !ctx.state.devices().scard_contexts.contains_key(&h) {
        return ctx.finish(SCARD_E_INVALID_HANDLE);
    }
    if count != 0 && states_ptr == 0 {
        return ctx.finish(SCARD_E_INVALID_PARAMETER);
    }
    for index in 0..count {
        let base = states_ptr
            .checked_add(u64::from(index).saturating_mul(READER_STATE_SIZE))
            .unwrap_or(0);
        if base == 0 {
            return ctx.finish(SCARD_E_INVALID_PARAMETER);
        }
        let reader_ptr = read_u64(&mut *ctx.engine, base)?;
        let current = read_u32(&mut *ctx.engine, base.wrapping_add(READER_STATE_CURRENT))?;
        let reader = if reader_ptr == 0 {
            String::new()
        } else {
            crate::guest_string::read_arg_string(&mut *ctx.engine, reader_ptr, true)?
                .trim_end_matches('\0')
                .to_string()
        };
        let known = reader.is_empty() || reader.eq_ignore_ascii_case(READER_NAME);
        let mut event = if known {
            SCARD_STATE_PRESENT
        } else {
            SCARD_STATE_EMPTY
        };
        if current == SCARD_STATE_UNAWARE {
            event |= SCARD_STATE_CHANGED;
        }
        write_u32(
            &mut *ctx.engine,
            base.wrapping_add(READER_STATE_EVENT),
            event,
        )?;
        if known {
            write_u32(
                &mut *ctx.engine,
                base.wrapping_add(READER_STATE_CB_ATR),
                u32::try_from(icc::ATR.len()).unwrap_or(0),
            )?;
            write_bytes(
                &mut *ctx.engine,
                base.wrapping_add(READER_STATE_ATR),
                &icc::ATR,
            )?;
        }
    }
    ctx.finish(SCARD_S_SUCCESS)
}

/// `LONG SCardGetAttrib(SCARDHANDLE hCard, DWORD dwAttrId, LPBYTE pbAttr,
/// LPDWORD pcbAttrLen)`
pub(super) fn handle_get_attrib(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let attribute = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "SCardGetAttrib")?;
    let buffer_ptr = ctx.engine.read_r8()?;
    let len_ptr = ctx.engine.read_r9()?;
    if !ctx.state.devices().scard_cards.contains_key(&h) {
        return ctx.finish(SCARD_E_INVALID_HANDLE);
    }
    let value: Vec<u8> = match attribute {
        SCARD_ATTR_ATR_STRING => icc::ATR.to_vec(),
        SCARD_ATTR_VENDOR_NAME => b"WIE\0".to_vec(),
        _ => return ctx.finish(SCARD_E_INVALID_PARAMETER),
    };
    if len_ptr == 0 {
        return ctx.finish(SCARD_E_INVALID_PARAMETER);
    }
    let length = u32::try_from(value.len()).unwrap_or(u32::MAX);
    let cap = read_u32(&mut *ctx.engine, len_ptr)?;
    write_u32(&mut *ctx.engine, len_ptr, length)?;
    if buffer_ptr == 0 {
        return ctx.finish(SCARD_S_SUCCESS);
    }
    if cap < length {
        return ctx.finish(SCARD_E_INSUFFICIENT_BUFFER);
    }
    write_bytes(&mut *ctx.engine, buffer_ptr, &value)?;
    ctx.finish(SCARD_S_SUCCESS)
}

/// `LONG SCardSetAttrib(SCARDHANDLE hCard, DWORD dwAttrId, LPCBYTE pbAttr,
/// DWORD cbAttrLen)`
///
/// No attribute of this reader is writeable, so the call reports
/// `SCARD_E_INVALID_VALUE` rather than pretending the setting took.
pub(super) fn handle_set_attrib(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    if !ctx.state.devices().scard_cards.contains_key(&h) {
        return ctx.finish(SCARD_E_INVALID_HANDLE);
    }
    ctx.finish(SCARD_E_INVALID_VALUE)
}
