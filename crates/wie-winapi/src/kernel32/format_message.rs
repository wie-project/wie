//! `FormatMessageA/W`: message text with `%1`-style inserts, from the caller's
//! string or from the texts of the Win32 errors.

use super::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, HandlerContext, PATH_ARG_MAX, Result,
    WinApiHandlerResult, read_u64, write_guest_u64,
};
use crate::guest_string::{encode_cp1252, read_ansi_lossy, read_utf16_lossy};
use crate::win64_args::arg;

const FORMAT_MESSAGE_ALLOCATE_BUFFER: u64 = 0x100;
const FORMAT_MESSAGE_IGNORE_INSERTS: u64 = 0x200;
const FORMAT_MESSAGE_FROM_STRING: u64 = 0x400;
const FORMAT_MESSAGE_FROM_SYSTEM: u64 = 0x1000;
const FORMAT_MESSAGE_MAX_WIDTH_MASK: u64 = 0xFF;
/// `ERROR_MR_MID_NOT_FOUND`.
const ERROR_MR_MID_NOT_FOUND: u32 = 317;
/// Windows formats at most 64K bytes, so a hostile width stops there too.
const MESSAGE_MAX: usize = 0x1_0000;

/// The texts Windows has for the errors WIE's handlers set most.
///
/// shortcut: no `HRESULT` and few rare codes; add rows when a program shows an
/// error without a text.
const SYSTEM_MESSAGES: &[(u32, &str)] = &[
    (0, "The operation completed successfully."),
    (1, "Incorrect function."),
    (2, "The system cannot find the file specified."),
    (3, "The system cannot find the path specified."),
    (4, "The system cannot open the file."),
    (5, "Access is denied."),
    (6, "The handle is invalid."),
    (
        8,
        "Not enough memory resources are available to process this command.",
    ),
    (
        11,
        "An attempt was made to load a program with an incorrect format.",
    ),
    (13, "The data is invalid."),
    (
        14,
        "Not enough memory resources are available to complete this operation.",
    ),
    (15, "The system cannot find the drive specified."),
    (16, "The directory cannot be removed."),
    (
        17,
        "The system cannot move the file to a different disk drive.",
    ),
    (18, "There are no more files."),
    (19, "The media is write protected."),
    (21, "The device is not ready."),
    (
        32,
        "The process cannot access the file because it is being used by another process.",
    ),
    (
        33,
        "The process cannot access the file because another process has locked a portion of the file.",
    ),
    (38, "Reached the end of the file."),
    (50, "The request is not supported."),
    (53, "The network path was not found."),
    (80, "The file exists."),
    (87, "The parameter is incorrect."),
    (109, "The pipe has been ended."),
    (110, "The system cannot open the device or file specified."),
    (112, "There is not enough space on the disk."),
    (120, "This function is not supported on this system."),
    (122, "The data area passed to a system call is too small."),
    (
        123,
        "The filename, directory name, or volume label syntax is incorrect.",
    ),
    (126, "The specified module could not be found."),
    (127, "The specified procedure could not be found."),
    (145, "The directory is not empty."),
    (161, "The specified path is invalid."),
    (183, "Cannot create a file when that file already exists."),
    (193, "%1 is not a valid Win32 application."),
    (
        203,
        "The system could not find the environment option that was entered.",
    ),
    (206, "The filename or extension is too long."),
    (231, "All pipe instances are busy."),
    (232, "The pipe is being closed."),
    (234, "More data is available."),
    (258, "The wait operation timed out."),
    (259, "No more data is available."),
    (267, "The directory name is invalid."),
    (
        995,
        "The I/O operation has been aborted because of either a thread exit or an application request.",
    ),
    (997, "Overlapped I/O operation is in progress."),
    (998, "Invalid access to memory location."),
    (
        1008,
        "An attempt was made to reference a token that does not exist.",
    ),
    (
        1114,
        "A dynamic link library (DLL) initialization routine failed.",
    ),
    (
        1155,
        "No application is associated with the specified file for this operation.",
    ),
    (1168, "Element not found."),
    (1223, "The operation was canceled by the user."),
    (1314, "A required privilege is not held by the client."),
    (1400, "Invalid window handle."),
    (
        1460,
        "This operation returned because the timeout period expired.",
    ),
    (1722, "The RPC server is unavailable."),
    (
        10048,
        "Only one usage of each socket address (protocol/network address/port) is normally permitted.",
    ),
    (
        10054,
        "An existing connection was forcibly closed by the remote host.",
    ),
    (
        10060,
        "A connection attempt failed because the connected party did not properly respond after a period of time, or established connection failed because connected host has failed to respond.",
    ),
    (
        10061,
        "No connection could be made because the target machine actively refused it.",
    ),
    (11001, "No such host is known."),
];

/// One piece of a message.
#[derive(Debug, PartialEq, Eq)]
enum Piece<'a> {
    Text(&'a str),
    /// `%n` with the `printf` conversion after it, `s` when there is none.
    Insert(u64, &'a str),
}

/// Cut `text` into its pieces, with the escapes and the line ends resolved.
fn parse(text: &str, inserts: bool, width: u64) -> Vec<Piece<'_>> {
    let mut pieces = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(['%', '\r', '\n']) {
        let (before, special) = rest.split_at_checked(at).unwrap_or((rest, ""));
        pieces.push(Piece::Text(before));
        if let Some(after) = special
            .strip_prefix("\r\n")
            .or_else(|| special.strip_prefix(['\r', '\n']))
        {
            // With a width the line ends of the text are only white space.
            // shortcut: such a message is not wrapped at the width, do it when
            // a program shows one that is too wide.
            pieces.push(Piece::Text(if width == 0 { "\r\n" } else { " " }));
            rest = after;
            continue;
        }
        let after = special.strip_prefix('%').unwrap_or(special);
        let Some(next) = after.chars().next() else {
            pieces.push(Piece::Text("%"));
            return pieces;
        };
        rest = after.get(next.len_utf8()..).unwrap_or("");
        match next {
            '0' => return pieces,
            '1'..='9' if inserts => {
                let digits = after.bytes().take(2).take_while(u8::is_ascii_digit).count();
                let (number, tail) = after.split_at_checked(digits).unwrap_or(("", after));
                let spec = tail.strip_prefix('!').and_then(|tail| tail.split_once('!'));
                let (spec, tail) = spec.unwrap_or(("s", tail));
                pieces.push(Piece::Insert(number.parse().unwrap_or(1), spec));
                rest = tail;
            }
            '1'..='9' => {
                pieces.push(Piece::Text("%"));
                rest = after;
            }
            'n' => pieces.push(Piece::Text("\r\n")),
            'r' => pieces.push(Piece::Text("\r")),
            't' => pieces.push(Piece::Text("\t")),
            'b' | ' ' => pieces.push(Piece::Text(" ")),
            _ => pieces.push(Piece::Text(after.get(..next.len_utf8()).unwrap_or(""))),
        }
    }
    pieces.push(Piece::Text(rest));
    pieces
}

/// Format one printf conversion, `spec` being what follows its `%`. `next`
/// answers the arguments in order.
pub(crate) fn format_insert(
    engine: &mut dyn wie_cpu::CpuEngine,
    spec: &str,
    mut next: impl FnMut(&mut dyn wie_cpu::CpuEngine) -> Result<u64>,
    wide: bool,
) -> Result<String> {
    let flags = spec
        .bytes()
        .take_while(|byte| b"-+ #0".contains(byte))
        .count();
    let (flags, rest) = spec.split_at_checked(flags).unwrap_or(("", spec));
    let mut number = |rest: &mut &str| -> Result<Option<usize>> {
        if let Some(tail) = rest.strip_prefix('*') {
            *rest = tail;
            return Ok(usize::try_from(next(engine)? & 0xFFFF_FFFF).ok());
        }
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let (text, tail) = rest.split_at_checked(digits).unwrap_or(("", rest));
        *rest = tail;
        Ok(text.parse().ok())
    };
    let mut rest = rest;
    let width = number(&mut rest)?.unwrap_or(0).min(MESSAGE_MAX);
    let precision = match rest.strip_prefix('.') {
        Some(tail) => {
            rest = tail;
            Some(number(&mut rest)?.unwrap_or(0).min(MESSAGE_MAX))
        }
        None => None,
    };
    let size =
        rest.trim_end_matches(|kind: char| kind.is_ascii_alphabetic() && !"hlwIL".contains(kind));
    let kind = rest.chars().last().unwrap_or('s');
    let value = next(engine)?;
    let long = size.contains("I64") || size.contains("ll") || size == "I";
    let low = value & 0xFFFF_FFFF;
    // Of text: the capital is the other width than the function's.
    let wide = match size {
        "h" => false,
        "l" | "w" => true,
        _ => wide == matches!(kind, 's' | 'c'),
    };
    let prefix = |text| if flags.contains('#') { text } else { "" };
    let (sign, body) = match kind {
        's' | 'S' => {
            let mut text = match (value, wide) {
                (0, _) => "(null)".to_owned(),
                (_, true) => read_utf16_lossy(engine, value, PATH_ARG_MAX)?,
                (_, false) => read_ansi_lossy(engine, value, PATH_ARG_MAX)?,
            };
            if let Some(precision) = precision {
                text = text.chars().take(precision).collect();
            }
            ("", text)
        }
        'c' | 'C' => {
            let mask = if wide { 0xFFFF } else { 0xFF };
            let unit = u16::try_from(value & mask).unwrap_or(0);
            ("", String::from_utf16_lossy(&[unit]))
        }
        'd' | 'i' => {
            let number = if long {
                i64::from_ne_bytes(value.to_ne_bytes())
            } else {
                let low = u32::try_from(low).unwrap_or(0);
                i64::from(i32::from_ne_bytes(low.to_ne_bytes()))
            };
            let sign = match number {
                ..0 => "-",
                _ if flags.contains('+') => "+",
                _ => "",
            };
            (sign, number.unsigned_abs().to_string())
        }
        'x' => (
            prefix("0x"),
            format!("{:x}", if long { value } else { low }),
        ),
        'X' => (
            prefix("0X"),
            format!("{:X}", if long { value } else { low }),
        ),
        'p' => ("", format!("{value:016X}")),
        _ => ("", (if long { value } else { low }).to_string()),
    };
    let numeric = !matches!(kind, 's' | 'S' | 'c' | 'C');
    let body = match precision {
        Some(precision) if numeric => format!("{body:0>precision$}"),
        _ => body,
    };
    let inner = width.saturating_sub(sign.len());
    Ok(if flags.contains('-') {
        format!("{sign}{body:<inner$}")
    } else if flags.contains('0') && numeric && precision.is_none() {
        format!("{sign}{body:0>inner$}")
    } else {
        format!("{:>width$}", format!("{sign}{body}"))
    })
}

/// Handles `KERNEL32.dll!FormatMessageA`.
pub fn handle_format_message_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    format_message(ctx, false)
}

/// Handles `KERNEL32.dll!FormatMessageW`.
pub fn handle_format_message_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    format_message(ctx, true)
}

/// `DWORD FormatMessage(DWORD Flags, LPCVOID Source, DWORD MessageId, DWORD
/// LanguageId, LPTSTR Buffer, DWORD Size, va_list *Arguments)`.
fn format_message(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    /// `FORMAT_MESSAGE_ARGUMENT_ARRAY`.
    const ARGUMENT_ARRAY: u64 = 0x2000;
    let engine = &mut *ctx.engine;
    let flags = engine.read_rcx()?;
    let source = engine.read_rdx()?;
    let id = u32::try_from(engine.read_r8()? & 0xFFFF_FFFF).unwrap_or(0);
    let buffer = arg(engine, 4)?;
    let size = usize::try_from(arg(engine, 5)? & 0xFFFF_FFFF).unwrap_or(0);
    let arguments = arg(engine, 6)?;
    if buffer == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }

    let text = if flags & FORMAT_MESSAGE_FROM_STRING != 0 {
        if wide {
            read_utf16_lossy(engine, source, MESSAGE_MAX)?
        } else {
            read_ansi_lossy(engine, source, MESSAGE_MAX)?
        }
    } else {
        // An HRESULT made of a Win32 error has that error's text.
        let code = if id >> 16 == 0x8007 { id & 0xFFFF } else { id };
        let found = SYSTEM_MESSAGES
            .binary_search_by_key(&code, |(code, _)| *code)
            .ok()
            .and_then(|at| SYSTEM_MESSAGES.get(at))
            .filter(|_| flags & FORMAT_MESSAGE_FROM_SYSTEM != 0);
        let Some((_, text)) = found else {
            tracing::debug!(flags, id, "FormatMessage: no such message");
            ctx.state.set_last_error(ERROR_MR_MID_NOT_FOUND);
            return ctx.finish(0);
        };
        format!("{text}\r\n")
    };

    let inserts = flags & FORMAT_MESSAGE_IGNORE_INSERTS == 0;
    // Both forms are 8-byte slots; without the flag there is a pointer between.
    let slots = if arguments == 0 || flags & ARGUMENT_ARRAY != 0 {
        arguments
    } else {
        read_u64(engine, arguments)?
    };
    let mut message = String::new();
    for piece in parse(&text, inserts, flags & FORMAT_MESSAGE_MAX_WIDTH_MASK) {
        match piece {
            Piece::Text(text) => message.push_str(text),
            Piece::Insert(_, _) if slots == 0 => {
                ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
                return ctx.finish(0);
            }
            Piece::Insert(index, spec) => {
                let mut at = slots.wrapping_add(index.wrapping_sub(1).wrapping_mul(8));
                let next = |engine: &mut dyn wie_cpu::CpuEngine| {
                    let value = read_u64(engine, at);
                    at = at.wrapping_add(8);
                    value
                };
                message.push_str(&format_insert(engine, spec, next, wide)?);
            }
        }
        if message.len() > MESSAGE_MAX {
            ctx.state.set_last_error(ERROR_INSUFFICIENT_BUFFER);
            return ctx.finish(0);
        }
    }

    let (mut bytes, unit) = if wide {
        let units: Vec<u16> = message.encode_utf16().collect();
        (crate::guest_string::utf16_units_to_le(&units), 2)
    } else {
        (encode_cp1252(&message), 1)
    };
    let length = bytes.len() / unit;
    bytes.extend(std::iter::repeat_n(0_u8, unit));
    let target = if flags & FORMAT_MESSAGE_ALLOCATE_BUFFER != 0 {
        let wanted = bytes.len().max(size.saturating_mul(unit));
        let wanted = u64::try_from(wanted).unwrap_or(u64::MAX);
        let block = super::misc::allocate_fake_heap_block(engine, &ctx.heap, wanted);
        write_guest_u64(engine, buffer, block)?;
        if block == 0 {
            ctx.state.set_last_error(super::ERROR_NOT_ENOUGH_MEMORY);
            return ctx.finish(0);
        }
        block
    } else if length >= size {
        ctx.state.set_last_error(ERROR_INSUFFICIENT_BUFFER);
        return ctx.finish(0);
    } else {
        buffer
    };
    engine.mem_write(target, &bytes)?;
    ctx.finish(u64::try_from(length).unwrap_or(0))
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use wie_cpu::CpuEngine as _;

    /// Format `text` with `slots` and return the message.
    fn format(text: &str, slots: &[u64], extra: u64) -> Option<String> {
        const SOURCE: u64 = 0x5000;
        const BUFFER: u64 = 0x5800;
        const SLOTS: u64 = 0x6000;
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let mut units: Vec<u16> = text.encode_utf16().collect();
        units.push(0);
        let bytes = crate::guest_string::utf16_units_to_le(&units);
        engine.mem_write(SOURCE, &bytes).expect("source");
        engine.mem_write(0x6100, b"narrow\0").expect("narrow");
        for (at, slot) in slots.iter().enumerate() {
            let at = SLOTS + 8 * u64::try_from(at).expect("slot");
            engine.mem_write(at, &slot.to_le_bytes()).expect("slot");
        }
        let rsp = engine.read_rsp().expect("rsp");
        for (at, value) in [(0x28, BUFFER), (0x30, 64), (0x38, SLOTS)] {
            engine
                .mem_write(rsp + at, &value.to_le_bytes())
                .expect("stack argument");
        }
        engine.write_rcx(0x2000 | extra).expect("rcx");
        engine.write_rdx(SOURCE).expect("rdx");
        engine
            .write_r8(slots.first().copied().unwrap_or(0))
            .expect("r8");
        let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
        let length = handle_format_message_w(&mut ctx)
            .expect("FormatMessageW")
            .return_value;
        let message = read_utf16_lossy(&mut engine, BUFFER, 64).expect("message");
        (length != 0).then(|| {
            assert_eq!(
                message.encode_utf16().count(),
                usize::try_from(length).expect("length")
            );
            message
        })
    }

    #[test]
    fn a_string_takes_its_inserts_in_any_order_and_form() {
        let from = FORMAT_MESSAGE_FROM_STRING;
        let text = |text, slots: &[u64]| format(text, slots, from).expect("a message");
        assert_eq!(text("a %2!S! %1!3d!|%n", &[7, 0x6100]), "a narrow   7|\r\n");
        assert_eq!(text("%1!-4u!|%1!04x!%%", &[10]), "10  |000a%");
        assert_eq!(text("%1!d! %1!u!", &[0xFFFF_FFFF]), "-1 4294967295");
        assert_eq!(text("%1!*.*hs!|", &[5, 3, 0x6100]), "  nar|");
        assert_eq!(text("one\ntwo%0 three", &[]), "one\r\ntwo");
        assert_eq!(
            format("%1 and %", &[], from | FORMAT_MESSAGE_IGNORE_INSERTS).as_deref(),
            Some("%1 and %")
        );
        // 64 units with the NUL is what the buffer takes.
        assert!(format(&"x".repeat(63), &[], from).is_some());
        assert_eq!(format(&"x".repeat(64), &[], from), None);
    }

    #[test]
    fn system_messages_are_found_by_error_and_by_hresult() {
        assert!(SYSTEM_MESSAGES.is_sorted_by_key(|(code, _)| *code));
        let from = FORMAT_MESSAGE_FROM_SYSTEM;
        let denied = Some("Access is denied.\r\n");
        assert_eq!(format("", &[5], from).as_deref(), denied);
        assert_eq!(format("", &[0x8007_0005], from).as_deref(), denied);
        assert_eq!(format("", &[0x7777], from), None);
    }
}
