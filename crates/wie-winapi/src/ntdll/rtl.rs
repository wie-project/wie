//! `Rtl*` helpers the Wine PE DLLs in `guest-dlls/wine` import from ntdll: the
//! CRT support routines (bitsets, CRC, `setjmp`), the string/time conversions,
//! and the address-wait pair.
//!
//! Two families forward rather than being restated. `RtlUnwind` /
//! `RtlLookupFunctionEntry` / `RtlPcToFileHeader` already have real handlers
//! under `kernel32` (`dispatch_kernel32_extra`) that an ntdll import could not
//! reach, so ntdll routes to those. `RtlVirtualUnwind2` has no equivalent and
//! forwards to the existing `RtlVirtualUnwind` answer ("no handler"), which is
//! the same contract.

use anyhow::{Context, Result};

use super::{STATUS_BUFFER_TOO_SMALL, STATUS_INVALID_PARAMETER, STATUS_SUCCESS, STATUS_TIMEOUT};
use crate::guest_memory::{
    read_u16, read_u32, read_u64, write_u16 as write_guest_u16, write_u32 as write_guest_u32,
    write_u64 as write_guest_u64,
};
use crate::guest_string::{read_utf16_lossy, utf16_units_to_le};
use crate::kernel32::allocate_fake_heap_block;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// `RTL_BITMAP` (x64): `SizeOfBitMap` u32 @0, `Buffer` pointer @8.
const BITMAP_SIZE: u64 = 0;
const BITMAP_BUFFER: u64 = 8;

/// `RTL_CRITICAL_SECTION.OwningThread` (x64: `LockCount` @8,
/// `RecursionCount` @12, `OwningThread` @16).
const CS_OWNING_THREAD: u64 = 16;

/// 100 ns ticks per second, and the second offset between 1601-01-01 (the
/// `FILETIME` epoch) and 1970-01-01 (the `RtlTimeToSecondsSince1970` epoch).
const TICKS_PER_SECOND: i64 = 10_000_000;
const EPOCH_1601_TO_1970: i64 = 11_644_473_600;

/// CRC-32 (reflected) polynomial, and the chunk size the buffer is walked in
/// so a page-crossing guest range never needs one bulk read.
const CRC32_POLYNOMIAL: u32 = 0xEDB8_8320;
const CRC32_CHUNK: usize = 4096;

/// `ERROR_MR_MID_NOT_FOUND` — `RtlNtStatusToDosError`'s answer for a code with
/// no Win32 equivalent.
const ERROR_MR_MID_NOT_FOUND: u64 = 317;

/// The SID-independent prefix `RtlDosPathNameToNtPathName_U` puts in front of a
/// DOS path.
const NT_DEVICE_PREFIX: &str = r"\??\";

/// The largest DOS path `RtlDosPathNameToNtPathName_U` will widen.
const MAX_DOS_PATH_UNITS: usize = 32_768;

/// `_JUMP_BUFFER` (MSVC x64, 0x100 bytes): `Frame` @0 — left zero, WIE has no
/// SEH frame chain to record — then `Rbx`, `Rsp`, `Rbp`, `Rsi`, `Rdi`,
/// `R12`..`R15`, `Rip`, `MxCsr`, `FpCsr`, `Spare`, then `Xmm6`..`Xmm15`.
const JMP_RBX: u64 = 0x08;
const JMP_RSP: u64 = 0x10;
const JMP_RBP: u64 = 0x18;
const JMP_RSI: u64 = 0x20;
const JMP_RDI: u64 = 0x28;
const JMP_R12: u64 = 0x30;
const JMP_RIP: u64 = 0x50;
const JMP_MXCSR: u64 = 0x58;
const JMP_FPCSR: u64 = 0x5C;
const JMP_XMM6: u64 = 0x60;
/// `sizeof(_JUMP_BUFFER)`.
const JUMP_BUFFER_SIZE: usize = 0x100;

/// GPR indices in [`wie_cpu::ThreadContext::gpr`] (RAX..R15).
const GPR_RAX: usize = 0;
const GPR_RBX: usize = 3;
const GPR_RSP: usize = 4;
const GPR_RBP: usize = 5;
const GPR_RSI: usize = 6;
const GPR_RDI: usize = 7;
const GPR_R12: usize = 12;

/// Handles `RtlNtStatusToDosError` — NTSTATUS → Win32 error.
///
/// Windows deliberately does not touch the thread last-error here (the caller
/// gets the code as the return value), so neither does this.
pub(crate) fn handle_rtl_nt_status_to_dos_error(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let status = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for RtlNtStatusToDosError")?;
    ctx.finish(nt_status_to_dos_error(status))
}

/// The status → error table. Codes with no Win32 equivalent answer
/// `ERROR_MR_MID_NOT_FOUND` (317), which is what Windows does for a status the
/// message-table lookup cannot map.
pub(crate) fn nt_status_to_dos_error(status: u64) -> u64 {
    // NTSTATUS is 32 bits; the upper half of the register is undefined.
    match status & u64::from(u32::MAX) {
        0 => 0,
        // A wrapped Win32 error: the code is the low half. libuv stores every
        // error in an `OVERLAPPED` as 0x8007xxxx, end-of-pipe included.
        wrapped if matches!(wrapped >> 16, 0x8007 | 0xC001 | 0xC007) => wrapped & 0xFFFF,
        // STATUS_PENDING
        0x0000_0103 => 997,
        // STATUS_UNSUCCESSFUL
        0xC000_0001 => 31,
        // STATUS_PIPE_DISCONNECTED
        0xC000_00B0 => 233,
        // STATUS_PIPE_CLOSING
        0xC000_00B1 => 232,
        // STATUS_PIPE_LISTENING
        0xC000_00B3 => 536,
        // STATUS_CANCELLED
        0xC000_0120 => 995,
        // STATUS_PIPE_BROKEN
        0xC000_014B => 109,
        // STATUS_OBJECT_NAME_NOT_FOUND
        0xC000_0034 => 2,
        // STATUS_INVALID_HANDLE
        0xC000_0008 => 6,
        // STATUS_INVALID_PARAMETER
        0xC000_000D => 87,
        // STATUS_NO_MEMORY
        0xC000_0017 => 8,
        // STATUS_ACCESS_DENIED
        0xC000_0022 => 5,
        // STATUS_SHARING_VIOLATION
        0xC000_0043 => 32,
        // STATUS_DIRECTORY_NOT_EMPTY
        0xC000_0101 => 145,
        // STATUS_INVALID_INFO_CLASS
        0xC000_0003 => 87,
        // STATUS_OBJECT_PATH_NOT_FOUND
        0xC000_003A => 3,
        // STATUS_OBJECT_NAME_COLLISION
        0xC000_0035 => 183,
        // STATUS_BUFFER_OVERFLOW
        0x8000_0005 => 234,
        // STATUS_BUFFER_TOO_SMALL
        0xC000_0023 => 122,
        _ => ERROR_MR_MID_NOT_FOUND,
    }
}

/// Handles `RtlInitializeBitMap` — record the bit count and backing buffer.
///
/// Windows does not clear the buffer here (the caller owns its contents), so
/// neither does this.
pub(super) fn handle_rtl_initialize_bit_map(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let header = engine.read_rcx()?;
    let buffer = engine.read_rdx()?;
    let size_bits = engine.read_r8()?;
    if header == 0 {
        return ctx.finish(0);
    }
    write_guest_u32(
        engine,
        header.wrapping_add(BITMAP_SIZE),
        u32::try_from(size_bits & u64::from(u32::MAX)).unwrap_or(u32::MAX),
    )?;
    write_guest_u64(engine, header.wrapping_add(BITMAP_BUFFER), buffer)?;
    ctx.finish(0)
}

/// Handles `RtlSetBits(BitMapHeader, StartingIndex, NumberToSet)`.
pub(super) fn handle_rtl_set_bits(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let header = ctx.engine.read_rcx()?;
    let start = ctx.engine.read_rdx()?;
    let count = ctx.engine.read_r8()?;
    write_bits(&mut *ctx.engine, header, start, count, true)?;
    ctx.finish(0)
}

/// Handles `RtlClearBits(BitMapHeader, StartingIndex, NumberToClear)`.
pub(super) fn handle_rtl_clear_bits(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let header = ctx.engine.read_rcx()?;
    let start = ctx.engine.read_rdx()?;
    let count = ctx.engine.read_r8()?;
    write_bits(&mut *ctx.engine, header, start, count, false)?;
    ctx.finish(0)
}

/// Handles `RtlFindClearBitsAndSet(BitMapHeader, NumberToFind, HintIndex)`: the
/// first clear run from the hint on, else from the start, or `0xFFFF_FFFF`.
pub(super) fn handle_rtl_find_clear_bits_and_set(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let header = engine.read_rcx()?;
    let count = engine.read_rdx()? & u64::from(u32::MAX);
    let (_, size_bits) = read_bit_map(engine, header)?;
    let size = u64::from(size_bits);
    let hint = Some(engine.read_r8()? & u64::from(u32::MAX))
        .filter(|hint| *hint < size)
        .unwrap_or(0);
    for start in (hint..size).chain(0..hint) {
        if are_all_bits_set(engine, header, start, count, false)? {
            write_bits(engine, header, start, count, true)?;
            return ctx.finish(start);
        }
    }
    ctx.finish(u64::from(u32::MAX))
}

/// Set or clear a bit range. Bits run LSB-first inside each 32-bit word, as
/// `RTL_BITMAP` documents.
fn write_bits(
    engine: &mut dyn wie_cpu::CpuEngine,
    header: u64,
    start: u64,
    count: u64,
    set: bool,
) -> Result<()> {
    let (buffer, size_bits) = read_bit_map(engine, header)?;
    let end = start.saturating_add(count).min(u64::from(size_bits));
    let mut index = start;
    while index < end && buffer != 0 {
        let word_va = buffer.wrapping_add((index / 32).wrapping_mul(4));
        let bit_in_word = index % 32;
        let take = (32 - bit_in_word).min(end - index);
        let word = read_u32(engine, word_va)?;
        // `take` is 32 only when `bit_in_word` is 0, where the shift below
        // would overflow; `u32::MAX` covers exactly that case.
        let run_len = if take >= 32 {
            u32::MAX
        } else {
            ((1_u32 << take) - 1) << bit_in_word
        };
        let word = if set { word | run_len } else { word & !run_len };
        crate::guest_memory::write_u32(engine, word_va, word)?;
        index = index.saturating_add(take);
    }
    Ok(())
}

/// Handles `RtlAreBitsClear(BitMapHeader, StartingIndex, Length)`.
pub(super) fn handle_rtl_are_bits_clear(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let header = ctx.engine.read_rcx()?;
    let start = ctx.engine.read_rdx()?;
    let count = ctx.engine.read_r8()?;
    let clear = are_all_bits_set(&mut *ctx.engine, header, start, count, false)?;
    ctx.finish(u64::from(clear))
}

/// Handles `RtlAreBitsSet(BitMapHeader, StartingIndex, Length)`.
pub(super) fn handle_rtl_are_bits_set(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let header = ctx.engine.read_rcx()?;
    let start = ctx.engine.read_rdx()?;
    let count = ctx.engine.read_r8()?;
    let bits_set = are_all_bits_set(&mut *ctx.engine, header, start, count, true)?;
    ctx.finish(u64::from(bits_set))
}

/// Read an `RTL_BITMAP` header into `(buffer, size_bits)`.
fn read_bit_map(engine: &mut dyn wie_cpu::CpuEngine, header: u64) -> Result<(u64, u32)> {
    if header == 0 {
        return Ok((0, 0));
    }
    let size_bits = read_u32(engine, header.wrapping_add(BITMAP_SIZE))
        .context("failed to read RTL_BITMAP.SizeOfBitMap")?;
    let buffer = read_u64(engine, header.wrapping_add(BITMAP_BUFFER))
        .context("failed to read RTL_BITMAP.Buffer")?;
    Ok((buffer, size_bits))
}

/// True when every bit of `[start, start + count)` already equals `want_set`.
/// A range past the end of the bitmap is not "all set"/"all clear" — Windows
/// answers FALSE.
fn are_all_bits_set(
    engine: &mut dyn wie_cpu::CpuEngine,
    header: u64,
    start: u64,
    count: u64,
    want_set: bool,
) -> Result<bool> {
    let (buffer, size_bits) = read_bit_map(engine, header)?;
    if header == 0 || buffer == 0 {
        return Ok(false);
    }
    let end = start.saturating_add(count);
    if end > u64::from(size_bits) {
        return Ok(false);
    }
    let mut index = start;
    while index < end {
        let bit_in_word = index % 32;
        let word_va = buffer.wrapping_add((index / 32).wrapping_mul(4));
        let take = (32 - bit_in_word).min(end - index);
        let word = read_u32(engine, word_va)?;
        let run_len = if take >= 32 {
            u32::MAX
        } else {
            ((1_u32 << take) - 1) << bit_in_word
        };
        if word & run_len != if want_set { run_len } else { 0 } {
            return Ok(false);
        }
        index = index.saturating_add(take);
    }
    Ok(true)
}

/// Handles `RtlTimeToSecondsSince1970(PLARGE_INTEGER Time, PULONG
/// ElapsedSeconds)` — a BOOLEAN, FALSE for a time before 1970 or one past the
/// 32-bit second count.
pub(super) fn handle_rtl_time_to_seconds_since1970(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let time_va = engine.read_rcx()?;
    let out_va = engine.read_rdx()?;
    if time_va == 0 {
        return ctx.finish(0);
    }
    let time_value =
        read_u64(engine, time_va).context("failed to read RtlTimeToSecondsSince1970 Time")?;
    let ticks = i64::from_le_bytes(time_value.to_le_bytes());
    if ticks <= 0 {
        return ctx.finish(0);
    }
    let seconds = ticks / TICKS_PER_SECOND - EPOCH_1601_TO_1970;
    if seconds < 0 {
        return ctx.finish(0);
    }
    let Ok(seconds) = u32::try_from(seconds) else {
        return ctx.finish(0);
    };
    if out_va != 0 {
        write_guest_u32(engine, out_va, seconds)?;
    }
    ctx.finish(1)
}

/// Handles `RtlComputeCrc32(ULONG PartialCrc, PUCHAR Buffer, ULONG Length)`.
///
/// The running-CRC contract: the caller's partial value is inverted, the bytes
/// are folded in, and the result is inverted again — so `PartialCrc == 0` over
/// `"123456789"` is the standard CRC-32 `0xCBF43926`, and chaining two calls
/// continues one CRC instead of restarting it.
pub(super) fn handle_rtl_compute_crc32(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let partial_crc = u32::try_from(engine.read_rcx()? & u64::from(u32::MAX)).unwrap_or(0);
    let buffer = engine.read_rdx()?;
    let length = usize::try_from(engine.read_r8()? & u64::from(u32::MAX)).unwrap_or(0);

    let mut crc = !partial_crc;
    let mut cursor = 0_usize;
    while cursor < length {
        let take = (length - cursor).min(CRC32_CHUNK);
        let mut chunk = vec![0_u8; take];
        engine
            .mem_read(
                buffer.wrapping_add(u64::try_from(cursor).unwrap_or(0)),
                &mut chunk,
            )
            .context("failed to read RtlComputeCrc32 buffer")?;
        for byte in chunk {
            crc = crc32_byte(crc, byte);
        }
        cursor = cursor.saturating_add(take);
    }
    ctx.finish(u64::from(!crc))
}

/// Fold one byte into a reflected CRC-32 (`CRC32_POLYNOMIAL`, bitwise so no
/// 256-entry table has to be stored).
fn crc32_byte(mut crc: u32, byte: u8) -> u32 {
    crc ^= u32::from(byte);
    for _ in 0..8 {
        crc = if crc & 1 != 0 {
            (crc >> 1) ^ CRC32_POLYNOMIAL
        } else {
            crc >> 1
        };
    }
    crc
}

/// Handles `RtlRandom(PULONG Seed)` — the RTL's linear congruential generator,
/// with the seed advanced in place.
///
/// The generator is `seed = seed * 69069 + 1`; the returned value is the
/// xorshift mix of the new seed the RTL applies (`(seed >> 16) ^ seed`). Wine's
/// `shell32` is the only importer, and it uses the value to mangle temporary
/// names, so a reproducible sequence is what matters.
pub(super) fn handle_rtl_random(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let seed_va = engine.read_rcx()?;
    if seed_va == 0 {
        return ctx.finish(0);
    }
    let seed = read_u32(engine, seed_va).context("failed to read RtlRandom seed")?;
    let next = seed.wrapping_mul(69_069).wrapping_add(1);
    crate::guest_memory::write_u32(engine, seed_va, next)?;
    ctx.finish(u64::from((next >> 16) ^ next))
}

/// Handles `RtlGUIDFromString(PUNICODE_STRING GuidString, GUID *Guid)` — parse
/// the braced-or-bare `XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX` form.
pub(super) fn handle_rtl_guid_from_string(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let string_va = engine.read_rcx()?;
    let guid_va = engine.read_rdx()?;
    if string_va == 0 || guid_va == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    if read_u16(engine, string_va).unwrap_or(0) == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    // Only the GUID's own text matters; a string with no NUL inside its
    // `Length` is what the caller promised.
    let length_bytes = usize::from(read_u16(engine, string_va).unwrap_or(0));
    let buffer = read_u64(engine, string_va.wrapping_add(8))
        .context("failed to read RtlGUIDFromString GuidString.Buffer")?;
    let units = length_bytes / 2;
    let text =
        read_utf16_lossy(engine, buffer, units).context("failed to read RtlGUIDFromString text")?;
    let Some(bytes) = parse_guid(&text) else {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    };
    engine
        .mem_write(guid_va, &bytes)
        .context("failed to write RtlGUIDFromString GUID")?;
    ctx.finish(STATUS_SUCCESS)
}

/// Parse one GUID text into its 16-byte `GUID` layout (`Data1` u32, `Data2`
/// u16, `Data3` u16, `Data4[8]`).
fn parse_guid(text: &str) -> Option<[u8; 16]> {
    let trimmed = text.trim();
    let body = trimmed
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
        .unwrap_or(trimmed);
    let mut groups = body.split('-');
    let data1 = u32::from_str_radix(groups.next()?, 16).ok()?;
    let data2 = u16::from_str_radix(groups.next()?, 16).ok()?;
    let data3 = u16::from_str_radix(groups.next()?, 16).ok()?;
    let high = groups.next()?;
    let low = groups.next()?;
    if groups.next().is_some() || high.len() != 4 || low.len() != 12 {
        return None;
    }
    let mut bytes = [0_u8; 16];
    bytes[0..4].copy_from_slice(&data1.to_le_bytes());
    bytes[4..6].copy_from_slice(&data2.to_le_bytes());
    bytes[6..8].copy_from_slice(&data3.to_le_bytes());
    for (slot, pair) in bytes[8..10].iter_mut().zip(high.as_bytes().chunks(2)) {
        *slot = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    for (slot, pair) in bytes[10..16].iter_mut().zip(low.as_bytes().chunks(2)) {
        *slot = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(bytes)
}

/// Handles `RtlIsCurrentProcess(HANDLE ProcessHandle)`.
///
/// True for the current-process pseudohandle (`(HANDLE)-1`, what
/// `GetCurrentProcess` returns) and for the emulated process id handed back to
/// guests as a handle-shaped token — this session's pid, so a caller that kept
/// `GetProcessId`'s answer still matches after a child process exists.
pub(super) fn handle_rtl_is_current_process(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let is_current = handle == u64::MAX || handle == u64::from(ctx.state.process.process_id);
    ctx.finish(u64::from(is_current))
}

/// Handles `RtlIsCriticalSectionLockedByThread(PRTL_CRITICAL_SECTION)`.
///
/// `OwningThread` is the guest TID of the owner, so the current thread owns the
/// section exactly when the two match — the same field `NtCurrentTeb`-driven
/// `CriticalSectionDebugInfo` checks read.
pub(super) fn handle_rtl_is_critical_section_locked_by_thread(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let section = engine.read_rcx()?;
    let tid = u64::from(ctx.state.kernel.threads.current_tid());
    if section == 0 {
        return ctx.finish(0);
    }
    let owner = read_u64(engine, section.wrapping_add(CS_OWNING_THREAD))
        .context("failed to read RTL_CRITICAL_SECTION.OwningThread")?;
    ctx.finish(u64::from(owner == tid && tid != 0))
}

/// Handles Wine's `wine_get_host_version(const char **sysname, const char
/// **release)` — the host OS name and release.
///
/// WIE runs on macOS, so `sysname` is `"Darwin"`. The kernel *release* is not a
/// fact WIE tracks, and this handler must not shell out while the shared WinAPI
/// lock is held (`host_facts` exists for exactly that reason), so it reports an
/// empty string — a valid C string a caller can print or compare, never a NULL
/// it would have to check. Both strings are guest-heap copies: Wine keeps the
/// pointers past the call.
pub(super) fn handle_wine_get_host_version(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let sysname_out = ctx.engine.read_rcx()?;
    let release_out = ctx.engine.read_rdx()?;
    if sysname_out != 0 {
        let copy = write_host_c_string(ctx, b"Darwin\0")?;
        write_guest_u64(&mut *ctx.engine, sysname_out, copy)?;
    }
    if release_out != 0 {
        let copy = write_host_c_string(ctx, b"\0")?;
        write_guest_u64(&mut *ctx.engine, release_out, copy)?;
    }
    ctx.finish(0)
}

/// Handles Wine's `const char *wine_get_build_id(void)`: its About box says what
/// it runs on with this.
pub(super) fn handle_wine_get_build_id(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name = write_host_c_string(
        ctx,
        concat!("WIE ", env!("CARGO_PKG_VERSION"), "\0").as_bytes(),
    )?;
    ctx.finish(name)
}

/// Copy an ANSI (with its NUL) string into a fresh guest-heap block.
fn write_host_c_string(ctx: &mut HandlerContext<'_>, bytes: &[u8]) -> Result<u64> {
    let size = u64::try_from(bytes.len()).context("host string length")?;
    let block = allocate_fake_heap_block(&mut *ctx.engine, &ctx.heap, size);
    if block != 0 {
        ctx.engine
            .mem_write(block, bytes)
            .context("failed to write the host string copy")?;
    }
    Ok(block)
}

/// Handles `RtlDosPathNameToNtPathName_U(PCWSTR DosName, PUNICODE_STRING
/// NtName, PCWSTR *PartName, CURDIR *RelativeName)`.
///
/// A DOS path becomes `\??\` + the name, widened into a fresh guest-heap
/// buffer. `*PartName` is NULL for a fully converted path (Windows only fills
/// it for the relative-name forms this does not take), and `RelativeName` is
/// ignored: WIE's guests pass absolute paths, and a relative one has no current
/// directory to resolve against here.
pub(super) fn handle_rtl_dos_path_name_to_nt_path_name_u(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let converted = dos_path_name_to_nt_path_name(ctx)?;
    ctx.finish(u64::from(converted))
}

/// The same, answering an `NTSTATUS`.
pub(super) fn handle_rtl_dos_path_name_to_nt_path_name_u_with_status(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const STATUS_OBJECT_NAME_INVALID: u64 = 0xC000_0033;
    let converted = dos_path_name_to_nt_path_name(ctx)?;
    ctx.finish(if converted {
        0
    } else {
        STATUS_OBJECT_NAME_INVALID
    })
}

fn dos_path_name_to_nt_path_name(ctx: &mut HandlerContext<'_>) -> Result<bool> {
    let engine = &mut *ctx.engine;
    let dos_va = engine.read_rcx()?;
    let nt_name_va = engine.read_rdx()?;
    let part_name_va = engine.read_r8()?;

    if dos_va == 0 || nt_name_va == 0 {
        return Ok(false);
    }
    let dos_path = read_utf16_lossy(engine, dos_va, MAX_DOS_PATH_UNITS)
        .context("failed to read RtlDosPathNameToNtPathName_U DosName")?;
    let nt_path = format!("{NT_DEVICE_PREFIX}{dos_path}");
    let units: Vec<u16> = nt_path.encode_utf16().collect();
    let mut bytes = utf16_units_to_le(&units);
    bytes.extend_from_slice(&0_u16.to_le_bytes());

    let size = u64::try_from(bytes.len()).context("RtlDosPathNameToNtPathName_U length")?;
    let buffer = allocate_fake_heap_block(engine, &ctx.heap, size);
    if buffer == 0 {
        return Ok(false);
    }
    engine
        .mem_write(buffer, &bytes)
        .context("failed to write the NT path")?;

    // UNICODE_STRING: Length excludes the NUL, MaximumLength includes it.
    let byte_len = u16::try_from(bytes.len().saturating_sub(2)).unwrap_or(u16::MAX);
    write_guest_u16(engine, nt_name_va, byte_len)?;
    write_guest_u16(
        engine,
        nt_name_va.wrapping_add(2),
        byte_len.saturating_add(2),
    )?;
    write_guest_u64(engine, nt_name_va.wrapping_add(8), buffer)?;
    if part_name_va != 0 {
        write_guest_u64(engine, part_name_va, 0)?;
    }
    Ok(true)
}

/// Handles `RtlIsTextUnicode(PVOID Buffer, INT Size, PINT Result)` — the RTL
/// spelling of `IsTextUnicode`, which `setupapi` imports from ntdll while
/// advapi32 serves the Win32 name.
///
/// The analysis is shared rather than restated: both entry points take the same
/// three arguments in the same registers and write the same masked flag word
/// through `Result`.
pub(super) fn handle_rtl_is_text_unicode(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    crate::advapi32::handle_istextunicode(ctx)
}

/// Longest buffer `RtlUnicodeToMultiByteN` / `RtlUnicodeToMultiByteSize` will
/// convert, in bytes. Both sides are bounded by the guest's own buffer, so the
/// cap only keeps a bogus length from staging an unbounded allocation.
const MAX_MULTIBYTE_SOURCE_BYTES: usize = 0x1_0000;

/// Handles `RtlUnicodeToMultiByteN(PCHAR MultiByteString, ULONG
/// MaxBytesInMultiByteString, PULONG BytesInMultiByteString, PCWCH
/// UnicodeString, ULONG BytesInUnicodeString)`.
///
/// The conversion is the ACP one (WIE's code page is 1252): one byte per UTF-16
/// unit, with a character the code page cannot represent becoming `?`, and the
/// written count reported through the optional out pointer. A destination too
/// small for the whole string is `STATUS_BUFFER_TOO_SMALL` and stays untouched,
/// which is what a caller that queried
/// [`handle_rtl_unicode_to_multi_byte_size`] first never hits.
pub(super) fn handle_rtl_unicode_to_multi_byte_n(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let destination_va = engine.read_rcx()?;
    let capacity = usize::try_from(engine.read_rdx()? & u64::from(u32::MAX)).unwrap_or(0);
    let written_va = engine.read_r8()?;
    let source_va = engine.read_r9()?;
    let source_bytes = usize::try_from(arg(engine, 4)? & u64::from(u32::MAX)).unwrap_or(usize::MAX);

    let bytes = convert_unicode_to_multi_byte(engine, source_va, source_bytes)?;
    if bytes.len() > capacity || destination_va == 0 {
        return ctx.finish(STATUS_BUFFER_TOO_SMALL);
    }
    engine
        .mem_write(destination_va, &bytes)
        .context("failed to write RtlUnicodeToMultiByteN output")?;
    if written_va != 0 {
        write_guest_u32(
            engine,
            written_va,
            u32::try_from(bytes.len()).unwrap_or(u32::MAX),
        )?;
    }
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `RtlUnicodeToMultiByteSize(PULONG BytesInMultiByteString, PCWCH
/// UnicodeString, ULONG BytesInUnicodeString)` — the byte count
/// [`handle_rtl_unicode_to_multi_byte_n`] would write.
///
/// Computed by running the same conversion instead of assuming one byte per
/// unit, so the two entry points can never disagree about a string the code
/// page cannot represent.
pub(super) fn handle_rtl_unicode_to_multi_byte_size(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let size_va = engine.read_rcx()?;
    let source_va = engine.read_rdx()?;
    let source_bytes = usize::try_from(engine.read_r8()? & u64::from(u32::MAX)).unwrap_or(0);

    let bytes = convert_unicode_to_multi_byte(engine, source_va, source_bytes)?;
    if size_va != 0 {
        write_guest_u32(
            engine,
            size_va,
            u32::try_from(bytes.len()).unwrap_or(u32::MAX),
        )?;
    }
    ctx.finish(STATUS_SUCCESS)
}

/// Convert `source_bytes` bytes of UTF-16LE at `source_va` into ACP bytes.
///
/// An odd trailing byte is dropped: `BytesInUnicodeString` counts bytes, and a
/// half unit is not text. A short or unmapped source reads as far as it can,
/// which is what the RTL does with a malformed length.
fn convert_unicode_to_multi_byte(
    engine: &mut dyn wie_cpu::CpuEngine,
    source_va: u64,
    source_bytes: usize,
) -> Result<Vec<u8>> {
    let length = source_bytes.min(MAX_MULTIBYTE_SOURCE_BYTES) & !1;
    if source_va == 0 || length == 0 {
        return Ok(Vec::new());
    }
    let mut raw = vec![0_u8; length];
    engine
        .mem_read(source_va, &mut raw)
        .context("failed to read RtlUnicodeToMultiByte source")?;
    let units: Vec<u16> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    Ok(crate::vfs::encode_acp(&String::from_utf16_lossy(&units)))
}

/// Handles `RtlIpv6StringToAddressW(PCWSTR Terminator, PCWSTR *Terminator,
/// PIN6_ADDR Address)` — parse an IPv6 literal into its 16 network-order bytes.
///
/// The literal ends at the first character that is not part of one, and
/// `*Terminator` reports where it stopped, which is how the IP helper API lets
/// a caller continue with a suffix (`/64`, a port, a path). A scope suffix
/// (`%12`) is accepted and dropped: this entry point has no scope out-parameter.
pub(super) fn handle_rtl_ipv6_string_to_address_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let text_va = engine.read_rcx()?;
    let terminator_va = engine.read_rdx()?;
    let address_va = engine.read_r8()?;
    if text_va == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let text = read_utf16_lossy(engine, text_va, 128)
        .context("failed to read RtlIpv6StringToAddressW text")?;
    let Some((address, consumed)) = parse_ipv6_prefix(&text) else {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    };
    if address_va != 0 {
        engine
            .mem_write(address_va, &address.octets())
            .context("failed to write RtlIpv6StringToAddressW address")?;
    }
    if terminator_va != 0 {
        let consumed_bytes = u64::try_from(consumed.saturating_mul(2)).unwrap_or(0);
        write_guest_u64(engine, terminator_va, text_va.wrapping_add(consumed_bytes))?;
    }
    ctx.finish(STATUS_SUCCESS)
}

/// Parse the longest IPv6 literal at the front of `text`; returns the address
/// and the number of UTF-16 units consumed.
fn parse_ipv6_prefix(text: &str) -> Option<(std::net::Ipv6Addr, usize)> {
    let mut candidate = String::new();
    let mut consumed = 0_usize;
    for character in text.chars() {
        let address_char = character.is_ascii_hexdigit()
            || character == ':'
            || character == '.'
            || character == '%';
        if !address_char {
            break;
        }
        candidate.push(character);
        consumed = consumed.saturating_add(character.len_utf16());
    }
    // Drop a scope suffix (`%12`): `Ipv6Addr` has no scope field, and this
    // entry point reports none.
    let literal = candidate.split('%').next().unwrap_or("");
    let address: std::net::Ipv6Addr = literal.parse().ok()?;
    Some((address, consumed))
}

/// Handles `RtlIpv6AddressToStringExW(const IN6_ADDR *Address, ULONG ScopeId,
/// USHORT Port, PWSTR AddressString, PULONG AddressStringLength)`.
///
/// `ScopeId` and `Port` are each included only when non-zero, so a caller
/// formatting a plain address gets the bare literal. `ERROR_INVALID_PARAMETER`
/// (87) with the required length written back is the "buffer too small" answer
/// the IP helper contract documents; `ERROR_SUCCESS` (0) on success.
pub(super) fn handle_rtl_ipv6_address_to_string_ex_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let address_va = engine.read_rcx()?;
    let scope_id = u32::try_from(engine.read_rdx()? & u64::from(u32::MAX)).unwrap_or(0);
    let port = u32::try_from(engine.read_r8()? & 0xffff).unwrap_or(0);
    let string_va = engine.read_r9()?;
    let length_va = arg(engine, 4)?;
    if address_va == 0 || length_va == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let mut octets = [0_u8; 16];
    engine
        .mem_read(address_va, &mut octets)
        .context("failed to read RtlIpv6AddressToStringExW address")?;
    let address = std::net::Ipv6Addr::from(octets);

    let mut text = address.to_string();
    if scope_id != 0 {
        text.push_str(&format!("%{scope_id}"));
    }
    if port != 0 {
        text = format!("[{text}]:{port}");
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    // The required length counts the terminating NUL.
    let required = u32::try_from(units.len().saturating_add(1)).unwrap_or(u32::MAX);
    let capacity = read_u32(engine, length_va)
        .context("failed to read RtlIpv6AddressToStringExW AddressStringLength")?;
    if string_va == 0 || capacity < required {
        write_guest_u32(engine, length_va, required)?;
        return ctx.finish(87);
    }
    let mut bytes = utf16_units_to_le(&units);
    bytes.extend_from_slice(&0_u16.to_le_bytes());
    engine
        .mem_write(string_va, &bytes)
        .context("failed to write RtlIpv6AddressToStringExW text")?;
    write_guest_u32(engine, length_va, required)?;
    ctx.finish(0)
}

/// The compare half of `RtlWaitOnAddress` / `WaitOnAddress`: read the `width`
/// bytes at both guest VAs and report whether they are equal. The caller
/// validates the width first — NT allows 1..=8 here, Win32 only 1/2/4/8 —
/// which is why the buffer is a full 8 bytes on the host stack.
pub(crate) fn wait_address_bytes_equal(
    engine: &mut dyn wie_cpu::CpuEngine,
    address_va: u64,
    compare_va: u64,
    width: u64,
) -> Result<bool> {
    let width = usize::try_from(width).unwrap_or(0);
    let mut current = [0_u8; 8];
    let mut expected = [0_u8; 8];
    let current_slice = current.get_mut(..width).context("wait address width")?;
    let expected_slice = expected.get_mut(..width).context("wait address width")?;
    engine
        .mem_read(address_va, current_slice)
        .context("failed to read the wait address value")?;
    engine
        .mem_read(compare_va, expected_slice)
        .context("failed to read the wait address compare value")?;
    Ok(current_slice == expected_slice)
}

/// Handles `RtlWaitOnAddress(void const *Address, void const *CompareAddress,
/// SIZE_T AddressSize, LARGE_INTEGER const *Timeout)`.
///
/// The `NTSTATUS` spelling of `WaitOnAddress`, on the same waiter table: a value
/// that already differs, or a wake-up, is `STATUS_SUCCESS`; a timeout is
/// `STATUS_TIMEOUT`.
pub(super) fn handle_rtl_wait_on_address(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let address_va = engine.read_rcx()?;
    let compare_va = engine.read_rdx()?;
    let size = engine.read_r8()?;
    let timeout_va = engine.read_r9()?;
    if address_va == 0 || compare_va == 0 || size == 0 || size > 8 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let timeout_ms = super::nt_timeout_ms(engine, timeout_va)?;
    if timeout_ms == 0 && wait_address_bytes_equal(engine, address_va, compare_va, size)? {
        return ctx.finish(STATUS_TIMEOUT);
    }
    crate::kernel32::wait_on_address(ctx, address_va, compare_va, size, timeout_ms, true)?;
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `RtlWakeAddressSingle(void const *Address)` — void.
pub(super) fn handle_rtl_wake_address_single(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    crate::kernel32::handle_wake_by_address_single(ctx)
}

/// Handles `_setjmp` / `_setjmpex` — snapshot the callee-saved state into the
/// caller's `_JUMP_BUFFER` and return 0.
///
/// The buffer's `Rsp`/`Rip` pair is the *post-return* frame (`rsp + 8`, and the
/// return address read out of it), so [`handle_longjmp`] resumes exactly where
/// this call returns to and needs no second pop — the shape MSVC's CRT stores
/// and the restore `seh::forced_unwind_to` already performs.
///
/// `_setjmpex` takes a second argument (the frame pointer of the enclosing
/// SEH frame). x64 Windows has table-driven unwinding, so the two are the same
/// function there; the argument is ignored.
pub(super) fn handle_setjmp(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let buffer = engine.read_rcx()?;
    if buffer == 0 {
        return ctx.finish(0);
    }
    let snapshot = engine.snapshot_thread_context();
    let rsp = engine.read_rsp()?;
    let rip = read_u64(engine, rsp).context("failed to read the _setjmp return address")?;

    let mut state = [0_u8; JUMP_BUFFER_SIZE];
    write_jump_field(&mut state, JMP_RBX, &snapshot.gpr[GPR_RBX].to_le_bytes());
    write_jump_field(&mut state, JMP_RSP, &rsp.wrapping_add(8).to_le_bytes());
    write_jump_field(&mut state, JMP_RBP, &snapshot.gpr[GPR_RBP].to_le_bytes());
    write_jump_field(&mut state, JMP_RSI, &snapshot.gpr[GPR_RSI].to_le_bytes());
    write_jump_field(&mut state, JMP_RDI, &snapshot.gpr[GPR_RDI].to_le_bytes());
    for register in 0..4_usize {
        let offset = JMP_R12.saturating_add(u64::try_from(register).unwrap_or(0) * 8);
        let value = snapshot.gpr.get(GPR_R12 + register).copied().unwrap_or(0);
        write_jump_field(&mut state, offset, &value.to_le_bytes());
    }
    write_jump_field(&mut state, JMP_RIP, &rip.to_le_bytes());
    write_jump_field(&mut state, JMP_MXCSR, &snapshot.mxcsr.to_le_bytes());
    write_jump_field(&mut state, JMP_FPCSR, &snapshot.x87_cw.to_le_bytes());
    for register in 6..16_usize {
        let offset = JMP_XMM6.saturating_add(u64::try_from(register - 6).unwrap_or(0) * 16);
        let value = snapshot.xmm.get(register).copied().unwrap_or(0);
        write_jump_field(&mut state, offset, &value.to_le_bytes());
    }
    engine
        .mem_write(buffer, &state)
        .context("failed to write the _JUMP_BUFFER")?;
    ctx.finish(0)
}

/// Handles `longjmp(jmp_buf Buffer, int Value)` — restore the callee-saved
/// state the matching `_setjmp` recorded and resume there with `Value` in `RAX`
/// (1 when the guest passed 0, as the C standard requires).
///
/// This is a control-flow transfer, not a call: the handler reports the
/// buffer's `Rip` as the resume address instead of popping a return address, so
/// the guest continues at the instruction after the original `_setjmp`.
pub(super) fn handle_longjmp(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let buffer = ctx.engine.read_rcx()?;
    let value = ctx.engine.read_rdx()? & u64::from(u32::MAX);
    if buffer != 0
        && let Some(result) = resume_at_jump_buffer(ctx.engine, buffer, value.max(1))?
    {
        return Ok(result);
    }
    // Nothing to resume at. Returning keeps a corrupt buffer from continuing at
    // an arbitrary address.
    ctx.finish(0)
}

/// The `_JUMP_BUFFER` a `STATUS_LONGJUMP` exception record names. Microsoft's
/// `longjmp` is an `RtlUnwind` with such a record, and the unwind must end with
/// the buffer's registers rather than the ones the stack walk recovers.
pub(crate) fn longjump_buffer(engine: &mut dyn wie_cpu::CpuEngine, record: u64) -> Option<u64> {
    const STATUS_LONGJUMP: u32 = 0x8000_0026;
    const NUMBER_PARAMETERS: u64 = 0x18;
    const EXCEPTION_INFORMATION: u64 = 0x20;
    if record == 0
        || crate::guest_memory::read_u32(engine, record).ok()? != STATUS_LONGJUMP
        || crate::guest_memory::read_u32(engine, record + NUMBER_PARAMETERS).ok()? == 0
    {
        return None;
    }
    read_u64(engine, record + EXCEPTION_INFORMATION)
        .ok()
        .filter(|&buffer| buffer != 0)
}

/// Restore the callee-saved state of `buffer` and resume at its `Rip` with
/// `value` in `RAX`; `None`, with nothing changed, when it holds no `Rip`.
pub(crate) fn resume_at_jump_buffer(
    engine: &mut dyn wie_cpu::CpuEngine,
    buffer: u64,
    value: u64,
) -> Result<Option<WinApiHandlerResult>> {
    let mut frame = [0_u8; JUMP_BUFFER_SIZE];
    engine
        .mem_read(buffer, &mut frame)
        .context("failed to read the _JUMP_BUFFER")?;
    let rip = read_jump_field(&frame, JMP_RIP);
    if rip == 0 {
        return Ok(None);
    }

    let mut restore = engine.snapshot_thread_context();
    for (destination, source) in [
        (GPR_RBX, JMP_RBX),
        (GPR_RSP, JMP_RSP),
        (GPR_RBP, JMP_RBP),
        (GPR_RSI, JMP_RSI),
        (GPR_RDI, JMP_RDI),
        (GPR_R12, JMP_R12),
        (GPR_R12 + 1, JMP_R12 + 8),
        (GPR_R12 + 2, JMP_R12 + 16),
        (GPR_R12 + 3, JMP_R12 + 24),
    ] {
        if let Some(slot) = restore.gpr.get_mut(destination) {
            *slot = read_jump_field(&frame, source);
        }
    }
    if let Some(slot) = restore.gpr.get_mut(GPR_RAX) {
        *slot = value;
    }
    restore.rip = rip;
    if let Some(bytes) = read_jump_field_bytes::<4>(&frame, JMP_MXCSR) {
        restore.mxcsr = u32::from_le_bytes(bytes);
    }
    if let Some(bytes) = read_jump_field_bytes::<2>(&frame, JMP_FPCSR) {
        restore.x87_cw = u16::from_le_bytes(bytes);
    }
    for register in 6..16_usize {
        let offset = JMP_XMM6.saturating_add(u64::try_from(register - 6).unwrap_or(0) * 16);
        if let Some(bytes) = read_jump_field_bytes::<16>(&frame, offset)
            && let Some(destination) = restore.xmm.get_mut(register)
        {
            *destination = u128::from_le_bytes(bytes);
        }
    }
    engine.restore_thread_context(&restore);
    engine
        .write_rip(rip)
        .context("failed to resume at the longjmp target")?;
    Ok(Some(WinApiHandlerResult {
        return_address: rip,
        return_value: value,
    }))
}

/// Write one little-endian field of the `_JUMP_BUFFER`; an offset that does not
/// fit is ignored, which keeps the layout constants from needing a panic path.
fn write_jump_field(buffer: &mut [u8; JUMP_BUFFER_SIZE], offset: u64, value: &[u8]) {
    let start = usize::try_from(offset).unwrap_or(usize::MAX);
    if let Some(end) = start.checked_add(value.len())
        && let Some(slot) = buffer.get_mut(start..end)
    {
        slot.copy_from_slice(value);
    }
}

/// Read one 8-byte field of the `_JUMP_BUFFER` (`0` when the offset is outside
/// it, which no layout constant is).
fn read_jump_field(buffer: &[u8; JUMP_BUFFER_SIZE], offset: u64) -> u64 {
    read_jump_field_bytes::<8>(buffer, offset).map_or(0, u64::from_le_bytes)
}

/// Read an `N`-byte field of the `_JUMP_BUFFER`.
fn read_jump_field_bytes<const N: usize>(
    buffer: &[u8; JUMP_BUFFER_SIZE],
    offset: u64,
) -> Option<[u8; N]> {
    let start = usize::try_from(offset).ok()?;
    let end = start.checked_add(N)?;
    <[u8; N]>::try_from(buffer.get(start..end)?).ok()
}
