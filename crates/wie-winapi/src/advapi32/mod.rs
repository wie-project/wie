use crate::guest_memory::{
    read_bytes, read_u32, write_u32 as write_guest_u32, write_u64 as write_guest_u64,
};
use crate::guest_string::{
    read_ansi_lossy as read_guest_ansi_lossy, read_utf16_lossy as read_guest_utf16_lossy,
};
use crate::kernel32::low_u32;
use crate::win64_args::arg;
use crate::{HandlerContext, RegistryKey, WinApiHandlerResult, WinApiState};
use anyhow::{Context, Result};

pub(crate) mod crypt;
pub mod services;

const ERROR_SUCCESS: u64 = 0;
const ERROR_FILE_NOT_FOUND: u64 = 2;
const ERROR_INVALID_HANDLE: u64 = 6;
const ERROR_INVALID_PARAMETER: u64 = 87;
const ERROR_MORE_DATA: u64 = 234;
const ERROR_NO_MORE_ITEMS: u64 = 259;
/// Win32 `ERROR_INSUFFICIENT_BUFFER` — the caller's buffer was too small.
const ERROR_INSUFFICIENT_BUFFER: u64 = 122;
pub(crate) const REG_CREATED_NEW_KEY: u32 = 1;
pub(crate) const REG_OPENED_EXISTING_KEY: u32 = 2;

/// Where a handler reads its `phkResult` out-pointer from.
///
/// The Win64 ABI position differs by API shape: `RegOpenKeyEx*` takes five
/// parameters, so `phkResult` is the first stack slot past the shadow space,
/// while legacy `RegOpenKey*` takes only three and carries it in R8.
enum PhkSource {
    /// First stack argument (`RSP + 0x28`) — the Ex variants.
    Stack,
    /// Register argument (`R8`) — the legacy variants.
    Register,
}

/// Shared `RegCreateKeyEx*` / legacy `RegCreateKey*` body.
fn reg_create_key(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    phk_source: PhkSource,
    api: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let parent_key = engine
        .read_rcx()
        .with_context(|| format!("failed to read RCX for {api}"))?;

    let subkey_va = engine
        .read_rdx()
        .with_context(|| format!("failed to read RDX for {api}"))?;

    // Only the Ex variants carry `lpdwDisposition`; the legacy pair stops at
    // `phkResult`, which it holds in R8.
    let (phk_result, disposition_va) = match phk_source {
        PhkSource::Register => (
            engine
                .read_r8()
                .with_context(|| format!("failed to read R8 for {api}"))?,
            0,
        ),
        PhkSource::Stack => (
            arg(engine, 7).with_context(|| format!("failed to read {api} phkResult"))?,
            arg(engine, 8).with_context(|| format!("failed to read {api} lpdwDisposition"))?,
        ),
    };

    let subkey = if wide {
        read_optional_utf16_string(engine, subkey_va)?
    } else {
        read_optional_ansi_string(engine, subkey_va)?
    };

    // RegCreateKey* is the only entry point permitted to create a key.
    let (handle, disposition) = open_or_create_registry_key(state, parent_key, subkey, true)?
        .with_context(|| format!("{api}: allow_create is set, key must be created"))?;

    if phk_result != 0 {
        write_guest_u64(engine, phk_result, handle)?;
    }

    if disposition_va != 0 {
        write_guest_u32(engine, disposition_va, disposition)?;
    }

    return_status(engine, ERROR_SUCCESS)
}

/// Handles `ADVAPI32.dll!RegCreateKeyExA`.
pub fn handle_reg_create_key_ex_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    reg_create_key(ctx, false, PhkSource::Stack, "RegCreateKeyExA")
}

/// Handles `ADVAPI32.dll!RegCreateKeyExW`.
pub fn handle_reg_create_key_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    reg_create_key(ctx, true, PhkSource::Stack, "RegCreateKeyExW")
}

/// Handles `ADVAPI32.dll!RegCreateKeyA` (legacy; ≡ RegCreateKeyExA with
/// `KEY_WRITE` and no options).
pub fn handle_reg_create_key_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    reg_create_key(ctx, false, PhkSource::Register, "RegCreateKeyA")
}

/// Handles `ADVAPI32.dll!RegCreateKeyW` (legacy; ≡ RegCreateKeyExW with
/// `KEY_WRITE` and no options).
pub fn handle_reg_create_key_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    reg_create_key(ctx, true, PhkSource::Register, "RegCreateKeyW")
}

/// Shared `RegOpenKeyEx*` / legacy `RegOpenKey*` body.
///
/// RegOpenKey opens only: a missing key is `ERROR_FILE_NOT_FOUND` and must not
/// be materialized (that is `RegCreateKeyEx`'s job).
fn reg_open_key(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    phk_source: PhkSource,
    api: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let parent_key = engine
        .read_rcx()
        .with_context(|| format!("failed to read RCX for {api}"))?;

    let subkey_va = engine
        .read_rdx()
        .with_context(|| format!("failed to read RDX for {api}"))?;

    let phk_result = match phk_source {
        // The legacy ABI takes only hKey / lpSubKey / phkResult — no
        // samDesired / options / reserved args, so phkResult travels in R8.
        PhkSource::Register => engine
            .read_r8()
            .with_context(|| format!("failed to read R8 for {api}"))?,
        PhkSource::Stack => {
            arg(engine, 4).with_context(|| format!("failed to read {api} phkResult"))?
        }
    };

    let subkey = if wide {
        read_optional_utf16_string(engine, subkey_va)?
    } else {
        read_optional_ansi_string(engine, subkey_va)?
    };
    let Some((handle, _disposition)) =
        open_or_create_registry_key(state, parent_key, subkey, false)?
    else {
        if phk_result != 0 {
            write_guest_u64(engine, phk_result, 0)?;
        }
        return return_status(engine, ERROR_FILE_NOT_FOUND);
    };

    if phk_result != 0 {
        write_guest_u64(engine, phk_result, handle)?;
    }

    return_status(engine, ERROR_SUCCESS)
}

/// Handles `ADVAPI32.dll!RegOpenKeyExA`.
pub fn handle_reg_open_key_ex_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    reg_open_key(ctx, false, PhkSource::Stack, "RegOpenKeyExA")
}

/// Handles `ADVAPI32.dll!RegOpenKeyExW`.
pub fn handle_reg_open_key_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    reg_open_key(ctx, true, PhkSource::Stack, "RegOpenKeyExW")
}

/// Handles `ADVAPI32.dll!RegOpenKeyA` (legacy; ≡ RegOpenKeyExA with `KEY_READ`).
///
/// Legacy `RegOpenKey` does not create a missing key: it returns
/// `ERROR_FILE_NOT_FOUND` and leaves `*phkResult` as 0, matching the
/// open-only semantics of the Ex pair.
pub fn handle_reg_open_key_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    reg_open_key(ctx, false, PhkSource::Register, "RegOpenKeyA")
}

/// Handles `ADVAPI32.dll!RegOpenKeyW` (legacy; ≡ RegOpenKeyExW with `KEY_READ`).
///
/// Legacy `RegOpenKey` does not create a missing key: it returns
/// `ERROR_FILE_NOT_FOUND` and leaves `*phkResult` as 0, matching the
/// open-only semantics of the Ex pair.
pub fn handle_reg_open_key_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    reg_open_key(ctx, true, PhkSource::Register, "RegOpenKeyW")
}

/// The `advapi32.dll` soft export census — the single list behind
/// [`crate::is_winapi_implemented`] and `names::SOFT_EXPORT_CENSUS`.
///
/// Declared beside the arms it describes, so a name is added in one file.
/// `dispatch_table::census_tests` proves every row here has a dispatch arm.
///
/// Not table-driven: `dispatch_advapi32_extra` also accepts `istextunicode`, which is not
/// censused.
pub(crate) const EXPORTS: &[&str] = &[
    "adjusttokenprivileges",
    "cryptacquirecontexta",
    "cryptacquirecontextw",
    "cryptcreatehash",
    "cryptdestroyhash",
    "cryptgenrandom",
    "cryptgethashparam",
    "crypthashdata",
    "cryptreleasecontext",
    "closeservicehandle",
    "controlservice",
    "createservicea",
    "createservicew",
    "deleteservice",
    "enumservicesstatusexa",
    "enumservicesstatusexw",
    "getfilesecuritya",
    "getfilesecurityw",
    "getusernamea",
    "getusernamew",
    "lookupprivilegevaluea",
    "openscmanagera",
    "openscmanagerw",
    "openservicea",
    "openservicew",
    "queryserviceconfiga",
    "queryserviceconfigw",
    "queryservicestatus",
    "queryservicestatusex",
    "registerservicectrlhandlera",
    "registerservicectrlhandlerw",
    "registerservicectrlhandlerexa",
    "registerservicectrlhandlerexw",
    "setservicestatus",
    "startservicea",
    "startservicew",
    "startservicectrldispatchera",
    "startservicectrldispatcherw",
    "lookupprivilegevaluew",
    "openprocesstoken",
    "regcreatekeya",
    "regcreatekeyexw",
    "regcreatekeyw",
    "regdeletekeya",
    "regdeletekeyw",
    "regdeletevaluew",
    "regenumkeyexa",
    "regenumkeyexw",
    "regenumvaluea",
    "regenumvaluew",
    "regflushkey",
    "reggetvaluew",
    "regopenkeyexw",
    "regqueryinfokeya",
    "regqueryinfokeyw",
    "regqueryvaluea",
    "regqueryvaluew",
    "regsavekeya",
    "regsavekeyw",
    "setfilesecuritya",
    "setfilesecurityw",
    "systemfunction036",
];

/// Soft-dispatch path for ADVAPI32 exports not yet in the dense `WinApiId` table.
pub fn dispatch_advapi32_extra(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    let lowercase_name = name.to_ascii_lowercase();
    match lowercase_name.as_str() {
        // Service Control Manager: create/open/query/control/enumerate services
        // and run a service main through StartServiceCtrlDispatcher.
        "openscmanagera" => Ok(Some(services::handle_open_sc_manager_a(ctx)?)),
        "openscmanagerw" => Ok(Some(services::handle_open_sc_manager_w(ctx)?)),
        "createservicea" => Ok(Some(services::handle_create_service_a(ctx)?)),
        "createservicew" => Ok(Some(services::handle_create_service_w(ctx)?)),
        "openservicea" => Ok(Some(services::handle_open_service_a(ctx)?)),
        "openservicew" => Ok(Some(services::handle_open_service_w(ctx)?)),
        "deleteservice" => Ok(Some(services::handle_delete_service(ctx)?)),
        "startservicea" => Ok(Some(services::handle_start_service_a(ctx)?)),
        "startservicew" => Ok(Some(services::handle_start_service_w(ctx)?)),
        "controlservice" => Ok(Some(services::handle_control_service(ctx)?)),
        "queryservicestatus" => Ok(Some(services::handle_query_service_status(ctx)?)),
        "queryservicestatusex" => Ok(Some(services::handle_query_service_status_ex(ctx)?)),
        "queryserviceconfiga" => Ok(Some(services::handle_query_service_config_a(ctx)?)),
        "queryserviceconfigw" => Ok(Some(services::handle_query_service_config_w(ctx)?)),
        "enumservicesstatusexa" => Ok(Some(services::handle_enum_services_status_ex_a(ctx)?)),
        "enumservicesstatusexw" => Ok(Some(services::handle_enum_services_status_ex_w(ctx)?)),
        "startservicectrldispatchera" => {
            Ok(Some(services::handle_start_service_ctrl_dispatcher_a(ctx)?))
        }
        "startservicectrldispatcherw" => {
            Ok(Some(services::handle_start_service_ctrl_dispatcher_w(ctx)?))
        }
        "registerservicectrlhandlera" => {
            Ok(Some(services::handle_register_service_ctrl_handler_a(ctx)?))
        }
        "registerservicectrlhandlerw" => {
            Ok(Some(services::handle_register_service_ctrl_handler_w(ctx)?))
        }
        "registerservicectrlhandlerexa" => Ok(Some(
            services::handle_register_service_ctrl_handler_ex_a(ctx)?,
        )),
        "registerservicectrlhandlerexw" => Ok(Some(
            services::handle_register_service_ctrl_handler_ex_w(ctx)?,
        )),
        "setservicestatus" => Ok(Some(services::handle_set_service_status(ctx)?)),
        "closeservicehandle" => Ok(Some(services::handle_close_service_handle(ctx)?)),
        "regopenkeyexw" => Ok(Some(handle_reg_open_key_ex_w(ctx)?)),
        "regqueryinfokeyw" | "regqueryinfokeya" => Ok(Some(handle_reg_query_info_key(ctx)?)),
        // The legacy pair Wine's PE shell32 reaches for the explorer settings.
        "reggetvaluew" => Ok(Some(handle_reg_get_value_w(ctx)?)),
        "regqueryvaluew" => Ok(Some(handle_reg_query_value_w(ctx)?)),
        "regqueryvaluea" => Ok(Some(handle_reg_query_value_a(ctx)?)),
        "regcreatekeyexw" => Ok(Some(handle_reg_create_key_ex_w(ctx)?)),
        // The legacy pair Wine's PE code reaches from `kernelbase`.
        "regcreatekeyw" => Ok(Some(handle_reg_create_key_w(ctx)?)),
        "regcreatekeya" => Ok(Some(handle_reg_create_key_a(ctx)?)),
        "regenumkeyexw" => Ok(Some(handle_reg_enum_key_ex(ctx, true)?)),
        "regenumkeyexa" => Ok(Some(handle_reg_enum_key_ex(ctx, false)?)),
        "regenumvaluew" | "regenumvaluea" => Ok(Some(handle_reg_enum_value(ctx)?)),
        "regdeletevaluew" => Ok(Some(handle_reg_delete_value_w(ctx)?)),
        "regdeletekeyw" => Ok(Some(handle_reg_delete_key_w(ctx)?)),
        "regdeletekeya" => Ok(Some(handle_reg_delete_key_a(ctx)?)),
        "regflushkey" => Ok(Some(handle_reg_flush_key(ctx)?)),
        "regsavekeyw" | "regsavekeya" => Ok(Some(handle_reg_save_key(ctx)?)),
        // The CryptoAPI CSP surface: Windows exports these from `advapi32.dll`,
        // and Wine's `crypt32.dll` forwards them here, so the handlers live
        // beside the registry ones in `crypt.rs`.
        "cryptacquirecontexta" | "cryptacquirecontextw" => {
            Ok(Some(crypt::handle_crypt_acquire_context(ctx)?))
        }
        "cryptreleasecontext" => Ok(Some(crypt::handle_crypt_release_context(ctx)?)),
        "cryptgenrandom" => Ok(Some(crypt::handle_crypt_gen_random(ctx)?)),
        "cryptcreatehash" => Ok(Some(crypt::handle_crypt_create_hash(ctx)?)),
        "cryptdestroyhash" => Ok(Some(crypt::handle_crypt_destroy_hash(ctx)?)),
        "crypthashdata" => Ok(Some(crypt::handle_crypt_hash_data(ctx)?)),
        "cryptgethashparam" => Ok(Some(crypt::handle_crypt_get_hash_param(ctx)?)),
        "openprocesstoken" => Ok(Some(handle_open_process_token(ctx)?)),
        "adjusttokenprivileges" => Ok(Some(handle_adjust_token_privileges(ctx)?)),
        "lookupprivilegevaluew" | "lookupprivilegevaluea" => {
            Ok(Some(handle_lookup_privilege_value(ctx)?))
        }
        "systemfunction036" => Ok(Some(handle_system_function036(ctx)?)),
        // `advapi32` only re-exports the identity getters; kernel32 serves them.
        "getusernamew" => Ok(Some(crate::kernel32::handle_get_user_name_w(ctx)?)),
        "getusernamea" => Ok(Some(crate::kernel32::handle_get_user_name_a(ctx)?)),
        "getfilesecurityw" | "getfilesecuritya" => Ok(Some(handle_get_file_security(ctx)?)),
        "setfilesecurityw" | "setfilesecuritya" => Ok(Some(handle_set_file_security(ctx)?)),
        "istextunicode" => Ok(Some(handle_istextunicode(ctx)?)),
        _ => Ok(None),
    }
}

/// Handles `ADVAPI32.dll!IsTextUnicode` — KISS subset: BOM signatures
/// (0xFFFE/0xFEFF), null-byte density, odd length, ASCII16 (even-position bytes
/// all zero) and the classic odd/even byte-sum divergence heuristic (4x
/// threshold) for STATISTICS. The full flag word is ANDed with the caller's
/// in-mask before writing `*lpiResult`; the return value reflects the unmasked
/// determination.
pub fn handle_istextunicode(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let (buf, lpi) = (engine.read_rcx()?, engine.read_r8()?);
    let byte_len = usize::try_from((engine.read_rdx()? & 0xffff_ffff).min(0x1_0000)).unwrap_or(0);
    let mut buffer = vec![0_u8; byte_len];
    let mut flags = 0_u32;
    if buf != 0 && byte_len > 0 {
        read_bytes(engine, buf, &mut buffer)?;
        if buffer.starts_with(&[0xff, 0xfe]) {
            flags |= 0x0008;
        }
        if buffer.starts_with(&[0xfe, 0xff]) {
            flags |= 0x0080;
        }
        if byte_len & 1 == 1 {
            flags |= 0x0200;
        }
        if buffer.iter().filter(|byte| **byte == 0).count() >= 2 {
            flags |= 0x1000;
        }
        let even_sum = buffer
            .iter()
            .step_by(2)
            .map(|&byte| u64::from(byte))
            .sum::<u64>();
        let odd_sum = buffer
            .iter()
            .skip(1)
            .step_by(2)
            .map(|&byte| u64::from(byte))
            .sum::<u64>();
        if even_sum >= odd_sum * 4 {
            flags |= 0x0002;
        } else if odd_sum > even_sum * 4 {
            flags |= 0x0020;
        }
        if even_sum == 0 {
            flags |= 0x0001;
        }
    }
    if lpi != 0 {
        let caller_mask = read_u32(engine, lpi)?;
        write_guest_u32(engine, lpi, flags & caller_mask)?;
    }
    return_bool(engine, flags != 0)
}

const FAKE_PROCESS_TOKEN: u64 = 0x0000_0000_7000_0001;

/// `BOOL OpenProcessToken(HANDLE ProcessHandle, DWORD DesiredAccess, PHANDLE TokenHandle)`.
fn handle_open_process_token(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _process = ctx.engine.read_rcx().context("OpenProcessToken RCX")?;
    let _access = ctx.engine.read_rdx().context("OpenProcessToken RDX")?;
    let token_out = ctx.engine.read_r8().context("OpenProcessToken R8")?;
    if token_out != 0 {
        write_guest_u64(&mut *ctx.engine, token_out, FAKE_PROCESS_TOKEN)?;
    }
    // The only state this handler touches: one alias write (ADR-0005 stage 3).
    ctx.last_error().set_process_last_error(0);
    return_bool(&mut *ctx.engine, true)
}

/// `BOOL AdjustTokenPrivileges(...)` — succeed without changing privileges.
fn handle_adjust_token_privileges(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _token = engine.read_rcx()?;
    let _disable_all = engine.read_rdx()?;
    let _new_state = engine.read_r8()?;
    let _buf_len = engine.read_r9()?;
    return_bool(engine, true)
}

/// `BOOL LookupPrivilegeValueW(LPCWSTR, LPCWSTR, PLUID)`.
fn handle_lookup_privilege_value(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _system = engine.read_rcx()?;
    let _name = engine.read_rdx()?;
    let luid = engine.read_r8()?;
    if luid != 0 {
        // LUID is 8 bytes (LowPart + HighPart).
        write_guest_u64(engine, luid, 0x20)?; // arbitrary Se* privilege id
    }
    return_bool(engine, true)
}

/// `BOOLEAN SystemFunction036(PVOID RandomBuffer, ULONG RandomBufferLength)` (RtlGenRandom).
fn handle_system_function036(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let buf = engine.read_rcx()?;
    let len = engine.read_rdx()? & 0xffff_ffff;
    let len_usize = usize::try_from(len).unwrap_or(0);
    if buf != 0 && len_usize > 0 {
        // Deterministic pseudo-random fill (not crypto-grade; enough for 7z nonces).
        let mut bytes = vec![0_u8; len_usize];
        let mut state = 0x00c0_ffee_u64;
        for byte in &mut bytes {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            *byte = u8::try_from((state >> 33) & 0xff).unwrap_or(0);
        }
        engine
            .mem_write(buf, &bytes)
            .context("SystemFunction036 write")?;
    }
    // BOOLEAN TRUE
    return_bool(engine, true)
}

/// Minimal security descriptor size claim for `GetFileSecurity*`.
const FAKE_SD_NEED: u32 = 20;

/// `BOOL GetFileSecurityW(...)` — report not enough buffer / fail soft.
fn handle_get_file_security(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _path = engine.read_rcx()?;
    let _si = engine.read_rdx()?;
    let sd = engine.read_r8()?;
    let len = engine.read_r9()? & 0xffff_ffff;
    let needed_va = arg(engine, 4).context("failed to read GetFileSecurity length needed")?;
    if needed_va != 0 {
        write_guest_u32(engine, needed_va, FAKE_SD_NEED)?;
    }
    if sd != 0 && len >= u64::from(FAKE_SD_NEED) {
        // Zeroed SD stub.
        let need = usize::try_from(FAKE_SD_NEED).unwrap_or(20);
        let zeros = vec![0_u8; need];
        engine.mem_write(sd, &zeros)?;
        return return_bool(engine, true);
    }
    return_bool(engine, false)
}

/// `BOOL SetFileSecurityW(...)` — accept.
fn handle_set_file_security(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _path = engine.read_rcx()?;
    let _si = engine.read_rdx()?;
    let _sd = engine.read_r8()?;
    return_bool(engine, true)
}

fn return_bool(engine: &mut dyn wie_cpu::CpuEngine, ok: bool) -> Result<WinApiHandlerResult> {
    let value = u64::from(ok);
    let return_address = engine
        .return_from_win64_api(value)
        .context("failed to return BOOL from ADVAPI32")?;
    Ok(WinApiHandlerResult {
        return_address,
        return_value: value,
    })
}

/// Shared legacy `RegQueryValueA/W` body.
///
/// The pre-Ex contract: the *default* (unnamed) value of `hKey`, optionally
/// after resolving `lpSubKey` (open-only — a missing key is
/// `ERROR_FILE_NOT_FOUND`), with `*lpcbData` counted in BYTES on the way in
/// and out. Unlike the Ex pair, a short buffer truncates and succeeds rather
/// than reporting `ERROR_MORE_DATA`.
fn reg_query_value(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let key = engine
        .read_rcx()
        .with_context(|| format!("failed to read RCX for {api}"))?;
    let subkey_va = engine
        .read_rdx()
        .with_context(|| format!("failed to read RDX for {api}"))?;
    let data_va = engine
        .read_r8()
        .with_context(|| format!("failed to read R8 for {api}"))?;
    let count_va = engine
        .read_r9()
        .with_context(|| format!("failed to read R9 for {api}"))?;
    let subkey = if wide {
        read_optional_utf16_string(engine, subkey_va)?
    } else {
        read_optional_ansi_string(engine, subkey_va)?
    };
    let state = &mut *ctx.state;
    let key = if subkey.is_empty() {
        key
    } else {
        match open_or_create_registry_key(state, key, subkey, false)? {
            Some((handle, _disposition)) => handle,
            None => {
                if count_va != 0 {
                    write_guest_u32(engine, count_va, 0)?;
                }
                return return_status(engine, ERROR_FILE_NOT_FOUND);
            }
        }
    };
    let Some(path) = registry_key_full_path(state, key) else {
        return return_status(engine, ERROR_INVALID_HANDLE);
    };
    let root = state.file_io.bottle_root.clone();
    let store = state.registry();
    store.ensure_loaded(root.as_deref());
    store.ensure_virtual_subtree(&path);
    let Some(value) = store.get_value(&path, "") else {
        if count_va != 0 {
            write_guest_u32(engine, count_va, 0)?;
        }
        return return_status(engine, ERROR_FILE_NOT_FOUND);
    };
    let mut capacity = 0_usize;
    if count_va != 0 {
        let mut cb_buf = [0_u8; 4];
        engine.mem_read(count_va, &mut cb_buf)?;
        capacity = usize::try_from(u32::from_le_bytes(cb_buf)).unwrap_or(usize::MAX);
    }
    let copied = value.data.len().min(capacity);
    if data_va != 0 {
        if let Some(bytes) = value.data.get(..copied) {
            engine.mem_write(data_va, bytes)?;
        }
    } else {
        // A NULL buffer is a size probe: report the stored length.
        if count_va != 0 {
            let required = u32::try_from(value.data.len()).unwrap_or(u32::MAX);
            write_guest_u32(engine, count_va, required)?;
        }
        return return_status(engine, ERROR_SUCCESS);
    }
    if count_va != 0 {
        write_guest_u32(engine, count_va, u32::try_from(copied).unwrap_or(u32::MAX))?;
    }
    return_status(engine, ERROR_SUCCESS)
}

/// Handles `ADVAPI32.dll!RegQueryValueA`.
pub fn handle_reg_query_value_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    reg_query_value(ctx, false, "RegQueryValueA")
}

/// Handles `ADVAPI32.dll!RegQueryValueW`.
pub fn handle_reg_query_value_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    reg_query_value(ctx, true, "RegQueryValueW")
}

/// Handles `ADVAPI32.dll!RegGetValueW` — the open-and-query form:
/// `RegOpenKeyEx` + `RegQueryValueEx` in one call.
///
/// Win64 ABI: 7 arguments, so `pdwType`/`pvData`/`pcbData` spill to
/// `[rsp+0x28]`/`[rsp+0x30]`/`[rsp+0x38]`. The query itself is shared with
/// `RegQueryValueExW` (buffer-size and `ERROR_MORE_DATA` semantics included).
///
/// `dwFlags`' type filter (`RRF_RT_*`) is not enforced: the store keeps one
/// typed value per name, and `pdwType` reports what is stored, so a mismatched
/// request is visible to the guest instead of silently answered with a
/// different value. `RRF_ZEROONFAIL` is likewise not honored (it is a
/// zero-on-failure convenience, not a value change).
pub fn handle_reg_get_value_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let key = engine
        .read_rcx()
        .context("failed to read RCX for RegGetValueW")?;
    let subkey_va = engine
        .read_rdx()
        .context("failed to read RDX for RegGetValueW")?;
    let value_name_va = engine
        .read_r8()
        .context("failed to read R8 for RegGetValueW")?;
    let _flags = engine
        .read_r9()
        .context("failed to read R9 for RegGetValueW")?;
    let type_va = arg(engine, 4).context("failed to read RegGetValueW pdwType")?;
    let data_va = arg(engine, 5).context("failed to read RegGetValueW pvData")?;
    let cb_va = arg(engine, 6).context("failed to read RegGetValueW pcbData")?;

    let subkey = read_optional_utf16_string(engine, subkey_va)?;
    let value_name = read_optional_utf16_string(engine, value_name_va)?;

    // `hkey` + sub-key resolve through the same open path `RegOpenKeyExW` uses;
    // an empty sub-key addresses `hkey` itself.
    let handle = if subkey.is_empty() {
        key
    } else {
        match open_or_create_registry_key(state, key, subkey, false)? {
            Some((handle, _disposition)) => handle,
            None => {
                if cb_va != 0 {
                    write_guest_u32(engine, cb_va, 0)?;
                }
                return return_status(engine, ERROR_FILE_NOT_FOUND);
            }
        }
    };
    let Some(path) = registry_key_full_path(state, handle) else {
        return return_status(engine, ERROR_INVALID_HANDLE);
    };
    query_registry_value_at(engine, state, &path, &value_name, type_va, data_va, cb_va)
}

/// Handles `ADVAPI32.dll!RegQueryValueExA`.
pub fn handle_reg_query_value_ex_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let key = engine
        .read_rcx()
        .context("failed to read RCX for RegQueryValueExA")?;
    let value_name_va = engine
        .read_rdx()
        .context("failed to read RDX for RegQueryValueExA")?;
    let _reserved = engine
        .read_r8()
        .context("failed to read R8 for RegQueryValueExA")?;
    let type_va = engine
        .read_r9()
        .context("failed to read R9 for RegQueryValueExA")?;
    let data_va = arg(engine, 4).context("failed to read RegQueryValueExA lpData")?;
    let cb_va = arg(engine, 5).context("failed to read RegQueryValueExA lpcbData")?;
    let value_name = read_optional_ansi_string(engine, value_name_va)?;
    let state = &mut *ctx.state;
    query_registry_value(engine, state, key, &value_name, type_va, data_va, cb_va)
}

/// Handles `ADVAPI32.dll!RegQueryValueExW`.
pub fn handle_reg_query_value_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let key = engine
        .read_rcx()
        .context("failed to read RCX for RegQueryValueExW")?;
    let value_name_va = engine
        .read_rdx()
        .context("failed to read RDX for RegQueryValueExW")?;
    let _reserved = engine
        .read_r8()
        .context("failed to read R8 for RegQueryValueExW")?;
    let type_va = engine
        .read_r9()
        .context("failed to read R9 for RegQueryValueExW")?;
    let data_va = arg(engine, 4).context("failed to read RegQueryValueExW lpData")?;
    let cb_va = arg(engine, 5).context("failed to read RegQueryValueExW lpcbData")?;
    let value_name = read_optional_utf16_string(engine, value_name_va)?;
    let state = &mut *ctx.state;
    query_registry_value(engine, state, key, &value_name, type_va, data_va, cb_va)
}

/// Shared `RegQueryValueEx` body — the A/W variants differ only in how the
/// value name is decoded.
///
/// Semantics follow real Windows: the stored type is returned regardless of
/// what the caller requested; `*lpcbData` is the buffer size in and the actual
/// byte count out; a buffer that is too small returns `ERROR_MORE_DATA` with
/// the required size and `*lpData` untouched; a `NULL` `lpData` is a size
/// probe that returns `ERROR_SUCCESS`.
fn query_registry_value(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    key: u64,
    value_name: &str,
    type_va: u64,
    data_va: u64,
    cb_va: u64,
) -> Result<WinApiHandlerResult> {
    let Some(path) = registry_key_full_path(state, key) else {
        return return_status(engine, ERROR_INVALID_HANDLE);
    };
    query_registry_value_at(engine, state, &path, value_name, type_va, data_va, cb_va)
}

/// [`query_registry_value`]'s body, addressed by full registry path.
///
/// Split out for `RegGetValueW`, which resolves its key as `hkey` + an optional
/// sub-key instead of through a handle.
fn query_registry_value_at(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    path: &str,
    value_name: &str,
    type_va: u64,
    data_va: u64,
    cb_va: u64,
) -> Result<WinApiHandlerResult> {
    let root = state.file_io.bottle_root.clone();
    let store = state.registry();
    store.ensure_loaded(root.as_deref());
    store.ensure_virtual_subtree(path);
    let Some(value) = store.get_value(path, value_name) else {
        // Real Windows zeroes *lpcbData when the value is missing.
        if cb_va != 0 {
            write_guest_u32(engine, cb_va, 0)?;
        }
        return return_status(engine, ERROR_FILE_NOT_FOUND);
    };
    if type_va != 0 {
        write_guest_u32(engine, type_va, value.value_type)?;
    }
    let required = u32::try_from(value.data.len()).unwrap_or(u32::MAX);
    if cb_va == 0 {
        return return_status(engine, ERROR_SUCCESS);
    }
    let mut cb_buf = [0_u8; 4];
    engine.mem_read(cb_va, &mut cb_buf)?;
    let capacity = u32::from_le_bytes(cb_buf);
    write_guest_u32(engine, cb_va, required)?;
    if data_va == 0 {
        // Size probe: the caller wants the required size, not the data.
        return return_status(engine, ERROR_SUCCESS);
    }
    if required > capacity {
        // Real Windows leaves *lpData untouched on ERROR_MORE_DATA; the caller
        // is expected to retry with a buffer of the reported size.
        return return_status(engine, ERROR_MORE_DATA);
    }
    if !value.data.is_empty() {
        engine.mem_write(data_va, &value.data)?;
    }
    return_status(engine, ERROR_SUCCESS)
}

/// Handles `ADVAPI32.dll!RegSetValueExA`.
pub fn handle_reg_set_value_ex_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let key = engine
        .read_rcx()
        .context("failed to read RCX for RegSetValueExA")?;
    let value_name_va = engine
        .read_rdx()
        .context("failed to read RDX for RegSetValueExA")?;
    let _reserved = engine
        .read_r8()
        .context("failed to read R8 for RegSetValueExA")?;
    let value_type = engine
        .read_r9()
        .context("failed to read R9 for RegSetValueExA")?;
    let value_type = u32::try_from(value_type & 0xffff_ffff).unwrap_or(0);
    let data_va = arg(engine, 4).context("failed to read RegSetValueExA lpData")?;
    let cb_data = low_u32(arg(engine, 5)?, "RegSetValueExA cbData")?;
    let value_name = read_optional_ansi_string(engine, value_name_va)?;
    let state = &mut *ctx.state;
    set_registry_value(engine, state, key, value_name, value_type, data_va, cb_data)
}

/// Handles `ADVAPI32.dll!RegSetValueExW`.
pub fn handle_reg_set_value_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let key = engine
        .read_rcx()
        .context("failed to read RCX for RegSetValueExW")?;
    let value_name_va = engine
        .read_rdx()
        .context("failed to read RDX for RegSetValueExW")?;
    let _reserved = engine
        .read_r8()
        .context("failed to read R8 for RegSetValueExW")?;
    let value_type = engine
        .read_r9()
        .context("failed to read R9 for RegSetValueExW")?;
    let value_type = u32::try_from(value_type & 0xffff_ffff).unwrap_or(0);
    let data_va = arg(engine, 4).context("failed to read RegSetValueExW lpData")?;
    let cb_data = low_u32(arg(engine, 5)?, "RegSetValueExW cbData")?;
    let value_name = read_optional_utf16_string(engine, value_name_va)?;
    let state = &mut *ctx.state;
    set_registry_value(engine, state, key, value_name, value_type, data_va, cb_data)
}

/// Shared `RegSetValueEx` body — stores the raw bytes exactly as given
/// (`REG_SZ` keeps its terminating NUL, `REG_DWORD` its 4 bytes) and writes the
/// whole hive through to disk so the value survives a relaunch.
fn set_registry_value(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    key: u64,
    value_name: String,
    value_type: u32,
    data_va: u64,
    cb_data: u32,
) -> Result<WinApiHandlerResult> {
    let Some(path) = registry_key_full_path(state, key) else {
        return return_status(engine, ERROR_INVALID_HANDLE);
    };
    let data_len = usize::try_from(cb_data).unwrap_or(0);
    if data_len > 0 && data_va == 0 {
        return return_status(engine, ERROR_INVALID_PARAMETER);
    }
    let data = if data_len == 0 {
        Vec::new()
    } else {
        let mut buf = vec![0_u8; data_len];
        engine.mem_read(data_va, &mut buf)?;
        buf
    };
    let root = state.file_io.bottle_root.clone();
    {
        let store = state.registry();
        store.ensure_loaded(root.as_deref());
        store.set_value(
            &path,
            crate::registry::RegistryValue::new(value_name, value_type, data),
        );
    }
    if root.is_some() {
        state.registry().persist(root.as_deref());
    }
    return_status(engine, ERROR_SUCCESS)
}

/// Handles `ADVAPI32.dll!RegDeleteValueA`.
pub fn handle_reg_delete_value_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let key = engine
        .read_rcx()
        .context("failed to read RCX for RegDeleteValueA")?;
    let value_name_va = engine
        .read_rdx()
        .context("failed to read RDX for RegDeleteValueA")?;
    let value_name = read_optional_ansi_string(engine, value_name_va)?;
    let state = &mut *ctx.state;
    delete_registry_value(engine, state, key, &value_name)
}

/// Handles `ADVAPI32.dll!RegDeleteValueW` (reached via soft dispatch; not in
/// the dense `WinApiId` table because no current guest imports it directly).
pub fn handle_reg_delete_value_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let key = engine
        .read_rcx()
        .context("failed to read RCX for RegDeleteValueW")?;
    let value_name_va = engine
        .read_rdx()
        .context("failed to read RDX for RegDeleteValueW")?;
    let value_name = read_optional_utf16_string(engine, value_name_va)?;
    let state = &mut *ctx.state;
    delete_registry_value(engine, state, key, &value_name)
}

/// Shared `RegDeleteValue` body.
fn delete_registry_value(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    key: u64,
    value_name: &str,
) -> Result<WinApiHandlerResult> {
    let Some(path) = registry_key_full_path(state, key) else {
        return return_status(engine, ERROR_INVALID_HANDLE);
    };
    let root = state.file_io.bottle_root.clone();
    let deleted = {
        let store = state.registry();
        store.ensure_loaded(root.as_deref());
        store.delete_value(&path, value_name)
    };
    if deleted && root.is_some() {
        state.registry().persist(root.as_deref());
    }
    return_status(
        engine,
        if deleted {
            ERROR_SUCCESS
        } else {
            ERROR_FILE_NOT_FOUND
        },
    )
}

/// Handles `ADVAPI32.dll!RegDeleteKeyW`.
pub fn handle_reg_delete_key_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let parent = engine.read_rcx().context("RegDeleteKeyW RCX")?;
    let subkey_va = engine.read_rdx().context("RegDeleteKeyW RDX")?;
    let subkey = read_optional_utf16_string(engine, subkey_va)?;
    delete_registry_key(engine, state, parent, &subkey)
}

/// Handles `ADVAPI32.dll!RegDeleteKeyA`.
pub fn handle_reg_delete_key_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let parent = engine.read_rcx().context("RegDeleteKeyA RCX")?;
    let subkey_va = engine.read_rdx().context("RegDeleteKeyA RDX")?;
    let subkey = read_optional_ansi_string(engine, subkey_va)?;
    delete_registry_key(engine, state, parent, &subkey)
}

/// Shared `RegDeleteKey` body: drops every handle record resolving to the
/// deleted path (or a subpath) and all values stored at-or-below it.
fn delete_registry_key(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    parent: u64,
    subkey: &str,
) -> Result<WinApiHandlerResult> {
    let Some(parent_path) = registry_key_full_path(state, parent) else {
        return return_status(engine, ERROR_INVALID_HANDLE);
    };
    let full_path = if parent_path.is_empty() {
        subkey.to_owned()
    } else {
        format!("{parent_path}\\{subkey}")
    };
    let prefix = format!("{full_path}\\");
    let doomed: Vec<u64> = state
        .process
        .registry_keys
        .iter()
        .filter(|k| {
            let Some(path) = registry_key_full_path(state, k.handle) else {
                return false;
            };
            path == full_path || path.starts_with(&prefix)
        })
        .map(|k| k.handle)
        .collect();
    state
        .process
        .registry_keys
        .retain(|k| !doomed.contains(&k.handle));
    let root = state.file_io.bottle_root.clone();
    let had_values = {
        let store = state.registry();
        store.ensure_loaded(root.as_deref());
        store.delete_key(&full_path)
    };
    let removed = had_values || !doomed.is_empty();
    if removed && root.is_some() {
        state.registry().persist(root.as_deref());
    }
    return_status(
        engine,
        if removed {
            ERROR_SUCCESS
        } else {
            ERROR_FILE_NOT_FOUND
        },
    )
}

/// `LSTATUS RegFlushKey(HKEY)` — values are write-through to the bottle hive
/// at mutation time, so the flush persists again (belt-and-braces) and
/// succeeds.
fn handle_reg_flush_key(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _key = engine.read_rcx().context("RegFlushKey RCX")?;
    let root = state.file_io.bottle_root.clone();
    if root.is_some() {
        state.registry().persist(root.as_deref());
    }
    return_status(engine, ERROR_SUCCESS)
}

/// `LSTATUS RegQueryInfoKeyW/A(HKEY, LPTSTR lpClass, LPDWORD lpcchClass, LPDWORD lpReserved,
/// LPDWORD lpcSubKeys, LPDWORD lpcbMaxSubKeyLen, LPDWORD lpcbMaxClassLen, LPDWORD lpcValues,
/// LPDWORD lpcbMaxValueNameLen, LPDWORD lpcbMaxValueLen, LPDWORD lpcbSecurityDescriptor,
/// PFILETIME lpftLastWriteTime)`
fn handle_reg_query_info_key(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let key = engine.read_rcx().context("RegQueryInfoKey RCX")?;
    if registry_key_full_path(state, key).is_none() {
        return return_status(engine, ERROR_INVALID_HANDLE);
    }
    let subkey_count = state
        .process
        .registry_keys
        .iter()
        .filter(|k| k.parent == key)
        .count() as u32;
    let max_subkey_len = state
        .process
        .registry_keys
        .iter()
        .filter(|k| k.parent == key)
        .map(|k| k.subkey.len() as u32)
        .max()
        .unwrap_or(0);

    // `lpcValues` and the two maximum lengths, so a caller that sizes its
    // enumeration buffers from this call gets the seeded values too.
    let (value_count, max_value_name_len, max_value_len) = registry_key_full_path(state, key)
        .map(|path| {
            let root = state.file_io.bottle_root.clone();
            let store = state.registry();
            store.ensure_loaded(root.as_deref());
            store.ensure_virtual_subtree(&path);
            let values = store.values_at(&path);
            (
                u32::try_from(values.len()).unwrap_or(u32::MAX),
                values
                    .iter()
                    .map(|value| {
                        u32::try_from(value.name.encode_utf16().count())
                            .unwrap_or(u32::MAX)
                            .saturating_add(1)
                            .saturating_mul(2)
                    })
                    .max()
                    .unwrap_or(0),
                values
                    .iter()
                    .map(|value| u32::try_from(value.data.len()).unwrap_or(u32::MAX))
                    .max()
                    .unwrap_or(0),
            )
        })
        .unwrap_or((0, 0, 0));

    let lpcch_class = engine.read_r8().context("RegQueryInfoKey R8")?;
    if lpcch_class != 0 {
        write_guest_u32(engine, lpcch_class, 0)?;
    }
    let out_u32s: [(usize, u32); 7] = [
        (4, subkey_count),
        (5, max_subkey_len),
        (6, 0),
        (7, value_count),
        (8, max_value_name_len),
        (9, max_value_len),
        (10, 0),
    ];
    for (slot, val) in out_u32s {
        let ptr = arg(engine, slot)?;
        if ptr != 0 {
            write_guest_u32(engine, ptr, val)?;
        }
    }
    let ft_ptr = arg(engine, 11)?;
    if ft_ptr != 0 {
        write_guest_u64(engine, ft_ptr, 0)?;
    }
    return_status(engine, ERROR_SUCCESS)
}

/// `LSTATUS RegSaveKeyW(HKEY, LPCWSTR, LPSECURITY_ATTRIBUTES)` — documented
/// no-op: the host hive already persists per-bottle, and no guest file is
/// written.
fn handle_reg_save_key(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _key = engine.read_rcx().context("RegSaveKey RCX")?;
    return_status(engine, ERROR_SUCCESS)
}

/// Resolve a key handle to its full hive path (`HKCU\Software\...`).
///
/// Walks the parent chain of the key record up to the root-handle constant the
/// guest passed to `RegOpenKey*`/`RegCreateKeyEx*`. Returns `None` for an
/// unknown handle (the callers report `ERROR_INVALID_HANDLE`).
pub(crate) fn registry_key_full_path(state: &WinApiState, key: u64) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut current = key;
    loop {
        if let Some(prefix) = crate::registry::root_prefix(current) {
            parts.push(prefix.to_owned());
            break;
        }
        let record = state
            .process
            .registry_keys
            .iter()
            .find(|key_record| key_record.handle == current)?;
        parts.push(record.subkey.clone());
        current = record.parent;
    }
    parts.reverse();
    Some(parts.join("\\"))
}

/// Handles `ADVAPI32.dll!RegCloseKey`.
pub fn handle_reg_close_key(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _key = engine
        .read_rcx()
        .context("failed to read RCX for RegCloseKey")?;

    return_status(engine, ERROR_SUCCESS)
}

/// Handles `ADVAPI32.dll!InitializeSecurityDescriptor`.
pub fn handle_initialize_security_descriptor(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let security_descriptor_va = engine
        .read_rcx()
        .context("failed to read RCX for InitializeSecurityDescriptor")?;

    if security_descriptor_va != 0 {
        // Minimal SECURITY_DESCRIPTOR-like marker. Enough for code that only
        // expects the call to succeed.
        write_guest_u32(engine, security_descriptor_va, 1)?;
    }

    ctx.finish(1)
}

/// Handles `ADVAPI32.dll!SetSecurityDescriptorDacl`.
pub fn handle_set_security_descriptor_dacl(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let security_descriptor_va = engine
        .read_rcx()
        .context("failed to read RCX for SetSecurityDescriptorDacl")?;
    let _dacl_present = engine
        .read_rdx()
        .context("failed to read RDX for SetSecurityDescriptorDacl")?;
    let _dacl_va = engine
        .read_r8()
        .context("failed to read R8 for SetSecurityDescriptorDacl")?;
    let _dacl_defaulted = engine
        .read_r9()
        .context("failed to read R9 for SetSecurityDescriptorDacl")?;

    let return_value = u64::from(security_descriptor_va != 0);

    ctx.finish(return_value)
}

/// `LSTATUS RegEnumKeyExA/W(HKEY, DWORD, LPTSTR, LPDWORD, ...)`.
fn handle_reg_enum_key_ex(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hkey = engine.read_rcx()?;
    let index = engine.read_rdx()? & 0xffff_ffff;
    let name_buf = engine.read_r8()?;
    let name_len_va = engine.read_r9()?;
    let _reserved = arg(engine, 4)
        .context("failed to read lpReserved")
        .unwrap_or(0);
    let _class = arg(engine, 5)
        .context("failed to read lpClass")
        .unwrap_or(0);
    let _class_len = arg(engine, 6)
        .context("failed to read lpcClass")
        .unwrap_or(0);
    let _ft = arg(engine, 7)
        .context("failed to read lpftLastWriteTime")
        .unwrap_or(0);

    // Gather both open in-memory subkeys and persisted/seeded subkeys.
    let mut subkeys: Vec<String> = state
        .process
        .registry_keys
        .iter()
        .filter(|k| k.parent == hkey)
        .map(|k| k.subkey.clone())
        .collect();
    if let Some(parent_path) = registry_key_full_path(state, hkey) {
        let root = state.file_io.bottle_root.clone();
        let store = state.registry();
        store.ensure_loaded(root.as_deref());
        store.ensure_virtual_subtree(&parent_path);
        for child in store.subkeys(&parent_path) {
            if !subkeys.iter().any(|k| k.eq_ignore_ascii_case(&child)) {
                subkeys.push(child);
            }
        }
    }

    let idx = usize::try_from(index).unwrap_or(usize::MAX);
    let Some(name) = subkeys.get(idx) else {
        return return_status(engine, ERROR_NO_MORE_ITEMS);
    };
    if name_buf == 0 || name_len_va == 0 {
        return return_status(engine, ERROR_INVALID_PARAMETER);
    }
    let mut len_buf = [0_u8; 4];
    engine.mem_read(name_len_va, &mut len_buf)?;
    let buf_len = u32::from_le_bytes(len_buf);
    if wide {
        let units: Vec<u16> = name.encode_utf16().collect();
        let needed = u32::try_from(units.len()).unwrap_or(0);
        if needed >= buf_len {
            write_guest_u32(engine, name_len_va, needed.saturating_add(1))?;
            return return_status(engine, ERROR_INSUFFICIENT_BUFFER);
        }
        let mut bytes = Vec::with_capacity(units.len().saturating_mul(2).saturating_add(2));
        for u in &units {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        bytes.extend_from_slice(&0_u16.to_le_bytes());
        engine.mem_write(name_buf, &bytes)?;
        write_guest_u32(engine, name_len_va, needed)?;
    } else {
        let raw = name.as_bytes();
        let needed = u32::try_from(raw.len()).unwrap_or(0);
        if needed >= buf_len {
            write_guest_u32(engine, name_len_va, needed.saturating_add(1))?;
            return return_status(engine, ERROR_INSUFFICIENT_BUFFER);
        }
        let mut bytes = Vec::with_capacity(raw.len().saturating_add(1));
        bytes.extend_from_slice(raw);
        bytes.push(0);
        engine.mem_write(name_buf, &bytes)?;
        write_guest_u32(engine, name_len_va, needed)?;
    }
    return_status(engine, ERROR_SUCCESS)
}

/// `LSTATUS RegEnumValueW(HKEY, DWORD dwIndex, LPWSTR lpValueName,
/// LPDWORD lpcchValueName, LPDWORD lpReserved, LPDWORD lpType, LPBYTE lpData,
/// LPDWORD lpcbData)`
///
/// Walks the key's values in the order the store holds them — persisted first,
/// then virtual. Wine's `msacm32`/`msvfw32` build their codec and video-driver
/// lists this way, so this is the call that turns a seeded
/// `Drivers32` subtree ([`crate::registry`]) into registered drivers.
fn handle_reg_enum_value(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hkey = engine.read_rcx()?;
    let index = usize::try_from(engine.read_rdx()? & 0xffff_ffff).unwrap_or(usize::MAX);
    let name_va = engine.read_r8()?;
    let name_len_va = engine.read_r9()?;
    let _reserved = arg(engine, 4).unwrap_or(0);
    let type_va = arg(engine, 5).unwrap_or(0);
    let data_va = arg(engine, 6).unwrap_or(0);
    let cb_va = arg(engine, 7).unwrap_or(0);

    let Some(path) = registry_key_full_path(state, hkey) else {
        return return_status(engine, ERROR_INVALID_HANDLE);
    };
    // Copy what the call needs out of the store, so the engine borrow below is
    // the only one live.
    let (name, value_type, data) = {
        let root = state.file_io.bottle_root.clone();
        let store = state.registry();
        store.ensure_loaded(root.as_deref());
        store.ensure_virtual_subtree(&path);
        let Some(value) = store.values_at(&path).get(index).copied() else {
            return return_status(engine, ERROR_NO_MORE_ITEMS);
        };
        (value.name.clone(), value.value_type, value.data.clone())
    };

    if name_va != 0 && name_len_va != 0 {
        let units: Vec<u16> = name.encode_utf16().collect();
        let required = u32::try_from(units.len())
            .unwrap_or(u32::MAX)
            .saturating_add(1);
        let capacity = read_u32(engine, name_len_va)?;
        if capacity < required {
            write_guest_u32(engine, name_len_va, required)?;
            return return_status(engine, ERROR_MORE_DATA);
        }
        let mut bytes = Vec::with_capacity(units.len().saturating_mul(2).saturating_add(2));
        for unit in &units {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes.extend_from_slice(&0_u16.to_le_bytes());
        engine.mem_write(name_va, &bytes)?;
        write_guest_u32(engine, name_len_va, required.saturating_sub(1))?;
    }
    if type_va != 0 {
        write_guest_u32(engine, type_va, value_type)?;
    }
    if cb_va != 0 {
        let required = u32::try_from(data.len()).unwrap_or(u32::MAX);
        let capacity = read_u32(engine, cb_va)?;
        if data_va == 0 || capacity < required {
            write_guest_u32(engine, cb_va, required)?;
            if data_va != 0 {
                return return_status(engine, ERROR_MORE_DATA);
            }
        } else {
            engine.mem_write(data_va, &data)?;
            write_guest_u32(engine, cb_va, required)?;
        }
    }
    return_status(engine, ERROR_SUCCESS)
}

/// Look up an existing registry key handle; `None` when the key is absent.
/// Shared by every registry-key entry point so they all agree on how a
/// (parent, subkey) pair resolves.
fn find_registry_key(state: &WinApiState, parent: u64, subkey: &str) -> Option<u64> {
    state
        .process
        .registry_keys
        .iter()
        .find(|key| key.parent == parent && key.subkey == subkey)
        .map(|key| key.handle)
}

/// Resolve a registry key, creating it when absent only if `allow_create` is set.
///
/// Only `RegCreateKeyEx*` may materialize a key: `RegOpenKeyEx*` and the
/// legacy `RegOpenKey*` must report a key the store does not know as missing
/// instead. A key that *is* in the store — seeded (`Drivers32`, the system
/// certificate stores) or written in an earlier session — opens without
/// creating anything, which is how a guest reaches a key it never wrote.
/// Returns `Ok(None)` when the key is absent and creation is not permitted; the
/// disposition follows the real REG_CREATED_NEW_KEY / REG_OPENED_EXISTING_KEY
/// constants otherwise.
pub(crate) fn open_or_create_registry_key(
    state: &mut WinApiState,
    parent: u64,
    subkey: String,
    allow_create: bool,
) -> Result<Option<(u64, u32)>> {
    if let Some(handle) = find_registry_key(state, parent, &subkey) {
        return Ok(Some((handle, REG_OPENED_EXISTING_KEY)));
    }

    let exists = store_has_key(state, parent, &subkey);
    if !allow_create && !exists {
        return Ok(None);
    }

    let disposition = if exists {
        REG_OPENED_EXISTING_KEY
    } else {
        REG_CREATED_NEW_KEY
    };
    let handle = push_registry_key(state, parent, subkey)?;
    Ok(Some((handle, disposition)))
}

/// Whether the store holds the key `parent` + `subkey` names.
fn store_has_key(state: &mut WinApiState, parent: u64, subkey: &str) -> bool {
    let Some(parent_path) = registry_key_full_path(state, parent) else {
        return false;
    };
    let path = if subkey.is_empty() {
        parent_path
    } else {
        format!("{parent_path}\\{subkey}")
    };
    let root = state.file_io.bottle_root.clone();
    let store = state.registry();
    store.ensure_loaded(root.as_deref());
    store.ensure_virtual_subtree(&path);
    store.has_key(&path)
}

/// Record a new open key handle for `parent` + `subkey`.
fn push_registry_key(state: &mut WinApiState, parent: u64, subkey: String) -> Result<u64> {
    let handle = state.process.next_registry_key_handle.as_u64();
    state.process.next_registry_key_handle = crate::RegistryKeyHandle::from(
        state
            .process
            .next_registry_key_handle
            .as_u64()
            .checked_add(1)
            .context("registry key handle overflow")?,
    );

    state.process.registry_keys.push(RegistryKey {
        handle,
        parent,
        subkey,
    });

    Ok(handle)
}

fn return_status(engine: &mut dyn wie_cpu::CpuEngine, status: u64) -> Result<WinApiHandlerResult> {
    let return_address = engine
        .return_from_win64_api(status)
        .context("failed to return registry status")?;

    Ok(WinApiHandlerResult {
        return_address,
        return_value: status,
    })
}

fn read_optional_ansi_string(engine: &mut dyn wie_cpu::CpuEngine, address: u64) -> Result<String> {
    if address == 0 {
        Ok(String::new())
    } else {
        read_guest_ansi_lossy(engine, address, 1024)
    }
}

fn read_optional_utf16_string(engine: &mut dyn wie_cpu::CpuEngine, address: u64) -> Result<String> {
    if address == 0 {
        Ok(String::new())
    } else {
        read_guest_utf16_lossy(engine, address, 1024)
    }
}

#[cfg(test)]
mod tests;
