//! Handles `localspl.dll` — the local print provider that sits behind the
//! spooler (all 63 Wine 11.0 exports, string dispatch).
//!
//! Host strategy: pure Rust (zero `unsafe`) over a stateful virtual provider —
//! spooler / printer / print-processor handle tables, the form / port / monitor
//! inventory, and per-printer key-value data. Enumeration and the directory
//! queries use the Win32 two-pass buffer contract (`ERROR_INSUFFICIENT_BUFFER`
//! plus the required size on the probe call), and every function reports BOOL
//! semantics: nonzero on success, `0` with `GetLastError` describing the
//! failure.
//!
//! ABI note: these exports are the provider half of the Win32 spooler surface
//! and their arguments are read positionally from the Win64 slots. Where an
//! export mirrors a documented Win32 call (`SplEnumPrinters`,
//! `SplGetPrinterData`, `SplEnumPorts`, …) the argument order is that call's;
//! where it takes a provider handle (`SplCreateSpooler`, `SplOpenPrinter`, …)
//! the handle is the first argument, as `localspl.spec` has it. Name arguments
//! that different provider revisions pack into different slots are resolved
//! against the store they address (see [`existing_among`]) rather than trusting
//! one position.
//!
//! An export whose published arguments would make it *invent* an object the
//! guest then prints to — printer creation, driver installation — says so
//! instead: it fails with `ERROR_NOT_SUPPORTED`. A guest that installs a
//! printer gets an honest failure, not a handle to a device that never renders.
//!
//! The whole surface is wide-character (`localspl` has no `*A` export), so only
//! the wide guest-string reader is imported.

use std::collections::hash_map::Entry;

use anyhow::Result;
use foldhash::{HashMap, HashMapExt};

use crate::guest_memory::{read_bytes, read_u32, read_u64, write_bytes, write_u32, write_u64};
use crate::kernel32::{low_u32, read_wide_string_from_cpu};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_NOT_SUPPORTED: u32 = 50;
const ERROR_FILE_EXISTS: u32 = 80;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_INVALID_LEVEL: u32 = 124;
const ERROR_MORE_DATA: u32 = 234;
const ERROR_NO_MORE_ITEMS: u32 = 259;
const ERROR_UNKNOWN_PRINT_PROCESSOR: u32 = 1905;
const ERROR_UNKNOWN_PRINT_MONITOR: u32 = 3000;

/// Where WIE keeps the x64 spool driver tree. Both the driver-directory and the
/// print-processor-directory queries answer with it: WIE's virtual provider
/// installs no driver or processor binary, so the directory exists as an answer,
/// not as content.
const SPOOL_DRIVER_DIR: &str = r"C:\Windows\System32\spool\drivers\x64";

/// Mirrors `winspool::DEFAULT_PRINTER_NAME`: the two DLLs front the same virtual
/// printer, so a guest that enumerates through either sees one device.
const DEFAULT_PRINTER_NAME: &str = "WIE PDF Printer";
const DEFAULT_DRIVER_NAME: &str = "WIE Virtual PDF Driver";
const DEFAULT_PORT_NAME: &str = "PORTPROMPT:";
const DEFAULT_PRINT_PROCESSOR: &str = "winprint";
const DEFAULT_DATATYPE: &str = "RAW";
const LOCAL_PORT_MONITOR: &str = "Local Port";

/// Form imagery in thousandths of a millimetre (the unit `FORM_INFO_1` uses);
/// the margin is the 0.25 mm unprintable border reported for both seeded sizes.
const FORM_LETTER_WIDTH: u32 = 215_900;
const FORM_LETTER_HEIGHT: u32 = 279_400;
const FORM_A4_WIDTH: u32 = 210_000;
const FORM_A4_HEIGHT: u32 = 297_000;
const FORM_MARGIN: u32 = 250;

/// `PRINTER_ENUM_LOCAL` — what `PRINTER_INFO_1` reports for the provider's
/// virtual printer.
const PRINTER_ENUM_LOCAL: u32 = 0x0000_0008;

/// `PRINTER_ATTRIBUTE_LOCAL` — reported by `PRINTER_INFO_2`/`PRINTER_INFO_4`.
const PRINTER_ATTRIBUTE_LOCAL: u32 = 0x0000_0040;

/// Upper bound on one stored printer-data value. The buffer a caller asks about
/// is sized by the guest, so an unbounded `cbData` would let one call pin host
/// memory.
const MAX_PRINTER_DATA: u32 = 64 * 1024;

/// Upper bound on the provider table `InitializePrintProvidor` zero-fills.
const MAX_PROVIDOR_TABLE: u32 = 1024;

/// Longest printer / value / form name the provider echoes back.
const MAX_NAME_CHARS: usize = 260;

/// One spooler instance (`SplCreateSpooler`), named by the print server it
/// fronts. The server name is what `PRINTER_INFO_2.pServerName` reports for a
/// printer opened through it.
#[derive(Debug, Clone)]
struct SpoolerRecord {
    server: String,
}

/// One printer handle (`SplOpenPrinter`).
#[derive(Debug, Clone)]
struct OpenPrinterRecord {
    name: String,
    server: String,
}

/// One entry of the provider's form inventory.
#[derive(Debug, Clone)]
struct FormRecord {
    name: String,
    flags: u32,
    width: u32,
    height: u32,
}

/// One printer-data value, stored with the type tag the caller handed us.
#[derive(Debug, Clone)]
struct PrinterValue {
    name: String,
    value_type: u32,
    data: Vec<u8>,
}

/// Virtual local print provider state.
///
/// Holds the live handle tables (`SplCreateSpooler` / `SplOpenPrinter` /
/// `OpenPrintProcessor` and their close/delete partners), the form / port /
/// monitor inventories, and printer data keyed by `(printer, key)` — the shape
/// `SplSetPrinterDataEx` / `SplEnumPrinterDataEx` / `SplEnumPrinterKey` address.
#[derive(Debug)]
pub struct LocalSplState {
    /// The provider name `InitializePrintProvidor` registered. Reused as the
    /// print-server name for a spooler created without one, so a guest that
    /// initialized the provider sees its own name in `PRINTER_INFO_2`.
    provider_name: Option<String>,
    next_spooler: u64,
    next_printer: u64,
    next_processor: u64,
    spoolers: HashMap<u64, SpoolerRecord>,
    open_printers: HashMap<u64, OpenPrinterRecord>,
    /// Print-processor handle → the processor's published name.
    print_processors: HashMap<u64, String>,
    /// Form inventory, keyed by folded name (form names are case-insensitive).
    forms: HashMap<String, FormRecord>,
    /// Port inventory, keyed by folded name.
    ports: HashMap<String, String>,
    /// Monitor inventory, keyed by folded name.
    monitors: HashMap<String, String>,
    /// Installed print processors, folded name → the name as the caller spelled
    /// it. The module path is accepted and not kept: it names a binary WIE never
    /// loads.
    installed_processors: HashMap<String, String>,
    /// Supported datatypes.
    datatypes: Vec<String>,
    /// `(printer, folded key path)` → folded value name → value.
    printer_data: HashMap<(String, String), HashMap<String, PrinterValue>>,
}

impl Default for LocalSplState {
    fn default() -> Self {
        let mut forms = HashMap::new();
        for form in [
            FormRecord {
                name: "Letter".into(),
                flags: 0,
                width: FORM_LETTER_WIDTH,
                height: FORM_LETTER_HEIGHT,
            },
            FormRecord {
                name: "A4".into(),
                flags: 0,
                width: FORM_A4_WIDTH,
                height: FORM_A4_HEIGHT,
            },
        ] {
            forms.insert(fold(&form.name), form);
        }

        let mut ports = HashMap::new();
        for name in [DEFAULT_PORT_NAME, "LPT1:"] {
            ports.insert(fold(name), name.to_owned());
        }

        let mut monitors = HashMap::new();
        for name in [LOCAL_PORT_MONITOR, "WIE Port Monitor"] {
            monitors.insert(fold(name), name.to_owned());
        }

        let mut installed_processors = HashMap::new();
        installed_processors.insert(
            fold(DEFAULT_PRINT_PROCESSOR),
            DEFAULT_PRINT_PROCESSOR.to_owned(),
        );

        Self {
            provider_name: None,
            next_spooler: 0x4C53_0001,
            next_printer: 0x4C50_0001,
            next_processor: 0x4C50_9001,
            spoolers: HashMap::new(),
            open_printers: HashMap::new(),
            print_processors: HashMap::new(),
            forms,
            ports,
            monitors,
            installed_processors,
            datatypes: vec![DEFAULT_DATATYPE.to_owned(), "EMF".to_owned()],
            printer_data: HashMap::new(),
        }
    }
}

crate::soft_dispatch::soft_exports! {
    ("closeprintprocessor", handle_close_print_processor),
    ("controlprintprocessor", handle_control_print_processor),
    ("enumprintprocessordatatypesw", handle_enum_print_processor_datatypes),
    ("getprintprocessorcapabilities", handle_get_print_processor_capabilities),
    ("initializeprintmonitor", handle_initialize_print_monitor),
    ("initializeprintprovidor", handle_initialize_print_providor),
    ("openprintprocessor", handle_open_print_processor),
    ("printdocumentonprintprocessor", handle_print_document_on_print_processor),
    ("printproclogevent", handle_print_proc_log_event),
    ("spladdform", handle_spl_add_form),
    ("spladdmonitor", handle_spl_add_monitor),
    ("spladdport", handle_spl_add_port),
    ("spladdportex", handle_spl_add_port_ex),
    ("spladdprintprocessor", handle_spl_add_print_processor),
    ("spladdprinter", handle_spl_add_printer),
    ("spladdprinterdriverex", handle_spl_add_printer_driver_ex),
    ("splbroadcastchange", handle_spl_broadcast_change),
    ("splcloseprinter", handle_spl_close_printer),
    ("splclosespooler", handle_spl_close_spooler),
    ("splconfigchange", handle_spl_config_change),
    ("splcopyfileevent", handle_spl_copy_file_event),
    ("splcopynumberoffiles", handle_spl_copy_number_of_files),
    ("splcreatespooler", handle_spl_create_spooler),
    ("spldeleteform", handle_spl_delete_form),
    ("spldeletemonitor", handle_spl_delete_monitor),
    ("spldeleteport", handle_spl_delete_port),
    ("spldeleteprintprocessor", handle_spl_delete_print_processor),
    ("spldeleteprinter", handle_spl_delete_printer),
    ("spldeleteprinterdriverex", handle_spl_delete_printer_driver_ex),
    ("spldeleteprinterkey", handle_spl_delete_printer_key),
    ("spldeletespooler", handle_spl_delete_spooler),
    ("spldriverevent", handle_spl_driver_event),
    ("splenumforms", handle_spl_enum_forms),
    ("splenummonitors", handle_spl_enum_monitors),
    ("splenumports", handle_spl_enum_ports),
    ("splenumprintprocessordatatypes", handle_enum_print_processor_datatypes),
    ("splenumprintprocessors", handle_spl_enum_print_processors),
    ("splenumprinterdataex", handle_spl_enum_printer_data_ex),
    ("splenumprinterkey", handle_spl_enum_printer_key),
    ("splenumprinters", handle_spl_enum_printers),
    ("splgetdriverdir", handle_spl_get_directory),
    ("splgetform", handle_spl_get_form),
    ("splgetprintprocessordirectory", handle_spl_get_directory),
    ("splgetprinter", handle_spl_get_printer),
    ("splgetprinterdata", handle_spl_get_printer_data),
    ("splgetprinterdataex", handle_spl_get_printer_data_ex),
    ("splgetprinterdriver", handle_spl_get_printer_driver),
    ("splgetprinterdriverdirectory", handle_spl_get_directory),
    ("splgetprinterdriverex", handle_spl_get_printer_driver),
    ("splgetprinterextra", handle_spl_get_printer_extra),
    ("splgetprinterextraex", handle_spl_get_printer_extra_ex),
    ("splloadlibrarythecopyfilemodule", handle_spl_load_library_copy_file_module),
    ("splmonitorisinstalled", handle_spl_monitor_is_installed),
    ("splopenprinter", handle_spl_open_printer),
    ("splreenumerateports", handle_spl_reenumerate_ports),
    ("splresetprinter", handle_spl_reset_printer),
    ("splsetform", handle_spl_set_form),
    ("splsetprinter", handle_spl_set_printer),
    ("splsetprinterdata", handle_spl_set_printer_data),
    ("splsetprinterdataex", handle_spl_set_printer_data_ex),
    ("splsetprinterextra", handle_spl_set_printer_extra),
    ("splsetprinterextraex", handle_spl_set_printer_extra_ex),
    ("splxcvdata", handle_spl_xcv_data),
}

/// Dispatch a `localspl.dll` export by name (case-insensitive).
pub fn dispatch_localspl(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

// ── Shared helpers ────────────────────────────────────────────────────────────

/// Case-folded table key: form, port, monitor, key and value names are all
/// case-insensitive in the spooler's own stores.
fn fold(name: &str) -> String {
    name.to_ascii_lowercase()
}

/// NUL-terminated UTF-16LE bytes.
fn encode_wide(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity((text.len() + 1) * 2);
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Copy `bytes` into `payload` at `offset`, ignoring an out-of-range write.
///
/// The offsets used below are the field layout of the struct being emitted, so
/// an out-of-range one is a programming error — refusing it keeps a wrong
/// constant from becoming a guest-reachable panic.
fn patch(payload: &mut [u8], offset: usize, bytes: &[u8]) {
    if let Some(chunk) = payload.get_mut(offset..offset.saturating_add(bytes.len())) {
        chunk.copy_from_slice(bytes);
    }
}

/// Guest address of `cursor` bytes into the buffer at `base`.
fn target_address(base: u64, cursor: usize) -> u64 {
    base.saturating_add(u64::try_from(cursor).unwrap_or(u64::MAX))
}

/// A host length reported through a `DWORD` out-parameter.
fn needed_u32(length: usize) -> u32 {
    u32::try_from(length).unwrap_or(u32::MAX)
}

fn invalid_parameter(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
    ctx.finish(0)
}

fn invalid_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_INVALID_HANDLE);
    ctx.finish(0)
}

fn invalid_level(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_INVALID_LEVEL);
    ctx.finish(0)
}

fn file_not_found(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_FILE_NOT_FOUND);
    ctx.finish(0)
}

/// The provider has no object of this kind. Reported, never faked: a handle or
/// TRUE here would hand the guest a device that never renders.
fn not_supported(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_NOT_SUPPORTED);
    ctx.finish(0)
}

/// The classic two-pass write: report the required size, then copy when the
/// caller's buffer holds it.
///
/// `returned_ptr` is the enumeration-only `pcReturned` out-parameter: zeroed on
/// the probe call, `count` on success. An empty payload is a successful empty
/// answer (`needed = 0`), which is what enumeration with nothing installed
/// reports.
fn respond_payload(
    ctx: &mut HandlerContext<'_>,
    out_ptr: u64,
    cb_buf: u32,
    needed_ptr: u64,
    returned_ptr: Option<u64>,
    count: u32,
    payload: &[u8],
) -> Result<WinApiHandlerResult> {
    let needed = needed_u32(payload.len());
    if needed_ptr != 0 {
        write_u32(&mut *ctx.engine, needed_ptr, needed)?;
    }
    if let Some(returned) = returned_ptr {
        write_u32(&mut *ctx.engine, returned, 0)?;
    }
    if payload.is_empty() {
        return ctx.finish(1);
    }
    if out_ptr == 0 || cb_buf < needed {
        ctx.state.set_last_error(ERROR_INSUFFICIENT_BUFFER);
        return ctx.finish(0);
    }
    write_bytes(&mut *ctx.engine, out_ptr, payload)?;
    if let Some(returned) = returned_ptr {
        write_u32(&mut *ctx.engine, returned, count)?;
    }
    ctx.finish(1)
}

/// Lay out `names.len()` fixed-stride records followed by their wide strings in
/// one buffer, pointing each record's `pName` at its own string.
///
/// This is the layout `PORT_INFO_1`, `MONITOR_INFO_1`, `PRINTPROCESSOR_INFO_1`
/// and `DATATYPES_INFO_1` share (`{ LPWSTR pName; }`, 8-byte stride).
fn name_records(base: u64, names: &[String]) -> Vec<u8> {
    const STRIDE: usize = 8;
    let header = STRIDE.saturating_mul(names.len());
    let mut payload = vec![0u8; header];
    let mut cursor = header;
    for (index, name) in names.iter().enumerate() {
        let encoded = encode_wide(name);
        payload.extend_from_slice(&encoded);
        let field = index.saturating_mul(STRIDE);
        patch(
            &mut payload,
            field,
            &target_address(base, cursor).to_le_bytes(),
        );
        cursor = cursor.saturating_add(encoded.len());
    }
    payload
}

/// `FORM_INFO_1` records plus their names (`Flags@0`, `pName@8`, `Size@16`,
/// `ImageableArea@24`, 40 bytes on x64).
fn form_records(base: u64, forms: &[&FormRecord]) -> Vec<u8> {
    const FORM_INFO_1_SIZE: usize = 40;
    let header = FORM_INFO_1_SIZE.saturating_mul(forms.len());
    let mut payload = vec![0u8; header];
    let mut cursor = header;
    for (index, form) in forms.iter().enumerate() {
        let encoded = encode_wide(&form.name);
        payload.extend_from_slice(&encoded);
        let record = index.saturating_mul(FORM_INFO_1_SIZE);
        patch(&mut payload, record, &form.flags.to_le_bytes());
        patch(
            &mut payload,
            record.saturating_add(8),
            &target_address(base, cursor).to_le_bytes(),
        );
        patch(
            &mut payload,
            record.saturating_add(16),
            &form.width.to_le_bytes(),
        );
        patch(
            &mut payload,
            record.saturating_add(20),
            &form.height.to_le_bytes(),
        );
        patch(
            &mut payload,
            record.saturating_add(24),
            &FORM_MARGIN.to_le_bytes(),
        );
        patch(
            &mut payload,
            record.saturating_add(28),
            &FORM_MARGIN.to_le_bytes(),
        );
        patch(
            &mut payload,
            record.saturating_add(32),
            &form.width.saturating_sub(FORM_MARGIN).to_le_bytes(),
        );
        patch(
            &mut payload,
            record.saturating_add(36),
            &form.height.saturating_sub(FORM_MARGIN).to_le_bytes(),
        );
        cursor = cursor.saturating_add(encoded.len());
    }
    payload
}

/// One `PRINTER_INFO_*` record describing the virtual printer.
///
/// `server` is the print-server name the record reports (`pServerName`); `None`
/// leaves that field `NULL`, which is what a guest that never opened a spooler
/// sees. `None` is also the answer for an unsupported level, which the callers
/// turn into `ERROR_INVALID_LEVEL`.
fn build_printer_info(
    level: u32,
    printer: &str,
    server: Option<&str>,
    base: u64,
) -> Option<Vec<u8>> {
    let name = encode_wide(printer);
    let description = encode_wide(&format!("{printer},{DEFAULT_DRIVER_NAME},"));
    let comment = encode_wide("WIE Virtual Printer");
    let driver = encode_wide(DEFAULT_DRIVER_NAME);
    let port = encode_wide(DEFAULT_PORT_NAME);
    let processor = encode_wide(DEFAULT_PRINT_PROCESSOR);
    let datatype = encode_wide(DEFAULT_DATATYPE);
    let server_wide = server.filter(|server| !server.is_empty()).map(encode_wide);
    let server_bytes: &[u8] = server_wide.as_deref().unwrap_or_default();

    // (record size, struct offset of each string pointer, the strings)
    let (struct_size, fields): (usize, Vec<(usize, &[u8])>) = match level {
        1 => (
            32,
            vec![
                (8, description.as_slice()),
                (16, name.as_slice()),
                (24, comment.as_slice()),
            ],
        ),
        2 => {
            // PRINTER_INFO_2 (x64): pServerName@0, pPrinterName@8, pShareName@16,
            // pPortName@24, pDriverName@32, pComment@40, pLocation@48,
            // pDevMode@56, pSepFile@64, pPrintProcessor@72, pDatatype@80,
            // pParameters@88, pSecurityDescriptor@96, Attributes@104.
            let mut fields = Vec::new();
            if !server_bytes.is_empty() {
                fields.push((0, server_bytes));
            }
            fields.push((8, name.as_slice()));
            fields.push((24, port.as_slice()));
            fields.push((32, driver.as_slice()));
            fields.push((40, comment.as_slice()));
            fields.push((72, processor.as_slice()));
            fields.push((80, datatype.as_slice()));
            (136, fields)
        }
        4 => {
            // PRINTER_INFO_4: pPrinterName@0, pServerName@8, Attributes@16.
            let mut fields = vec![(0, name.as_slice())];
            if !server_bytes.is_empty() {
                fields.push((8, server_bytes));
            }
            (24, fields)
        }
        _ => return None,
    };

    let mut payload = vec![0u8; struct_size];
    let mut cursor = struct_size;
    for (offset, bytes) in fields {
        payload.extend_from_slice(bytes);
        patch(
            &mut payload,
            offset,
            &target_address(base, cursor).to_le_bytes(),
        );
        cursor = cursor.saturating_add(bytes.len());
    }
    match level {
        1 => patch(&mut payload, 0, &PRINTER_ENUM_LOCAL.to_le_bytes()),
        2 => patch(&mut payload, 104, &PRINTER_ATTRIBUTE_LOCAL.to_le_bytes()),
        4 => patch(&mut payload, 16, &PRINTER_ATTRIBUTE_LOCAL.to_le_bytes()),
        _ => {}
    }

    Some(payload)
}

/// Read a wide-string argument, treating `NULL` as absent.
fn wide_arg(ctx: &mut HandlerContext<'_>, index: usize) -> Result<Option<String>> {
    let pointer = arg(&mut *ctx.engine, index)?;
    if pointer == 0 {
        return Ok(None);
    }
    read_wide_string_from_cpu(&mut *ctx.engine, pointer, MAX_NAME_CHARS).map(Some)
}

/// Read a wide-string argument, substituting `fallback` for `NULL` or `""`.
fn name_or(ctx: &mut HandlerContext<'_>, index: usize, fallback: &str) -> Result<String> {
    Ok(wide_arg(ctx, index)?
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| fallback.to_owned()))
}

/// Every non-empty name the given argument slots hold.
///
/// The provider packs its name arguments differently across revisions
/// (`SplDeleteMonitor` is `(pName, pEnvironment, pMonitorName)`, `SplDeletePort`
/// is `(pName, pPortName)`), so a revision that omits the environment shifts the
/// name into an earlier slot. A slot that cannot be read as a wide string is not
/// a name and is skipped.
fn candidate_names(ctx: &mut HandlerContext<'_>, indices: &[usize]) -> Vec<String> {
    let mut names = Vec::new();
    for index in indices {
        let pointer = match arg(&mut *ctx.engine, *index) {
            Ok(pointer) => pointer,
            Err(_) => continue,
        };
        if pointer == 0 {
            continue;
        }
        if let Ok(name) = read_wide_string_from_cpu(&mut *ctx.engine, pointer, MAX_NAME_CHARS)
            && !name.is_empty()
        {
            names.push(name);
        }
    }
    names
}

/// Resolve which of `indices` holds the name of an object `present` reports.
///
/// Deletion cannot guess: removing the wrong record is worse than failing, and
/// the argument that carries the environment (`"Windows x64"`) is never a stored
/// name, so the store itself decides between the candidate slots. `None` means
/// no candidate names anything the store holds, which the caller answers with
/// `ERROR_FILE_NOT_FOUND`.
fn existing_among(
    ctx: &mut HandlerContext<'_>,
    indices: &[usize],
    present: fn(&LocalSplState, &str) -> bool,
) -> Option<String> {
    let candidates = candidate_names(ctx, indices);
    let state = ctx.state.localspl();
    candidates
        .into_iter()
        .find(|candidate| present(state, candidate))
}

fn forms_contain(state: &LocalSplState, name: &str) -> bool {
    state.forms.contains_key(&fold(name))
}

fn ports_contain(state: &LocalSplState, name: &str) -> bool {
    state.ports.contains_key(&fold(name))
}

fn monitors_contain(state: &LocalSplState, name: &str) -> bool {
    state.monitors.contains_key(&fold(name))
}

fn processors_contain(state: &LocalSplState, name: &str) -> bool {
    state.installed_processors.contains_key(&fold(name))
}

/// The file stem of a module path (`…\winprint.dll` → `winprint`), which is the
/// name a print processor publishes when the caller supplies only a path.
fn module_stem(path: &str) -> String {
    let file = path.rsplit(['\\', '/']).next().unwrap_or(path);
    file.strip_suffix(".dll")
        .or_else(|| file.strip_suffix(".DLL"))
        .unwrap_or(file)
        .to_owned()
}

/// Resolve a printer handle to its name. A `NULL` handle names the provider's
/// single virtual printer — the meaning of a caller that skipped
/// `SplOpenPrinter` to query the provider directly.
fn printer_name_for(ctx: &mut HandlerContext<'_>, handle: u64) -> Option<String> {
    if handle == 0 {
        return Some(DEFAULT_PRINTER_NAME.to_owned());
    }
    ctx.state
        .localspl()
        .open_printers
        .get(&handle)
        .map(|record| record.name.clone())
}

/// The print-server name a handle reports: the server a printer was opened
/// through, the server a spooler fronts, or — for a caller that never created
/// either — the initialized provider's own name.
fn spooler_server(ctx: &mut HandlerContext<'_>, handle: u64) -> Option<String> {
    let state = ctx.state.localspl();
    if handle != 0 {
        if let Some(record) = state.open_printers.get(&handle) {
            return Some(record.server.clone());
        }
        if let Some(record) = state.spoolers.get(&handle) {
            return Some(record.server.clone());
        }
    }
    state.provider_name.clone()
}

/// A spooler handle is valid if the provider created it. `NULL` is accepted as
/// "the running provider": the spooler passes its own handle, but a guest that
/// calls the provider directly has none to pass.
fn spooler_valid(ctx: &mut HandlerContext<'_>, handle: u64) -> bool {
    handle == 0 || ctx.state.localspl().spoolers.contains_key(&handle)
}

/// Copy a guest buffer of at most [`MAX_PRINTER_DATA`] bytes into a host vector.
fn read_guest_bytes(ctx: &mut HandlerContext<'_>, pointer: u64, length: u32) -> Result<Vec<u8>> {
    let len = usize::try_from(length.min(MAX_PRINTER_DATA)).unwrap_or(0);
    if pointer == 0 || len == 0 {
        return Ok(Vec::new());
    }
    let mut buffer = vec![0u8; len];
    read_bytes(&mut *ctx.engine, pointer, &mut buffer)?;
    Ok(buffer)
}

/// Read one guest `FORM_INFO_1` (`Flags@0`, `pName@8`, `Size@16`).
fn read_form_info(ctx: &mut HandlerContext<'_>, base: u64) -> Result<Option<FormRecord>> {
    if base == 0 {
        return Ok(None);
    }
    let name_pointer = read_u64(&mut *ctx.engine, base.saturating_add(8))?;
    if name_pointer == 0 {
        return Ok(None);
    }
    let name = read_wide_string_from_cpu(&mut *ctx.engine, name_pointer, MAX_NAME_CHARS)?;
    if name.is_empty() {
        return Ok(None);
    }
    Ok(Some(FormRecord {
        name,
        flags: read_u32(&mut *ctx.engine, base)?,
        width: read_u32(&mut *ctx.engine, base.saturating_add(16))?,
        height: read_u32(&mut *ctx.engine, base.saturating_add(20))?,
    }))
}

/// The monitor name inside a guest `MONITOR_INFO_1` (`pName@0`, `pDllName@8`).
fn read_monitor_name(ctx: &mut HandlerContext<'_>, base: u64) -> Result<Option<String>> {
    if base == 0 {
        return Ok(None);
    }
    let name_pointer = read_u64(&mut *ctx.engine, base)?;
    if name_pointer == 0 {
        return Ok(None);
    }
    let name = read_wide_string_from_cpu(&mut *ctx.engine, name_pointer, MAX_NAME_CHARS)?;
    Ok(Some(name).filter(|name| !name.is_empty()))
}

fn lookup_printer_value(
    ctx: &mut HandlerContext<'_>,
    printer: &str,
    key: &str,
    value_name: &str,
) -> Option<PrinterValue> {
    let table_key = (fold(printer), fold(key));
    ctx.state
        .localspl()
        .printer_data
        .get(&table_key)
        .and_then(|values| values.get(&fold(value_name)))
        .cloned()
}

fn store_printer_value(
    ctx: &mut HandlerContext<'_>,
    printer: &str,
    key: &str,
    value: PrinterValue,
) {
    let state = ctx.state.localspl();
    let table_key = (fold(printer), fold(key));
    state
        .printer_data
        .entry(table_key)
        .or_default()
        .insert(fold(&value.name), value);
}

/// One-level subkeys of `key` in the printer's key tree.
///
/// Key paths are stored folded, so the subkeys are reported folded as well —
/// the store is case-insensitive, which is the property the spooler's registry
/// has too.
fn subkeys(state: &LocalSplState, printer: &str, key: &str) -> Vec<String> {
    let printer_part = fold(printer);
    let prefix = fold(key);
    let mut out: Vec<String> = Vec::new();
    for (stored_printer, path) in state.printer_data.keys() {
        if *stored_printer != printer_part {
            continue;
        }
        let remainder = if prefix.is_empty() {
            path.as_str()
        } else if let Some(rest) = path.strip_prefix(&prefix)
            && let Some(rest) = rest.strip_prefix('\\')
        {
            rest
        } else {
            continue;
        };
        let head = remainder.split('\\').next().unwrap_or(remainder);
        if head.is_empty() || out.iter().any(|existing| existing == head) {
            continue;
        }
        out.push(head.to_owned());
    }
    out.sort();
    out
}

/// Store one value of the printer's key tree. `value_index` is the slot holding
/// the value name; the type, data and length follow it.
fn set_printer_value(
    ctx: &mut HandlerContext<'_>,
    key: &str,
    value_index: usize,
) -> Result<WinApiHandlerResult> {
    let handle = arg(&mut *ctx.engine, 0)?;
    let Some(printer) = printer_name_for(ctx, handle) else {
        return invalid_handle(ctx);
    };
    let Some(value_name) = wide_arg(ctx, value_index)? else {
        return invalid_parameter(ctx);
    };
    if value_name.is_empty() {
        return invalid_parameter(ctx);
    }
    let value_type = low_u32(
        arg(&mut *ctx.engine, value_index.saturating_add(1))?,
        "SplSetPrinterData",
    )?;
    let data_ptr = arg(&mut *ctx.engine, value_index.saturating_add(2))?;
    let cb_data = low_u32(
        arg(&mut *ctx.engine, value_index.saturating_add(3))?,
        "SplSetPrinterData",
    )?;
    let data = read_guest_bytes(ctx, data_ptr, cb_data)?;
    store_printer_value(
        ctx,
        &printer,
        key,
        PrinterValue {
            name: value_name,
            value_type,
            data,
        },
    );
    ctx.finish(1)
}

/// Read one value of the printer's key tree — the shared body of
/// `SplGetPrinterData`, `SplGetPrinterDataEx` and the `Extra` pair: report the
/// type and the required size, then copy when the caller's buffer holds the
/// value. `value_index` is the slot holding the value name; type, data, size and
/// needed follow it.
fn get_printer_value(
    ctx: &mut HandlerContext<'_>,
    key: &str,
    value_index: usize,
) -> Result<WinApiHandlerResult> {
    let handle = arg(&mut *ctx.engine, 0)?;
    let Some(printer) = printer_name_for(ctx, handle) else {
        return invalid_handle(ctx);
    };
    let Some(value_name) = wide_arg(ctx, value_index)? else {
        return invalid_parameter(ctx);
    };
    let type_ptr = arg(&mut *ctx.engine, value_index.saturating_add(1))?;
    let data_ptr = arg(&mut *ctx.engine, value_index.saturating_add(2))?;
    let size = low_u32(
        arg(&mut *ctx.engine, value_index.saturating_add(3))?,
        "SplGetPrinterData",
    )?;
    let needed_ptr = arg(&mut *ctx.engine, value_index.saturating_add(4))?;

    let Some(value) = lookup_printer_value(ctx, &printer, key, &value_name) else {
        if needed_ptr != 0 {
            write_u32(&mut *ctx.engine, needed_ptr, 0)?;
        }
        return file_not_found(ctx);
    };
    let needed = needed_u32(value.data.len());
    if type_ptr != 0 {
        write_u32(&mut *ctx.engine, type_ptr, value.value_type)?;
    }
    if needed_ptr != 0 {
        write_u32(&mut *ctx.engine, needed_ptr, needed)?;
    }
    if needed > 0 && (data_ptr == 0 || size < needed) {
        ctx.state.set_last_error(ERROR_MORE_DATA);
        return ctx.finish(0);
    }
    if needed > 0 {
        write_bytes(&mut *ctx.engine, data_ptr, &value.data)?;
    }
    ctx.finish(1)
}

// ── Provider and monitor initialization ───────────────────────────────────────

/// `BOOL InitializePrintProvidor(LPWSTR pName, DWORD cbSize,
/// LPPRINTPROVIDOR pPrintProvidor)`
///
/// The provider table is a block of callable function pointers. WIE serves these
/// exports directly, so the block is zero-filled over the size the caller
/// declared rather than filled with addresses WIE cannot manufacture: a spooler
/// that walks it sees NULL and falls back to the loader, which is the path WIE
/// actually serves. The name is kept and reported as the print server of the
/// spooler `SplCreateSpooler` hands out.
fn handle_initialize_print_providor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let size = low_u32(arg(&mut *ctx.engine, 1)?, "InitializePrintProvidor")?;
    let table_ptr = arg(&mut *ctx.engine, 2)?;
    if table_ptr == 0 || size < 8 {
        return invalid_parameter(ctx);
    }
    let block = vec![0u8; usize::try_from(size.min(MAX_PROVIDOR_TABLE)).unwrap_or(0)];
    write_bytes(&mut *ctx.engine, table_ptr, &block)?;
    let name = name_or(ctx, 0, DEFAULT_PRINTER_NAME)?;
    ctx.state.localspl().provider_name = Some(name);
    ctx.finish(1)
}

/// `BOOL InitializePrintMonitor(LPWSTR pName, LPMONITORINIT pMonitorInit,
/// PHANDLE phMonitor)`
///
/// A monitor is a DLL with XCV and PnP callbacks; WIE has no port monitor to
/// hand back, so the load fails with the status a missing monitor reports
/// instead of returning a handle with no callbacks behind it.
fn handle_initialize_print_monitor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = arg(&mut *ctx.engine, 2)?;
    if out != 0 {
        write_u64(&mut *ctx.engine, out, 0)?;
    }
    ctx.state.set_last_error(ERROR_UNKNOWN_PRINT_MONITOR);
    ctx.finish(0)
}

// ── Spooler handles ───────────────────────────────────────────────────────────

/// `BOOL SplCreateSpooler(PHANDLE phSpooler, LPWSTR pName)`
fn handle_spl_create_spooler(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = arg(&mut *ctx.engine, 0)?;
    if out == 0 {
        return invalid_parameter(ctx);
    }
    let name = wide_arg(ctx, 1)?;
    let state = ctx.state.localspl();
    let server = name
        .filter(|name| !name.is_empty())
        .or_else(|| state.provider_name.clone())
        .unwrap_or_else(|| DEFAULT_PRINTER_NAME.to_owned());
    let handle = state.next_spooler;
    state.next_spooler = handle.saturating_add(1);
    state.spoolers.insert(handle, SpoolerRecord { server });
    write_u64(&mut *ctx.engine, out, handle)?;
    ctx.finish(1)
}

/// `BOOL SplCloseSpooler(handle_t hSpooler)` and `BOOL
/// SplDeleteSpooler(handle_t hSpooler)` — closing and deleting a provider
/// instance are the same release here: the state a spooler owns is its handle.
fn close_spooler_common(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = arg(&mut *ctx.engine, 0)?;
    if ctx.state.localspl().spoolers.remove(&handle).is_some() {
        return ctx.finish(1);
    }
    invalid_handle(ctx)
}

fn handle_spl_close_spooler(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    close_spooler_common(ctx)
}

fn handle_spl_delete_spooler(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    close_spooler_common(ctx)
}

// ── Printer handles ───────────────────────────────────────────────────────────

/// `BOOL SplOpenPrinter(handle_t hSpooler, LPWSTR pPrinterName, PHANDLE
/// phPrinter, LPPRINTER_DEFAULTSW pDefault)`
fn handle_spl_open_printer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let spooler = arg(&mut *ctx.engine, 0)?;
    if !spooler_valid(ctx, spooler) {
        return invalid_handle(ctx);
    }
    let out = arg(&mut *ctx.engine, 2)?;
    if out == 0 {
        return invalid_parameter(ctx);
    }
    let name = name_or(ctx, 1, DEFAULT_PRINTER_NAME)?;
    let server = spooler_server(ctx, spooler).unwrap_or_default();
    let state = ctx.state.localspl();
    let handle = state.next_printer;
    state.next_printer = handle.saturating_add(1);
    state
        .open_printers
        .insert(handle, OpenPrinterRecord { name, server });
    write_u64(&mut *ctx.engine, out, handle)?;
    ctx.finish(1)
}

/// `BOOL SplClosePrinter(handle_t hPrinter)`
fn handle_spl_close_printer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = arg(&mut *ctx.engine, 0)?;
    if ctx.state.localspl().open_printers.remove(&handle).is_some() {
        return ctx.finish(1);
    }
    invalid_handle(ctx)
}

/// `BOOL SplGetPrinter(handle_t hPrinter, DWORD Level, LPBYTE pPrinter, DWORD
/// cbBuf, LPDWORD pcbNeeded)`
fn handle_spl_get_printer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = arg(&mut *ctx.engine, 0)?;
    let Some(printer) = printer_name_for(ctx, handle) else {
        return invalid_handle(ctx);
    };
    let level = low_u32(arg(&mut *ctx.engine, 1)?, "SplGetPrinter")?;
    let buf_ptr = arg(&mut *ctx.engine, 2)?;
    let cb_buf = low_u32(arg(&mut *ctx.engine, 3)?, "SplGetPrinter")?;
    let needed_ptr = arg(&mut *ctx.engine, 4)?;
    let server = spooler_server(ctx, handle);
    let Some(payload) = build_printer_info(level, &printer, server.as_deref(), buf_ptr) else {
        return invalid_level(ctx);
    };
    respond_payload(ctx, buf_ptr, cb_buf, needed_ptr, None, 1, &payload)
}

/// `BOOL SplSetPrinter(handle_t hPrinter, DWORD Level, LPBYTE pPrinter, DWORD
/// Command)`
///
/// WIE's virtual printer has no mutable `PRINTER_INFO` to rewrite. The call
/// succeeds for a live handle so a spooler applying its own defaults does not
/// fail, and the defaults it reads back are the ones [`build_printer_info`]
/// reports — a read-modify-write round trip is stable rather than lossy.
fn handle_spl_set_printer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = arg(&mut *ctx.engine, 0)?;
    if printer_name_for(ctx, handle).is_none() {
        return invalid_handle(ctx);
    }
    ctx.finish(1)
}

/// `BOOL SplResetPrinter(handle_t hPrinter, LPWSTR pDefaultDatatype,
/// LPDEVMODEW pDefaultDevMode)`
fn handle_spl_reset_printer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = arg(&mut *ctx.engine, 0)?;
    if printer_name_for(ctx, handle).is_none() {
        return invalid_handle(ctx);
    }
    ctx.finish(1)
}

/// `BOOL SplAddPrinter(...)` / `BOOL SplDeletePrinter(handle_t hPrinter)`
///
/// The virtual provider owns exactly one printer. Registering another would
/// advertise a device the guest can open, enumerate and print to that never
/// renders anywhere, so creation and deletion report `ERROR_NOT_SUPPORTED`.
fn handle_spl_add_printer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_supported(ctx)
}

fn handle_spl_delete_printer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_supported(ctx)
}

/// `BOOL SplAddPrinterDriverEx(...)` / `BOOL SplDeletePrinterDriverEx(...)`
///
/// Driver installation unpacks a vendor driver package; WIE has no driver store
/// to install into, so both fail honestly rather than reporting a driver that
/// `SplGetPrinterDriver` would then have to describe.
fn handle_spl_add_printer_driver_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_supported(ctx)
}

fn handle_spl_delete_printer_driver_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    not_supported(ctx)
}

/// `BOOL SplGetPrinterDriver(handle_t hPrinter, LPWSTR pEnvironment, DWORD
/// Level, LPBYTE pDriverInfo, DWORD cbBuf, LPDWORD pcbNeeded)` — also
/// `SplGetPrinterDriverEx`, whose extra driver-version argument WIE ignores.
///
/// Answers `DRIVER_INFO_2` (48 bytes on x64, five strings) for the one virtual
/// driver, pointing its paths into the directory [`handle_spl_get_directory`]
/// reports.
fn handle_spl_get_printer_driver(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = arg(&mut *ctx.engine, 0)?;
    if printer_name_for(ctx, handle).is_none() {
        return invalid_handle(ctx);
    }
    let level = low_u32(arg(&mut *ctx.engine, 2)?, "SplGetPrinterDriver")?;
    let buf_ptr = arg(&mut *ctx.engine, 3)?;
    let cb_buf = low_u32(arg(&mut *ctx.engine, 4)?, "SplGetPrinterDriver")?;
    let needed_ptr = arg(&mut *ctx.engine, 5)?;
    if level != 2 {
        return invalid_level(ctx);
    }

    // DRIVER_INFO_2 (x64): cVersion@0, pName@8, pEnvironment@16,
    // pDriverPath@24, pDataFile@32, pConfigFile@40.
    const DRIVER_INFO_2_SIZE: usize = 48;
    let name = encode_wide(DEFAULT_DRIVER_NAME);
    let environment = encode_wide("Windows x64");
    let driver_path = encode_wide(&format!("{SPOOL_DRIVER_DIR}\\WIEVPDF.DLL"));
    let data_file = encode_wide(&format!("{SPOOL_DRIVER_DIR}\\WIEVPDF.DAT"));
    let config_file = encode_wide(&format!("{SPOOL_DRIVER_DIR}\\WIEVPDFUI.DLL"));
    let strings: [&[u8]; 5] = [
        name.as_slice(),
        environment.as_slice(),
        driver_path.as_slice(),
        data_file.as_slice(),
        config_file.as_slice(),
    ];

    let mut payload = vec![0u8; DRIVER_INFO_2_SIZE];
    let mut cursor = DRIVER_INFO_2_SIZE;
    for (index, string) in strings.iter().enumerate() {
        payload.extend_from_slice(string);
        let field = 8usize.saturating_add(index.saturating_mul(8));
        patch(
            &mut payload,
            field,
            &target_address(buf_ptr, cursor).to_le_bytes(),
        );
        cursor = cursor.saturating_add(string.len());
    }
    patch(&mut payload, 0, &3u32.to_le_bytes()); // cVersion

    respond_payload(ctx, buf_ptr, cb_buf, needed_ptr, None, 1, &payload)
}

// ── Enumeration ───────────────────────────────────────────────────────────────

/// `BOOL SplEnumPrinters(DWORD Flags, LPWSTR Name, DWORD Level, LPBYTE
/// pPrinterEnum, DWORD cbBuf, LPDWORD pcbNeeded, LPDWORD pcReturned)`
fn handle_spl_enum_printers(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let level = low_u32(arg(&mut *ctx.engine, 2)?, "SplEnumPrinters")?;
    let buf_ptr = arg(&mut *ctx.engine, 3)?;
    let cb_buf = low_u32(arg(&mut *ctx.engine, 4)?, "SplEnumPrinters")?;
    let needed_ptr = arg(&mut *ctx.engine, 5)?;
    let returned_ptr = arg(&mut *ctx.engine, 6)?;
    let server = wide_arg(ctx, 1)?;
    let Some(payload) = build_printer_info(level, DEFAULT_PRINTER_NAME, server.as_deref(), buf_ptr)
    else {
        return invalid_level(ctx);
    };
    respond_payload(
        ctx,
        buf_ptr,
        cb_buf,
        needed_ptr,
        Some(returned_ptr),
        1,
        &payload,
    )
}

/// `BOOL SplEnumPorts(LPWSTR pName, DWORD Level, LPBYTE pPorts, DWORD cbBuf,
/// LPDWORD pcbNeeded, LPDWORD pcReturned)`
fn handle_spl_enum_ports(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let level = low_u32(arg(&mut *ctx.engine, 1)?, "SplEnumPorts")?;
    let buf_ptr = arg(&mut *ctx.engine, 2)?;
    let cb_buf = low_u32(arg(&mut *ctx.engine, 3)?, "SplEnumPorts")?;
    let needed_ptr = arg(&mut *ctx.engine, 4)?;
    let returned_ptr = arg(&mut *ctx.engine, 5)?;
    if level != 1 {
        return invalid_level(ctx);
    }
    let mut names: Vec<String> = ctx.state.localspl().ports.values().cloned().collect();
    names.sort();
    let payload = name_records(buf_ptr, &names);
    let count = needed_u32(names.len());
    respond_payload(
        ctx,
        buf_ptr,
        cb_buf,
        needed_ptr,
        Some(returned_ptr),
        count,
        &payload,
    )
}

/// `BOOL SplEnumMonitors(LPWSTR pName, DWORD Level, LPBYTE pMonitors, DWORD
/// cbBuf, LPDWORD pcbNeeded, LPDWORD pcReturned)`
fn handle_spl_enum_monitors(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let level = low_u32(arg(&mut *ctx.engine, 1)?, "SplEnumMonitors")?;
    let buf_ptr = arg(&mut *ctx.engine, 2)?;
    let cb_buf = low_u32(arg(&mut *ctx.engine, 3)?, "SplEnumMonitors")?;
    let needed_ptr = arg(&mut *ctx.engine, 4)?;
    let returned_ptr = arg(&mut *ctx.engine, 5)?;
    if level != 1 {
        return invalid_level(ctx);
    }
    let mut names: Vec<String> = ctx.state.localspl().monitors.values().cloned().collect();
    names.sort();
    let payload = name_records(buf_ptr, &names);
    let count = needed_u32(names.len());
    respond_payload(
        ctx,
        buf_ptr,
        cb_buf,
        needed_ptr,
        Some(returned_ptr),
        count,
        &payload,
    )
}

/// `BOOL SplEnumForms(handle_t hPrinter, DWORD Level, LPBYTE pForm, DWORD
/// cbBuf, LPDWORD pcbNeeded, LPDWORD pcReturned)`
fn handle_spl_enum_forms(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = arg(&mut *ctx.engine, 0)?;
    if printer_name_for(ctx, handle).is_none() {
        return invalid_handle(ctx);
    }
    let level = low_u32(arg(&mut *ctx.engine, 1)?, "SplEnumForms")?;
    let buf_ptr = arg(&mut *ctx.engine, 2)?;
    let cb_buf = low_u32(arg(&mut *ctx.engine, 3)?, "SplEnumForms")?;
    let needed_ptr = arg(&mut *ctx.engine, 4)?;
    let returned_ptr = arg(&mut *ctx.engine, 5)?;
    if level != 1 {
        return invalid_level(ctx);
    }
    let mut forms: Vec<FormRecord> = ctx.state.localspl().forms.values().cloned().collect();
    forms.sort_by(|left, right| left.name.cmp(&right.name));
    let references: Vec<&FormRecord> = forms.iter().collect();
    let payload = form_records(buf_ptr, &references);
    let count = needed_u32(forms.len());
    respond_payload(
        ctx,
        buf_ptr,
        cb_buf,
        needed_ptr,
        Some(returned_ptr),
        count,
        &payload,
    )
}

/// `BOOL SplEnumPrintProcessors(LPWSTR pName, LPWSTR pEnvironment, DWORD Level,
/// LPBYTE pPrintProcessorInfo, DWORD cbBuf, LPDWORD pcbNeeded, LPDWORD
/// pcReturned)`
fn handle_spl_enum_print_processors(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let level = low_u32(arg(&mut *ctx.engine, 2)?, "SplEnumPrintProcessors")?;
    let buf_ptr = arg(&mut *ctx.engine, 3)?;
    let cb_buf = low_u32(arg(&mut *ctx.engine, 4)?, "SplEnumPrintProcessors")?;
    let needed_ptr = arg(&mut *ctx.engine, 5)?;
    let returned_ptr = arg(&mut *ctx.engine, 6)?;
    if level != 1 {
        return invalid_level(ctx);
    }
    let mut names: Vec<String> = ctx
        .state
        .localspl()
        .installed_processors
        .values()
        .cloned()
        .collect();
    names.sort();
    names.dedup();
    let payload = name_records(buf_ptr, &names);
    let count = needed_u32(names.len());
    respond_payload(
        ctx,
        buf_ptr,
        cb_buf,
        needed_ptr,
        Some(returned_ptr),
        count,
        &payload,
    )
}

/// `BOOL EnumPrintProcessorDatatypesW(LPWSTR pName, LPWSTR
/// pPrintProcessorName, DWORD Level, LPBYTE pDatatypes, DWORD cbBuf, LPDWORD
/// pcbNeeded, LPDWORD pcReturned)` — also `localspl`'s own
/// `SplEnumPrintProcessorDatatypes`, which has the same seven arguments.
fn handle_enum_print_processor_datatypes(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let level = low_u32(arg(&mut *ctx.engine, 2)?, "EnumPrintProcessorDatatypesW")?;
    let buf_ptr = arg(&mut *ctx.engine, 3)?;
    let cb_buf = low_u32(arg(&mut *ctx.engine, 4)?, "EnumPrintProcessorDatatypesW")?;
    let needed_ptr = arg(&mut *ctx.engine, 5)?;
    let returned_ptr = arg(&mut *ctx.engine, 6)?;
    if level != 1 {
        return invalid_level(ctx);
    }
    let mut names = ctx.state.localspl().datatypes.clone();
    names.sort();
    let payload = name_records(buf_ptr, &names);
    let count = needed_u32(names.len());
    respond_payload(
        ctx,
        buf_ptr,
        cb_buf,
        needed_ptr,
        Some(returned_ptr),
        count,
        &payload,
    )
}

/// `BOOL SplGetPrintProcessorDirectory(...)`,
/// `BOOL SplGetPrinterDriverDirectory(...)` and `BOOL SplGetDriverDir(...)`
///
/// All three answer the same question — where this environment keeps its x64
/// spool modules — and all three are `(pName|hSpooler, pEnvironment, Level,
/// pOut, cbBuf, pcbNeeded)`, so one handler serves them: Level 1 puts the
/// NUL-terminated path in the buffer, sized two-pass.
fn handle_spl_get_directory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let level = low_u32(arg(&mut *ctx.engine, 2)?, "SplGetPrinterDriverDirectory")?;
    let buf_ptr = arg(&mut *ctx.engine, 3)?;
    let cb_buf = low_u32(arg(&mut *ctx.engine, 4)?, "SplGetPrinterDriverDirectory")?;
    let needed_ptr = arg(&mut *ctx.engine, 5)?;
    if level != 1 {
        return invalid_level(ctx);
    }
    let payload = encode_wide(SPOOL_DRIVER_DIR);
    respond_payload(ctx, buf_ptr, cb_buf, needed_ptr, None, 1, &payload)
}

// ── Form inventory ────────────────────────────────────────────────────────────

/// `BOOL SplAddForm(handle_t hSpooler, DWORD Level, LPBYTE pForm)`
fn handle_spl_add_form(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let level = low_u32(arg(&mut *ctx.engine, 1)?, "SplAddForm")?;
    if level != 1 {
        return invalid_level(ctx);
    }
    let form_ptr = arg(&mut *ctx.engine, 2)?;
    let Some(form) = read_form_info(ctx, form_ptr)? else {
        return invalid_parameter(ctx);
    };
    let key = fold(&form.name);
    let inserted = {
        let state = ctx.state.localspl();
        match state.forms.entry(key) {
            Entry::Occupied(_) => false,
            Entry::Vacant(slot) => {
                slot.insert(form);
                true
            }
        }
    };
    if !inserted {
        ctx.state.set_last_error(ERROR_FILE_EXISTS);
        return ctx.finish(0);
    }
    ctx.finish(1)
}

/// `BOOL SplDeleteForm(handle_t hSpooler, LPWSTR pFormName)` — the name slot is
/// resolved against the form inventory (see [`existing_among`]).
fn handle_spl_delete_form(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let Some(name) = existing_among(ctx, &[1, 2], forms_contain) else {
        return file_not_found(ctx);
    };
    ctx.state.localspl().forms.remove(&fold(&name));
    ctx.finish(1)
}

/// `BOOL SplSetForm(handle_t hSpooler, LPWSTR pFormName, DWORD Level, LPBYTE
/// pForm)` — rewrites the named form's flags and size in place.
fn handle_spl_set_form(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let level = low_u32(arg(&mut *ctx.engine, 2)?, "SplSetForm")?;
    if level != 1 {
        return invalid_level(ctx);
    }
    let Some(target) = wide_arg(ctx, 1)? else {
        return invalid_parameter(ctx);
    };
    let form_ptr = arg(&mut *ctx.engine, 3)?;
    let Some(form) = read_form_info(ctx, form_ptr)? else {
        return invalid_parameter(ctx);
    };
    let key = fold(&target);
    let updated = {
        let state = ctx.state.localspl();
        match state.forms.get_mut(&key) {
            Some(record) => {
                record.flags = form.flags;
                record.width = form.width;
                record.height = form.height;
                true
            }
            None => false,
        }
    };
    if !updated {
        return file_not_found(ctx);
    }
    ctx.finish(1)
}

/// `BOOL SplGetForm(handle_t hSpooler, LPWSTR pFormName, DWORD Level, LPBYTE
/// pForm, DWORD cbBuf, LPDWORD pcbNeeded)`
fn handle_spl_get_form(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let level = low_u32(arg(&mut *ctx.engine, 2)?, "SplGetForm")?;
    let buf_ptr = arg(&mut *ctx.engine, 3)?;
    let cb_buf = low_u32(arg(&mut *ctx.engine, 4)?, "SplGetForm")?;
    let needed_ptr = arg(&mut *ctx.engine, 5)?;
    if level != 1 {
        return invalid_level(ctx);
    }
    let Some(name) = wide_arg(ctx, 1)? else {
        return invalid_parameter(ctx);
    };
    let stored = {
        let state = ctx.state.localspl();
        state.forms.get(&fold(&name)).cloned()
    };
    let Some(form) = stored else {
        return file_not_found(ctx);
    };
    let payload = form_records(buf_ptr, &[&form]);
    respond_payload(ctx, buf_ptr, cb_buf, needed_ptr, None, 1, &payload)
}

// ── Port and monitor inventory ────────────────────────────────────────────────

/// `BOOL SplAddPort(handle_t hSpooler, LPWSTR pName, HWND hWnd)`
fn handle_spl_add_port(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let Some(name) = wide_arg(ctx, 1)? else {
        return invalid_parameter(ctx);
    };
    if name.is_empty() {
        return invalid_parameter(ctx);
    }
    let state = ctx.state.localspl();
    state.ports.insert(fold(&name), name);
    ctx.finish(1)
}

/// `BOOL SplAddPortEx(handle_t hSpooler, LPWSTR pName, DWORD Level, LPBYTE
/// pPortInfo, LPWSTR pMonitorName)`
///
/// The port's monitor is not recorded: every port the provider knows sits behind
/// the local port monitor, and a port claiming a monitor WIE never loads would
/// be a binding the guest could then try to use.
fn handle_spl_add_port_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let level = low_u32(arg(&mut *ctx.engine, 2)?, "SplAddPortEx")?;
    if level != 1 {
        return invalid_level(ctx);
    }
    let name = match wide_arg(ctx, 1)? {
        Some(name) if !name.is_empty() => name,
        _ => {
            // No name argument: `PORT_INFO_1.pName` carries it.
            let info_ptr = arg(&mut *ctx.engine, 3)?;
            if info_ptr == 0 {
                return invalid_parameter(ctx);
            }
            let name_pointer = read_u64(&mut *ctx.engine, info_ptr)?;
            if name_pointer == 0 {
                return invalid_parameter(ctx);
            }
            read_wide_string_from_cpu(&mut *ctx.engine, name_pointer, MAX_NAME_CHARS)?
        }
    };
    let state = ctx.state.localspl();
    state.ports.insert(fold(&name), name);
    ctx.finish(1)
}

/// `BOOL SplDeletePort(handle_t hSpooler, LPWSTR pPortName)`
fn handle_spl_delete_port(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let Some(name) = existing_among(ctx, &[1, 2], ports_contain) else {
        return file_not_found(ctx);
    };
    ctx.state.localspl().ports.remove(&fold(&name));
    ctx.finish(1)
}

/// `BOOL SplAddMonitor(handle_t hSpooler, LPWSTR pEnvironment, DWORD Level,
/// LPBYTE pMonitors)` — the name comes from `MONITOR_INFO_1.pName`.
fn handle_spl_add_monitor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let level = low_u32(arg(&mut *ctx.engine, 2)?, "SplAddMonitor")?;
    if level != 1 {
        return invalid_level(ctx);
    }
    let info_ptr = arg(&mut *ctx.engine, 3)?;
    let Some(name) = read_monitor_name(ctx, info_ptr)? else {
        return invalid_parameter(ctx);
    };
    let state = ctx.state.localspl();
    state.monitors.insert(fold(&name), name);
    ctx.finish(1)
}

/// `BOOL SplDeleteMonitor(handle_t hSpooler, LPWSTR pEnvironment, LPWSTR
/// pMonitorName)`
fn handle_spl_delete_monitor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let Some(name) = existing_among(ctx, &[2, 1], monitors_contain) else {
        return file_not_found(ctx);
    };
    if fold(&name) == fold(LOCAL_PORT_MONITOR) {
        // The local port monitor is the one every port in the inventory sits
        // behind; removing it would leave those ports without an owner.
        return not_supported(ctx);
    }
    ctx.state.localspl().monitors.remove(&fold(&name));
    ctx.finish(1)
}

/// `BOOL SplMonitorIsInstalled(LPWSTR pName, LPWSTR pMonitorName)`
fn handle_spl_monitor_is_installed(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let Some(name) = wide_arg(ctx, 1)? else {
        return invalid_parameter(ctx);
    };
    let installed = ctx.state.localspl().monitors.contains_key(&fold(&name));
    ctx.finish(u64::from(installed))
}

/// `DWORD SplReenumeratePorts(LPWSTR pName)` — the number of ports the provider
/// now knows about, which is what the spooler compares against its own list.
fn handle_spl_reenumerate_ports(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let count = ctx.state.localspl().ports.len();
    ctx.finish(u64::try_from(count).unwrap_or(u64::MAX))
}

// ── Print processor inventory ─────────────────────────────────────────────────

/// `BOOL SplAddPrintProcessor(handle_t hSpooler, LPWSTR pEnvironment, LPWSTR
/// pPathName, LPWSTR pPrintProcessorName)`
///
/// Only the name is kept: `pPathName` names a module WIE never loads, so
/// recording it would let `SplEnumPrintProcessors` advertise a processor with no
/// code behind it. A caller that supplies only a path is registered under that
/// path's stem, which is the name the processor publishes.
fn handle_spl_add_print_processor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name = match wide_arg(ctx, 3)? {
        Some(name) if !name.is_empty() => name,
        _ => {
            let Some(path) = wide_arg(ctx, 2)? else {
                return invalid_parameter(ctx);
            };
            module_stem(&path)
        }
    };
    if name.is_empty() {
        return invalid_parameter(ctx);
    }
    let state = ctx.state.localspl();
    state.installed_processors.insert(fold(&name), name);
    ctx.finish(1)
}

/// `BOOL SplDeletePrintProcessor(handle_t hSpooler, LPWSTR pEnvironment, LPWSTR
/// pPrintProcessorName)`
fn handle_spl_delete_print_processor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let Some(name) = existing_among(ctx, &[2, 1], processors_contain) else {
        return file_not_found(ctx);
    };
    if fold(&name) == fold(DEFAULT_PRINT_PROCESSOR) {
        // The provider's own processor: every queued job is printed through it,
        // so removing it would leave the printer unable to print.
        return not_supported(ctx);
    }
    ctx.state
        .localspl()
        .installed_processors
        .remove(&fold(&name));
    ctx.finish(1)
}

/// `BOOL OpenPrintProcessor(LPWSTR pPrinterName, LPWSTR pPrintProcessorName,
/// PHANDLE phPrintProcessor)`
///
/// The instance is bound to the printer it was opened for, so a printer name
/// that addresses neither the provider's virtual printer nor an open handle is
/// `ERROR_FILE_NOT_FOUND` — and an uninstalled processor is
/// `ERROR_UNKNOWN_PRINT_PROCESSOR`, the status the spooler reports for it.
fn handle_open_print_processor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = arg(&mut *ctx.engine, 2)?;
    if out == 0 {
        return invalid_parameter(ctx);
    }
    let printer = name_or(ctx, 0, DEFAULT_PRINTER_NAME)?;
    let processor = name_or(ctx, 1, DEFAULT_PRINT_PROCESSOR)?;
    let known_printer = fold(&printer) == fold(DEFAULT_PRINTER_NAME)
        || ctx
            .state
            .localspl()
            .open_printers
            .values()
            .any(|record| fold(&record.name) == fold(&printer));
    if !known_printer {
        return file_not_found(ctx);
    }
    let known_processor = ctx
        .state
        .localspl()
        .installed_processors
        .contains_key(&fold(&processor));
    if !known_processor {
        ctx.state.set_last_error(ERROR_UNKNOWN_PRINT_PROCESSOR);
        return ctx.finish(0);
    }
    let state = ctx.state.localspl();
    let handle = state.next_processor;
    state.next_processor = handle.saturating_add(1);
    state.print_processors.insert(handle, processor);
    write_u64(&mut *ctx.engine, out, handle)?;
    ctx.finish(1)
}

/// `BOOL ClosePrintProcessor(HANDLE hPrintProcessor)`
fn handle_close_print_processor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = arg(&mut *ctx.engine, 0)?;
    if ctx
        .state
        .localspl()
        .print_processors
        .remove(&handle)
        .is_some()
    {
        return ctx.finish(1);
    }
    invalid_handle(ctx)
}

/// `DWORD ControlPrintProcessor(HANDLE hPrintProcessor, DWORD command)` — the
/// `WINSPOOL` pause / resume / purge commands. WIE has no job queue behind the
/// processor, so a live handle accepts the command and reports success.
fn handle_control_print_processor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = arg(&mut *ctx.engine, 0)?;
    if !ctx.state.localspl().print_processors.contains_key(&handle) {
        return invalid_handle(ctx);
    }
    ctx.finish(1)
}

/// `BOOL PrintDocumentOnPrintProcessor(HANDLE hPrintProcessor, LPWSTR
/// pDocumentName)`
///
/// The document is consumed, not rendered: the provider has no printer device to
/// hand pages to, so the call reports that the document was processed.
fn handle_print_document_on_print_processor(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = arg(&mut *ctx.engine, 0)?;
    if !ctx.state.localspl().print_processors.contains_key(&handle) {
        return invalid_handle(ctx);
    }
    ctx.finish(1)
}

/// `BOOL PrintProcLogEvent(HANDLE hPrintProcessor, ...)` — job event
/// notification. There is no event log to write to, so a live handle is the
/// whole contract.
fn handle_print_proc_log_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = arg(&mut *ctx.engine, 0)?;
    if !ctx.state.localspl().print_processors.contains_key(&handle) {
        return invalid_handle(ctx);
    }
    ctx.finish(1)
}

/// `DWORD GetPrintProcessorCapabilities(LPWSTR pValueName, DWORD dwInValueType,
/// LPBYTE pInValue, LPDWORD pcbNeeded, LPDWORD pType, LPBYTE pOutValue, DWORD
/// cbOutValue)`
///
/// The capability table is per-processor configuration the provider reads from
/// its own driver store, which WIE does not have: the call reports
/// `ERROR_NOT_SUPPORTED` with a zero required size rather than inventing a
/// capability set the processor would then be queried against.
fn handle_get_print_processor_capabilities(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let needed_ptr = arg(&mut *ctx.engine, 3)?;
    if needed_ptr != 0 {
        write_u32(&mut *ctx.engine, needed_ptr, 0)?;
    }
    ctx.state.set_last_error(ERROR_NOT_SUPPORTED);
    ctx.finish(u64::from(ERROR_NOT_SUPPORTED))
}

// ── Printer data ──────────────────────────────────────────────────────────────

/// `BOOL SplSetPrinterData(handle_t hPrinter, LPWSTR pValueName, DWORD Type,
/// LPBYTE pData, DWORD cbData)` — stored under the printer's root key.
fn handle_spl_set_printer_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    set_printer_value(ctx, "", 1)
}

/// `BOOL SplSetPrinterDataEx(handle_t hPrinter, LPWSTR pKeyName, LPWSTR
/// pValueName, DWORD Type, LPBYTE pData, DWORD cbData)`
fn handle_spl_set_printer_data_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let key = wide_arg(ctx, 1)?.unwrap_or_default();
    set_printer_value(ctx, &key, 2)
}

/// `BOOL SplGetPrinterData(handle_t hPrinter, LPWSTR pValueName, LPDWORD pType,
/// LPBYTE pData, DWORD nSize, LPDWORD pcbNeeded)`
fn handle_spl_get_printer_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_printer_value(ctx, "", 1)
}

/// `BOOL SplGetPrinterDataEx(handle_t hPrinter, LPWSTR pKeyName, LPWSTR
/// pValueName, LPDWORD pType, LPBYTE pData, DWORD nSize, LPDWORD pcbNeeded)`
fn handle_spl_get_printer_data_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let key = wide_arg(ctx, 1)?.unwrap_or_default();
    get_printer_value(ctx, &key, 2)
}

/// `BOOL SplGetPrinterExtra(...)` / `BOOL SplSetPrinterExtra(...)`.
///
/// The `Extra` pair differs from the `Data` pair only in which provider-private
/// store it addresses — `localspl` keeps the driver's own values apart from the
/// spooler's. WIE's provider has one store, so both shapes address the same
/// records: a guest that writes through one and reads through the other sees its
/// own value, which is the property the split exists to preserve.
fn handle_spl_get_printer_extra(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_printer_value(ctx, "", 1)
}

fn handle_spl_get_printer_extra_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let key = wide_arg(ctx, 1)?.unwrap_or_default();
    get_printer_value(ctx, &key, 2)
}

fn handle_spl_set_printer_extra(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    set_printer_value(ctx, "", 1)
}

fn handle_spl_set_printer_extra_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let key = wide_arg(ctx, 1)?.unwrap_or_default();
    set_printer_value(ctx, &key, 2)
}

/// `BOOL SplEnumPrinterDataEx(handle_t hPrinter, LPWSTR pKeyName, LPBYTE
/// pValueName, DWORD cbValueName, LPDWORD pcbValueName, LPBYTE pData, DWORD
/// cbData, LPDWORD pcbData, LPDWORD pcbTotal, LPDWORD pcReturned)`
///
/// One call reports every value of the key: the NUL-terminated value names are
/// packed into `pValueName` and their bytes into `pData`, with the length
/// out-parameters sizing the two halves. A key nothing was written under answers
/// `ERROR_NO_MORE_ITEMS`, which is how a caller tells "empty key" from "buffer
/// too small" (`ERROR_MORE_DATA`).
fn handle_spl_enum_printer_data_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = arg(&mut *ctx.engine, 0)?;
    let Some(printer) = printer_name_for(ctx, handle) else {
        return invalid_handle(ctx);
    };
    let key = wide_arg(ctx, 1)?.unwrap_or_default();
    let name_ptr = arg(&mut *ctx.engine, 2)?;
    let cb_name = low_u32(arg(&mut *ctx.engine, 3)?, "SplEnumPrinterDataEx")?;
    let needed_name_ptr = arg(&mut *ctx.engine, 4)?;
    let data_ptr = arg(&mut *ctx.engine, 6)?;
    let cb_data = low_u32(arg(&mut *ctx.engine, 7)?, "SplEnumPrinterDataEx")?;
    let needed_data_ptr = arg(&mut *ctx.engine, 8)?;
    let total_ptr = arg(&mut *ctx.engine, 9)?;
    let returned_ptr = arg(&mut *ctx.engine, 10)?;

    let table_key = (fold(&printer), fold(&key));
    let mut values: Vec<PrinterValue> = ctx
        .state
        .localspl()
        .printer_data
        .get(&table_key)
        .map(|stored| stored.values().cloned().collect())
        .unwrap_or_default();
    if values.is_empty() {
        for pointer in [needed_name_ptr, needed_data_ptr, total_ptr, returned_ptr] {
            if pointer != 0 {
                write_u32(&mut *ctx.engine, pointer, 0)?;
            }
        }
        ctx.state.set_last_error(ERROR_NO_MORE_ITEMS);
        return ctx.finish(0);
    }

    values.sort_by(|left, right| left.name.cmp(&right.name));
    let mut names = Vec::new();
    let mut data = Vec::new();
    for value in &values {
        names.extend_from_slice(&encode_wide(&value.name));
        data.extend_from_slice(&value.data);
    }
    let needed_names = needed_u32(names.len());
    let needed_data = needed_u32(data.len());
    if needed_name_ptr != 0 {
        write_u32(&mut *ctx.engine, needed_name_ptr, needed_names)?;
    }
    if needed_data_ptr != 0 {
        write_u32(&mut *ctx.engine, needed_data_ptr, needed_data)?;
    }
    if total_ptr != 0 {
        write_u32(
            &mut *ctx.engine,
            total_ptr,
            needed_names.saturating_add(needed_data),
        )?;
    }
    if returned_ptr != 0 {
        write_u32(&mut *ctx.engine, returned_ptr, 0)?;
    }
    if name_ptr == 0 || cb_name < needed_names || data_ptr == 0 || cb_data < needed_data {
        ctx.state.set_last_error(ERROR_MORE_DATA);
        return ctx.finish(0);
    }
    write_bytes(&mut *ctx.engine, name_ptr, &names)?;
    write_bytes(&mut *ctx.engine, data_ptr, &data)?;
    if returned_ptr != 0 {
        write_u32(&mut *ctx.engine, returned_ptr, needed_u32(values.len()))?;
    }
    ctx.finish(1)
}

/// `BOOL SplEnumPrinterKey(handle_t hPrinter, LPWSTR pKeyName, LPWSTR pSubkey,
/// DWORD cbSubkey, LPDWORD pcbSubkey)`
///
/// The answer is one level of the key tree: the direct subkeys, each
/// NUL-terminated, followed by an extra NUL — the `REG_MULTI_SZ`-shaped list
/// `WINSPOOL` builds the same way.
fn handle_spl_enum_printer_key(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = arg(&mut *ctx.engine, 0)?;
    let Some(printer) = printer_name_for(ctx, handle) else {
        return invalid_handle(ctx);
    };
    let key = wide_arg(ctx, 1)?.unwrap_or_default();
    let buf_ptr = arg(&mut *ctx.engine, 2)?;
    let cb_buf = low_u32(arg(&mut *ctx.engine, 3)?, "SplEnumPrinterKey")?;
    let needed_ptr = arg(&mut *ctx.engine, 4)?;

    let names = subkeys(ctx.state.localspl(), &printer, &key);
    let mut payload = Vec::new();
    if !names.is_empty() {
        for name in &names {
            payload.extend_from_slice(&encode_wide(name));
        }
        payload.extend_from_slice(&0u16.to_le_bytes());
    }
    respond_payload(ctx, buf_ptr, cb_buf, needed_ptr, None, 1, &payload)
}

/// `BOOL SplDeletePrinterKey(handle_t hPrinter, LPWSTR pKeyName)` — removes the
/// key and every key below it, the way a registry delete does.
fn handle_spl_delete_printer_key(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = arg(&mut *ctx.engine, 0)?;
    let Some(printer) = printer_name_for(ctx, handle) else {
        return invalid_handle(ctx);
    };
    let Some(key) = wide_arg(ctx, 1)? else {
        return invalid_parameter(ctx);
    };
    let printer_part = fold(&printer);
    let prefix = fold(&key);
    let subtree = format!("{prefix}\\");
    let state = ctx.state.localspl();
    let before = state.printer_data.len();
    state.printer_data.retain(|(stored_printer, path), _| {
        if *stored_printer != printer_part {
            return true;
        }
        *path != prefix && !path.starts_with(subtree.as_str())
    });
    if state.printer_data.len() == before {
        return file_not_found(ctx);
    }
    ctx.finish(1)
}

// ── Notifications and provider events ─────────────────────────────────────────

/// `BOOL SplBroadcastChange(handle_t hSpooler, LPWSTR pPrinterName, DWORD, DWORD,
/// DWORD)`
///
/// A change broadcast calls back into every registered print-change listener.
/// WIE's provider has none, so the no-op is the complete answer and reports
/// success — a caller that read it as a failure would retry it forever.
fn handle_spl_broadcast_change(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

/// `BOOL SplConfigChange(handle_t hSpooler, DWORD, HWND)` — the printer's
/// configuration changed. Nothing is cached per spooler, so validating the
/// handle is the whole contract.
fn handle_spl_config_change(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = arg(&mut *ctx.engine, 0)?;
    if !spooler_valid(ctx, handle) {
        return invalid_handle(ctx);
    }
    ctx.finish(1)
}

/// `DWORD SplCopyNumberOfFiles(LPWSTR pName, LPWSTR pEnvironment)` — how many
/// processor files the spooler must copy. WIE's provider ships no files to copy,
/// so the honest count is zero.
fn handle_spl_copy_number_of_files(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// `HINSTANCE SplLoadLibraryTheCopyFileModule(...)` — the copy-file helper module
/// a provider uses to install driver files. WIE has none to load, so the answer
/// is `NULL`, which callers read as "no helper available".
fn handle_spl_load_library_copy_file_module(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// `BOOL SplCopyFileEvent(handle_t hSpooler, LPWSTR pEnvironment, DWORD, LPBYTE,
/// LPBYTE, LPBYTE, LPWSTR, LPWSTR)` — copies one file between two paths during a
/// driver install. There is no driver store to copy into, so the event fails
/// rather than reporting a copy that did not happen.
fn handle_spl_copy_file_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_supported(ctx)
}

/// `BOOL SplDriverEvent(handle_t hSpooler, LPWSTR pEnvironment, DWORD Level,
/// LPBYTE pDriverInfo)` — the driver-install event. Same reason as
/// [`handle_spl_add_printer_driver_ex`].
fn handle_spl_driver_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    not_supported(ctx)
}

/// `BOOL SplXcvData(handle_t hXcv, LPWSTR pszDataName, LPBYTE pInputData, DWORD
/// cbInputData, LPBYTE pOutputData, DWORD cbOutputData, LPDWORD pcbOutputNeeded,
/// LPDWORD pdwStatus)`
///
/// XCV data is the monitor's own command channel — port enumeration, port
/// configuration, host addresses. WIE loads no port monitor, so no data name
/// resolves: the status out-parameter says `ERROR_NOT_SUPPORTED` and the required
/// size stays zero.
fn handle_spl_xcv_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let needed_ptr = arg(&mut *ctx.engine, 6)?;
    let status_ptr = arg(&mut *ctx.engine, 7)?;
    if needed_ptr != 0 {
        write_u32(&mut *ctx.engine, needed_ptr, 0)?;
    }
    if status_ptr != 0 {
        write_u32(&mut *ctx.engine, status_ptr, ERROR_NOT_SUPPORTED)?;
    }
    ctx.state.set_last_error(ERROR_NOT_SUPPORTED);
    ctx.finish(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pointer a record at `offset` reports.
    fn pointer_at(payload: &[u8], offset: usize) -> u64 {
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&payload[offset..offset + 8]);
        u64::from_le_bytes(bytes)
    }

    /// The NUL-terminated wide string a record at `offset` points at.
    fn wide_at(payload: &[u8], base: u64, offset: usize) -> String {
        let pointer = pointer_at(payload, offset);
        assert!(
            pointer >= base,
            "pointer {pointer:#x} points before the buffer"
        );
        let start = usize::try_from(pointer - base).expect("pointer offset fits usize");
        let units: Vec<u16> = payload[start..]
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .take_while(|unit| *unit != 0)
            .collect();
        String::from_utf16(&units).expect("record strings are valid UTF-16")
    }

    fn state_with_keys(paths: &[&str]) -> LocalSplState {
        let mut state = LocalSplState::default();
        for path in paths {
            let mut values = HashMap::new();
            values.insert(
                "value".to_owned(),
                PrinterValue {
                    name: "value".to_owned(),
                    value_type: 1,
                    data: Vec::new(),
                },
            );
            state
                .printer_data
                .insert((fold("WIE PDF Printer"), fold(path)), values);
        }
        state
    }

    #[test]
    fn wide_encoding_is_nul_terminated_utf16() {
        assert_eq!(encode_wide("AB"), vec![b'A', 0, b'B', 0, 0, 0]);
        assert_eq!(encode_wide(""), vec![0, 0]);
    }

    #[test]
    fn module_stem_drops_directory_and_extension() {
        assert_eq!(
            module_stem(r"C:\Windows\System32\spool\prtprocs\x64\winprint.dll"),
            "winprint"
        );
        assert_eq!(module_stem("winprint.DLL"), "winprint");
        assert_eq!(module_stem("winprint"), "winprint");
    }

    #[test]
    fn printer_info_2_points_at_every_string_it_reports() {
        const SIZE: u64 = 136;
        let base = 0x1000_0000u64;
        let payload =
            build_printer_info(2, "WIE PDF Printer", Some(r"\\localhost"), base).expect("level 2");
        assert_eq!(wide_at(&payload, base, 0), r"\\localhost");
        assert_eq!(wide_at(&payload, base, 8), "WIE PDF Printer");
        assert_eq!(wide_at(&payload, base, 24), DEFAULT_PORT_NAME);
        assert_eq!(wide_at(&payload, base, 32), DEFAULT_DRIVER_NAME);
        assert_eq!(wide_at(&payload, base, 72), DEFAULT_PRINT_PROCESSOR);
        assert_eq!(wide_at(&payload, base, 80), DEFAULT_DATATYPE);
        assert_eq!(
            u32::from_le_bytes(payload[104..108].try_into().expect("attributes field")),
            PRINTER_ATTRIBUTE_LOCAL
        );
        // Every pointer resolves inside the buffer the caller was told to size.
        for offset in [0, 8, 24, 32, 40, 72, 80] {
            let pointer = pointer_at(&payload, offset);
            assert!(
                pointer >= base + SIZE,
                "field at {offset} shares the record"
            );
            assert!(
                pointer < base + payload.len() as u64,
                "field at {offset} escapes"
            );
        }
    }

    #[test]
    fn printer_info_2_leaves_the_server_null_when_none_is_known() {
        let payload = build_printer_info(2, "WIE PDF Printer", None, 0x1000).expect("level 2");
        assert_eq!(pointer_at(&payload, 0), 0);
        assert_eq!(wide_at(&payload, 0x1000, 8), "WIE PDF Printer");
    }

    #[test]
    fn printer_info_1_and_4_report_their_own_layouts() {
        let base = 0x2000_u64;
        let one = build_printer_info(1, "WIE PDF Printer", None, base).expect("level 1");
        assert_eq!(
            u32::from_le_bytes(one[0..4].try_into().expect("flags field")),
            PRINTER_ENUM_LOCAL
        );
        assert_eq!(wide_at(&one, base, 16), "WIE PDF Printer");

        let four = build_printer_info(4, "WIE PDF Printer", Some("srv"), base).expect("level 4");
        assert_eq!(wide_at(&four, base, 0), "WIE PDF Printer");
        assert_eq!(wide_at(&four, base, 8), "srv");
        assert_eq!(
            u32::from_le_bytes(four[16..20].try_into().expect("attributes field")),
            PRINTER_ATTRIBUTE_LOCAL
        );
    }

    #[test]
    fn unsupported_printer_info_levels_report_nothing() {
        assert!(build_printer_info(3, "WIE PDF Printer", None, 0).is_none());
        assert!(build_printer_info(0, "WIE PDF Printer", None, 0).is_none());
    }

    #[test]
    fn form_info_1_reports_the_imageable_area_inside_the_size() {
        let base = 0x3000_u64;
        let form = FormRecord {
            name: "Letter".to_owned(),
            flags: 0,
            width: FORM_LETTER_WIDTH,
            height: FORM_LETTER_HEIGHT,
        };
        let payload = form_records(base, &[&form]);
        assert!(payload.len() > 40);
        assert_eq!(wide_at(&payload, base, 8), "Letter");
        assert_eq!(
            u32::from_le_bytes(payload[16..20].try_into().expect("width field")),
            FORM_LETTER_WIDTH
        );
        assert_eq!(
            u32::from_le_bytes(payload[20..24].try_into().expect("height field")),
            FORM_LETTER_HEIGHT
        );
        assert_eq!(
            u32::from_le_bytes(payload[32..36].try_into().expect("imageable width")),
            FORM_LETTER_WIDTH - FORM_MARGIN
        );
        assert_eq!(
            u32::from_le_bytes(payload[36..40].try_into().expect("imageable height")),
            FORM_LETTER_HEIGHT - FORM_MARGIN
        );
    }

    #[test]
    fn name_records_use_one_eight_byte_record_per_name() {
        let base = 0x4000_u64;
        let names = vec!["A4".to_owned(), "LPT1:".to_owned()];
        let payload = name_records(base, &names);
        assert_eq!(pointer_at(&payload, 0), base + 16);
        assert_eq!(pointer_at(&payload, 8), base + 16 + 6);
        assert_eq!(wide_at(&payload, base, 0), "A4");
        assert_eq!(wide_at(&payload, base, 8), "LPT1:");
    }

    #[test]
    fn subkeys_report_one_level_below_the_named_key() {
        let state = state_with_keys(&[
            "PrinterDriverData",
            r"PrinterDriverData\Sub",
            r"PrinterDriverData\Sub\Deeper",
        ]);
        assert_eq!(
            subkeys(&state, "WIE PDF Printer", "PrinterDriverData"),
            vec!["sub".to_owned()]
        );
        assert_eq!(
            subkeys(&state, "WIE PDF Printer", r"PrinterDriverData\Sub"),
            vec!["deeper".to_owned()]
        );
        // A printer with nothing stored has no subkeys at the root.
        assert!(subkeys(&state, "Other Printer", "").is_empty());
    }
}
