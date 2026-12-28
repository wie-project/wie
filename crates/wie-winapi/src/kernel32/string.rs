use super::{
    ANSI_CODE_PAGE, C1_ALPHA, C1_BLANK, C1_CNTRL, C1_DIGIT, C1_LOWER, C1_PUNCT, C1_SPACE, C1_UPPER,
    C1_XDIGIT, CT_CTYPE1, Context, ERROR_INSUFFICIENT_BUFFER, HandlerContext, OEM_CODE_PAGE,
    Result, WinApiHandlerResult, checked_address, read_guest_ansi_lossy, read_u16, write_guest_u16,
    write_guest_u32,
};
use crate::user32::low_i32;
use crate::win64_args::arg;

/// Cap on a single `lstr*W` scan: unit count for `lstrlenW`, doubled to a
/// byte offset for the copy/append helpers (2 bytes per UTF-16 unit). A
/// bogus pointer therefore cannot make the guest stall forever.
const MAX_LSTR_SCAN: u64 = 1_000_000;

/// Read one UTF-16 unit at `va + byte_off` (cold-path scalar read).
///
/// The single home of the two-byte `mem_read` + LE decode the `lstr*W`
/// scanners and `CompareStringW` previously repeated.
fn read_utf16_unit_at(engine: &mut dyn wie_cpu::CpuEngine, va: u64, byte_off: u64) -> Result<u16> {
    let mut buf = [0_u8; 2];
    engine
        .mem_read(checked_address(va, byte_off, "UTF-16 unit"), &mut buf)
        .context("failed to read guest UTF-16 unit")?;
    Ok(u16::from_le_bytes(buf))
}

/// Handles `KERNEL32.dll!lstrlenW`.
pub fn handle_lstrlen_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let string_va = engine
        .read_rcx()
        .context("failed to read RCX for lstrlenW")?;
    let return_value = if string_va == 0 {
        0_u64
    } else {
        let mut len = 0_u64;
        loop {
            if read_utf16_unit_at(engine, string_va, len.saturating_mul(2))? == 0 {
                break;
            }
            len = len.saturating_add(1);
            if len > MAX_LSTR_SCAN {
                break;
            }
        }
        len
    };
    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!lstrcpyW` — copy wide string; returns dest.
pub fn handle_lstrcpy_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let dest = engine
        .read_rcx()
        .context("failed to read RCX for lstrcpyW")?;
    let src = engine
        .read_rdx()
        .context("failed to read RDX for lstrcpyW")?;
    if dest != 0 && src != 0 {
        let mut offset = 0_u64;
        loop {
            let unit = read_utf16_unit_at(engine, src, offset)?;
            write_guest_u16(engine, dest.wrapping_add(offset), unit)?;
            if unit == 0 {
                break;
            }
            offset = offset.saturating_add(2);
            if offset > MAX_LSTR_SCAN.saturating_mul(2) {
                break;
            }
        }
    }
    ctx.finish(dest)
}
/// Handles `KERNEL32.dll!lstrcatW` — append wide string; returns dest.
pub fn handle_lstrcat_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let dest = engine
        .read_rcx()
        .context("failed to read RCX for lstrcatW")?;
    let src = engine
        .read_rdx()
        .context("failed to read RDX for lstrcatW")?;
    if dest != 0 && src != 0 {
        // Find end of dest.
        let mut dest_end = 0_u64;
        loop {
            if read_utf16_unit_at(engine, dest, dest_end)? == 0 {
                break;
            }
            dest_end = dest_end.saturating_add(2);
            if dest_end > MAX_LSTR_SCAN.saturating_mul(2) {
                break;
            }
        }
        let mut offset = 0_u64;
        loop {
            let unit = read_utf16_unit_at(engine, src, offset)?;
            write_guest_u16(
                engine,
                dest.wrapping_add(dest_end).wrapping_add(offset),
                unit,
            )?;
            if unit == 0 {
                break;
            }
            offset = offset.saturating_add(2);
            if offset > MAX_LSTR_SCAN.saturating_mul(2) {
                break;
            }
        }
    }
    ctx.finish(dest)
}
/// The character at `va`, of `size` bytes.
fn read_character(engine: &mut dyn wie_cpu::CpuEngine, va: u64, size: u64) -> Result<u16> {
    let mut unit = [0_u8; 2];
    let bytes = if size == 1 {
        &mut unit[..1]
    } else {
        &mut unit[..]
    };
    engine
        .mem_read(va, bytes)
        .context("failed to read a guest character")?;
    Ok(u16::from_le_bytes(unit))
}

/// The length in bytes of the string at `va`, without its NUL.
fn string_bytes(engine: &mut dyn wie_cpu::CpuEngine, va: u64, size: u64) -> Result<u64> {
    let mut offset = 0;
    while offset <= MAX_LSTR_SCAN && read_character(engine, va.wrapping_add(offset), size)? != 0 {
        offset += size;
    }
    Ok(offset)
}

/// Copy the string at `source` to `dest`, which has room for `room` characters
/// with the NUL.
fn copy_string(
    engine: &mut dyn wie_cpu::CpuEngine,
    dest: u64,
    source: u64,
    room: u64,
    size: u64,
) -> Result<()> {
    for index in 0..room.min(MAX_LSTR_SCAN) {
        let offset = index * size;
        let last = index + 1 == room;
        let unit = if last {
            0
        } else {
            read_character(engine, source.wrapping_add(offset), size)?
        };
        let bytes = unit.to_le_bytes();
        let bytes = if size == 1 { &bytes[..1] } else { &bytes[..] };
        engine
            .mem_write(dest.wrapping_add(offset), bytes)
            .context("failed to write a guest character")?;
        if unit == 0 {
            break;
        }
    }
    Ok(())
}

/// Handles `KERNEL32.dll!lstrlenA`.
pub fn handle_lstrlen_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let string_va = ctx.engine.read_rcx()?;
    let length = if string_va == 0 {
        0
    } else {
        string_bytes(ctx.engine, string_va, 1)?
    };
    ctx.finish(length)
}

/// Handles `KERNEL32.dll!lstrcpyA`.
pub fn handle_lstrcpy_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (dest, source) = (ctx.engine.read_rcx()?, ctx.engine.read_rdx()?);
    if dest == 0 || source == 0 {
        return ctx.finish(0);
    }
    copy_string(ctx.engine, dest, source, u64::MAX, 1)?;
    ctx.finish(dest)
}

/// Handles `KERNEL32.dll!lstrcatA`.
pub fn handle_lstrcat_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (dest, source) = (ctx.engine.read_rcx()?, ctx.engine.read_rdx()?);
    if dest == 0 || source == 0 {
        return ctx.finish(0);
    }
    let end = dest.wrapping_add(string_bytes(ctx.engine, dest, 1)?);
    copy_string(ctx.engine, end, source, u64::MAX, 1)?;
    ctx.finish(dest)
}

/// `LPTSTR lstrcpyn(LPTSTR, LPCTSTR, int iMaxLength)`: the count includes the
/// NUL, which is always written.
fn lstrcpyn(ctx: &mut HandlerContext<'_>, size: u64) -> Result<WinApiHandlerResult> {
    let (dest, source) = (ctx.engine.read_rcx()?, ctx.engine.read_rdx()?);
    let room = low_i32(ctx.engine.read_r8()?, "lstrcpyn length")?;
    if dest == 0 || source == 0 {
        return ctx.finish(0);
    }
    let room = u64::try_from(room).unwrap_or(0);
    copy_string(ctx.engine, dest, source, room, size)?;
    ctx.finish(dest)
}

/// Handles `KERNEL32.dll!lstrcpynA`.
pub fn handle_lstrcpyn_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    lstrcpyn(ctx, 1)
}

/// Handles `KERNEL32.dll!lstrcpynW`.
pub fn handle_lstrcpyn_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    lstrcpyn(ctx, 2)
}

/// A 32-bit argument from the stack. The caller writes only the low half of the
/// 8-byte slot, so the rest is whatever was there before.
fn int_arg(engine: &mut dyn wie_cpu::CpuEngine, index: usize) -> Result<u64> {
    Ok(arg(engine, index)? & 0xffff_ffff)
}

pub(crate) fn read_utf16_units(
    engine: &mut dyn wie_cpu::CpuEngine,
    wide_va: u64,
    wide_len_raw: u64,
) -> Result<Vec<u16>> {
    if wide_va == 0 {
        return Ok(Vec::new());
    }

    let wide_len_i32 = low_i32(wide_len_raw, "WideCharToMultiByte cchWideChar")?;

    if wide_len_i32 == -1 {
        read_null_terminated_utf16_units(engine, wide_va)
    } else {
        let wide_len =
            usize::try_from(wide_len_i32).context("negative UTF-16 length is not supported")?;

        read_fixed_utf16_units(engine, wide_va, wide_len)
    }
}
pub(crate) fn read_null_terminated_utf16_units(
    engine: &mut dyn wie_cpu::CpuEngine,
    wide_va: u64,
) -> Result<Vec<u16>> {
    const MAX_UNITS: usize = 32_768;

    // Geometric growth from a small preallocated capacity: long strings
    // (up to 32_768 units) avoid the Vec::new reallocation chain.
    let mut units = Vec::with_capacity(32);

    for index in 0..MAX_UNITS {
        let offset = u64::try_from(index)
            .context("UTF-16 index does not fit u64")?
            .checked_mul(2)
            .context("UTF-16 offset overflow")?;

        let address = checked_address(wide_va, offset, "UTF-16 NUL scan");
        let unit = read_u16(engine, address)?;

        units.push(unit);

        if unit == 0 {
            return Ok(units);
        }
    }

    anyhow::bail!("unterminated UTF-16 string")
}
pub(crate) fn read_fixed_utf16_units(
    engine: &mut dyn wie_cpu::CpuEngine,
    wide_va: u64,
    wide_len: usize,
) -> Result<Vec<u16>> {
    let mut units = Vec::with_capacity(wide_len);

    for index in 0..wide_len {
        let offset = u64::try_from(index)
            .context("UTF-16 index does not fit u64")?
            .checked_mul(2)
            .context("UTF-16 offset overflow")?;

        let address = checked_address(wide_va, offset, "fixed UTF-16 read");
        units.push(read_u16(engine, address)?);
    }

    Ok(units)
}
pub(crate) fn classify_ctype1(unit: u16) -> u16 {
    let Some(ch) = char::from_u32(u32::from(unit)) else {
        return 0;
    };

    if ch == '\0' {
        return C1_CNTRL;
    }

    let mut flags = 0_u16;

    if ch.is_uppercase() {
        flags |= C1_UPPER | C1_ALPHA;
    }

    if ch.is_lowercase() {
        flags |= C1_LOWER | C1_ALPHA;
    }

    if ch.is_alphabetic() && (flags & C1_ALPHA) == 0 {
        flags |= C1_ALPHA;
    }

    if ch.is_ascii_digit() {
        flags |= C1_DIGIT;
    }

    if ch.is_ascii_hexdigit() {
        flags |= C1_XDIGIT;
    }

    if ch.is_whitespace() {
        flags |= C1_SPACE;
    }

    if ch == ' ' || ch == '\t' {
        flags |= C1_BLANK;
    }

    if ch.is_control() {
        flags |= C1_CNTRL;
    }

    if ch.is_ascii_punctuation() {
        flags |= C1_PUNCT;
    }

    flags
}
pub(crate) fn read_multibyte_bytes(
    engine: &mut dyn wie_cpu::CpuEngine,
    input_va: u64,
    input_len_raw: u64,
) -> Result<Vec<u8>> {
    if input_va == 0 {
        return Ok(Vec::new());
    }

    let input_len_i32 = low_i32(input_len_raw, "MultiByteToWideChar cbMultiByte")?;

    if input_len_i32 == -1 {
        read_null_terminated_bytes(engine, input_va)
    } else {
        let input_len =
            usize::try_from(input_len_i32).context("negative multibyte length is not supported")?;

        read_fixed_bytes(engine, input_va, input_len)
    }
}
pub(crate) fn read_null_terminated_bytes(
    engine: &mut dyn wie_cpu::CpuEngine,
    input_va: u64,
) -> Result<Vec<u8>> {
    const MAX_BYTES: usize = 32_768;

    let mut bytes = Vec::new();

    for index in 0..MAX_BYTES {
        let offset = u64::try_from(index).context("byte index does not fit u64")?;
        let address = checked_address(input_va, offset, "multibyte NUL scan");

        let mut byte = [0_u8; 1];
        engine
            .mem_read(address, &mut byte)
            .context("failed to read multibyte byte")?;

        bytes.push(byte[0]);

        if byte[0] == 0 {
            return Ok(bytes);
        }
    }

    anyhow::bail!("unterminated multibyte string")
}
pub(crate) fn read_fixed_bytes(
    engine: &mut dyn wie_cpu::CpuEngine,
    input_va: u64,
    input_len: usize,
) -> Result<Vec<u8>> {
    let mut bytes = vec![0_u8; input_len];

    engine
        .mem_read(input_va, &mut bytes)
        .context("failed to read fixed multibyte bytes")?;

    Ok(bytes)
}
/// Handles `KERNEL32.dll!WideCharToMultiByte`.
pub fn handle_wide_char_to_multi_byte(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let code_page = engine
        .read_rcx()
        .context("failed to read RCX for WideCharToMultiByte")?;

    let _flags = engine
        .read_rdx()
        .context("failed to read RDX for WideCharToMultiByte")?;

    let wide_va = engine
        .read_r8()
        .context("failed to read R8 for WideCharToMultiByte")?;

    let wide_len_raw = engine
        .read_r9()
        .context("failed to read R9 for WideCharToMultiByte")?;

    let out_va = arg(engine, 4).context("failed to read WideCharToMultiByte lpMultiByteStr")?;
    let out_len = int_arg(engine, 5).context("failed to read WideCharToMultiByte cbMultiByte")?;

    let units = read_utf16_units(engine, wide_va, wide_len_raw)?;
    let cp = u32::try_from(code_page & 0xffff_ffff).unwrap_or(crate::vfs::CP_ACP);
    let bytes = crate::vfs::wide_to_multibyte(cp, &units)
        .ok_or_else(|| anyhow::anyhow!("WideCharToMultiByte invalid UTF-16"))?;

    let required_size =
        u64::try_from(bytes.len()).context("WideCharToMultiByte result length does not fit u64")?;

    let return_value = if out_va == 0 || out_len == 0 {
        required_size
    } else {
        let out_len_usize = usize::try_from(out_len)
            .context("WideCharToMultiByte output size does not fit usize")?;

        if out_len_usize < bytes.len() {
            ctx.last_error()
                .set_process_last_error(ERROR_INSUFFICIENT_BUFFER);
            0
        } else {
            engine
                .mem_write(out_va, &bytes)
                .context("failed to write WideCharToMultiByte output")?;

            required_size
        }
    };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GetACP`.
pub fn handle_get_acp(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(ANSI_CODE_PAGE)
}
/// Handles `KERNEL32.dll!GetOEMCP`.
pub fn handle_get_oem_cp(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(OEM_CODE_PAGE)
}
/// Handles `KERNEL32.dll!GetCPInfo`.
pub fn handle_get_cp_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _code_page = engine
        .read_rcx()
        .context("failed to read RCX for GetCPInfo")?;

    let cp_info_va = engine
        .read_rdx()
        .context("failed to read RDX for GetCPInfo")?;

    if cp_info_va != 0 {
        let max_char_size_address = checked_address(cp_info_va, 0, "MaxCharSize");
        let default_char_address = checked_address(cp_info_va, 4, "DefaultChar");
        let lead_byte_address = checked_address(cp_info_va, 6, "LeadByte");

        write_guest_u32(engine, max_char_size_address, 1)?;
        engine
            .mem_write(default_char_address, &[b'?', 0])
            .context("failed to write CPINFO DefaultChar")?;
        engine
            .mem_write(lead_byte_address, &[0_u8; 12])
            .context("failed to write CPINFO LeadByte")?;
    }

    ctx.finish(1)
}
/// `GetCPInfoExW(CodePage, dwFlags, lpCPInfoEx)`.
pub fn handle_get_cp_info_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    /// `CP_ACP`, `CP_OEMCP`, `CP_THREAD_ACP`: whichever is current.
    const ALIASES: [u32; 3] = [0, 1, 3];
    const UNICODE_DEFAULT_AT: usize = 18;
    const CODE_PAGE_AT: usize = 20;
    const NAME_AT: usize = 24;
    /// `sizeof(CPINFOEXW)`: the name is `WCHAR[MAX_PATH]`.
    const SIZE: usize = NAME_AT + 260 * 2;
    let requested = super::low_u32(ctx.engine.read_rcx()?, "GetCPInfoExW CodePage")?;
    let info_va = ctx.engine.read_r8()?;
    let (code_page, longest, name) = match requested {
        page if ALIASES.contains(&page) => (ANSI_CODE_PAGE, 1, "1252  (ANSI - Latin I)"),
        65001 => (65001, 4, "65001 (UTF-8)"),
        437 => (437, 1, "437   (OEM - United States)"),
        page if u64::from(page) == u64::from(ANSI_CODE_PAGE) => {
            (ANSI_CODE_PAGE, 1, "1252  (ANSI - Latin I)")
        }
        _ => {
            ctx.state.process.last_error = super::ERROR_INVALID_PARAMETER;
            return ctx.finish(0);
        }
    };
    let mut info = [0_u8; SIZE];
    let mut put = |at: usize, bytes: &[u8]| {
        if let Some(field) = info.get_mut(at..at.saturating_add(bytes.len())) {
            field.copy_from_slice(bytes);
        }
    };
    put(0, &u32::to_le_bytes(longest));
    put(4, b"?");
    put(UNICODE_DEFAULT_AT, &u16::from(b'?').to_le_bytes());
    put(
        CODE_PAGE_AT,
        &super::low_u32(u64::from(code_page), "code page")?.to_le_bytes(),
    );
    let name: Vec<u16> = name.encode_utf16().collect();
    put(NAME_AT, &crate::guest_string::utf16_units_to_le(&name));
    ctx.engine
        .mem_write(info_va, &info)
        .context("failed to write CPINFOEXW")?;
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!IsValidCodePage`.
pub fn handle_is_valid_code_page(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let code_page = engine
        .read_rcx()
        .context("failed to read RCX for IsValidCodePage")?;

    // The 0 alias + the code pages WIE actually round-trips. Out-of-range
    // registers stay invalid exactly as the old u64 match left them.
    let cp32 = u32::try_from(code_page).unwrap_or(u32::MAX);
    let return_value = match cp32 {
        0
        | crate::vfs::CP_OEMCP
        | crate::vfs::CP_ACP
        | crate::vfs::CP_UTF16
        | crate::vfs::CP_UTF8 => 1,
        _ => 0,
    };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GetStringTypeW`.
pub fn handle_get_string_type_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let info_type = engine
        .read_rcx()
        .context("failed to read RCX for GetStringTypeW")?;

    let source_va = engine
        .read_rdx()
        .context("failed to read RDX for GetStringTypeW")?;

    let source_len_raw = engine
        .read_r8()
        .context("failed to read R8 for GetStringTypeW")?;

    let char_type_va = engine
        .read_r9()
        .context("failed to read R9 for GetStringTypeW")?;

    let return_value = if source_va == 0 || char_type_va == 0 {
        0
    } else {
        let units = read_utf16_units(engine, source_va, source_len_raw)?;

        for (index, unit) in units.iter().enumerate() {
            let index_u64 =
                u64::try_from(index).context("GetStringTypeW index does not fit u64")?;
            let offset = index_u64
                .checked_mul(2)
                .context("GetStringTypeW output offset overflow")?;
            let output_address = checked_address(char_type_va, offset, "GetStringTypeW output");

            let flags = if info_type == CT_CTYPE1 {
                classify_ctype1(*unit)
            } else {
                0
            };

            write_guest_u16(engine, output_address, flags)?;
        }

        1
    };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!MultiByteToWideChar`.
pub fn handle_multi_byte_to_wide_char(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let code_page = engine.read_rcx()?;
    let _flags = engine.read_rdx()?;
    let input_va = engine.read_r8()?;
    let input_len_raw = engine.read_r9()?;

    let output_va = arg(engine, 4).context("failed to read MultiByteToWideChar lpWideCharStr")?;
    let output_len =
        int_arg(engine, 5).context("failed to read MultiByteToWideChar cchWideChar")?;

    let input_bytes = read_multibyte_bytes(engine, input_va, input_len_raw)?;
    let cp = u32::try_from(code_page & 0xffff_ffff).unwrap_or(0);
    let units = crate::vfs::multibyte_to_wide(cp, &input_bytes);

    let required_units =
        u64::try_from(units.len()).context("MultiByteToWideChar unit length does not fit u64")?;

    let return_value = if output_va == 0 || output_len == 0 {
        required_units
    } else {
        let output_len_usize = usize::try_from(output_len)
            .context("MultiByteToWideChar output size does not fit usize")?;
        if output_len_usize < units.len() {
            // Too small a buffer: Windows fails with ERROR_INSUFFICIENT_BUFFER
            // (the pump publishes it to the TEB so a guest GetLastError sees it).
            ctx.last_error()
                .set_process_last_error(ERROR_INSUFFICIENT_BUFFER);
            0
        } else {
            let output_bytes = crate::guest_string::utf16_units_to_le(&units);
            engine
                .mem_write(output_va, &output_bytes)
                .context("failed to write MultiByteToWideChar output")?;
            required_units
        }
    };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!LCMapStringW`.
pub fn handle_lc_map_string_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _locale = engine
        .read_rcx()
        .context("failed to read RCX for LCMapStringW")?;

    let map_flags = engine
        .read_rdx()
        .context("failed to read RDX for LCMapStringW")?;

    let source_va = engine
        .read_r8()
        .context("failed to read R8 for LCMapStringW")?;

    let source_len_raw = engine
        .read_r9()
        .context("failed to read R9 for LCMapStringW")?;

    let dest_va = arg(engine, 4).context("failed to read LCMapStringW lpDestStr")?;
    let dest_len = int_arg(engine, 5).context("failed to read LCMapStringW cchDest")?;

    let mut source_units = read_utf16_units(engine, source_va, source_len_raw)?;
    if map_flags & (LCMAP_SORTKEY | LCMAP_HASH) != 0 {
        // Two texts that compare equal have the same key and hash, and keys
        // are in the order the texts compare in.
        if map_flags & (NORM_IGNORECASE | LINGUISTIC_IGNORECASE) != 0 {
            source_units = map_case(&source_units, char::to_lowercase);
        }
        let mut key: Vec<u8> = source_units
            .iter()
            .flat_map(|unit| unit.to_be_bytes())
            .collect();
        if map_flags & LCMAP_HASH != 0 {
            // FNV-1a.
            let hash = key.iter().fold(0x811C_9DC5_u32, |hash, &byte| {
                (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
            });
            key = hash.to_le_bytes().to_vec();
        } else {
            key.push(0);
        }
        // Both are counted in bytes.
        let needed = u64::try_from(key.len()).context("sort key length")?;
        if dest_va != 0 && dest_len != 0 {
            if dest_len < needed {
                ctx.state.process.last_error = ERROR_INSUFFICIENT_BUFFER;
                return ctx.finish(0);
            }
            engine
                .mem_write(dest_va, &key)
                .context("failed to write LCMapStringW sort key")?;
        }
        return ctx.finish(needed);
    }
    if map_flags & LCMAP_LOWERCASE != 0 {
        source_units = map_case(&source_units, char::to_lowercase);
    } else if map_flags & LCMAP_UPPERCASE != 0 {
        source_units = map_case(&source_units, char::to_uppercase);
    }
    let required_units =
        u64::try_from(source_units.len()).context("LCMapStringW result length does not fit u64")?;

    let return_value = if dest_va == 0 || dest_len == 0 {
        required_units
    } else {
        let dest_len_usize =
            usize::try_from(dest_len).context("LCMapStringW output size does not fit usize")?;

        if dest_len_usize < source_units.len() {
            0
        } else {
            let output_bytes = crate::guest_string::utf16_units_to_le(&source_units);

            engine
                .mem_write(dest_va, &output_bytes)
                .context("failed to write LCMapStringW output")?;

            required_units
        }
    };

    ctx.finish(return_value)
}

/// Compare two strings and return the CSTR_* ordering (1 = less, 2 = equal,
/// 3 = greater).
fn compare_result(ordering: std::cmp::Ordering) -> u64 {
    match ordering {
        std::cmp::Ordering::Less => 1,
        std::cmp::Ordering::Equal => 2,
        std::cmp::Ordering::Greater => 3,
    }
}
/// Handles `KERNEL32.dll!CompareStringA` — binary byte comparison (the locale
/// flags are accepted; WIE has no collation tables).
pub fn handle_compare_string_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _locale = engine.read_rcx()?;
    let _flags = engine.read_rdx()?;
    let first_va = engine.read_r8()?;
    let first_len = engine.read_r9()?;
    // s2 and its length are the 5th and 6th arguments.
    let second_va = arg(engine, 4)?;
    let second_len = arg(engine, 5)?;
    let mut read = |va: u64, len: u64| -> Result<Vec<u8>> {
        let mut bytes = read_multibyte_bytes(engine, va, len)?;
        // -1 asks for the text up to its NUL, which is not compared.
        if low_i32(len, "CompareStringA count")? == -1 {
            bytes.pop_if(|last| *last == 0);
        }
        Ok(bytes)
    };
    let first = read(first_va, first_len)?;
    let second = read(second_va, second_len)?;
    ctx.finish(compare_result(first.cmp(&second)))
}
/// Handles `KERNEL32.dll!CompareStringW` — binary UTF-16 unit comparison.
pub fn handle_compare_string_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _locale = engine.read_rcx()?;
    let flags = engine.read_rdx()?;
    let first_va = engine.read_r8()?;
    let first_len = engine.read_r9()?;
    let second_va = arg(engine, 4)?;
    let second_len = arg(engine, 5)?;
    let first_count = low_i32(first_len, "CompareStringW cchCount1")?;
    let second_count = low_i32(second_len, "CompareStringW cchCount2")?;
    let first = read_counted_units(engine, first_va, first_count)?;
    let second = read_counted_units(engine, second_va, second_count)?;
    let ignore_case = flags & (NORM_IGNORECASE | LINGUISTIC_IGNORECASE) != 0;
    ctx.finish(compare_result(compare_units(&first, &second, ignore_case)))
}

const NORM_IGNORECASE: u64 = 0x1;
const LINGUISTIC_IGNORECASE: u64 = 0x10;
const LCMAP_LOWERCASE: u64 = 0x100;
const LCMAP_UPPERCASE: u64 = 0x200;
const LCMAP_SORTKEY: u64 = 0x400;
const LCMAP_HASH: u64 = 0x4_0000;
const FIND_STARTSWITH: u64 = 0x10_0000;
const FIND_ENDSWITH: u64 = 0x20_0000;
const FIND_FROMEND: u64 = 0x80_0000;

/// `FindNLSStringEx(lpLocaleName, dwFlags, lpSource, cchSource, lpValue,
/// cchValue, pcchFound, …)`: where the value is, or -1.
pub fn handle_find_nls_string_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let flags = engine.read_rdx()?;
    let source_va = engine.read_r8()?;
    let source_count = low_i32(engine.read_r9()?, "FindNLSStringEx cchSource")?;
    let value_va = arg(engine, 4)?;
    let value_count = low_i32(arg(engine, 5)?, "FindNLSStringEx cchValue")?;
    let found_va = arg(engine, 6)?;
    let source = read_counted_units(engine, source_va, source_count)?;
    let value = read_counted_units(engine, value_va, value_count)?;
    let ignore_case = flags & (NORM_IGNORECASE | LINGUISTIC_IGNORECASE) != 0;
    let at = find_units(&source, &value, flags, ignore_case);
    if at.is_some() && found_va != 0 {
        let length = u32::try_from(value.len()).unwrap_or(u32::MAX);
        write_guest_u32(engine, found_va, length)?;
    }
    finish_position(ctx, at)
}

/// `FindStringOrdinal(dwFindStringOrdinalFlags, lpStringSource, cchSource,
/// lpStringValue, cchValue, bIgnoreCase)`.
pub fn handle_find_string_ordinal(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let flags = engine.read_rcx()?;
    let source_va = engine.read_rdx()?;
    let source_count = low_i32(engine.read_r8()?, "FindStringOrdinal cchSource")?;
    let value_va = engine.read_r9()?;
    let value_count = low_i32(arg(engine, 4)?, "FindStringOrdinal cchValue")?;
    let ignore_case = int_arg(engine, 5)? != 0;
    let source = read_counted_units(engine, source_va, source_count)?;
    let value = read_counted_units(engine, value_va, value_count)?;
    let at = find_units(&source, &value, flags, ignore_case);
    finish_position(ctx, at)
}

fn finish_position(ctx: &mut HandlerContext<'_>, at: Option<usize>) -> Result<WinApiHandlerResult> {
    ctx.state.process.last_error = 0;
    // -1 as the `int` it is returned as.
    ctx.finish(at.map_or(u64::from(u32::MAX), |at| at as u64))
}

/// Where `value` is in `source`, searched the way the `FIND_*` flags say.
fn find_units(source: &[u16], value: &[u16], flags: u64, ignore_case: bool) -> Option<usize> {
    let fold = |units: &[u16]| {
        if ignore_case {
            map_case(units, char::to_lowercase)
        } else {
            units.to_vec()
        }
    };
    let (source, value) = (fold(source), fold(value));
    let last = source.len().checked_sub(value.len())?;
    let is_at = |at: &usize| {
        source
            .get(*at..)
            .is_some_and(|rest| rest.starts_with(&value))
    };
    if flags & FIND_STARTSWITH != 0 {
        Some(0).filter(is_at)
    } else if flags & FIND_ENDSWITH != 0 {
        Some(last).filter(is_at)
    } else if flags & FIND_FROMEND != 0 {
        (0..=last).rev().find(is_at)
    } else {
        (0..=last).find(is_at)
    }
}

/// Three-way result as the signed `int` `lstrcmp*` returns.
fn signed_result(ordering: std::cmp::Ordering) -> u64 {
    let value: i32 = match ordering {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    };
    u64::from(value as u32)
}

/// `CSTR_LESS_THAN`, `CSTR_EQUAL`, `CSTR_GREATER_THAN` (`CompareStringOrdinal`).
fn cstr_result(ordering: std::cmp::Ordering) -> u64 {
    match ordering {
        std::cmp::Ordering::Less => 1,
        std::cmp::Ordering::Equal => 2,
        std::cmp::Ordering::Greater => 3,
    }
}

/// Read a NUL-terminated wide string as raw units (no lossy decoding: `lstrcmp`
/// and friends compare code units, not characters).
fn read_wide_units(engine: &mut dyn wie_cpu::CpuEngine, va: u64) -> Result<Vec<u16>> {
    let mut units = Vec::new();
    if va == 0 {
        return Ok(units);
    }
    for i in 0..MAX_LSTR_SCAN {
        let unit = read_utf16_unit_at(engine, va, i.saturating_mul(2))?;
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    Ok(units)
}

/// Read `count` wide units, or a NUL-terminated string when `count` is negative
/// (the `cchCount` convention of [`handle_compare_string_ordinal`]).
fn read_counted_units(
    engine: &mut dyn wie_cpu::CpuEngine,
    va: u64,
    count: i32,
) -> Result<Vec<u16>> {
    if count < 0 {
        return read_wide_units(engine, va);
    }
    let count = usize::try_from(count).unwrap_or(0);
    let mut units = Vec::with_capacity(count);
    for i in 0..count {
        let byte_off = u64::try_from(i).unwrap_or(0).saturating_mul(2);
        units.push(read_utf16_unit_at(engine, va, byte_off)?);
    }
    Ok(units)
}

/// `units` with each character that has a one-unit counterpart replaced by it,
/// so the length never changes, as Windows does.
pub(crate) fn map_case<I: Iterator<Item = char>>(
    units: &[u16],
    to_case: impl Fn(char) -> I,
) -> Vec<u16> {
    units
        .iter()
        .map(|&unit| {
            let mut mapped = char::from_u32(u32::from(unit))
                .into_iter()
                .flat_map(&to_case);
            match (mapped.next(), mapped.next()) {
                (Some(single), None) => u16::try_from(u32::from(single)).unwrap_or(unit),
                _ => unit,
            }
        })
        .collect()
}

/// `lstrcmp`/`lstrcmpi` and `CompareStringOrdinal` share one comparison:
/// code-unit ordinal, optionally with simple case folding (WIE has no collation
/// tables, so ordinal is the whole model).
fn compare_units(first: &[u16], second: &[u16], ignore_case: bool) -> std::cmp::Ordering {
    if ignore_case {
        let fold = |units| map_case(units, char::to_lowercase);
        fold(first).cmp(&fold(second))
    } else {
        first.cmp(second)
    }
}

/// Handles `KERNEL32.dll!lstrcmpW` — case-sensitive ordinal comparison, result
/// as a signed `int`.
pub fn handle_lstrcmp_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let first_va = engine.read_rcx()?;
    let second_va = engine.read_rdx()?;
    let first = read_wide_units(engine, first_va)?;
    let second = read_wide_units(engine, second_va)?;
    let ordering = compare_units(&first, &second, false);
    ctx.finish(signed_result(ordering))
}

/// Handles `KERNEL32.dll!lstrcmpA` — the ANSI spelling of
/// [`handle_lstrcmp_w`], comparing code units after the same cp1252 decode the
/// other A APIs use.
pub fn handle_lstrcmp_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let first_va = engine.read_rcx()?;
    let second_va = engine.read_rdx()?;
    let cap = usize::try_from(MAX_LSTR_SCAN).unwrap_or(usize::MAX);
    let first: Vec<u16> = read_guest_ansi_lossy(engine, first_va, cap)?
        .bytes()
        .map(u16::from)
        .collect();
    let second: Vec<u16> = read_guest_ansi_lossy(engine, second_va, cap)?
        .bytes()
        .map(u16::from)
        .collect();
    let ordering = compare_units(&first, &second, false);
    ctx.finish(signed_result(ordering))
}

/// Handles `KERNEL32.dll!lstrcmpiW` — case-insensitive ordinal comparison.
pub fn handle_lstrcmpi_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let first_va = engine.read_rcx()?;
    let second_va = engine.read_rdx()?;
    let first = read_wide_units(engine, first_va)?;
    let second = read_wide_units(engine, second_va)?;
    let ordering = compare_units(&first, &second, true);
    ctx.finish(signed_result(ordering))
}

/// Handles `KERNEL32.dll!lstrcmpiA` — the ANSI spelling of
/// [`handle_lstrcmpi_w`]: the same case-insensitive comparison over the bytes
/// of each string, decoded exactly as `lstrcmpA` decodes them.
pub fn handle_lstrcmpi_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let first_va = engine.read_rcx()?;
    let second_va = engine.read_rdx()?;
    let cap = usize::try_from(MAX_LSTR_SCAN).unwrap_or(usize::MAX);
    let first: Vec<u16> = read_guest_ansi_lossy(engine, first_va, cap)?
        .bytes()
        .map(u16::from)
        .collect();
    let second: Vec<u16> = read_guest_ansi_lossy(engine, second_va, cap)?
        .bytes()
        .map(u16::from)
        .collect();
    let ordering = compare_units(&first, &second, true);
    ctx.finish(signed_result(ordering))
}

/// Handles `KERNEL32.dll!CompareStringOrdinal(LPCWCH, int cchCount1, LPCWCH,
/// int cchCount2, BOOL bIgnoreCase)` — `CSTR_*`, not the `CompareString` 1/2/3
/// convention.
pub fn handle_compare_string_ordinal(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let first_va = engine.read_rcx()?;
    let first_count = low_i32(engine.read_rdx()?, "CompareStringOrdinal cchCount1")?;
    let second_va = engine.read_r8()?;
    let second_count = low_i32(engine.read_r9()?, "CompareStringOrdinal cchCount2")?;
    let ignore_case = int_arg(engine, 4)? != 0;
    let first = read_counted_units(engine, first_va, first_count)?;
    let second = read_counted_units(engine, second_va, second_count)?;
    ctx.finish(cstr_result(compare_units(&first, &second, ignore_case)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use wie_cpu::CpuEngine;

    /// Guest addresses for the two lstrcmpiA arguments.
    const FIRST_VA: u64 = 0x3000;
    const SECOND_VA: u64 = 0x4000;

    fn write_ansi(engine: &mut wie_cpu::IcedCpu, address: u64, text: &str) {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        engine.mem_write(address, &bytes).expect("write string");
    }

    fn write_regs(engine: &mut wie_cpu::IcedCpu, rcx: u64, rdx: u64) {
        engine.write_rcx(rcx).ok();
        engine.write_rdx(rdx).ok();
    }

    /// lstrcmpiA is the case-insensitive ordinal comparison of the two byte
    /// strings, and reports a signed `int` in RAX.
    #[test]
    fn lstrcmpi_a_compares_an_ansi_strings_case_insensitively() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_ansi(&mut engine, FIRST_VA, "Driver");
        write_ansi(&mut engine, SECOND_VA, "driver");
        write_regs(&mut engine, FIRST_VA, SECOND_VA);

        let equal = crate::kernel32::handle_lstrcmpi_a(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("lstrcmpiA");
        assert_eq!(equal.return_value, 0, "the case difference is not an order");

        write_ansi(&mut engine, SECOND_VA, "driven");
        let ordered = crate::kernel32::handle_lstrcmpi_a(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("lstrcmpiA");
        assert_eq!(
            ordered.return_value, 1,
            "a longer string that shares its prefix sorts greater"
        );
    }

    #[test]
    fn lstr_functions_keep_the_nul_inside_the_count() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let mut call = |handler: fn(&mut HandlerContext<'_>) -> Result<WinApiHandlerResult>,
                        count: u64| {
            write_regs(&mut engine, FIRST_VA, SECOND_VA);
            engine.write_r8(count).expect("r8");
            let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
            let _dest = handler(&mut ctx).expect("handler");
            let mut bytes = [0_u8; 12];
            engine.mem_read(FIRST_VA, &mut bytes).expect("read");
            write_ansi(&mut engine, SECOND_VA, "driver");
            bytes
        };
        let _first = call(handle_lstrlen_a, 0);
        assert_eq!(&call(handle_lstrcpy_a, 0)[..7], b"driver\0");
        assert_eq!(&call(handle_lstrcat_a, 0), b"driverdriver");
        assert_eq!(
            &call(handle_lstrcpyn_a, 4)[..5],
            b"dri\0e",
            "three and the NUL"
        );
        assert_eq!(&call(handle_lstrcpyn_a, 0)[..5], b"dri\0e", "no room");
        // The same bytes as wide characters.
        assert_eq!(&call(handle_lstrcpyn_w, 2)[..5], b"dr\0\0e");
    }
}
