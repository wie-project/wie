//! Handles `WINSPOOL.DRV` — Windows Print Spooler APIs (string dispatch).
//!
//! Host strategy: pure Rust (zero `unsafe`) with a stateful virtual printer
//! (`"WIE PDF Printer"`) and live printer/job handle tables. Supports two-pass
//! buffer sizing for `EnumPrinters`, `GetDefaultPrinter`, `GetPrinter`,
//! `DocumentProperties` (`DEVMODEA`/`DEVMODEW`), `DeviceCapabilities`, and the
//! `OpenPrinter` -> `StartDocPrinter` -> `StartPagePrinter` -> `WritePrinter`
//! -> `EndPagePrinter` -> `EndDocPrinter` -> `ClosePrinter` spooling lifecycle.

use anyhow::Result;
use foldhash::{HashMap, HashMapExt};

use crate::guest_memory::{read_u16, read_u32, write_bytes, write_u32, write_u64};
use crate::kernel32::{read_ansi_string_from_cpu, read_wide_string_from_cpu};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_INVALID_LEVEL: u32 = 124;

const DEFAULT_PRINTER_NAME: &str = "WIE PDF Printer";
const DEFAULT_DRIVER_NAME: &str = "WIE Virtual PDF Driver";
const DEFAULT_PORT_NAME: &str = "PORTPROMPT:";

const DEVMODEA_SIZE: usize = 156;
const DEVMODEW_SIZE: usize = 220;

#[derive(Debug, Clone)]
struct OpenPrinterRecord {
    name: String,
    active_job_id: Option<u32>,
    spooled_bytes: u64,
    pages: u32,
}

/// Live printer/job handle table for `WINSPOOL.DRV`.
#[derive(Debug)]
pub struct WinspoolState {
    default_printer: String,
    next_handle: u64,
    next_job_id: u32,
    open_printers: HashMap<u64, OpenPrinterRecord>,
}

impl Default for WinspoolState {
    fn default() -> Self {
        Self {
            default_printer: DEFAULT_PRINTER_NAME.into(),
            next_handle: 0x5700_0001,
            next_job_id: 1,
            open_printers: HashMap::new(),
        }
    }
}

crate::soft_dispatch::soft_exports! {
    ("closeprinter", handle_close_printer),
    ("devicecapabilitiesa", handle_device_capabilities_a),
    ("devicecapabilitiesw", handle_device_capabilities_w),
    ("documentpropertiesa", handle_document_properties_a),
    ("documentpropertiesw", handle_document_properties_w),
    ("enddocprinter", handle_end_doc_printer),
    ("endpageprinter", handle_end_page_printer),
    ("enumprintersa", handle_enum_printers_a),
    ("enumprintersw", handle_enum_printers_w),
    ("getdefaultprintera", handle_get_default_printer_a),
    ("getdefaultprinterw", handle_get_default_printer_w),
    ("getprintera", handle_get_printer_a),
    ("getprinterdrivera", handle_get_printer_driver_a),
    ("getprinterdriverw", handle_get_printer_driver_w),
    ("getprinterw", handle_get_printer_w),
    ("isvaliddevmodea", handle_is_valid_devmode_a),
    ("isvaliddevmodew", handle_is_valid_devmode_w),
    ("openprintera", handle_open_printer_a),
    ("openprinterw", handle_open_printer_w),
    ("setdefaultprintera", handle_set_default_printer_a),
    ("setdefaultprinterw", handle_set_default_printer_w),
    ("startdocprintera", handle_start_doc_printer),
    ("startdocprinterw", handle_start_doc_printer),
    ("startpageprinter", handle_start_page_printer),
    ("writeprinter", handle_write_printer),
}

// ── Printer enumeration & default printer ─────────────────────────────────────

fn encode_string(s: &str, wide: bool) -> Vec<u8> {
    if wide {
        s.encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(u16::to_le_bytes)
            .collect()
    } else {
        let mut v = s.as_bytes().to_vec();
        v.push(0);
        v
    }
}

fn fill_printer_info(
    ctx: &mut HandlerContext<'_>,
    level: u32,
    buf_ptr: u64,
    cb_buf: u32,
    needed_ptr: u64,
    returned_ptr: Option<u64>,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let printer_name = ctx.state.winspool().default_printer.clone();
    let name_bytes = encode_string(&printer_name, wide);
    let desc_bytes = encode_string(&format!("{printer_name},{DEFAULT_DRIVER_NAME},"), wide);
    let comment_bytes = encode_string("WIE Virtual Printer", wide);
    let driver_bytes = encode_string(DEFAULT_DRIVER_NAME, wide);
    let port_bytes = encode_string(DEFAULT_PORT_NAME, wide);
    let print_proc_bytes = encode_string("winprint", wide);
    let datatype_bytes = encode_string("RAW", wide);

    let (struct_size, extra_strings): (usize, Vec<&[u8]>) = match level {
        1 => (
            32,
            vec![
                desc_bytes.as_slice(),
                name_bytes.as_slice(),
                comment_bytes.as_slice(),
            ],
        ),
        2 => (
            136,
            vec![
                name_bytes.as_slice(),
                port_bytes.as_slice(),
                driver_bytes.as_slice(),
                comment_bytes.as_slice(),
                print_proc_bytes.as_slice(),
                datatype_bytes.as_slice(),
            ],
        ),
        4 => (24, vec![name_bytes.as_slice()]),
        _ => {
            ctx.state.set_last_error(ERROR_INVALID_LEVEL);
            return ctx.finish(0);
        }
    };

    let str_total: usize = extra_strings.iter().map(|s| s.len()).sum();
    let total_needed = (struct_size + str_total) as u32;
    if needed_ptr != 0 {
        write_u32(&mut *ctx.engine, needed_ptr, total_needed)?;
    }
    if let Some(rp) = returned_ptr {
        write_u32(&mut *ctx.engine, rp, 0)?;
    }
    if buf_ptr == 0 || cb_buf < total_needed {
        ctx.state.set_last_error(ERROR_INSUFFICIENT_BUFFER);
        return ctx.finish(0);
    }

    let mut out = vec![0u8; total_needed as usize];
    let mut cursor = struct_size;
    let mut ptrs = Vec::with_capacity(extra_strings.len());
    for s in &extra_strings {
        out[cursor..cursor + s.len()].copy_from_slice(s);
        ptrs.push(buf_ptr.saturating_add(cursor as u64));
        cursor += s.len();
    }

    match level {
        1 => {
            // PRINTER_INFO_1: Flags@0, pDescription@8, pName@16, pComment@24
            out[0..4].copy_from_slice(&0x0000_0008u32.to_le_bytes()); // PRINTER_ENUM_LOCAL
            out[8..16].copy_from_slice(&ptrs[0].to_le_bytes());
            out[16..24].copy_from_slice(&ptrs[1].to_le_bytes());
            out[24..32].copy_from_slice(&ptrs[2].to_le_bytes());
        }
        2 => {
            // PRINTER_INFO_2 (x64):
            // pServerName@0 (0), pPrinterName@8, pShareName@16 (0), pPortName@24,
            // pDriverName@32, pComment@40, pLocation@48 (0), pDevMode@56 (0),
            // pSepFile@64 (0), pPrintProcessor@72, pDatatype@80, pParameters@88 (0),
            // pSecurityDescriptor@96 (0), Attributes@104 (PRINTER_ATTRIBUTE_LOCAL=0x40)
            out[8..16].copy_from_slice(&ptrs[0].to_le_bytes());
            out[24..32].copy_from_slice(&ptrs[1].to_le_bytes());
            out[32..40].copy_from_slice(&ptrs[2].to_le_bytes());
            out[40..48].copy_from_slice(&ptrs[3].to_le_bytes());
            out[72..80].copy_from_slice(&ptrs[4].to_le_bytes());
            out[80..88].copy_from_slice(&ptrs[5].to_le_bytes());
            out[104..108].copy_from_slice(&0x0000_0040u32.to_le_bytes());
        }
        4 => {
            // PRINTER_INFO_4: pPrinterName@0, pServerName@8 (0), Attributes@16
            out[0..8].copy_from_slice(&ptrs[0].to_le_bytes());
            out[16..20].copy_from_slice(&0x0000_0040u32.to_le_bytes());
        }
        _ => {}
    }

    write_bytes(&mut *ctx.engine, buf_ptr, &out)?;
    if let Some(rp) = returned_ptr {
        write_u32(&mut *ctx.engine, rp, 1)?;
    }
    ctx.finish(1)
}

fn handle_enum_printers_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let level = crate::kernel32::low_u32(ctx.engine.read_r8()?, "EnumPrintersA")?;
    let buf_ptr = ctx.engine.read_r9()?;
    let cb_buf = crate::kernel32::low_u32(arg(&mut *ctx.engine, 4)?, "EnumPrintersA")?;
    let needed_ptr = arg(&mut *ctx.engine, 5)?;
    let returned_ptr = arg(&mut *ctx.engine, 6)?;
    fill_printer_info(
        ctx,
        level,
        buf_ptr,
        cb_buf,
        needed_ptr,
        Some(returned_ptr),
        false,
    )
}

fn handle_enum_printers_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let level = crate::kernel32::low_u32(ctx.engine.read_r8()?, "EnumPrintersW")?;
    let buf_ptr = ctx.engine.read_r9()?;
    let cb_buf = crate::kernel32::low_u32(arg(&mut *ctx.engine, 4)?, "EnumPrintersW")?;
    let needed_ptr = arg(&mut *ctx.engine, 5)?;
    let returned_ptr = arg(&mut *ctx.engine, 6)?;
    fill_printer_info(
        ctx,
        level,
        buf_ptr,
        cb_buf,
        needed_ptr,
        Some(returned_ptr),
        true,
    )
}

fn handle_get_default_printer_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let buf_ptr = ctx.engine.read_rcx()?;
    let pcch = ctx.engine.read_rdx()?;
    if pcch == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let name = ctx.state.winspool().default_printer.clone();
    let bytes = encode_string(&name, false);
    let needed = bytes.len() as u32;
    let cap = read_u32(&mut *ctx.engine, pcch)?;
    write_u32(&mut *ctx.engine, pcch, needed)?;
    if buf_ptr == 0 || cap < needed {
        ctx.state.set_last_error(ERROR_INSUFFICIENT_BUFFER);
        return ctx.finish(0);
    }
    write_bytes(&mut *ctx.engine, buf_ptr, &bytes)?;
    ctx.finish(1)
}

fn handle_get_default_printer_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let buf_ptr = ctx.engine.read_rcx()?;
    let pcch = ctx.engine.read_rdx()?;
    if pcch == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let name = ctx.state.winspool().default_printer.clone();
    let units: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let needed = units.len() as u32;
    let cap = read_u32(&mut *ctx.engine, pcch)?;
    write_u32(&mut *ctx.engine, pcch, needed)?;
    if buf_ptr == 0 || cap < needed {
        ctx.state.set_last_error(ERROR_INSUFFICIENT_BUFFER);
        return ctx.finish(0);
    }
    let raw: Vec<u8> = units.iter().flat_map(|c| c.to_le_bytes()).collect();
    write_bytes(&mut *ctx.engine, buf_ptr, &raw)?;
    ctx.finish(1)
}

fn handle_set_default_printer_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_ptr = ctx.engine.read_rcx()?;
    if name_ptr != 0 {
        let name = read_ansi_string_from_cpu(&mut *ctx.engine, name_ptr, 260)?;
        if !name.is_empty() {
            ctx.state.winspool().default_printer = name;
        }
    }
    ctx.finish(1)
}

fn handle_set_default_printer_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_ptr = ctx.engine.read_rcx()?;
    if name_ptr != 0 {
        let name = read_wide_string_from_cpu(&mut *ctx.engine, name_ptr, 260)?;
        if !name.is_empty() {
            ctx.state.winspool().default_printer = name;
        }
    }
    ctx.finish(1)
}

// ── Printer handles & queries ─────────────────────────────────────────────────

fn open_printer_common(ctx: &mut HandlerContext<'_>, name: String) -> Result<WinApiHandlerResult> {
    let ph_printer = ctx.engine.read_rdx()?;
    if ph_printer == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let ws = ctx.state.winspool();
    let h = ws.next_handle;
    ws.next_handle = h.saturating_add(1);
    let resolved = if name.is_empty() {
        ws.default_printer.clone()
    } else {
        name
    };
    ws.open_printers.insert(
        h,
        OpenPrinterRecord {
            name: resolved,
            active_job_id: None,
            spooled_bytes: 0,
            pages: 0,
        },
    );
    write_u64(&mut *ctx.engine, ph_printer, h)?;
    ctx.finish(1)
}

fn handle_open_printer_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_ptr = ctx.engine.read_rcx()?;
    let name = if name_ptr != 0 {
        read_ansi_string_from_cpu(&mut *ctx.engine, name_ptr, 260)?
    } else {
        String::new()
    };
    open_printer_common(ctx, name)
}

fn handle_open_printer_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_ptr = ctx.engine.read_rcx()?;
    let name = if name_ptr != 0 {
        read_wide_string_from_cpu(&mut *ctx.engine, name_ptr, 260)?
    } else {
        String::new()
    };
    open_printer_common(ctx, name)
}

fn handle_close_printer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let removed = ctx.state.winspool().open_printers.remove(&h).is_some();
    if !removed {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
    }
    ctx.finish(u64::from(removed))
}

fn handle_get_printer_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    if !ctx.state.winspool().open_printers.contains_key(&h) {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    let level = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "GetPrinterA")?;
    let buf_ptr = ctx.engine.read_r8()?;
    let cb_buf = crate::kernel32::low_u32(ctx.engine.read_r9()?, "GetPrinterA")?;
    let needed_ptr = arg(&mut *ctx.engine, 4)?;
    fill_printer_info(ctx, level, buf_ptr, cb_buf, needed_ptr, None, false)
}

fn handle_get_printer_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    if !ctx.state.winspool().open_printers.contains_key(&h) {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    let level = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "GetPrinterW")?;
    let buf_ptr = ctx.engine.read_r8()?;
    let cb_buf = crate::kernel32::low_u32(ctx.engine.read_r9()?, "GetPrinterW")?;
    let needed_ptr = arg(&mut *ctx.engine, 4)?;
    fill_printer_info(ctx, level, buf_ptr, cb_buf, needed_ptr, None, true)
}

fn get_printer_driver_common(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    if !ctx.state.winspool().open_printers.contains_key(&h) {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    let level = crate::kernel32::low_u32(ctx.engine.read_r8()?, "GetPrinterDriver")?;
    let Some((size, name_at)) = driver_info_layout(level) else {
        ctx.state.set_last_error(ERROR_INVALID_LEVEL);
        return ctx.finish(0);
    };
    let buf_ptr = ctx.engine.read_r9()?;
    let cb_buf = crate::kernel32::low_u32(arg(&mut *ctx.engine, 4)?, "GetPrinterDriver")?;
    let needed_ptr = arg(&mut *ctx.engine, 5)?;
    let name_bytes = encode_string(DEFAULT_DRIVER_NAME, wide);
    // The other strings (files, environment) are one shared empty string.
    let empty = encode_string("", wide);
    let total = (size + name_bytes.len() + empty.len()) as u32;
    if needed_ptr != 0 {
        write_u32(&mut *ctx.engine, needed_ptr, total)?;
    }
    if buf_ptr == 0 || cb_buf < total {
        ctx.state.set_last_error(ERROR_INSUFFICIENT_BUFFER);
        return ctx.finish(0);
    }
    let mut out = vec![0u8; total as usize];
    let name_va = buf_ptr.saturating_add(size as u64);
    let empty_va = name_va.saturating_add(name_bytes.len() as u64);
    if level > 1 {
        out[0..4].copy_from_slice(&3_u32.to_le_bytes()); // cVersion: a user-mode driver
        for field in out[name_at..size].chunks_exact_mut(8) {
            field.copy_from_slice(&empty_va.to_le_bytes());
        }
    }
    out[name_at..name_at + 8].copy_from_slice(&name_va.to_le_bytes());
    out[size..size + name_bytes.len()].copy_from_slice(&name_bytes);
    write_bytes(&mut *ctx.engine, buf_ptr, &out)?;
    ctx.finish(1)
}

/// The size of `DRIVER_INFO_<level>` and where its `pName` is. All that follows
/// the name is string pointers.
fn driver_info_layout(level: u32) -> Option<(usize, usize)> {
    match level {
        1 => Some((8, 0)),
        2 => Some((48, 8)),
        3 => Some((80, 8)),
        _ => None,
    }
}

fn handle_get_printer_driver_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_printer_driver_common(ctx, false)
}

fn handle_get_printer_driver_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_printer_driver_common(ctx, true)
}

// ── DEVMODE & DeviceCapabilities ──────────────────────────────────────────────

fn build_devmode_a(name: &str) -> [u8; DEVMODEA_SIZE] {
    let mut dm = [0u8; DEVMODEA_SIZE];
    let n = name.as_bytes();
    let take = n.len().min(31);
    dm[..take].copy_from_slice(&n[..take]);
    dm[32..34].copy_from_slice(&0x0401u16.to_le_bytes()); // dmSpecVersion
    dm[34..36].copy_from_slice(&0x0100u16.to_le_bytes()); // dmDriverVersion
    dm[36..38].copy_from_slice(&(DEVMODEA_SIZE as u16).to_le_bytes()); // dmSize
    dm[40..44].copy_from_slice(&0x0000_3F03u32.to_le_bytes()); // dmFields
    dm[44..46].copy_from_slice(&1i16.to_le_bytes()); // DMORIENT_PORTRAIT
    dm[46..48].copy_from_slice(&1i16.to_le_bytes()); // DMPAPER_LETTER
    dm[48..50].copy_from_slice(&2794i16.to_le_bytes()); // 279.4 mm
    dm[50..52].copy_from_slice(&2159i16.to_le_bytes()); // 215.9 mm
    dm[52..54].copy_from_slice(&100i16.to_le_bytes()); // dmScale
    dm[54..56].copy_from_slice(&1i16.to_le_bytes()); // dmCopies
    dm[58..60].copy_from_slice(&600i16.to_le_bytes()); // dmPrintQuality (600 DPI)
    dm[60..62].copy_from_slice(&2i16.to_le_bytes()); // DMCOLOR_COLOR
    dm[62..64].copy_from_slice(&1i16.to_le_bytes()); // DMDUP_SIMPLEX
    dm[64..66].copy_from_slice(&600i16.to_le_bytes()); // dmYResolution
    dm
}

fn build_devmode_w(name: &str) -> [u8; DEVMODEW_SIZE] {
    let mut dm = [0u8; DEVMODEW_SIZE];
    for (i, ch) in name.encode_utf16().take(31).enumerate() {
        dm[i * 2..i * 2 + 2].copy_from_slice(&ch.to_le_bytes());
    }
    dm[64..66].copy_from_slice(&0x0401u16.to_le_bytes());
    dm[66..68].copy_from_slice(&0x0100u16.to_le_bytes());
    dm[68..70].copy_from_slice(&(DEVMODEW_SIZE as u16).to_le_bytes());
    dm[72..76].copy_from_slice(&0x0000_3F03u32.to_le_bytes());
    dm[76..78].copy_from_slice(&1i16.to_le_bytes());
    dm[78..80].copy_from_slice(&1i16.to_le_bytes());
    dm[80..82].copy_from_slice(&2794i16.to_le_bytes());
    dm[82..84].copy_from_slice(&2159i16.to_le_bytes());
    dm[84..86].copy_from_slice(&100i16.to_le_bytes());
    dm[86..88].copy_from_slice(&1i16.to_le_bytes());
    dm[90..92].copy_from_slice(&600i16.to_le_bytes());
    dm[92..94].copy_from_slice(&2i16.to_le_bytes());
    dm[94..96].copy_from_slice(&1i16.to_le_bytes());
    dm[96..98].copy_from_slice(&600i16.to_le_bytes());
    dm
}

/// `LONG DocumentPropertiesA/W(HWND hWnd, HANDLE hPrinter, LPTSTR pDeviceName, PDEVMODE pDevModeOutput, PDEVMODE pDevModeInput, DWORD fMode)`
fn handle_document_properties_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let dm_out = ctx.engine.read_r9()?;
    let mode = crate::kernel32::low_u32(arg(&mut *ctx.engine, 5)?, "DocumentPropertiesA")?;
    if mode == 0 {
        return ctx.finish(DEVMODEA_SIZE as u64);
    }
    if (mode & 2) != 0 && dm_out != 0 {
        let name = ctx.state.winspool().default_printer.clone();
        let dm = build_devmode_a(&name);
        write_bytes(&mut *ctx.engine, dm_out, &dm)?;
    }
    ctx.finish(1) // IDOK
}

fn handle_document_properties_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let dm_out = ctx.engine.read_r9()?;
    let mode = crate::kernel32::low_u32(arg(&mut *ctx.engine, 5)?, "DocumentPropertiesW")?;
    if mode == 0 {
        return ctx.finish(DEVMODEW_SIZE as u64);
    }
    if (mode & 2) != 0 && dm_out != 0 {
        let name = ctx.state.winspool().default_printer.clone();
        let dm = build_devmode_w(&name);
        write_bytes(&mut *ctx.engine, dm_out, &dm)?;
    }
    ctx.finish(1) // IDOK
}

fn device_capabilities_common(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let cap = (ctx.engine.read_r8()? & 0xFFFF) as u16;
    let out_ptr = ctx.engine.read_r9()?;
    match cap {
        2 => {
            // DC_PAPERS: Letter (1), A4 (9)
            if out_ptr != 0 {
                write_bytes(&mut *ctx.engine, out_ptr, &[1, 0, 9, 0])?;
            }
            ctx.finish(2)
        }
        3 => {
            // DC_PAPERSIZE: two POINTs in tenths of mm
            if out_ptr != 0 {
                let mut raw = [0u8; 16];
                raw[0..4].copy_from_slice(&2159i32.to_le_bytes());
                raw[4..8].copy_from_slice(&2794i32.to_le_bytes());
                raw[8..12].copy_from_slice(&2100i32.to_le_bytes());
                raw[12..16].copy_from_slice(&2970i32.to_le_bytes());
                write_bytes(&mut *ctx.engine, out_ptr, &raw)?;
            }
            ctx.finish(2)
        }
        7 => ctx.finish(1),  // DC_DUPLEX
        10 => ctx.finish(1), // DC_VERSION
        11 => ctx.finish(1), // DC_DRIVER
        16 => {
            // DC_PAPERNAMES: 64 chars per entry
            if out_ptr != 0 {
                let stride = if wide { 128 } else { 64 };
                let mut raw = vec![0u8; stride * 2];
                for (idx, label) in ["Letter", "A4"].iter().enumerate() {
                    let enc = encode_string(label, wide);
                    let base = idx * stride;
                    let take = enc.len().min(stride);
                    raw[base..base + take].copy_from_slice(&enc[..take]);
                }
                write_bytes(&mut *ctx.engine, out_ptr, &raw)?;
            }
            ctx.finish(2)
        }
        18 => ctx.finish(999), // DC_COPIES
        32 => ctx.finish(1),   // DC_COLORDEVICE
        _ => ctx.finish(0),
    }
}

fn handle_device_capabilities_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    device_capabilities_common(ctx, false)
}

fn handle_device_capabilities_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    device_capabilities_common(ctx, true)
}

/// `BOOL IsValidDevmodeW(PDEVMODEW pDevmode, size_t DevmodeSize)`
fn handle_is_valid_devmode_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ptr = ctx.engine.read_rcx()?;
    let sz = ctx.engine.read_rdx()?;
    if ptr == 0 || sz < 72 {
        return ctx.finish(0);
    }
    let dm_size = read_u16(&mut *ctx.engine, ptr + 68)?;
    let dm_extra = read_u16(&mut *ctx.engine, ptr + 70)?;
    let valid = dm_size >= 72 && u64::from(dm_size).saturating_add(u64::from(dm_extra)) <= sz;
    ctx.finish(u64::from(valid))
}

/// `BOOL IsValidDevmodeA(PDEVMODEA pDevmode, size_t DevmodeSize)`
fn handle_is_valid_devmode_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ptr = ctx.engine.read_rcx()?;
    let sz = ctx.engine.read_rdx()?;
    if ptr == 0 || sz < 40 {
        return ctx.finish(0);
    }
    let dm_size = read_u16(&mut *ctx.engine, ptr + 36)?;
    let dm_extra = read_u16(&mut *ctx.engine, ptr + 38)?;
    let valid = dm_size >= 40 && u64::from(dm_size).saturating_add(u64::from(dm_extra)) <= sz;
    ctx.finish(u64::from(valid))
}

// ── Spooling lifecycle ────────────────────────────────────────────────────────

fn handle_start_doc_printer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let ws = ctx.state.winspool();
    let job_id = ws.next_job_id;
    let Some(rec) = ws.open_printers.get_mut(&h) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let _ = &rec.name;
    ws.next_job_id = job_id.saturating_add(1);
    rec.active_job_id = Some(job_id);
    rec.spooled_bytes = 0;
    rec.pages = 0;
    ctx.finish(u64::from(job_id))
}

fn handle_start_page_printer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let Some(rec) = ctx.state.winspool().open_printers.get_mut(&h) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    rec.pages = rec.pages.saturating_add(1);
    ctx.finish(1)
}

fn handle_write_printer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let cb_buf = crate::kernel32::low_u32(ctx.engine.read_r8()?, "WritePrinter")?;
    let written_ptr = ctx.engine.read_r9()?;
    let Some(rec) = ctx.state.winspool().open_printers.get_mut(&h) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    rec.spooled_bytes = rec.spooled_bytes.saturating_add(u64::from(cb_buf));
    if written_ptr != 0 {
        write_u32(&mut *ctx.engine, written_ptr, cb_buf)?;
    }
    ctx.finish(1)
}

fn handle_end_page_printer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    if !ctx.state.winspool().open_printers.contains_key(&h) {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    ctx.finish(1)
}

fn handle_end_doc_printer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let h = ctx.engine.read_rcx()?;
    let Some(rec) = ctx.state.winspool().open_printers.get_mut(&h) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    rec.active_job_id = None;
    ctx.finish(1)
}
