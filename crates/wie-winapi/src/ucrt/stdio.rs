//! UCRT stdio surface: `FILE` cookie streams, printf/scanf format engines, and
//! the single host console-write path shared across the crate.

use crate::guest_memory::read_u64;
use crate::{GuestStdinMode, HandlerContext, WinApiHandlerResult};
use anyhow::{Context, Result};

use super::{
    EINVAL, ENOENT, FILE_STDERR, FILE_STDIN, FILE_STDOUT, MAX_GUEST_STR, finish, i32_status_to_u64,
    read_guest_str,
};

/// Cap on one host-stdin line buffered for the CRT (`fgets` / `getchar` /
/// scanf refills) so a huge paste cannot grow the buffer without bound.
const MAX_STDIN_LINE: usize = 4096;
/// `__acrt_iob_func(ix)` → `FILE*` for stdin/stdout/stderr.
pub(crate) fn handle_acrt_iob_func(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let ix = engine.read_rcx()? & 0xffff_ffff;
    let ptr = match ix {
        0 => FILE_STDIN,
        1 => FILE_STDOUT,
        2 => FILE_STDERR,
        _ => 0,
    };
    finish(engine, ptr)
}
/// Cap output at 64 KiB per call (matches JIT fast path guard).
const MAX_FWRITE_OUTPUT: usize = 64 * 1024;

/// Cap on a single `fputs`/`puts` line. Long enough for any real console line,
/// short enough that a stray pointer into a huge zero-free region cannot make
/// the emulator read megabytes on the guest's behalf.
const MAX_CONSOLE_STRING: usize = 1_000_000;

/// Read a NUL-terminated guest string headed for the console.
///
/// One lock acquisition per 4 KiB page. The previous shape in `fputs` and `puts`
/// called `mem_read` once per byte — a lock acquire, a generation load and a
/// page-table walk per character, so a 200-character line cost 200 of them.
/// Best-effort: a line whose tail page is unmapped prints short rather than
/// failing the call.
fn read_console_string(engine: &mut dyn wie_cpu::CpuEngine, address: u64) -> Result<Vec<u8>> {
    crate::guest_string::read_ansi_bytes_best_effort(engine, address, MAX_CONSOLE_STRING)
}

pub(crate) fn handle_fwrite(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let buf = engine.read_rcx()?;
    let size = engine.read_rdx()?;
    let count = engine.read_r8()?;
    let stream = engine.read_r9()?;

    if size == 0 || count == 0 {
        return finish(engine, 0);
    }
    let total = size.saturating_mul(count);
    let total_usize = usize::try_from(total).unwrap_or(0);
    if total_usize == 0 {
        return finish(engine, 0);
    }
    // Probe-read first byte to validate buffer is readable.
    if buf != 0 {
        let mut probe = [0_u8; 1];
        if engine.mem_read(buf, &mut probe).is_err() {
            return finish(engine, count); // skip silently
        }
    }
    let capped = total_usize.min(MAX_FWRITE_OUTPUT);
    // Short writes use a stack buffer; only large writes hit the heap.
    let mut stack_buf = [0_u8; 256];
    let mut heap_buf = Vec::new();
    let bytes: &mut [u8] = if capped <= stack_buf.len() {
        &mut stack_buf[..capped]
    } else {
        heap_buf.resize(capped, 0);
        &mut heap_buf
    };
    if capped > 0 && buf != 0 {
        engine.mem_read(buf, bytes).context("fwrite guest buffer")?;
    }

    // Host stdout/stderr for console programs (independent CRT expects console I/O).
    if stream == FILE_STDOUT || stream == FILE_STDERR {
        write_host_console(stream, bytes);
    }

    finish(engine, count)
}

pub(crate) fn handle_fflush(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _stream = engine.read_rcx()?;
    // Flush the console buffer so the terminal receives output immediately.
    // The previous design deferred to Sleep for atomic frame flushing,
    // but fflush is the standard C mechanism for this purpose.
    ctx.state.flush_console();
    finish(engine, 0)
}

/// Host console write without `std::io::{stdout,stderr}` lock (hot CRT path).
#[cfg(unix)]
pub(crate) fn write_host_console(stream: u64, bytes: &[u8]) {
    let fd = if stream == FILE_STDOUT {
        libc::STDOUT_FILENO
    } else {
        libc::STDERR_FILENO
    };
    write_all_fd(fd, bytes);
}

/// Write the full buffer to `fd`, retrying EINTR; give up on other errors.
///
/// Deliberately raw rather than `std::io::Stdout`: that would take a reentrant
/// lock and buffer on every guest `fwrite`, and Rust's buffers are not flushed
/// when the guest's `ExitProcess` terminates the host process, which would lose
/// trailing output. This is the single console-write path for the crate —
/// `kernel32`'s console handles delegate here rather than duplicating the loop.
#[cfg(unix)]
pub(crate) fn write_all_fd(fd: libc::c_int, bytes: &[u8]) {
    let mut offset = 0_usize;
    while offset < bytes.len() {
        let Some(chunk) = bytes.get(offset..) else {
            break;
        };
        // SAFETY: `chunk` is a valid contiguous slice; write does not retain the pointer.
        // Hot path: avoid `std::io` mutex on every guest `fwrite` to stdout/stderr.
        #[expect(unsafe_code)]
        let n = unsafe { libc::write(fd, chunk.as_ptr().cast::<libc::c_void>(), chunk.len()) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if n == 0 {
            break;
        }
        offset = offset.saturating_add(usize::try_from(n).unwrap_or(0));
    }
}

#[cfg(not(unix))]
pub(crate) fn write_host_console(stream: u64, bytes: &[u8]) {
    use std::io::Write;
    if stream == FILE_STDOUT {
        drop(std::io::stdout().write_all(bytes));
    } else if stream == FILE_STDERR {
        drop(std::io::stderr().write_all(bytes));
    }
}
pub(crate) fn handle_setvbuf(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _stream = engine.read_rcx()?;
    let _buf = engine.read_rdx()?;
    let _mode = engine.read_r8()?;
    let _size = engine.read_r9()?;
    finish(engine, 0)
}
/// Consume a printf length modifier starting at `i` and return the index of the
/// conversion character that follows it.
///
/// Every Win64 vararg occupies one 8-byte slot and these walkers read the whole
/// slot for every integer conversion, so a modifier never changes the value read
/// — `%llx` and `%x` consume the same bytes. It still has to be *consumed*: left
/// in place, `%llx` formatted nothing and printed "lx" (the `l` took the unknown
/// conversion path). `h`/`hh`/`l`/`L` are dropped without truncating, matching
/// the `format` module's walker, and `I32`/`I64` are UCRT's fixed-width
/// prefixes.
fn skip_length_modifier(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        match bytes[i] {
            b'h' | b'l' | b'j' | b'z' | b't' | b'L' => i += 1,
            b'I' if i + 2 < bytes.len()
                && bytes[i + 1].is_ascii_digit()
                && bytes[i + 2].is_ascii_digit() =>
            {
                i += 3;
            }
            b'I' => i += 1,
            _ => break,
        }
    }
    i
}

/// Core printf format walker shared by the `FILE*` vfprintf family.
///
/// Reads `%` conversions from `fmt`, consuming va_list slots from guest memory
/// starting at `va` (8 bytes per slot, Win64). Returns the formatted bytes
/// without a NUL terminator; the caller picks the sink. Sibling walkers with
/// buffer targets live inside `handle_stdio_common_vsprintf`.
pub(crate) fn walk_vfprintf_format(
    engine: &mut dyn wie_cpu::CpuEngine,
    fmt: &str,
    mut va: u64,
) -> Vec<u8> {
    const MAX_OUTPUT: usize = 4096;
    let mut out = Vec::with_capacity(256);
    let bytes = fmt.as_bytes();
    let mut i = 0;
    while i < bytes.len() && out.len() < MAX_OUTPUT {
        if bytes[i] == b'%' && i + 1 < bytes.len() {
            i += 1;
            let mut field_width: Option<i32> = None;
            // Parse optional field width (digits or *).
            if bytes[i] == b'*' {
                field_width = Some(read_u64(engine, va).unwrap_or(0) as i32);
                va = va.wrapping_add(8);
                i += 1;
            } else if bytes[i].is_ascii_digit() {
                let mut w: i32 = 0;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    w = w
                        .saturating_mul(10)
                        .saturating_add(i32::from(bytes[i] - b'0'));
                    i += 1;
                }
                field_width = Some(w);
            }
            // Skip optional precision (`.` then digits or *).
            if i < bytes.len() && bytes[i] == b'.' {
                i += 1;
                if i < bytes.len() && bytes[i] == b'*' {
                    let _prec: i32 = read_u64(engine, va).unwrap_or(0) as i32;
                    va = va.wrapping_add(8);
                    i += 1;
                } else {
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            // Length modifier: consumed, not applied — every slot is already
            // one register wide (see `skip_length_modifier`).
            i = skip_length_modifier(bytes, i);
            if i >= bytes.len() {
                // A format that ends inside a directive has no conversion to
                // read a slot for; nothing left to format either.
                break;
            }
            match bytes[i] {
                b'd' | b'i' => {
                    let v = read_u64(engine, va).unwrap_or(0);
                    va = va.wrapping_add(8);
                    let s = format!("{}", i64::from_ne_bytes(v.to_ne_bytes()));
                    pad_or_trim(&mut out, field_width, &s);
                }
                b'u' | b'o' | b'x' | b'X' => {
                    let v = read_u64(engine, va).unwrap_or(0);
                    va = va.wrapping_add(8);
                    let s = match bytes[i] {
                        b'u' => format!("{v}"),
                        b'o' => format!("{v:o}"),
                        b'X' => format!("{v:X}"),
                        _ => format!("{v:x}"),
                    };
                    pad_or_trim(&mut out, field_width, &s);
                }
                b's' => {
                    let p = read_u64(engine, va).unwrap_or(0);
                    va = va.wrapping_add(8);
                    let s = read_guest_str(engine, p, 1024).unwrap_or_default();
                    pad_or_trim(&mut out, field_width, &s);
                }
                b'c' => {
                    let v = read_u64(engine, va).unwrap_or(0);
                    va = va.wrapping_add(8);
                    out.push(v as u8);
                }
                _ => {
                    va = va.wrapping_add(8);
                }
            }
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    out
}

/// `__stdio_common_vfprintf(options, FILE*, format, locale, va_list)`.
/// Formats the string and writes it to the host console.
pub(crate) fn handle_stdio_common_vfprintf(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (out, is_stderr) = {
        let engine = &mut *ctx.engine;
        let _options = engine.read_rcx()?;
        let file_va = engine.read_rdx()?; // FILE* (0=stdin, 1=stdout, 2=stderr)
        let fmt_va = engine.read_r8()?;
        let _locale = engine.read_r9()?;
        if fmt_va == 0 {
            return finish(engine, 0);
        }
        let fmt = read_guest_str(engine, fmt_va, MAX_GUEST_STR)?;
        let rsp = engine.read_rsp()?;
        let va = read_u64(engine, rsp.wrapping_add(0x28)).unwrap_or(0);
        (walk_vfprintf_format(engine, &fmt, va), file_va == 2)
    };
    // Engine borrow is dropped — now we can use ctx.
    if is_stderr {
        write_host_console(FILE_STDERR, &out);
    } else {
        crate::console::api::emit_text_from_bytes(&mut *ctx.state, &out);
    }
    finish(&mut *ctx.engine, out.len() as u64)
}

/// `vfprintf(stream, fmt, argptr)` — format to a `FILE*` from an explicit
/// `va_list` (R8), the export form msvcrt.dll ships. Mirrors
/// `__stdio_common_vfprintf` but takes the va_list from the register instead
/// of the stack; file streams (only stdout/stderr exist today) go to the
/// console. Returns the number of characters written.
pub(crate) fn handle_vfprintf(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (out, is_stderr) = {
        let engine = &mut *ctx.engine;
        let stream = engine.read_rcx()?;
        let fmt_va = engine.read_rdx()?;
        let argptr = engine.read_r8()?; // va_list — guest pointer, not a stack slot
        if fmt_va == 0 {
            return finish(engine, 0);
        }
        let fmt = read_guest_str(engine, fmt_va, MAX_GUEST_STR)?;
        (
            walk_vfprintf_format(engine, &fmt, argptr),
            stream == FILE_STDERR,
        )
    };
    if is_stderr {
        write_host_console(FILE_STDERR, &out);
    } else {
        crate::console::api::emit_text_from_bytes(&mut *ctx.state, &out);
    }
    finish(&mut *ctx.engine, out.len() as u64)
}

/// `__stdio_common_vsprintf(options, buf, count, format, locale, va_list)`.
/// Apply field-width padding: if `width` is Some and > `s.len()`, pad left
/// with spaces; otherwise append `s` as-is.
pub(crate) fn pad_or_trim(out: &mut Vec<u8>, width: Option<i32>, s: &str) {
    if let Some(w) = width {
        let w_usize = w.max(0) as usize;
        if w_usize > s.len() {
            for _ in 0..(w_usize.saturating_sub(s.len())) {
                out.push(b' ');
            }
        }
    }
    out.extend_from_slice(s.as_bytes());
}

pub(crate) fn handle_stdio_common_vsprintf(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let buf = engine.read_rdx()?;
    let fmt_va = engine.read_r9()?;
    if buf == 0 || fmt_va == 0 {
        return finish(engine, 0);
    }
    let fmt = read_guest_str(engine, fmt_va, MAX_GUEST_STR)?;
    let rsp = engine.read_rsp()?;
    let mut va = read_u64(engine, rsp.wrapping_add(0x30)).unwrap_or(0);

    const MAX_OUTPUT: usize = 4096;
    let mut out = Vec::with_capacity(256);
    let bytes = fmt.as_bytes();
    let mut i = 0;
    while i < bytes.len() && out.len() < MAX_OUTPUT {
        if bytes[i] == b'%' && i + 1 < bytes.len() {
            i += 1;
            let mut field_width: Option<i32> = None;
            // Parse optional field width (digits or *).
            if bytes[i] == b'*' {
                field_width = Some(read_u64(engine, va).unwrap_or(0) as i32);
                va = va.wrapping_add(8);
                i += 1;
            } else if bytes[i].is_ascii_digit() {
                let mut w: i32 = 0;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    w = w
                        .saturating_mul(10)
                        .saturating_add(i32::from(bytes[i] - b'0'));
                    i += 1;
                }
                field_width = Some(w);
            }
            // Skip optional precision (`.` then digits or *).
            if i < bytes.len() && bytes[i] == b'.' {
                i += 1;
                if i < bytes.len() && bytes[i] == b'*' {
                    let _prec: i32 = read_u64(engine, va).unwrap_or(0) as i32;
                    va = va.wrapping_add(8);
                    i += 1;
                } else {
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            // Length modifier: consumed, not applied — every slot is already
            // one register wide (see `skip_length_modifier`).
            i = skip_length_modifier(bytes, i);
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'd' | b'i' | b'u' => {
                    let v = read_u64(engine, va).unwrap_or(0);
                    va = va.wrapping_add(8);
                    let s = if bytes[i] == b'u' {
                        format!("{v}")
                    } else {
                        format!("{}", v as i64)
                    };
                    crate::ucrt::pad_or_trim(&mut out, field_width, &s);
                }
                b'x' | b'X' | b'o' => {
                    let v = read_u64(engine, va).unwrap_or(0);
                    va = va.wrapping_add(8);
                    // `%X` is the upper-case conversion; `%o` is base 8. The
                    // vfprintf walker's conversion set, so a `sprintf` and a
                    // `printf` of the same format agree.
                    let s = match bytes[i] {
                        b'X' => format!("{v:X}"),
                        b'o' => format!("{v:o}"),
                        _ => format!("{v:x}"),
                    };
                    crate::ucrt::pad_or_trim(&mut out, field_width, &s);
                }
                b's' => {
                    let p = read_u64(engine, va).unwrap_or(0);
                    va = va.wrapping_add(8);
                    let s = read_guest_str(engine, p, 1024).unwrap_or_default();
                    crate::ucrt::pad_or_trim(&mut out, field_width, &s);
                }
                b'c' => {
                    let v = read_u64(engine, va).unwrap_or(0);
                    va = va.wrapping_add(8);
                    out.push(v as u8);
                }
                b'%' => out.push(b'%'),
                _ => {
                    out.push(b'%');
                    out.push(bytes[i]);
                }
            }
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    out.push(0);
    drop(engine.mem_write(buf, &out));
    finish(engine, (out.len().saturating_sub(1)) as u64)
}

/// `__stdio_common_vsscanf(options, buf, count, format, locale, va_list)`.
pub(crate) fn handle_stdio_common_vsscanf(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let src_va = engine.read_rdx()?;
    let fmt_va = engine.read_r9()?;
    if src_va == 0 || fmt_va == 0 {
        return finish(engine, 0);
    }
    let src = read_guest_str(engine, src_va, MAX_GUEST_STR)?;
    let fmt = read_guest_str(engine, fmt_va, MAX_GUEST_STR)?;
    let rsp = engine.read_rsp()?;
    let mut va = read_u64(engine, rsp.wrapping_add(0x30)).unwrap_or(0);
    let sb = src.as_bytes();
    let fb = fmt.as_bytes();
    let mut si = 0;
    let mut fi = 0;
    let mut items = 0;
    while fi < fb.len() && si < sb.len() {
        if fb[fi] == b'%' && fi + 1 < fb.len() {
            fi += 1;
            // Skip optional field-width digits (e.g. %2d → skip '2').
            while fi < fb.len() && fb[fi].is_ascii_digit() {
                fi += 1;
            }
            match fb[fi] {
                b'd' | b'i' | b'u' => {
                    while si < sb.len() && sb[si].is_ascii_whitespace() {
                        si += 1;
                    }
                    let neg = si < sb.len() && sb[si] == b'-';
                    if neg || (si < sb.len() && sb[si] == b'+') {
                        si += 1;
                    }
                    let start = si;
                    while si < sb.len() && sb[si].is_ascii_digit() {
                        si += 1;
                    }
                    if si > start {
                        let s = std::str::from_utf8(&sb[start..si]).unwrap_or("0");
                        let val_i32 = if neg {
                            s.parse::<i32>().unwrap_or(0).wrapping_neg()
                        } else {
                            s.parse::<i32>().unwrap_or(0)
                        };
                        let out = read_u64(engine, va).unwrap_or(0);
                        va = va.wrapping_add(8);
                        if out != 0 {
                            drop(engine.mem_write(out, &val_i32.to_le_bytes()));
                        }
                        items += 1;
                    }
                }
                b's' => {
                    while si < sb.len() && sb[si].is_ascii_whitespace() {
                        si += 1;
                    }
                    let start = si;
                    while si < sb.len() && !sb[si].is_ascii_whitespace() {
                        si += 1;
                    }
                    let out = read_u64(engine, va).unwrap_or(0);
                    va = va.wrapping_add(8);
                    if out != 0 {
                        let mut w = sb[start..si].to_vec();
                        w.push(0);
                        drop(engine.mem_write(out, &w));
                    }
                    items += 1;
                }
                _ => {}
            }
        } else if fb[fi].is_ascii_whitespace() {
            while si < sb.len() && sb[si].is_ascii_whitespace() {
                si += 1;
            }
        } else if si < sb.len() && sb[si] == fb[fi] {
            si += 1;
        }
        fi += 1;
    }
    finish(engine, items)
}
/// `__stdio_common_vfscanf(options, FILE*, format, locale, va_list)`.
/// Used by `scanf`, `fscanf`, etc. — reads from stdin via the file-io buffer.
///
/// Only advances the stdin cursor by the bytes actually consumed by format
/// parsing, so remaining input (e.g. the newline after a number) stays
/// available for subsequent `getchar` / `fgets` calls.
pub(crate) fn handle_stdio_common_vfscanf(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.state.flush_console();
    let engine = &mut *ctx.engine;
    let fmt_va = engine.read_r8()?;
    if fmt_va == 0 {
        return finish(engine, 0);
    }
    let fmt = read_guest_str(engine, fmt_va, MAX_GUEST_STR)?;
    let rsp = engine.read_rsp()?;
    let mut va = read_u64(engine, rsp.wrapping_add(0x28)).unwrap_or(0);
    let fb = fmt.as_bytes();
    let mut fi = 0;
    let mut items = 0_usize;

    // Refill from host stdin if needed, then snapshot a local copy.
    let (input, base) = {
        let state = &mut *ctx.state;
        let base_cursor = state.file_io.stdin_cursor;
        if base_cursor >= state.file_io.stdin_bytes.len()
            && state.file_io.stdin_mode == GuestStdinMode::LiveHost
        {
            use std::io::Read;
            let mut line = Vec::new();
            let mut byte = [0_u8; 1];
            let mut host_stdin = std::io::stdin().lock();
            loop {
                if line.len() >= MAX_STDIN_LINE || host_stdin.read(&mut byte).unwrap_or(0) == 0 {
                    break;
                }
                line.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
            if line.is_empty() {
                let c = base_cursor;
                let buf: Vec<u8> = state.file_io.stdin_bytes[c..].to_vec();
                (buf, c)
            } else {
                state.file_io.stdin_bytes = line;
                let c = 0_usize;
                let buf: Vec<u8> = state.file_io.stdin_bytes[c..].to_vec();
                (buf, c)
            }
        } else {
            let c = base_cursor;
            let buf: Vec<u8> = state.file_io.stdin_bytes[c..].to_vec();
            (buf, c)
        }
    };
    let engine = &mut *ctx.engine;

    let mut pos = 0_usize;
    while fi < fb.len() && pos < input.len() {
        if fb[fi] == b'%' && fi + 1 < fb.len() {
            fi += 1;
            // Skip optional field-width digits (e.g. %2d → skip '2').
            while fi < fb.len() && fb[fi].is_ascii_digit() {
                fi += 1;
            }
            match fb[fi] {
                b'd' | b'i' | b'u' => {
                    while pos < input.len() && input[pos].is_ascii_whitespace() {
                        pos += 1;
                    }
                    let neg = if pos < input.len() && input[pos] == b'-' {
                        pos += 1;
                        true
                    } else {
                        if pos < input.len() && input[pos] == b'+' {
                            pos += 1;
                        }
                        false
                    };
                    let start = pos;
                    while pos < input.len() && input[pos].is_ascii_digit() {
                        pos += 1;
                    }
                    if pos > start {
                        let s = std::str::from_utf8(&input[start..pos]).unwrap_or("0");
                        let val_i32 = if neg {
                            s.parse::<i32>().unwrap_or(0).wrapping_neg()
                        } else {
                            s.parse::<i32>().unwrap_or(0)
                        };
                        let out = read_u64(engine, va).unwrap_or(0);
                        va = va.wrapping_add(8);
                        if out != 0 {
                            drop(engine.mem_write(out, &val_i32.to_le_bytes()));
                        }
                        items += 1;
                    }
                }
                b'c' => {
                    // Skip optional field-width digits (e.g. %1c → skip '1').
                    // %c always reads exactly 1 char regardless of field width
                    // (the width limits the maximum, but the minimum is 1).
                    if pos < input.len() {
                        let c = input[pos];
                        pos += 1;
                        let out = read_u64(engine, va).unwrap_or(0);
                        va = va.wrapping_add(8);
                        if out != 0 {
                            // Write a full i32 (zero-extended). Many student
                            // programs store the %c result in an int variable
                            // and compare with integer constants. A single-byte
                            // write leaves garbage in the upper 3 bytes.
                            drop(engine.mem_write(out, &i32::from(c).to_le_bytes()));
                        }
                        items += 1;
                    }
                }
                b's' => {
                    while pos < input.len() && input[pos].is_ascii_whitespace() {
                        pos += 1;
                    }
                    let start = pos;
                    while pos < input.len() && !input[pos].is_ascii_whitespace() {
                        pos += 1;
                    }
                    let out = read_u64(engine, va).unwrap_or(0);
                    va = va.wrapping_add(8);
                    if out != 0 && pos > start {
                        let mut w = input[start..pos].to_vec();
                        w.push(0);
                        drop(engine.mem_write(out, &w));
                        items += 1;
                    }
                }
                _ => {}
            }
        } else if fb[fi].is_ascii_whitespace() {
            while pos < input.len() && input[pos].is_ascii_whitespace() {
                pos += 1;
            }
        } else if pos < input.len() && input[pos] == fb[fi] {
            pos += 1;
        }
        fi += 1;
    }
    // Advance stdin cursor only by the bytes actually consumed.
    {
        let state = &mut *ctx.state;
        state.file_io.stdin_cursor = base
            .saturating_add(pos)
            .min(state.file_io.stdin_bytes.len());
    }
    finish(engine, items.try_into().unwrap_or(0))
}
/// `fputc(c, stream)`.
pub(crate) fn handle_fputc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let c = ctx.engine.read_rcx()? & 0xff;
    let stream = ctx.engine.read_rdx()?;
    let ch = u8::try_from(c).unwrap_or(0);
    if stream == FILE_STDERR {
        write_host_console(FILE_STDERR, &[ch]);
        let engine = &mut *ctx.engine;
        return finish(engine, u64::from(ch));
    }
    if stream == FILE_STDIN {
        let engine = &mut *ctx.engine;
        return finish(engine, u64::from(u32::MAX)); // EOF
    }
    // stdout or unknown FILE* — route through console buffer.
    crate::console::api::emit_text_from_bytes(&mut *ctx.state, &[ch]);
    let engine = &mut *ctx.engine;
    finish(engine, u64::from(ch))
}
/// `putchar(c)` — write character to stdout, return the character or EOF on error.
pub(crate) fn handle_putchar(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let c = ctx.engine.read_rcx()? & 0xff;
    let ch = u8::try_from(c).unwrap_or(0);
    crate::console::api::emit_text_from_bytes(&mut *ctx.state, &[ch]);
    let engine = &mut *ctx.engine;
    finish(engine, u64::from(ch))
}
/// `getchar()` — read one character from stdin, return it or EOF.
///
/// Narrows onto [`ConsoleCall`] (ADR-0005 stage 2): the handler reads no
/// argument (so it never touches the engine) and the line-at-a-time buffer rule
/// is the console's, behind
/// [`ConsoleAccess::stdin_read_char`](crate::capability::ConsoleAccess::stdin_read_char).
/// Before the narrowing this body carried the raw `file_io.stdin_bytes` /
/// `stdin_cursor` / `stdin_mode` pokes plus the TTY poll; all of it now sits in
/// `console::stdin`, where the buffer lives.
pub(crate) fn handle_getchar(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let cx = ctx.console();
    cx.state.flush_console();
    // `None` is EOF, which the CRT reports as `u32::MAX` (not `-1` as i32).
    let value = match cx.state.stdin_read_char() {
        Some(ch) => u64::from(ch),
        None => u64::from(u32::MAX),
    };
    finish(cx.engine, value)
}
/// `fputs(s, stream)`.
pub(crate) fn handle_fputs(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let s = ctx.engine.read_rcx()?;
    let stream = ctx.engine.read_rdx()?;
    if s == 0 {
        return finish(&mut *ctx.engine, u64::from(u32::MAX)); // EOF
    }
    let bytes = read_console_string(&mut *ctx.engine, s)?;
    if stream == FILE_STDERR {
        write_host_console(FILE_STDERR, &bytes);
    } else {
        // Buffer through the console module — flushes atomically on Sleep.
        crate::console::api::emit_text_from_bytes(&mut *ctx.state, &bytes);
    }
    finish(&mut *ctx.engine, 0)
}
/// `puts(s)` — write NUL-terminated string + newline to stdout.
pub(crate) fn handle_puts(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let s = ctx.engine.read_rcx()?;
    if s == 0 {
        return finish(&mut *ctx.engine, u64::from(u32::MAX)); // EOF
    }
    let mut bytes = read_console_string(&mut *ctx.engine, s)?;
    bytes.push(b'\n');
    crate::console::api::emit_text_from_bytes(&mut *ctx.state, &bytes);
    let engine = &mut *ctx.engine;
    finish(engine, 0) // non-negative = success
}
/// `fopen(path, mode)` — open a file for stdio access.
pub(crate) fn handle_fopen(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let p = engine.read_rcx()?;
    let m = engine.read_rdx()?;
    drop(read_guest_str(engine, p, 1024).ok());
    drop(read_guest_str(engine, m, 16).ok());
    finish(engine, 0) // NULL = not implemented yet (needs VFS-to-CRT bridge)
}

/// `fopen_s(FILE **pFile, const char *filename, const char *mode)` — secure
/// `FILE*` variant. `fopen` has no VFS-to-CRT bridge and always fails, so the
/// honest outcome is `*pFile = NULL` plus an errno; ENOENT mirrors the most
/// common real failure callers branch on.
pub(crate) fn handle_fopen_s(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let pfile = engine.read_rcx()?;
    let filename = engine.read_rdx()?;
    let mode = engine.read_r8()?;
    if pfile == 0 {
        return finish(engine, i32_status_to_u64(EINVAL));
    }
    drop(read_guest_str(engine, filename, 1024).ok());
    drop(read_guest_str(engine, mode, 16).ok());
    engine.mem_write(pfile, &0_u64.to_le_bytes())?;
    finish(engine, i32_status_to_u64(ENOENT))
}

/// `freopen_s(FILE **pFile, const char *path, const char *mode, FILE *stream)`
/// — same secure contract as `fopen_s` (no file streams exist today).
pub(crate) fn handle_freopen_s(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let pfile = engine.read_rcx()?;
    let path = engine.read_rdx()?;
    let mode = engine.read_r8()?;
    let _stream = engine.read_r9()?;
    if pfile == 0 {
        return finish(engine, i32_status_to_u64(EINVAL));
    }
    drop(read_guest_str(engine, path, 1024).ok());
    drop(read_guest_str(engine, mode, 16).ok());
    engine.mem_write(pfile, &0_u64.to_le_bytes())?;
    finish(engine, i32_status_to_u64(ENOENT))
}

/// `fclose(stream)` — close a stdio file handle.
pub(crate) fn handle_fclose(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    engine.read_rcx()?;
    finish(engine, u64::from(u32::MAX)) // EOF = not implemented
}
/// `fgets(buf, max, stream)` — read one line from stdin.
///
/// Narrows onto [`ConsoleCall`] (ADR-0005 stage 2): the line-refill policy and
/// the buffer are the console's, reached through
/// [`ConsoleAccess::stdin_refill`](crate::capability::ConsoleAccess::stdin_refill)
/// / [`stdin_is_live_host`](crate::capability::ConsoleAccess::stdin_is_live_host)
/// / [`stdin_take`](crate::capability::ConsoleAccess::stdin_take). The copy loop
/// still consumes the buffer ONE byte at a time so the cursor advance stays
/// interleaved with the guest store, exactly as before the narrowing.
pub(crate) fn handle_fgets(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let cx = ctx.console();
    cx.state.flush_console();
    let engine = cx.engine;
    let buf = engine.read_rcx()?;
    let max = engine.read_rdx()?;
    let _stream = engine.read_r8()?;
    if buf == 0 || max == 0 {
        return finish(engine, 0); // NULL
    }
    let cap = usize::try_from(max).unwrap_or(0);
    // Refill from host stdin if buffer is empty and LiveHost mode. The 4 KiB
    // cap is the CRT's own (`MAX_STDIN_LINE`), not the console's line cap.
    // A host read error leaves the buffer unrefilled (the console's refill
    // contract: `Err` stores nothing), where the pre-narrowing inline loop kept
    // the partial line — the one difference, on an unreachable-in-practice path
    // (`stdin` read failure after a partial line).
    if cx.state.stdin_available() == 0 && cx.state.stdin_is_live_host() {
        let _ = cx.state.stdin_refill(MAX_STDIN_LINE);
    }
    // Copy from stdin buffer to guest buffer.
    let mut written = 0_usize;
    while written < cap.saturating_sub(1) {
        let Some(&c) = cx.state.stdin_take(1).first() else {
            break;
        };
        let byte = [c];
        engine.mem_write(buf.wrapping_add(u64::try_from(written).unwrap_or(0)), &byte)?;
        written = written.wrapping_add(1);
        if c == b'\n' {
            break;
        }
    }
    if written == 0 {
        return finish(engine, 0); // NULL -> EOF / error
    }
    // NUL-terminate.
    let nul_byte = [0_u8];
    engine.mem_write(
        buf.wrapping_add(u64::try_from(written).unwrap_or(0)),
        &nul_byte,
    )?;
    finish(engine, buf) // returns buf on success
}
/// Consume one raw byte from the guest stdin (no newline translation).
///
/// Serves injected bytes first; refills a line from host stdin in
/// `LiveHost` mode (mirrors the `getchar` refill). `None` = EOF.
fn stdin_read_byte(state: &mut crate::WinApiState) -> Option<u8> {
    let file_io = &mut state.file_io;
    if file_io.stdin_cursor < file_io.stdin_bytes.len() {
        let idx = file_io.stdin_cursor;
        let ch = file_io.stdin_bytes[idx];
        file_io.stdin_cursor = idx.wrapping_add(1);
        return Some(ch);
    }
    if file_io.stdin_mode != GuestStdinMode::LiveHost {
        return None; // EOF
    }
    if crate::console::host_term::is_tty() {
        use crate::console::host_term;
        const BUF_CAP: usize = 64;
        let mut buf = [0_u8; BUF_CAP];
        if host_term::poll_stdin_ready(-1) {
            let n = host_term::read_stdin(&mut buf);
            if n > 0 {
                file_io.stdin_bytes = buf[..n].to_vec();
                file_io.stdin_cursor = 0;
                let idx = file_io.stdin_cursor;
                let ch = file_io.stdin_bytes[idx];
                file_io.stdin_cursor = idx.wrapping_add(1);
                return Some(ch);
            }
        }
        return None;
    }
    // Piped input: read a line (like getchar) so shared state works.
    use std::io::Read;
    let mut line = Vec::new();
    let mut byte = [0_u8; 1];
    let mut host_stdin = std::io::stdin().lock();
    loop {
        if line.len() >= MAX_STDIN_LINE || host_stdin.read(&mut byte).unwrap_or(0) == 0 {
            break;
        }
        line.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
    }
    if line.is_empty() {
        return None;
    }
    file_io.stdin_bytes = line;
    file_io.stdin_cursor = 0;
    let idx = file_io.stdin_cursor;
    let ch = file_io.stdin_bytes[idx];
    file_io.stdin_cursor = idx.wrapping_add(1);
    Some(ch)
}
/// `fgetc(stream)` — read one byte from stdin (or a UCRT file stream);
/// `getc` is a macro for it in the real headers, so both dispatch here.
/// EOF (-1) when the stream is exhausted.
pub(crate) fn handle_fgetc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.flush_console();
    let engine = &mut *ctx.engine;
    let stream = engine.read_rcx()?;
    // UCRT file-stream cookie (vestigial today — fopen returns NULL): read
    // the byte the cookie's mapped value points at as the low half.
    let from_file = ctx.state.file_io.ucrt_files.get(&stream).copied();
    let byte = if let Some(file_va) = from_file {
        let mut b = [0_u8; 1];
        engine.mem_read(file_va, &mut b).ok().map(|()| b[0])
    } else {
        stdin_read_byte(ctx.state)
    };
    let engine = &mut *ctx.engine;
    match byte {
        Some(b) => finish(engine, u64::from(b)),
        None => finish(engine, u64::from(u32::MAX)), // EOF
    }
}
/// `fgetwc(stream)` — wide `fgetc`: reads one byte and sign-extends it to a
/// `wchar_t` (MSVC signed-`char` convention); `WEOF` (0xFFFF) on EOF.
pub(crate) fn handle_fgetwc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.flush_console();
    let engine = &mut *ctx.engine;
    let stream = engine.read_rcx()?;
    let from_file = ctx.state.file_io.ucrt_files.get(&stream).copied();
    let byte = if let Some(file_va) = from_file {
        let mut b = [0_u8; 1];
        engine.mem_read(file_va, &mut b).ok().map(|()| b[0])
    } else {
        stdin_read_byte(ctx.state)
    };
    let engine = &mut *ctx.engine;
    match byte {
        Some(b) => {
            // Sign-extend like a signed `char`: bytes ≥ 0x80 collapse toward
            // WEOF in the low 16 bits of the `wchar_t`.
            let wide = u16::from_ne_bytes(i16::from(i8::from_ne_bytes([b])).to_ne_bytes());
            finish(engine, u64::from(wide))
        }
        None => finish(engine, u64::from(0xFFFF_u16)), // WEOF
    }
}
