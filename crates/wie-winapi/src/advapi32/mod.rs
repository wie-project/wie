use crate::guest_memory::{
    read_bytes, read_u32, write_u32 as write_guest_u32, write_u64 as write_guest_u64,
};
use crate::guest_string::{
    read_ansi_lossy as read_guest_ansi_lossy, read_utf16_lossy as read_guest_utf16_lossy,
};
use crate::kernel32::{allocate_fake_heap_block, low_u32};
use crate::win64_args::arg;
use crate::{HandlerContext, RegistryKey, WinApiHandlerResult, WinApiState};
use anyhow::{Context, Result};

mod compat;
pub(crate) mod credentials;
pub(crate) mod crypt;
pub(crate) mod etw;
pub(crate) use compat::EXPORTS as COMPAT_EXPORTS;
mod lsa;
pub(crate) mod security;
pub mod services;

const ERROR_SUCCESS: u64 = 0;
const ERROR_NOT_ENOUGH_MEMORY: u64 = 8;
const ERROR_FILE_NOT_FOUND: u64 = 2;
const ERROR_INVALID_HANDLE: u64 = 6;
const ERROR_INVALID_PARAMETER: u64 = 87;
/// Win32 `ERROR_ALREADY_EXISTS` — the target key of a rename is taken.
const ERROR_ALREADY_EXISTS: u64 = 183;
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
    "gettokeninformation",
    "cryptacquirecontexta",
    "cryptacquirecontextw",
    "cryptcontextaddref",
    "cryptcreatehash",
    "cryptderivekey",
    "cryptdestroyhash",
    "cryptdestroykey",
    "cryptdecrypt",
    "cryptencrypt",
    "cryptenumprovidersa",
    "cryptenumprovidersw",
    "cryptenumprovidertypesa",
    "cryptenumprovidertypesw",
    "cryptgenrandom",
    "cryptgethashparam",
    "crypthashdata",
    "cryptreleasecontext",
    "buildtrusteewithsidw",
    "setentriesinaclw",
    "closeservicehandle",
    "controlservice",
    "createservicea",
    "createservicew",
    "deleteservice",
    "eventactivityidcontrol",
    "eventenabled",
    "eventregister",
    "eventsetinformation",
    "eventunregister",
    "eventwrite",
    "registereventsourcew",
    "deregistereventsource",
    "reporteventw",
    "setkernelobjectsecurity",
    "eventwritetransfer",
    "enumservicesstatusexa",
    "enumservicesstatusexw",
    "getfilesecuritya",
    "getfilesecurityw",
    "getsecuritydescriptorcontrol",
    "getsecuritydescriptordacl",
    "getsecuritydescriptorgroup",
    "getsecuritydescriptorowner",
    "getsecuritydescriptorsacl",
    "getlengthsid",
    "copysid",
    "getsidsubauthority",
    "getsidsubauthoritycount",
    "getsecurityinfo",
    "isvalidsecuritydescriptor",
    "isvalidsid",
    "getusernamea",
    "getusernamew",
    "getcurrenthwprofilea",
    "lookupaccountnamew",
    "lookupaccountsidw",
    "lsaclose",
    "lsafreememory",
    "lsalookupsids",
    "lsaopenpolicy",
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
    "privilegecheck",
    "regcreatekeya",
    "regcreatekeyexw",
    "regcreatekeyw",
    "regdeletekeya",
    "regdeletekeyw",
    "regdeletevaluew",
    "regenumkeya",
    "regenumkeyexa",
    "regenumkeyexw",
    "regenumkeyw",
    "regenumvaluea",
    "regenumvaluew",
    "regflushkey",
    "reggetvaluew",
    "regopencurrentuser",
    "regopenkeyexw",
    "regopenkeytransactedw",
    "addace",
    "closetrace",
    "controltracea",
    "controltracew",
    "cryptexportkey",
    "cryptgetuserkey",
    "enabletrace",
    "getaclinformation",
    "getkernelobjectsecurity",
    "getsidlengthrequired",
    "initializesid",
    "istokenrestricted",
    "makeabsolutesd",
    "makeselfrelativesd",
    "opentracea",
    "opentracew",
    "processtrace",
    "queryserviceobjectsecurity",
    "setsecuritydescriptorcontrol",
    "setserviceobjectsecurity",
    "starttracea",
    "starttracew",
    "tracesetinformation",
    "regqueryinfokeya",
    "regqueryinfokeyw",
    "regqueryvaluea",
    "regqueryvaluew",
    "regsavekeya",
    "regsavekeyw",
    "setfilesecuritya",
    "setfilesecurityw",
    "systemfunction036",
    // The Chromium delay-load surface: SIDs, ACLs, security descriptors, tokens.
    "accesscheck",
    "addconditionalace",
    "addmandatoryace",
    "allocateandinitializesid",
    "buildexplicitaccesswithnamew",
    "buildsecuritydescriptorw",
    "checktokenmembership",
    "safercloselevel",
    "safercomputetokenfromlevel",
    "saferidentifylevel",
    "convertsidtostringsidw",
    "convertstringsidtosidw",
    "convertstringsecuritydescriptortosecuritydescriptorw",
    "convertsecuritydescriptortostringsecuritydescriptorw",
    "getsecuritydescriptorlength",
    "regdeletetreew",
    "createprocessasuserw",
    "createrestrictedtoken",
    "createwellknownsid",
    "duplicatetoken",
    "duplicatetokenex",
    "equalsid",
    "freesid",
    "getace",
    "getnamedsecurityinfow",
    "impersonateanonymoustoken",
    "impersonateloggedonuser",
    "impersonatenamedpipeclient",
    "impersonateself",
    "initializeacl",
    "addaccessallowedace",
    "addaccessallowedaceex",
    "addaccessdeniedaceex",
    "setsecuritydescriptorgroup",
    "setsecuritydescriptorowner",
    "isvalidacl",
    "mapgenericmask",
    "openthreadtoken",
    "reverttoself",
    "setnamedsecurityinfow",
    "setsecurityinfo",
    "setthreadtoken",
    "settokeninformation",
    // The CSP parameters WIE answers with an `NTE_*` rather than a value.
    "cryptgetprovparam",
    "cryptsethashparam",
    "cryptsignhashw",
    "cryptimportkey",
    "cryptverifysignaturea",
    "cryptverifysignaturew",
    // Registry calls whose answer is a constant.
    "regdeletekeyexw",
    "regrenamekey",
    "regdisablepredefinedcache",
    "regnotifychangekeyvalue",
];

/// Soft-dispatch path for ADVAPI32 exports not yet in the dense `WinApiId` table.
pub(crate) fn soft_handler(name: &str) -> Option<crate::soft_dispatch::SoftHandler> {
    let handler: crate::soft_dispatch::SoftHandler = match name.to_ascii_lowercase().as_str() {
        // Service Control Manager: create/open/query/control/enumerate services
        // and run a service main through StartServiceCtrlDispatcher.
        "openscmanagera" => services::handle_open_sc_manager_a,

        "openscmanagerw" => services::handle_open_sc_manager_w,

        "createservicea" => services::handle_create_service_a,

        "createservicew" => services::handle_create_service_w,

        "openservicea" => services::handle_open_service_a,

        "openservicew" => services::handle_open_service_w,

        "deleteservice" => services::handle_delete_service,

        "startservicea" => services::handle_start_service_a,

        "startservicew" => services::handle_start_service_w,

        "controlservice" => services::handle_control_service,

        "queryservicestatus" => services::handle_query_service_status,

        "queryservicestatusex" => services::handle_query_service_status_ex,

        "queryserviceconfiga" => services::handle_query_service_config_a,

        "queryserviceconfigw" => services::handle_query_service_config_w,

        "enumservicesstatusexa" => services::handle_enum_services_status_ex_a,

        "enumservicesstatusexw" => services::handle_enum_services_status_ex_w,

        "startservicectrldispatchera" => services::handle_start_service_ctrl_dispatcher_a,

        "startservicectrldispatcherw" => services::handle_start_service_ctrl_dispatcher_w,

        "registerservicectrlhandlera" => services::handle_register_service_ctrl_handler_a,

        "registerservicectrlhandlerw" => services::handle_register_service_ctrl_handler_w,

        "registerservicectrlhandlerexa" => services::handle_register_service_ctrl_handler_ex_a,

        "registerservicectrlhandlerexw" => services::handle_register_service_ctrl_handler_ex_w,

        "setservicestatus" => services::handle_set_service_status,

        "closeservicehandle" => services::handle_close_service_handle,

        "regopencurrentuser" => handle_reg_open_current_user,

        "regopenkeyexw" | "regopenkeytransactedw" => handle_reg_open_key_ex_w,

        "regqueryinfokeyw" | "regqueryinfokeya" => handle_reg_query_info_key,

        // The legacy pair Wine's PE shell32 reaches for the explorer settings.
        "reggetvaluew" => handle_reg_get_value_w,

        "regqueryvaluew" => handle_reg_query_value_w,

        "regqueryvaluea" => handle_reg_query_value_a,

        "regcreatekeyexw" => handle_reg_create_key_ex_w,

        // The legacy pair Wine's PE code reaches from `kernelbase`.
        "regcreatekeyw" => handle_reg_create_key_w,

        "regcreatekeya" => handle_reg_create_key_a,

        "regenumkeyexw" => |ctx| handle_reg_enum_key_ex(ctx, true),

        "regenumkeyexa" => |ctx| handle_reg_enum_key_ex(ctx, false),

        "regenumkeyw" => |ctx| handle_reg_enum_key(ctx, true),

        "regenumkeya" => |ctx| handle_reg_enum_key(ctx, false),

        "regenumvaluew" | "regenumvaluea" => handle_reg_enum_value,

        "regdeletevaluew" => handle_reg_delete_value_w,

        "regdeletekeyw" => handle_reg_delete_key_w,

        "regdeletetreew" => handle_reg_delete_tree_w,

        "regdeletekeya" => handle_reg_delete_key_a,

        "regflushkey" => handle_reg_flush_key,

        "regsavekeyw" | "regsavekeya" => handle_reg_save_key,

        // The CryptoAPI CSP surface: Windows exports these from `advapi32.dll`,
        // and Wine's `crypt32.dll` forwards them here, so the handlers live
        // beside the registry ones in `crypt.rs`.
        "cryptacquirecontexta" => crypt::handle_crypt_acquire_context_a,

        "cryptacquirecontextw" => crypt::handle_crypt_acquire_context_w,

        "cryptcontextaddref" => crypt::handle_crypt_context_add_ref,

        "cryptenumprovidersa" => |ctx| crypt::handle_crypt_enum_providers(ctx, false),

        "cryptenumprovidersw" => |ctx| crypt::handle_crypt_enum_providers(ctx, true),

        "cryptenumprovidertypesa" => |ctx| crypt::handle_crypt_enum_provider_types(ctx, false),

        "cryptenumprovidertypesw" => |ctx| crypt::handle_crypt_enum_provider_types(ctx, true),

        "cryptreleasecontext" => crypt::handle_crypt_release_context,

        "cryptgenrandom" => crypt::handle_crypt_gen_random,

        "cryptcreatehash" => crypt::handle_crypt_create_hash,

        "cryptderivekey" => crypt::handle_crypt_derive_key,

        "cryptdestroyhash" => crypt::handle_crypt_destroy_hash,

        "cryptdestroykey" => crypt::handle_crypt_destroy_key,

        "cryptencrypt" => crypt::handle_crypt_encrypt,

        "cryptdecrypt" => crypt::handle_crypt_decrypt,

        "crypthashdata" => crypt::handle_crypt_hash_data,

        "cryptgethashparam" => crypt::handle_crypt_get_hash_param,

        "openprocesstoken" => handle_open_process_token,

        "adjusttokenprivileges" => handle_adjust_token_privileges,
        "privilegecheck" => handle_privilege_check,

        "gettokeninformation" => handle_get_token_information,

        "lookupaccountnamew" => lsa::handle_lookup_account_name_w,
        "lookupaccountsidw" => handle_lookup_account_sid::<true>,

        "lsaclose" => lsa::handle_close,

        "lsafreememory" => lsa::handle_free_memory,

        "lsalookupsids" => lsa::handle_lookup_sids,

        "lsaopenpolicy" => lsa::handle_open_policy,

        "lookupprivilegevaluew" | "lookupprivilegevaluea" => handle_lookup_privilege_value,

        "systemfunction036" => handle_system_function036,

        // `advapi32` only re-exports the identity getters; kernel32 serves them.
        "getcurrenthwprofilea" => handle_get_current_hw_profile_a,

        "getusernamew" => crate::kernel32::handle_get_user_name_w,

        "getusernamea" => crate::kernel32::handle_get_user_name_a,

        "getfilesecurityw" | "getfilesecuritya" => handle_get_file_security,

        "setfilesecurityw" | "setfilesecuritya" => handle_set_file_security,

        "getsecurityinfo" => handle_get_security_info,

        "isvalidsid" => handle_is_valid_sid,

        "getlengthsid" => handle_get_length_sid,

        "copysid" => handle_copy_sid,

        "getsidsubauthoritycount" => handle_get_sid_sub_authority_count,

        "getsidsubauthority" => handle_get_sid_sub_authority,

        "isvalidsecuritydescriptor" => handle_is_valid_security_descriptor,

        "getsecuritydescriptorcontrol" => handle_get_security_descriptor_control,

        "getsecuritydescriptorowner" => handle_get_security_descriptor_owner,

        "getsecuritydescriptorgroup" => handle_get_security_descriptor_group,

        "getsecuritydescriptorsacl" => handle_get_security_descriptor_sacl,

        "getsecuritydescriptordacl" => handle_get_security_descriptor_dacl,

        "buildtrusteewithsidw" => handle_build_trustee_with_sid_w,

        "eventactivityidcontrol" => etw::handle_event_activity_id_control,

        "eventregister" => etw::handle_event_register,

        "eventunregister" => etw::handle_event_unregister,

        "eventsetinformation" => etw::handle_event_set_information,

        "eventwrite" => etw::handle_event_write,

        "registereventsourcew" => etw::handle_register_event_source_w,

        "deregistereventsource" | "reporteventw" => etw::handle_event_log_call,

        // WIE keeps no access rights on kernel objects.
        "setkernelobjectsecurity" | "setsecuritydescriptorcontrol" | "setserviceobjectsecurity" => {
            |ctx| ctx.finish(1)
        }

        "istokenrestricted"
        | "addace"
        | "getaclinformation"
        | "getkernelobjectsecurity"
        | "makeabsolutesd"
        | "makeselfrelativesd"
        | "queryserviceobjectsecurity"
        | "cryptexportkey"
        | "cryptgetuserkey" => |ctx| {
            ctx.state.set_last_error(120); // ERROR_CALL_NOT_IMPLEMENTED
            ctx.finish(0)
        },

        "getsidlengthrequired" => |ctx| {
            let sub_auth_count = ctx.engine.read_rcx()? & 0xFF;
            ctx.finish(8 + 4 * sub_auth_count)
        },

        "initializesid" => |ctx| {
            let sid = ctx.engine.read_rcx()?;
            let auth_ptr = ctx.engine.read_rdx()?;
            let sub_auth_count = u8::try_from(ctx.engine.read_r8()? & 0xFF).unwrap_or(0);
            if sid == 0 || auth_ptr == 0 {
                ctx.state.set_last_error(87);
                return ctx.finish(0);
            }
            let mut auth = [0u8; 6];
            ctx.engine.mem_read(auth_ptr, &mut auth)?;
            let mut header = [0u8; 8];
            header[0] = 1; // SID_REVISION
            header[1] = sub_auth_count;
            header[2..8].copy_from_slice(&auth);
            ctx.engine.mem_write(sid, &header)?;
            ctx.finish(1)
        },

        "opentracea" | "opentracew" => |ctx| ctx.finish(u64::MAX), // INVALID_PROCESSTRACE_HANDLE

        "closetrace"
        | "controltracea"
        | "controltracew"
        | "enabletrace"
        | "processtrace"
        | "starttracea"
        | "starttracew"
        | "tracesetinformation" => |ctx| ctx.finish(120), // ERROR_CALL_NOT_IMPLEMENTED

        "eventwritetransfer" => etw::handle_event_write_transfer,

        "eventenabled" => etw::handle_event_enabled,

        "setentriesinaclw" => handle_set_entries_in_acl_w,

        "istextunicode" => handle_istextunicode,

        // The security surface Chromium's delay-load covers: SIDs, ACLs,
        // descriptors and the token / impersonation calls live in `security.rs`.
        "allocateandinitializesid" => security::handle_allocate_and_initialize_sid,

        "freesid" => security::handle_free_sid,

        "equalsid" => security::handle_equal_sid,

        "convertsidtostringsidw" => security::handle_convert_sid_to_string_sid::<true>,

        "convertstringsidtosidw" => security::handle_convert_string_sid_to_sid_w,

        "checktokenmembership" => security::handle_check_token_membership,

        "createwellknownsid" => security::handle_create_well_known_sid,

        "saferidentifylevel" => security::handle_safer_identify_level,

        "safercomputetokenfromlevel" => security::handle_safer_compute_token,

        "safercloselevel" => |ctx| ctx.finish(1),

        "initializeacl" => security::handle_initialize_acl,

        "addaccessallowedace" => security::handle_add_access_allowed_ace,

        "addaccessallowedaceex" => security::handle_add_access_allowed_ace_ex,

        "addaccessdeniedaceex" => security::handle_add_access_denied_ace_ex,

        // Nothing looks at who owns a descriptor.
        "setsecuritydescriptorowner" | "setsecuritydescriptorgroup" => {
            handle_set_security_descriptor_dacl
        }

        "isvalidacl" => security::handle_is_valid_acl,

        "getace" => security::handle_get_ace,

        "addmandatoryace" => security::handle_add_mandatory_ace,

        "addconditionalace" => security::handle_add_conditional_ace,

        "mapgenericmask" => security::handle_map_generic_mask,

        "buildexplicitaccesswithnamew" => security::handle_build_explicit_access_with_name_w,

        "buildsecuritydescriptorw" => security::handle_build_security_descriptor_w,

        "getsecuritydescriptorlength" => security::handle_get_security_descriptor_length,

        "convertsecuritydescriptortostringsecuritydescriptorw" => {
            security::handle_convert_sd_to_string_sd_w
        }

        "convertstringsecuritydescriptortosecuritydescriptorw" => {
            security::handle_convert_string_sd_to_sd_w
        }

        "getnamedsecurityinfow" => security::handle_get_named_security_info_w,

        "setnamedsecurityinfow" => security::handle_set_named_security_info_w,

        "setsecurityinfo" => security::handle_set_security_info,

        "accesscheck" => security::handle_access_check,

        "openthreadtoken" => security::handle_open_thread_token,

        "duplicatetoken" => security::handle_duplicate_token,

        "duplicatetokenex" => security::handle_duplicate_token_ex,

        "createrestrictedtoken" => security::handle_create_restricted_token,

        "settokeninformation" => security::handle_set_token_information,

        "setthreadtoken" => security::handle_set_thread_token,

        "reverttoself" => security::handle_revert_to_self,

        "impersonateanonymoustoken" => security::handle_impersonate_anonymous_token,

        "impersonateloggedonuser" => security::handle_impersonate_logged_on_user,

        "impersonateself" => security::handle_impersonate_self,

        "impersonatenamedpipeclient" => security::handle_impersonate_named_pipe_client,

        // `CreateProcessAsUserW` is `CreateProcessW` with the token dropped.
        "createprocessasuserw" => security::handle_create_process_as_user_w,

        // The CSP calls WIE cannot answer: each reports its documented
        // `NTE_*` instead of a plausible-looking success.
        "cryptgetprovparam" => crypt::handle_crypt_get_prov_param,

        "cryptsethashparam" => crypt::handle_crypt_set_hash_param,

        "cryptsignhashw" => crypt::handle_crypt_sign_hash_w,
        "cryptimportkey" => crypt::handle_crypt_import_key,
        "cryptverifysignaturea" | "cryptverifysignaturew" => crypt::handle_crypt_verify_signature,

        "regdeletekeyexw" => handle_reg_delete_key_ex_w,

        "regrenamekey" => handle_reg_rename_key,

        "regdisablepredefinedcache" => handle_reg_disable_predefined_cache,

        "regnotifychangekeyvalue" => handle_reg_notify_change_key_value,

        _ => return crate::soft_dispatch::find(compat::DISPATCH, name),
    };
    Some(handler)
}

#[cfg(test)]
pub fn dispatch_advapi32_extra(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::run(ctx, soft_handler(name))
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

/// The one fake process token handle: every token the guest can hold — from
/// `OpenProcessToken`, `CreateRestrictedToken` or `DuplicateTokenEx` — is this
/// value, so the token APIs cannot disagree about which token they were given.
pub(crate) const FAKE_PROCESS_TOKEN: u64 = 0x0000_0000_7000_0001;

/// The one fake *impersonation* token handle: what `OpenThreadToken` hands back
/// for a thread that is impersonating.
///
/// Distinct from [`FAKE_PROCESS_TOKEN`] because the two answer different
/// `GetTokenInformation` classes: a primary token reports `TokenPrimary` and
/// `SecurityAnonymous`, an impersonation token `TokenImpersonation` and
/// `SecurityImpersonation`. Chromium's `base::win::AccessToken::FromThread`
/// reads exactly that difference, and the sandbox broker treats a thread token
/// it cannot classify as a launch failure (`SBOX_ERROR_SET_THREAD_TOKEN`, which
/// the guest reports as `GPU process launch failed: error_code=21`).
pub(crate) const FAKE_THREAD_TOKEN: u64 = 0x0000_0000_7000_0002;

/// `sizeof(TOKEN_MANDATORY_LABEL)`: an 8-byte `Label.Sid` and the 4-byte
/// `Label.Attributes`, padded to the pointer alignment.
const MANDATORY_LABEL_SIZE: u32 = 16;

/// `S-1-16-8192`, the medium mandatory level of a normal user process: revision
/// 1, one sub-authority, identifier authority 16
/// (`SECURITY_MANDATORY_LABEL_AUTHORITY`), sub-authority
/// `SECURITY_MANDATORY_MEDIUM_RID`.
const MEDIUM_MANDATORY_SID: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 16, 0x00, 0x20, 0x00, 0x00];

/// `SE_GROUP_INTEGRITY | SE_GROUP_INTEGRITY_ENABLED`: the label is on.
const MANDATORY_LABEL_ATTRIBUTES: u32 = 0x0000_0060;

/// `SE_GROUP_MANDATORY | SE_GROUP_ENABLED_BY_DEFAULT | SE_GROUP_ENABLED`.
const GROUP_ENABLED: u32 = 0x7;
/// `SE_GROUP_LOGON_ID`: Chromium locates the logon SID by this flag.
const GROUP_LOGON_ID: u32 = 0xC000_0000;

/// The groups of a standard interactive user: Everyone (S-1-1-0),
/// BUILTIN\Users (S-1-5-32-545), Authenticated Users (S-1-5-11) and a logon SID
/// (S-1-5-5-0-1000).
///
/// Two calls answer from this one table: `TokenGroups` returns it verbatim, and
/// `CheckTokenMembership` is a look-up in it, so a group WIE reports is exactly
/// a group it says the user belongs to.
const TOKEN_GROUP_SIDS: [(&[u8], u32); 4] = [
    (&[1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0], GROUP_ENABLED),
    (
        &[1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 0x21, 2, 0, 0],
        GROUP_ENABLED,
    ),
    (&[1, 1, 0, 0, 0, 0, 0, 5, 11, 0, 0, 0], GROUP_ENABLED),
    (
        &[
            1, 3, 0, 0, 0, 0, 0, 5, 5, 0, 0, 0, 0, 0, 0, 0, 0xE8, 3, 0, 0,
        ],
        GROUP_ENABLED | GROUP_LOGON_ID,
    ),
];

/// The one group behind `TokenLogonSid`: the same logon SID
/// [`TOKEN_GROUP_SIDS`] reports under `SE_GROUP_LOGON_ID`.
///
/// The sandbox's restricted-token builder asks for this class to find the
/// logon SID it must keep enabled in the restricted token, and treats
/// `ERROR_INVALID_PARAMETER` as a launch failure — which is how a VSCodium
/// sandboxed child became `ResultCode 49` with no other symptom.
const TOKEN_LOGON_SID_GROUPS: &[(&[u8], u32)] = &[TOKEN_GROUP_SIDS[3]];

/// `BOOL OpenProcessToken(HANDLE ProcessHandle, DWORD DesiredAccess, PHANDLE TokenHandle)`.
pub(crate) fn handle_open_process_token(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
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

/// `BOOL GetTokenInformation(HANDLE Token, TOKEN_INFORMATION_CLASS Class,
/// LPVOID Info, DWORD InfoLength, PDWORD ReturnLength)`.
///
/// WIE's token is one fake handle ([`FAKE_PROCESS_TOKEN`]) with fixed answers,
/// so this is a class switch over constant payloads. Modelled: the classes that
/// answer a scalar (am I elevated? am I packaged? which session?) plus the one
/// that carries a SID a startup path inspects unprivileged — `TokenIntegrityLevel`
/// (Qt and the CRT read the mandatory level to tell a normal run from an
/// elevated one) and `TokenLogonSid` (the sandbox keeps the logon SID enabled
/// in the restricted token it builds). A class WIE does not model reports `ERROR_INVALID_PARAMETER`
/// with a `WARN` naming it, so the next one is diagnosable instead of silent.
fn handle_get_token_information(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    /// `TokenUser`.
    const TOKEN_USER_INFORMATION: u32 = 1;
    const DEFAULT_USER_SID: [u8; 12] = lsa::USER_SID;
    /// `TokenGroups`.
    const TOKEN_GROUPS_INFORMATION: u32 = 2;
    /// `TokenPrivileges`.
    const TOKEN_PRIVILEGES_INFORMATION: u32 = 3;
    /// `TOKEN_PRIVILEGES` header: `PrivilegeCount`, already 4-byte aligned.
    const PRIVILEGES_HEADER: usize = 4;
    /// One `LUID_AND_ATTRIBUTES` on x64: `LUID` (two `DWORD`s) and a `DWORD`
    /// attribute word.
    const PRIVILEGE_ENTRY: usize = 12;
    /// The privileges an ordinary, non-elevated desktop token holds, as
    /// `(LUID low part, attributes)`; every `Se*Privilege` LUID is
    /// `{ low = N, high = 0 }`.
    ///
    /// `PrivilegeCount = 0` is not what Windows reports for any interactive
    /// token — every logon has at least `SeChangeNotifyPrivilege` — and Chromium's
    /// token-privilege reader is compiled against that: a four-byte
    /// `TOKEN_PRIVILEGES` sends it into a branch the compiler proved unreachable
    /// (`int3`), which is what killed a VSCodium worker right after the first
    /// window. The set below is a standard user's: `SeChangeNotifyPrivilege`
    /// enabled, the rest enabled-by-default but disabled.
    const TOKEN_PRIVILEGES: [(u32, u32); 5] = [
        (19, 0), // SeShutdownPrivilege
        (23, 2), // SeChangeNotifyPrivilege, SE_PRIVILEGE_ENABLED
        (25, 1), // SeUndockPrivilege, SE_PRIVILEGE_ENABLED_BY_DEFAULT
        (34, 1), // SeIncreaseWorkingSetPrivilege
        (35, 1), // SeTimeZonePrivilege
    ];
    /// `TokenOwner`.
    const TOKEN_OWNER_INFORMATION: u32 = 4;
    /// `TokenPrimaryGroup`.
    const TOKEN_PRIMARY_GROUP_INFORMATION: u32 = 5;
    /// `TokenDefaultDacl`.
    const TOKEN_DEFAULT_DACL_INFORMATION: u32 = 6;
    /// The `PACL` a `TOKEN_DEFAULT_DACL` starts with, on x64.
    const DACL_POINTER: u32 = 8;
    /// An empty ACL: revision 2, no ACEs. `ACL` is an 8-byte header on x64.
    const EMPTY_ACL: [u8; 8] = [2, 0, 8, 0, 0, 0, 0, 0];
    /// `TOKEN_GROUPS` header: `GroupCount` padded to the 8-byte array.
    const GROUPS_HEADER: usize = 8;
    /// One `SID_AND_ATTRIBUTES` entry on x64.
    const GROUP_ENTRY: usize = 16;
    /// `TokenType`.
    const TOKEN_TYPE_INFORMATION: u32 = 8;
    /// `TokenImpersonationLevel`.
    const TOKEN_IMPERSONATION_LEVEL_INFORMATION: u32 = 9;
    /// `TokenStatistics`.
    const TOKEN_STATISTICS_INFORMATION: u32 = 10;
    /// `TokenSessionId`.
    const TOKEN_SESSION_ID: u32 = 12;
    /// `TokenElevationType`.
    const TOKEN_ELEVATION_TYPE_INFORMATION: u32 = 18;
    /// `TokenElevation`.
    const TOKEN_ELEVATION_INFORMATION: u32 = 20;
    /// `TokenHasRestrictions`.
    const TOKEN_HAS_RESTRICTIONS: u32 = 21;
    /// `TokenIntegrityLevel`.
    const TOKEN_INTEGRITY_LEVEL: u32 = 25;
    /// `TokenIsAppContainer`.
    const TOKEN_IS_APP_CONTAINER: u32 = 29;
    /// `TokenLogonSid` (`TOKEN_INFORMATION_CLASS`, winnt.h).
    const TOKEN_LOGON_SID: u32 = 28;
    /// `TokenPrimary` (winnt.h `TOKEN_TYPE`).
    const TOKEN_PRIMARY: u32 = 1;
    /// `TokenImpersonation` (winnt.h `TOKEN_TYPE`).
    const TOKEN_IMPERSONATION: u32 = 2;
    /// `SecurityAnonymous` (winnt.h `SECURITY_IMPERSONATION_LEVEL`) — what a
    /// primary token reports: it is nobody's impersonation.
    const SECURITY_ANONYMOUS: u32 = 0;
    /// `SecurityImpersonation`: the level every impersonation token WIE hands
    /// out claims, and the one level a probe insists on. `SecurityDelegation`
    /// would claim remote impersonation rights this process does not have.
    const SECURITY_IMPERSONATION: u32 = 3;
    /// `TokenElevationTypeDefault` (winnt.h `TOKEN_ELEVATION_TYPE`).
    const TOKEN_ELEVATION_TYPE_DEFAULT: u32 = 1;
    /// The one interactive session WIE reports.
    const SESSION_ID: u32 = 1;
    /// What one modelled class answers: a payload WIE builds for the caller's
    /// buffer, sized to the class.
    enum Payload {
        /// One `DWORD` at offset 0.
        Scalar(u32),
        /// `TOKEN_STATISTICS`, all zero but the token type and the impersonation
        /// level, which follow the token the caller asked about.
        Statistics { impersonation: bool },
        /// `TOKEN_MANDATORY_LABEL` plus the label SID right behind it.
        MandatoryLabel,
        /// `TOKEN_DEFAULT_DACL` plus the ACL right behind it.
        DefaultDacl,
        /// `TOKEN_USER` (`SID_AND_ATTRIBUTES`) plus the user SID right behind it.
        /// `TOKEN_OWNER` / `TOKEN_PRIMARY_GROUP` share the shape: a SID pointer
        /// first, the SID in the same buffer.
        User,
        /// `TOKEN_GROUPS` with the given `(SID, attributes)` table behind the
        /// entry array — every enabled group for `TokenGroups`, the logon SID
        /// alone for `TokenLogonSid`.
        Groups(&'static [(&'static [u8], u32)]),
        /// `TOKEN_PRIVILEGES` with [`TOKEN_PRIVILEGES`] behind the count.
        Privileges,
    }

    /// Bytes a `TOKEN_GROUPS` payload needs: the header, one
    /// `SID_AND_ATTRIBUTES` per group, then the SIDs themselves.
    fn groups_payload_size(groups: &[(&[u8], u32)]) -> u32 {
        let sids: usize = groups.iter().map(|(sid, _)| sid.len()).sum();
        let size = GROUPS_HEADER + GROUP_ENTRY * groups.len() + sids;
        u32::try_from(size).unwrap_or(u32::MAX)
    }

    let token = ctx.engine.read_rcx().context("GetTokenInformation RCX")?;
    // A token answers as an impersonation token when it *is* the handle
    // `OpenThreadToken` hands out, or while the calling thread is impersonating
    // through that very handle (`ImpersonateLoggedOnUser` on the process token).
    // That is the only difference between the two: everything else about WIE's
    // token is one fixed answer.
    let impersonation =
        token == FAKE_THREAD_TOKEN || security::current_thread_impersonates(ctx.state, token);
    let engine = &mut *ctx.engine;
    let class =
        u32::try_from(engine.read_rdx().context("GetTokenInformation RDX")? & u64::from(u32::MAX))
            .unwrap_or(0);
    let info_va = engine.read_r8().context("GetTokenInformation R8")?;
    let info_len =
        u32::try_from(engine.read_r9().context("GetTokenInformation R9")? & u64::from(u32::MAX))
            .unwrap_or(0);
    // The fifth argument lives in the caller's home space at `[rsp+0x28]`.
    let return_len_va = crate::win64_args::arg(engine, 4).unwrap_or(0);

    // Payload size and shape, per class.
    let (needed, shape): (u32, Payload) = match class {
        TOKEN_USER_INFORMATION => (
            MANDATORY_LABEL_SIZE.saturating_add(u32::try_from(DEFAULT_USER_SID.len()).unwrap_or(0)),
            Payload::User,
        ),
        TOKEN_OWNER_INFORMATION | TOKEN_PRIMARY_GROUP_INFORMATION => (
            MANDATORY_LABEL_SIZE.saturating_add(u32::try_from(DEFAULT_USER_SID.len()).unwrap_or(0)),
            Payload::User,
        ),
        // `TOKEN_DEFAULT_DACL`: the `DefaultDacl` pointer, then the ACL it
        // names, in the same buffer. The DACL is empty because every object a
        // guest creates here gets `WIE`'s own security descriptor, and a caller
        // that wants entries (`SetTokenInformation`) rebuilds the ACL itself.
        TOKEN_DEFAULT_DACL_INFORMATION => (
            DACL_POINTER.saturating_add(u32::try_from(EMPTY_ACL.len()).unwrap_or(0)),
            Payload::DefaultDacl,
        ),
        TOKEN_GROUPS_INFORMATION => (
            groups_payload_size(&TOKEN_GROUP_SIDS),
            Payload::Groups(&TOKEN_GROUP_SIDS),
        ),
        TOKEN_LOGON_SID => (
            groups_payload_size(TOKEN_LOGON_SID_GROUPS),
            Payload::Groups(TOKEN_LOGON_SID_GROUPS),
        ),
        // `TOKEN_PRIVILEGES`: the count, then one `LUID_AND_ATTRIBUTES` per
        // privilege — never a bare count, which no real token reports.
        TOKEN_PRIVILEGES_INFORMATION => (
            u32::try_from(PRIVILEGES_HEADER + PRIVILEGE_ENTRY * TOKEN_PRIVILEGES.len())
                .unwrap_or(u32::MAX),
            Payload::Privileges,
        ),
        TOKEN_TYPE_INFORMATION => (
            4,
            Payload::Scalar(if impersonation {
                TOKEN_IMPERSONATION
            } else {
                TOKEN_PRIMARY
            }),
        ),
        TOKEN_IMPERSONATION_LEVEL_INFORMATION => (
            4,
            Payload::Scalar(if impersonation {
                SECURITY_IMPERSONATION
            } else {
                SECURITY_ANONYMOUS
            }),
        ),
        TOKEN_SESSION_ID => (4, Payload::Scalar(SESSION_ID)),
        TOKEN_ELEVATION_TYPE_INFORMATION => (4, Payload::Scalar(TOKEN_ELEVATION_TYPE_DEFAULT)),
        // Not elevated, so not restricted either, and not an app container.
        TOKEN_ELEVATION_INFORMATION | TOKEN_HAS_RESTRICTIONS | TOKEN_IS_APP_CONTAINER => {
            (4, Payload::Scalar(0))
        }
        // `TOKEN_STATISTICS`: two LUIDs, expiration, type, impersonation level,
        // the dynamic charge/available pair, group and privilege counts, and a
        // modified LUID. All zero except a primary token type.
        TOKEN_STATISTICS_INFORMATION => (56, Payload::Statistics { impersonation }),
        // `TOKEN_MANDATORY_LABEL`: the label struct, then the SID it points at
        // in the same buffer (`Label.Sid` is a fixed-up VA, so the two cannot
        // be written apart).
        TOKEN_INTEGRITY_LEVEL => (
            MANDATORY_LABEL_SIZE
                .saturating_add(u32::try_from(MEDIUM_MANDATORY_SID.len()).unwrap_or(0)),
            Payload::MandatoryLabel,
        ),
        _ => {
            tracing::warn!(
                target: "wiegui",
                class,
                "GetTokenInformation: unmodelled TOKEN_INFORMATION_CLASS, reporting invalid parameter"
            );
            ctx.last_error()
                .set_process_last_error(u32::try_from(ERROR_INVALID_PARAMETER).unwrap_or(87));
            return ctx.finish(0);
        }
    };

    if return_len_va != 0 {
        write_guest_u32(engine, return_len_va, needed).context("write token ReturnLength")?;
    }
    if info_len < needed || info_va == 0 {
        ctx.last_error()
            .set_process_last_error(u32::try_from(ERROR_INSUFFICIENT_BUFFER).unwrap_or(122));
        return ctx.finish(0);
    }

    let mut payload = vec![0_u8; usize::try_from(needed).unwrap_or(0)];
    match shape {
        Payload::Scalar(value) => payload[0..4].copy_from_slice(&value.to_le_bytes()),
        Payload::Statistics { impersonation } => {
            // `TOKEN_STATISTICS.TokenType` and `.ImpersonationLevel` sit after
            // the two 8-byte `LUID`s and the 8-byte expiration time.
            let (token_type, level) = if impersonation {
                (TOKEN_IMPERSONATION, SECURITY_IMPERSONATION)
            } else {
                (TOKEN_PRIMARY, SECURITY_ANONYMOUS)
            };
            payload[24..28].copy_from_slice(&token_type.to_le_bytes());
            payload[28..32].copy_from_slice(&level.to_le_bytes());
        }
        Payload::MandatoryLabel => {
            let sid_va = info_va
                .checked_add(u64::from(MANDATORY_LABEL_SIZE))
                .context("token integrity level SID VA overflow")?;
            let sid_offset = usize::try_from(MANDATORY_LABEL_SIZE).unwrap_or(0);
            let sid_end = sid_offset.saturating_add(MEDIUM_MANDATORY_SID.len());
            payload[0..8].copy_from_slice(&sid_va.to_le_bytes());
            payload[8..12].copy_from_slice(&MANDATORY_LABEL_ATTRIBUTES.to_le_bytes());
            payload[sid_offset..sid_end].copy_from_slice(&MEDIUM_MANDATORY_SID);
        }
        Payload::DefaultDacl => {
            let acl_va = info_va
                .checked_add(u64::from(DACL_POINTER))
                .context("token default DACL VA overflow")?;
            let acl_offset = usize::try_from(DACL_POINTER).unwrap_or(0);
            let acl_end = acl_offset.saturating_add(EMPTY_ACL.len());
            payload[0..8].copy_from_slice(&acl_va.to_le_bytes());
            payload[acl_offset..acl_end].copy_from_slice(&EMPTY_ACL);
        }
        Payload::User => {
            let sid_va = info_va
                .checked_add(u64::from(MANDATORY_LABEL_SIZE))
                .context("token user SID VA overflow")?;
            let sid_offset = usize::try_from(MANDATORY_LABEL_SIZE).unwrap_or(0);
            let sid_end = sid_offset.saturating_add(DEFAULT_USER_SID.len());
            payload[0..8].copy_from_slice(&sid_va.to_le_bytes());
            payload[sid_offset..sid_end].copy_from_slice(&DEFAULT_USER_SID);
        }
        Payload::Groups(groups) => {
            let count = u32::try_from(groups.len()).unwrap_or(0);
            payload[0..4].copy_from_slice(&count.to_le_bytes());
            let mut sid_offset = GROUPS_HEADER + GROUP_ENTRY * groups.len();
            for (index, (sid, attributes)) in groups.iter().enumerate() {
                let entry = GROUPS_HEADER + GROUP_ENTRY * index;
                let sid_va = info_va
                    .checked_add(u64::try_from(sid_offset).unwrap_or(u64::MAX))
                    .context("token group SID VA overflow")?;
                payload[entry..entry + 8].copy_from_slice(&sid_va.to_le_bytes());
                payload[entry + 8..entry + 12].copy_from_slice(&attributes.to_le_bytes());
                payload[sid_offset..sid_offset + sid.len()].copy_from_slice(sid);
                sid_offset += sid.len();
            }
        }
        Payload::Privileges => {
            let count = u32::try_from(TOKEN_PRIVILEGES.len()).unwrap_or(0);
            payload[0..4].copy_from_slice(&count.to_le_bytes());
            for (index, (luid_low, attributes)) in TOKEN_PRIVILEGES.iter().enumerate() {
                let entry = PRIVILEGES_HEADER + PRIVILEGE_ENTRY * index;
                // `LUID.HighPart` stays zero: every `Se*Privilege` is a low LUID.
                payload[entry..entry + 4].copy_from_slice(&luid_low.to_le_bytes());
                payload[entry + 8..entry + 12].copy_from_slice(&attributes.to_le_bytes());
            }
        }
    }
    engine
        .mem_write(info_va, &payload)
        .context("write token information payload")?;
    return_bool(engine, true)
}

/// `BOOL AdjustTokenPrivileges(...)` — succeed without changing privileges.
///
/// The success path must leave `ERROR_SUCCESS` in the last-error slot: the
/// documented caller contract is "the return value is nonzero, **but** call
/// `GetLastError` to see whether every privilege was adjusted", so a stale
/// error from an earlier call reads as `ERROR_NOT_ALL_ASSIGNED`. Chromium's
/// `AccessToken::RemoveAllPrivileges` is exactly that caller — it reported a
/// sandboxed launch failure (`SBOX_ERROR_CANNOT_CREATE_RESTRICTED_TOKEN`,
/// `ResultCode 49`) because the thread's last error was still the
/// `ERROR_INSUFFICIENT_BUFFER` of the `GetTokenInformation` size probe before
/// it.
fn handle_adjust_token_privileges(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _token = ctx.engine.read_rcx()?;
    let _disable_all = ctx.engine.read_rdx()?;
    let _new_state = ctx.engine.read_r8()?;
    let _buf_len = ctx.engine.read_r9()?;
    // Cleared before the engine borrow `return_bool` takes, because the
    // capability needs the state field.
    ctx.last_error().set_process_last_error(0);
    return_bool(&mut *ctx.engine, true)
}

/// `BOOL GetCurrentHwProfileA(LPHW_PROFILE_INFOA)`: `DWORD dwDockInfo` @0,
/// `CHAR szHwProfileGuid[39]` @4, `CHAR szHwProfileName[80]` @43.
///
/// shortcut: every Mac reports the same identifier; derive one per bottle when a
/// program tells machines apart by it.
fn handle_get_current_hw_profile_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const DOCKINFO_UNDOCKED: u8 = 1;
    let info_va = ctx.engine.read_rcx()?;
    let mut info = [0_u8; 124];
    let guid = b"{57494500-0000-4000-8000-000000000001}";
    for (slot, byte) in info.iter_mut().zip([DOCKINFO_UNDOCKED]) {
        *slot = byte;
    }
    for (slot, byte) in info.iter_mut().skip(4).zip(guid) {
        *slot = *byte;
    }
    for (slot, byte) in info.iter_mut().skip(43).zip(b"Undocked Profile") {
        *slot = *byte;
    }
    ctx.engine.mem_write(info_va, &info)?;
    ctx.finish(1)
}

/// `BOOL PrivilegeCheck(HANDLE, PPRIVILEGE_SET, LPBOOL)` — every privilege is
/// held, as [`handle_adjust_token_privileges`] says it is.
fn handle_privilege_check(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let result = ctx.engine.read_r8()?;
    ctx.engine.mem_write(result, &1_u32.to_le_bytes())?;
    ctx.finish(1)
}

/// `BOOL LookupAccountSidW(LPCWSTR, PSID, LPWSTR, LPDWORD, LPWSTR, LPDWORD, PSID_NAME_USE)`.
fn handle_lookup_account_sid<const WIDE: bool>(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const SID_TYPE_USER: u32 = 1;
    let engine = &mut *ctx.engine;
    let _system = engine.read_rcx()?;
    let _sid = engine.read_rdx()?;
    let name_va = engine.read_r8()?;
    let cch_name_va = engine.read_r9()?;
    let domain_va = crate::win64_args::arg(engine, 4).unwrap_or(0);
    let cch_domain_va = crate::win64_args::arg(engine, 5).unwrap_or(0);
    let use_va = crate::win64_args::arg(engine, 6).unwrap_or(0);

    if cch_name_va == 0 || cch_domain_va == 0 {
        ctx.last_error()
            .set_process_last_error(u32::try_from(ERROR_INVALID_PARAMETER).unwrap_or(87));
        return ctx.finish(0);
    }

    let mut buf4 = [0_u8; 4];
    engine.mem_read(cch_name_va, &mut buf4)?;
    let name_cap = u32::from_le_bytes(buf4);
    engine.mem_read(cch_domain_va, &mut buf4)?;
    let domain_cap = u32::from_le_bytes(buf4);

    // Same name `host_profile_dir` builds `C:\Users\{user}` from, so Wine
    // userenv's `GetUserProfileDirectoryW` lands on the same directory.
    let name_units: Vec<u16> = crate::state::GUEST_USER_NAME.encode_utf16().collect();
    let domain_units: Vec<u16> = crate::kernel32::misc::netbios_name()
        .encode_utf16()
        .collect();
    let name_needed = u32::try_from(name_units.len() + 1).unwrap_or(u32::MAX);
    let domain_needed = u32::try_from(domain_units.len() + 1).unwrap_or(u32::MAX);

    // Wine semantics: only the capacities decide; a NULL buffer with a large
    // enough count is skipped. Wine userenv passes a NULL domain this way.
    if name_cap < name_needed || domain_cap < domain_needed {
        write_guest_u32(engine, cch_name_va, name_needed)?;
        write_guest_u32(engine, cch_domain_va, domain_needed)?;
        ctx.last_error()
            .set_process_last_error(u32::try_from(ERROR_INSUFFICIENT_BUFFER).unwrap_or(122));
        return ctx.finish(0);
    }

    // Both names are ASCII.
    let text = |units: &[u16]| -> Vec<u8> {
        let units = units.iter().chain(&[0]);
        match WIDE {
            true => units.flat_map(|unit| unit.to_le_bytes()).collect(),
            false => units
                .map(|unit| u8::try_from(*unit).unwrap_or(b'?'))
                .collect(),
        }
    };
    if name_va != 0 {
        engine.mem_write(name_va, &text(&name_units))?;
    }
    if domain_va != 0 {
        engine.mem_write(domain_va, &text(&domain_units))?;
    }

    write_guest_u32(
        engine,
        cch_name_va,
        u32::try_from(name_units.len()).unwrap_or(4),
    )?;
    write_guest_u32(
        engine,
        cch_domain_va,
        u32::try_from(domain_units.len()).unwrap_or(3),
    )?;
    if use_va != 0 {
        write_guest_u32(engine, use_va, SID_TYPE_USER)?;
    }
    ctx.last_error().set_process_last_error(0);
    ctx.finish(1)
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
        // GUIDs and encryption salts come from here.
        let bytes = crate::bcrypt::fill_random(len_usize)?;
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

/// Size of the self-relative `SECURITY_DESCRIPTOR` {@link handle_get_security_info}
/// hands back: revision, control word, and four self-relative offsets.
const EMPTY_SD_BYTES: u32 = 20;

/// `SECURITY_DESCRIPTOR_CONTROL` bit saying the offsets are RVAs, not pointers.
const SE_SELF_RELATIVE: u16 = 0x8000;

/// `DWORD GetSecurityInfo(HANDLE, SE_OBJECT_TYPE, SECURITY_INFORMATION,
///                        PSID *owner, PSID *group, PACL *dacl, PACL *sacl,
///                        PSECURITY_DESCRIPTOR *sd)`
///
/// WIE models no ACLs, so every object answers "no security": a self-relative
/// `SECURITY_DESCRIPTOR` with every SID and ACL offset zero, allocated from the
/// guest heap because the caller frees it with `LocalFree`. The out-parameters
/// stay NULL — an absent owner or ACL *is* a NULL pointer with the present bit
/// clear, so a caller that inspects them sees exactly that.
fn handle_get_security_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let sid_owner = engine
        .read_r9()
        .context("failed to read GetSecurityInfo owner")?;

    let sid_group = arg(engine, 4).context("failed to read GetSecurityInfo group")?;

    let dacl = arg(engine, 5).context("failed to read GetSecurityInfo DACL")?;

    let sacl = arg(engine, 6).context("failed to read GetSecurityInfo SACL")?;

    let sd_va = arg(engine, 7).context("failed to read GetSecurityInfo descriptor")?;

    for out in [sid_owner, sid_group, dacl, sacl] {
        if out != 0 {
            write_guest_u64(engine, out, 0)?;
        }
    }
    let sd = allocate_fake_heap_block(engine, &ctx.heap, u64::from(EMPTY_SD_BYTES));
    if sd == 0 {
        return return_status(engine, ERROR_NOT_ENOUGH_MEMORY);
    }
    let mut descriptor = [0_u8; EMPTY_SD_BYTES as usize];
    descriptor[0] = 1; // SECURITY_DESCRIPTOR_REVISION
    descriptor[2..4].copy_from_slice(&SE_SELF_RELATIVE.to_le_bytes());
    engine
        .mem_write(sd, &descriptor)
        .context("failed to write GetSecurityInfo descriptor")?;
    if sd_va != 0 {
        write_guest_u64(engine, sd_va, sd)?;
    }
    return_status(engine, ERROR_SUCCESS)
}

/// Byte offsets inside the fixed `SECURITY_DESCRIPTOR` header.
const SD_CONTROL: u64 = 2;
/// Owner SID offset (RVA from the descriptor start when self-relative).
const SD_OWNER: u64 = 4;
const SD_GROUP: u64 = 8;
const SD_SACL: u64 = 12;
const SD_DACL: u64 = 16;

/// Read the self-relative section pointer at `offset`, or 0 when absent.
fn sd_section(engine: &mut dyn wie_cpu::CpuEngine, sd: u64, offset: u64) -> Result<u64> {
    let mut word = [0_u8; 4];
    read_bytes(engine, sd.saturating_add(offset), &mut word)?;
    let rva = u32::from_le_bytes(word);
    Ok(if rva == 0 {
        0
    } else {
        sd.saturating_add(u64::from(rva))
    })
}

/// `BOOL GetSecurityDescriptorControl(sd, PWORD control, PDWORD revision)`
///
/// The control word and revision are the only header fields that are absolute
/// rather than self-relative offsets, so this is a straight read back.
fn handle_get_security_descriptor_control(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let sd = engine
        .read_rcx()
        .context("failed to read GetSecurityDescriptorControl descriptor")?;
    let control_va = engine
        .read_rdx()
        .context("failed to read GetSecurityDescriptorControl control")?;
    let revision_va = engine
        .read_r8()
        .context("failed to read GetSecurityDescriptorControl revision")?;
    if sd == 0 {
        return return_bool(engine, false);
    }
    let mut header = [0_u8; EMPTY_SD_BYTES as usize];
    if read_bytes(engine, sd, &mut header).is_err() {
        return return_bool(engine, false);
    }
    if control_va != 0 {
        let control =
            u16::from_le_bytes([header[SD_CONTROL as usize], header[SD_CONTROL as usize + 1]]);
        engine
            .mem_write(control_va, &control.to_le_bytes())
            .context("failed to write GetSecurityDescriptorControl control")?;
    }
    if revision_va != 0 {
        write_guest_u32(engine, revision_va, u32::from(header[0]))?;
    }
    return_bool(engine, true)
}

/// `BOOL GetSecurityDescriptorDacl/Sacl(sd, LPBOOL present, PACL *section,
/// LPBOOL defaulted)` — the ACL variants, which carry a present flag.
///
/// An absent section is a NULL out-pointer with its present bit clear, which is
/// exactly how WIE's empty descriptor describes every section.
fn get_security_descriptor_acl_section(
    ctx: &mut HandlerContext<'_>,
    offset: u64,
    api: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let sd = engine
        .read_rcx()
        .with_context(|| format!("failed to read {api} descriptor"))?;
    let present_va = engine
        .read_rdx()
        .with_context(|| format!("failed to read {api} present"))?;
    let section_va = engine
        .read_r8()
        .with_context(|| format!("failed to read {api} section"))?;
    let defaulted_va = engine
        .read_r9()
        .with_context(|| format!("failed to read {api} defaulted"))?;
    if sd == 0 {
        return return_bool(engine, false);
    }
    let section = sd_section(engine, sd, offset)?;
    if present_va != 0 {
        write_guest_u32(engine, present_va, u32::from(section != 0))?;
    }
    if section_va != 0 {
        write_guest_u64(engine, section_va, section)?;
    }
    if defaulted_va != 0 {
        write_guest_u32(engine, defaulted_va, 0)?;
    }
    return_bool(engine, true)
}

/// `BOOL GetSecurityDescriptorOwner/Group(sd, PSID *section, LPBOOL defaulted)`
/// — the SID variants, which have **no** present flag.
///
/// The shapes differ and must not be shared: the SID variants take the pointer
/// in RDX and the BOOL in R8, so a handler that reads them as
/// present-then-pointer writes the SID pointer over the caller's BOOL and eight
/// bytes of BOOL over whatever follows it — in a `/GS` frame, the stack cookie.
fn get_security_descriptor_sid_section(
    ctx: &mut HandlerContext<'_>,
    offset: u64,
    api: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let sd = engine
        .read_rcx()
        .with_context(|| format!("failed to read {api} descriptor"))?;
    let section_va = engine
        .read_rdx()
        .with_context(|| format!("failed to read {api} section"))?;
    let defaulted_va = engine
        .read_r8()
        .with_context(|| format!("failed to read {api} defaulted"))?;
    if sd == 0 {
        return return_bool(engine, false);
    }
    let section = sd_section(engine, sd, offset)?;
    if section_va != 0 {
        write_guest_u64(engine, section_va, section)?;
    }
    if defaulted_va != 0 {
        write_guest_u32(engine, defaulted_va, 0)?;
    }
    return_bool(engine, true)
}

/// `BOOL GetSecurityDescriptorOwner(sd, PSID *owner, LPBOOL defaulted)`.
fn handle_get_security_descriptor_owner(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_security_descriptor_sid_section(ctx, SD_OWNER, "GetSecurityDescriptorOwner")
}

/// `BOOL GetSecurityDescriptorGroup(sd, PSID *group, LPBOOL defaulted)`.
fn handle_get_security_descriptor_group(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_security_descriptor_sid_section(ctx, SD_GROUP, "GetSecurityDescriptorGroup")
}

/// `BOOL GetSecurityDescriptorSacl(sd, LPBOOL present, PACL *sacl, LPBOOL defaulted)`.
fn handle_get_security_descriptor_sacl(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_security_descriptor_acl_section(ctx, SD_SACL, "GetSecurityDescriptorSacl")
}

/// `BOOL GetSecurityDescriptorDacl(sd, LPBOOL present, PACL *dacl, LPBOOL defaulted)`.
fn handle_get_security_descriptor_dacl(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_security_descriptor_acl_section(ctx, SD_DACL, "GetSecurityDescriptorDacl")
}

/// `SID` header: `Revision`, `SubAuthorityCount`, then a 6-byte identifier
/// authority and the sub-authorities, each 4 bytes.
const SID_HEADER_BYTES: u64 = 8;
/// A `SID` is at most 15 sub-authorities (the count field is a byte, and
/// `SID_MAX_SUB_AUTHORITIES` bounds it by the 68-byte maximum SID size).
const SID_MAX_SUB_AUTHORITIES: u8 = 15;

/// Read a SID's `SubAuthorityCount`, or `None` when the pointer is not a SID
/// this emulator can read.
fn sid_sub_authority_count(engine: &mut dyn wie_cpu::CpuEngine, sid: u64) -> Option<u8> {
    if sid == 0 {
        return None;
    }
    let mut header = [0_u8; 2];
    read_bytes(engine, sid, &mut header).ok()?;
    if header[0] != 1 {
        return None;
    }
    Some(header[1])
}

/// `BOOL IsValidSid(PSID sid)`.
///
/// Revision 1 and a sub-authority count within `SID_MAX_SUB_AUTHORITIES` is
/// what the bytes can prove. WIE hands out no owner or group SID, so the answer
/// a caller gets for the NULL it received is FALSE — which is exactly what that
/// NULL means.
fn handle_is_valid_sid(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let sid = engine.read_rcx().context("failed to read IsValidSid SID")?;
    let valid =
        sid_sub_authority_count(engine, sid).is_some_and(|count| count <= SID_MAX_SUB_AUTHORITIES);
    return_bool(engine, valid)
}

/// `DWORD GetLengthSid(PSID sid)` — `8 + 4 * SubAuthorityCount`, or 0 when the
/// pointer is not a readable SID (Windows has no answer for that either).
pub(crate) fn handle_get_length_sid(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let sid = engine
        .read_rcx()
        .context("failed to read GetLengthSid SID")?;
    let length = sid_sub_authority_count(engine, sid)
        .map_or(0, |count| SID_HEADER_BYTES + 4 * u64::from(count));
    ctx.finish(length)
}

/// `BOOL CopySid(DWORD nDestinationSidLength, PSID pDestinationSid,
/// PSID pSourceSid)`.
pub(crate) fn handle_copy_sid(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    /// `ERROR_INVALID_SID`.
    const ERROR_INVALID_SID: u32 = 1337;
    let engine = &mut *ctx.engine;
    let capacity = engine.read_rcx()? & 0xffff_ffff;
    let dest = engine.read_rdx()?;
    let source = engine.read_r8()?;
    let Some(count) =
        sid_sub_authority_count(engine, source).filter(|&count| count <= SID_MAX_SUB_AUTHORITIES)
    else {
        ctx.last_error().set_process_last_error(ERROR_INVALID_SID);
        return ctx.finish(0);
    };
    let length = SID_HEADER_BYTES + 4 * u64::from(count);
    if dest == 0 || capacity < length {
        ctx.last_error()
            .set_process_last_error(u32::try_from(ERROR_INSUFFICIENT_BUFFER).unwrap_or(122));
        return ctx.finish(0);
    }
    let mut sid = vec![0_u8; usize::try_from(length).unwrap_or(0)];
    read_bytes(engine, source, &mut sid)?;
    engine
        .mem_write(dest, &sid)
        .context("failed to write CopySid destination")?;
    ctx.finish(1)
}

/// `PUCHAR GetSidSubAuthorityCount(PSID sid)` — the count byte itself.
pub(crate) fn handle_get_sid_sub_authority_count(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let sid = engine
        .read_rcx()
        .context("failed to read GetSidSubAuthorityCount SID")?;
    let count_va = if sid_sub_authority_count(engine, sid).is_some() {
        sid.saturating_add(1)
    } else {
        0
    };
    ctx.finish(count_va)
}

/// `PDWORD GetSidSubAuthority(PSID sid, DWORD index)` — NULL past the count.
pub(crate) fn handle_get_sid_sub_authority(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let sid = engine
        .read_rcx()
        .context("failed to read GetSidSubAuthority SID")?;
    let index = engine
        .read_rdx()
        .context("failed to read GetSidSubAuthority index")?;
    let sub_authority = match sid_sub_authority_count(engine, sid) {
        Some(count) if index < u64::from(count) => sid
            .saturating_add(SID_HEADER_BYTES)
            .saturating_add(index.saturating_mul(4)),
        _ => 0,
    };
    ctx.finish(sub_authority)
}

/// `EXPLICIT_ACCESS_W` on x64: three DWORDs, padding, then the trustee.
const EXPLICIT_ACCESS_W_BYTES: u64 = 48;
/// The trustee starts after the three DWORDs and their padding.
const EXPLICIT_ACCESS_W_TRUSTEE: u64 = 16;
/// `TRUSTEE_W` field offsets inside an explicit-access entry.
const TRUSTEE_FORM_OFFSET: u64 = 12;
const TRUSTEE_NAME_OFFSET: u64 = 24;
/// `ACCESS_ALLOWED_ACE_TYPE` / `ACCESS_DENIED_ACE_TYPE`.
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;
/// `ACL_REVISION` — the only revision a DACL built here needs.
const ACL_REVISION: u8 = 2;
/// An empty ACL is its own header and nothing else.
const ACL_HEADER_BYTES: u64 = 8;
/// `DENY_ACCESS` / `REVOKE_ACCESS` — the two modes that change an ACE's type.
const DENY_ACCESS: u64 = 3;
const REVOKE_ACCESS: u64 = 4;

/// One ACE under construction: its type, mask, and the SID it names.
struct Ace {
    ace_type: u8,
    mask: u32,
    sid: u64,
    sid_bytes: u64,
}

impl Ace {
    /// `ACCESS_*_ACE` header (type, flags, size, mask) plus the SID, padded to
    /// the 4-byte alignment every ACE after it needs.
    fn size(&self) -> u64 {
        let raw = 8 + self.sid_bytes;
        raw.saturating_add(3) & !3
    }
}

/// `DWORD SetEntriesInAclW(ULONG count, PEXPLICIT_ACCESS_W entries,
/// PACL old_acl, PACL *new_acl)`
///
/// Builds an ACL out of the SID trustees the caller asked for. WIE enforces no
/// ACLs, so the ACE list is written for inspection only — but it is written
/// faithfully (real `ACCESS_ALLOWED_ACE`/`ACCESS_DENIED_ACE` records with the
/// caller's masks and SIDs), because the next call in these chains hands the
/// ACL straight back to `SetSecurityInfo`.
///
/// `REVOKE_ACCESS` drops an entry: revoking from an ACL WIE never tracked has
/// nothing to remove. `old_acl` is ignored — the new ACL carries only the
/// entries in this request, which is what the API's contract asks for.
fn handle_set_entries_in_acl_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let count = engine
        .read_rcx()
        .context("failed to read SetEntriesInAclW count")?;
    let entries = engine
        .read_rdx()
        .context("failed to read SetEntriesInAclW entries")?;
    let _old_acl = engine
        .read_r8()
        .context("failed to read SetEntriesInAclW old ACL")?;
    let new_acl_va = engine
        .read_r9()
        .context("failed to read SetEntriesInAclW new ACL")?;
    if new_acl_va == 0 {
        return return_status(engine, ERROR_INVALID_PARAMETER);
    }

    let mut aces: Vec<Ace> = Vec::new();
    for index in 0..count.min(64) {
        let base = entries.saturating_add(index.saturating_mul(EXPLICIT_ACCESS_W_BYTES));
        let mut head = [0_u8; 16];
        if read_bytes(engine, base, &mut head).is_err() {
            break;
        }
        let mask = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
        let mode = u64::from(u32::from_le_bytes([head[4], head[5], head[6], head[7]]));
        let mut trustee = [0_u8; 8];
        if read_bytes(
            engine,
            base.saturating_add(EXPLICIT_ACCESS_W_TRUSTEE + TRUSTEE_FORM_OFFSET),
            &mut trustee,
        )
        .is_err()
        {
            break;
        }
        let form = u64::from(u32::from_le_bytes([
            trustee[0], trustee[1], trustee[2], trustee[3],
        ]));
        // Only SID trustees: a name trustee would need LookupAccountName, which
        // resolves users this emulator does not have.
        if form != u64::from(TRUSTEE_IS_SID) || mode == REVOKE_ACCESS {
            continue;
        }
        let mut name = [0_u8; 8];
        if read_bytes(
            engine,
            base.saturating_add(EXPLICIT_ACCESS_W_TRUSTEE + TRUSTEE_NAME_OFFSET),
            &mut name,
        )
        .is_err()
        {
            break;
        }
        let sid = u64::from_le_bytes(name);
        let Some(sub_authorities) = sid_sub_authority_count(engine, sid) else {
            continue;
        };
        let ace_type = if mode == DENY_ACCESS {
            ACCESS_DENIED_ACE_TYPE
        } else {
            ACCESS_ALLOWED_ACE_TYPE
        };
        aces.push(Ace {
            ace_type,
            mask,
            sid,
            sid_bytes: SID_HEADER_BYTES + 4 * u64::from(sub_authorities),
        });
    }

    let acl_size = aces.iter().fold(ACL_HEADER_BYTES, |total, ace| {
        total.saturating_add(ace.size())
    });
    let acl = allocate_fake_heap_block(engine, &ctx.heap, acl_size);
    if acl == 0 {
        return return_status(engine, ERROR_NOT_ENOUGH_MEMORY);
    }
    let mut bytes = vec![0_u8; usize::try_from(acl_size).unwrap_or(0)];
    bytes[0] = ACL_REVISION;
    bytes[2..4].copy_from_slice(&u16::try_from(acl_size).unwrap_or(u16::MAX).to_le_bytes());
    bytes[4..6].copy_from_slice(&u16::try_from(aces.len()).unwrap_or(u16::MAX).to_le_bytes());
    let mut caret = usize::try_from(ACL_HEADER_BYTES).unwrap_or(0);
    for ace in &aces {
        let size = u16::try_from(ace.size()).unwrap_or(0);
        bytes[caret] = ace.ace_type;
        bytes[caret + 1] = 0; // AceFlags
        bytes[caret + 2..caret + 4].copy_from_slice(&size.to_le_bytes());
        bytes[caret + 4..caret + 8].copy_from_slice(&ace.mask.to_le_bytes());
        let sid_len = usize::try_from(ace.sid_bytes).unwrap_or(0);
        read_bytes(engine, ace.sid, &mut bytes[caret + 8..caret + 8 + sid_len])?;
        caret = caret.saturating_add(usize::try_from(ace.size()).unwrap_or(0));
    }
    engine
        .mem_write(acl, &bytes)
        .context("failed to write SetEntriesInAclW ACL")?;
    write_guest_u64(engine, new_acl_va, acl)?;
    return_status(engine, ERROR_SUCCESS)
}

/// `TRUSTEE_W` on x64: pointer, two enums, padding, then the name pointer.
const TRUSTEE_W_BYTES: u64 = 32;
/// `NO_MULTIPLE_TRUSTEE` — this trustee is not part of a list.
const NO_MULTIPLE_TRUSTEE: u32 = 0;
/// `TRUSTEE_IS_SID` — `ptstrName` holds a SID, not a name string.
const TRUSTEE_IS_SID: u32 = 0;
/// `TRUSTEE_IS_UNKNOWN` — the SID type is resolved when the trustee is used.
const TRUSTEE_IS_UNKNOWN: u32 = 0;

/// `void BuildTrusteeWithSidW(PTRUSTEEW trustee, PSID sid)`
///
/// Fills the struct exactly as Windows does; the SID is stored by reference,
/// not copied, so the caller's pointer must stay alive until the trustee is
/// used. Callers reach this while cloning a security descriptor's owner into an
/// ACL entry, which is why the answer must be a real `TRUSTEE_IS_SID` form.
fn handle_build_trustee_with_sid_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let trustee = engine
        .read_rcx()
        .context("failed to read BuildTrusteeWithSidW trustee")?;
    let sid = engine
        .read_rdx()
        .context("failed to read BuildTrusteeWithSidW SID")?;

    if trustee == 0 {
        return ctx.finish(0);
    }
    let mut bytes = [0_u8; TRUSTEE_W_BYTES as usize];
    // pMultipleTrustee = NULL (already zero).
    bytes[8..12].copy_from_slice(&NO_MULTIPLE_TRUSTEE.to_le_bytes());
    bytes[12..16].copy_from_slice(&TRUSTEE_IS_SID.to_le_bytes());
    bytes[16..20].copy_from_slice(&TRUSTEE_IS_UNKNOWN.to_le_bytes());
    bytes[24..32].copy_from_slice(&sid.to_le_bytes());
    engine
        .mem_write(trustee, &bytes)
        .context("failed to write BuildTrusteeWithSidW trustee")?;
    // The API returns nothing.
    ctx.finish(0)
}

/// `BOOL IsValidSecurityDescriptor(PSECURITY_DESCRIPTOR sd)`
///
/// Only what the buffer itself proves: it reads back and carries revision 1,
/// the only revision Windows defines. The empty descriptor
/// {@link handle_get_security_info} hands out has to pass here — the callers
/// that reach this API are the ones that just asked for one.
fn handle_is_valid_security_descriptor(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let sd = engine
        .read_rcx()
        .context("failed to read IsValidSecurityDescriptor descriptor")?;

    let mut header = [0_u8; EMPTY_SD_BYTES as usize];
    let valid = sd != 0 && read_bytes(engine, sd, &mut header).is_ok() && header[0] == 1;
    return_bool(engine, valid)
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
    reg_get_value::<true>(ctx, "RegGetValueW")
}

/// Handles `ADVAPI32.dll!RegGetValueA`.
pub(crate) fn handle_reg_get_value_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    reg_get_value::<false>(ctx, "RegGetValueA")
}

fn reg_get_value<const WIDE: bool>(
    ctx: &mut HandlerContext<'_>,
    api: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let key = engine
        .read_rcx()
        .with_context(|| format!("failed to read RCX for {api}"))?;
    let subkey_va = engine
        .read_rdx()
        .with_context(|| format!("failed to read RDX for {api}"))?;
    let value_name_va = engine
        .read_r8()
        .with_context(|| format!("failed to read R8 for {api}"))?;
    let _flags = engine
        .read_r9()
        .with_context(|| format!("failed to read R9 for {api}"))?;
    let type_va = arg(engine, 4).with_context(|| format!("failed to read {api} pdwType"))?;
    let data_va = arg(engine, 5).with_context(|| format!("failed to read {api} pvData"))?;
    let cb_va = arg(engine, 6).with_context(|| format!("failed to read {api} pcbData"))?;

    let subkey = if WIDE {
        read_optional_utf16_string(engine, subkey_va)?
    } else {
        read_optional_ansi_string(engine, subkey_va)?
    };
    let value_name = if WIDE {
        read_optional_utf16_string(engine, value_name_va)?
    } else {
        read_optional_ansi_string(engine, value_name_va)?
    };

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
pub(crate) fn set_registry_value(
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
    if let Some(scheme) = registered_url_scheme(state.registry(), &path) {
        crate::desktop::notify_url_scheme(state, scheme);
    }
    return_status(engine, ERROR_SUCCESS)
}

/// If a registry write under `HKCU\Software\Classes\<scheme>` completed a
/// custom URL protocol registration (both `URL Protocol` and
/// `shell\open\command` present), return the lowercased scheme name.
fn registered_url_scheme(store: &crate::registry::RegistryState, path: &str) -> Option<String> {
    let prefix = r"hkcu\software\classes\";
    let lower = path.to_ascii_lowercase();
    let rest = lower.strip_prefix(prefix)?;
    let (scheme, tail) = match rest.split_once('\\') {
        Some((s, t)) => (s, t),
        None => (rest, ""),
    };
    if !(tail.is_empty() || tail == r"shell\open\command") {
        return None;
    }
    if scheme.is_empty()
        || !scheme.as_bytes()[0].is_ascii_alphabetic()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    if matches!(
        scheme,
        "http" | "https" | "file" | "mailto" | "ftp" | "tel" | "sms"
    ) {
        return None;
    }
    let root_key = format!(r"HKCU\Software\Classes\{scheme}");
    let cmd_key = format!(r"HKCU\Software\Classes\{scheme}\shell\open\command");
    let has_proto = store.get_value(&root_key, "URL Protocol").is_some();
    let has_cmd = store.get_value(&cmd_key, "").is_some();
    (has_proto && has_cmd).then(|| scheme.to_owned())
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

/// Handles `ADVAPI32.dll!RegDeleteTreeW`: without a subkey name, the key stays
/// and what it holds goes.
pub fn handle_reg_delete_tree_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let key = engine.read_rcx().context("RegDeleteTreeW RCX")?;
    let subkey_va = engine.read_rdx().context("RegDeleteTreeW RDX")?;
    let subkey = read_optional_utf16_string(engine, subkey_va)?;
    if !subkey.is_empty() {
        return delete_registry_key(engine, state, key, &subkey);
    }
    let Some(path) = registry_key_full_path(state, key) else {
        return return_status(engine, ERROR_INVALID_HANDLE);
    };
    let root = state.file_io.bottle_root.clone();
    state.registry().ensure_loaded(root.as_deref());
    for child in state.registry().subkeys(&path) {
        let _ = remove_registry_key(state, &format!("{path}\\{child}"));
    }
    let store = state.registry();
    let _ = store.delete_key(&path);
    store.create_key(&path);
    store.persist(root.as_deref());
    return_status(engine, ERROR_SUCCESS)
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
    let Some(full_path) = registry_child_path(state, parent, subkey) else {
        return return_status(engine, ERROR_INVALID_HANDLE);
    };
    let removed = remove_registry_key(state, &full_path);
    return_status(
        engine,
        if removed {
            ERROR_SUCCESS
        } else {
            ERROR_FILE_NOT_FOUND
        },
    )
}

/// The state side of deleting the key at `full_path`; whether there was one.
fn remove_registry_key(state: &mut WinApiState, full_path: &str) -> bool {
    let doomed: Vec<u64> = state
        .process
        .registry_keys
        .iter()
        .filter(|k| {
            let Some(path) = registry_key_full_path(state, k.handle) else {
                return false;
            };
            path.eq_ignore_ascii_case(full_path)
                || crate::registry::is_descendant_of(&path, full_path)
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
        store.delete_key(full_path)
    };
    let removed = had_values || !doomed.is_empty();
    if removed && root.is_some() {
        state.registry().persist(root.as_deref());
    }
    removed
}

/// Handles `ADVAPI32.dll!RegRenameKey`.
///
/// `LONG RegRenameKey(HKEY hKey, LPCWSTR lpSubKeyName, LPCWSTR lpNewKeyName)`:
/// with `lpSubKeyName` NULL the key itself takes the new name, otherwise the
/// *subkey* is renamed in place and `lpNewKeyName` is a single name — Windows
/// rejects a backslash there with `ERROR_INVALID_PARAMETER`, because the new
/// name may not move the key to another parent.
///
/// Open handles follow the rename: Windows keeps a handle to a renamed key
/// valid, so every handle record whose path runs through the old name is
/// re-pointed at the new one instead of resolving to a key that no longer
/// exists.
pub fn handle_reg_rename_key(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let key = engine.read_rcx().context("RegRenameKey RCX")?;
    let subkey_va = engine.read_rdx().context("RegRenameKey RDX")?;
    let new_name_va = engine.read_r8().context("RegRenameKey R8")?;
    if new_name_va == 0 {
        return return_status(engine, ERROR_INVALID_PARAMETER);
    }
    let new_name = crate::guest_string::read_arg_string(engine, new_name_va, true)?;
    if new_name.is_empty() || new_name.contains('\\') {
        return return_status(engine, ERROR_INVALID_PARAMETER);
    }
    let Some(key_path) = registry_key_full_path(ctx.state, key) else {
        return return_status(engine, ERROR_INVALID_HANDLE);
    };
    // `from` is the key that moves; `parent_path` is the key it stays under,
    // which the new name is appended to.
    let (from, parent_path) = if subkey_va == 0 {
        let Some((head, _)) = key_path.rsplit_once('\\') else {
            return return_status(engine, ERROR_INVALID_PARAMETER);
        };
        (key_path.clone(), head.to_owned())
    } else {
        let subkey = crate::guest_string::read_arg_string(engine, subkey_va, true)?;
        if subkey.is_empty() {
            return return_status(engine, ERROR_INVALID_PARAMETER);
        }
        let full = if key_path.is_empty() {
            subkey
        } else {
            format!("{key_path}\\{subkey}")
        };
        (full, key_path.clone())
    };
    let to = if parent_path.is_empty() {
        new_name
    } else {
        format!("{parent_path}\\{new_name}")
    };
    let root = ctx.state.file_io.bottle_root.clone();
    let store = ctx.state.registry();
    store.ensure_loaded(root.as_deref());
    if !store.has_key(&from) {
        return return_status(engine, ERROR_FILE_NOT_FOUND);
    }
    if store.has_key(&to) {
        return return_status(engine, ERROR_ALREADY_EXISTS);
    }
    if store.rename_key(&from, &to) && root.is_some() {
        store.persist(root.as_deref());
    }
    // Re-point the open handle records. A record's path is built from its
    // parent chain, so only the record whose own path *is* `from` needs the
    // new name — every handle below it resolves through that record.
    let renamed_handles: Vec<u64> = ctx
        .state
        .process
        .registry_keys
        .iter()
        .filter(|record| {
            registry_key_full_path(ctx.state, record.handle)
                .is_some_and(|path| path.eq_ignore_ascii_case(&from))
        })
        .map(|record| record.handle)
        .collect();
    for record in &mut ctx.state.process.registry_keys {
        if renamed_handles.contains(&record.handle) {
            record.subkey = new_name_spelling(&to, &parent_path);
        }
    }
    return_status(engine, ERROR_SUCCESS)
}

/// The last path component of `path` — the spelling an open handle record
/// stores after its key was renamed.
fn new_name_spelling(path: &str, parent: &str) -> String {
    let offset = if parent.is_empty() {
        0
    } else {
        parent.len().saturating_add(1)
    };
    path.get(offset..).unwrap_or(path).to_owned()
}

/// Handles `ADVAPI32.dll!RegDeleteKeyExW` — the `samDesired`/`Reserved` pair a
/// 64-bit caller adds to `RegDeleteKeyW`, with the same deletion semantics.
pub fn handle_reg_delete_key_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let parent = engine.read_rcx().context("RegDeleteKeyExW RCX")?;
    let subkey_va = engine.read_rdx().context("RegDeleteKeyExW RDX")?;
    let _sam_desired = engine.read_r8().context("RegDeleteKeyExW R8")?;
    let _reserved = engine.read_r9().context("RegDeleteKeyExW R9")?;
    let subkey = read_optional_utf16_string(engine, subkey_va)?;
    delete_registry_key(engine, state, parent, &subkey)
}

/// Handles `ADVAPI32.dll!RegDisablePredefinedCache` — WIE holds no predefined
/// handle cache to drop, so the call is already in the state it asks for.
pub fn handle_reg_disable_predefined_cache(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    return_status(engine, ERROR_SUCCESS)
}

/// Handles `ADVAPI32.dll!RegNotifyChangeKeyValue` — accepted, and fires only for
/// the host's light or dark setting ([`crate::dark_mode`]).
///
/// WIE has no other change notifications: the event the caller passed is left
/// unsignalled, so a guest that waits on it in a worker thread sees the
/// documented "nothing changed yet" state rather than a spurious wakeup, and a
/// guest that passed `fAsynchronous = FALSE` with no event blocks exactly as it
/// would on Windows when nothing is being written.
pub fn handle_reg_notify_change_key_value(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let key = engine.read_rcx().context("RegNotifyChangeKeyValue RCX")?;
    let _watch_subtree = engine.read_rdx().context("RegNotifyChangeKeyValue RDX")?;
    let _notify_filter = engine.read_r8().context("RegNotifyChangeKeyValue R8")?;
    let event = engine.read_r9().context("RegNotifyChangeKeyValue R9")?;
    let _asynchronous = arg(engine, 4).context("RegNotifyChangeKeyValue fAsynchronous")?;
    let watches_colors = registry_key_full_path(ctx.state, key)
        .is_some_and(|path| path.eq_ignore_ascii_case(crate::dark_mode::PERSONALIZE_KEY));
    if event != 0 && watches_colors {
        let events = &mut ctx.state.window_state().colors.events;
        if !events.contains(&event) {
            events.push(event);
        }
    }
    return_status(engine, ERROR_SUCCESS)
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
    let subkeys = subkeys_of(state, key);
    let subkey_count = u32::try_from(subkeys.len()).unwrap_or(u32::MAX);
    let max_subkey_len = subkeys
        .iter()
        .map(|name| u32::try_from(name.encode_utf16().count()).unwrap_or(u32::MAX))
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

/// The full path of `subkey` under the key `parent`; an empty name is that key
/// itself, which is how .NET deletes one.
fn registry_child_path(state: &WinApiState, parent: u64, subkey: &str) -> Option<String> {
    let parent = registry_key_full_path(state, parent)?;
    Some(if subkey.is_empty() {
        parent
    } else {
        format!("{parent}\\{subkey}")
    })
}

/// Handles `ADVAPI32.dll!RegCloseKey`.
pub fn handle_reg_close_key(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _key = engine
        .read_rcx()
        .context("failed to read RCX for RegCloseKey")?;

    return_status(engine, ERROR_SUCCESS)
}

/// Handles `ADVAPI32.dll!RegOpenCurrentUser(samDesired, PHKEY)`.
///
/// There is one user, so its key is the predefined `HKEY_CURRENT_USER`, which
/// every registry handler already resolves and `RegCloseKey` accepts.
pub fn handle_reg_open_current_user(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let result_va = engine.read_rdx()?;
    if result_va == 0 {
        return return_status(engine, ERROR_INVALID_PARAMETER);
    }
    write_guest_u64(engine, result_va, crate::registry::HKEY_CURRENT_USER)?;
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

    let Some(name) = subkey_at(state, hkey, index) else {
        return return_status(engine, ERROR_NO_MORE_ITEMS);
    };
    if name_buf == 0 || name_len_va == 0 {
        return return_status(engine, ERROR_INVALID_PARAMETER);
    }
    let mut len_buf = [0_u8; 4];
    engine.mem_read(name_len_va, &mut len_buf)?;
    let capacity = u32::from_le_bytes(len_buf);
    let Some(length) = write_subkey_name(engine, name_buf, capacity, &name, wide)? else {
        return return_status(engine, ERROR_MORE_DATA);
    };
    write_guest_u32(engine, name_len_va, length)?;
    return_status(engine, ERROR_SUCCESS)
}

/// `LSTATUS RegEnumKeyA/W(HKEY, DWORD, LPTSTR, DWORD cchName)`: the older call,
/// with the size of the buffer by value.
fn handle_reg_enum_key(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let hkey = ctx.engine.read_rcx()?;
    let index = ctx.engine.read_rdx()? & 0xffff_ffff;
    let name_buf = ctx.engine.read_r8()?;
    let capacity = u32::try_from(ctx.engine.read_r9()? & 0xffff_ffff).unwrap_or(0);
    let Some(name) = subkey_at(ctx.state, hkey, index) else {
        return return_status(ctx.engine, ERROR_NO_MORE_ITEMS);
    };
    if name_buf == 0 {
        return return_status(ctx.engine, ERROR_INVALID_PARAMETER);
    }
    let status = match write_subkey_name(ctx.engine, name_buf, capacity, &name, wide)? {
        Some(_) => ERROR_SUCCESS,
        None => ERROR_MORE_DATA,
    };
    return_status(ctx.engine, status)
}

/// The name of subkey number `index` of `hkey`.
fn subkey_at(state: &mut WinApiState, hkey: u64, index: u64) -> Option<String> {
    let mut subkeys = subkeys_of(state, hkey);
    let index = usize::try_from(index).ok()?;
    (index < subkeys.len()).then(|| subkeys.swap_remove(index))
}

/// The names of the keys directly under `hkey`: the open in-memory ones, then
/// the persisted and seeded ones.
fn subkeys_of(state: &mut WinApiState, hkey: u64) -> Vec<String> {
    let mut subkeys: Vec<String> = Vec::new();
    let mut add = |name: &str| {
        if !name.is_empty() && !subkeys.iter().any(|k| k.eq_ignore_ascii_case(name)) {
            subkeys.push(name.to_owned());
        }
    };
    for key in &state.process.registry_keys {
        // A key may have been opened by a path of several levels.
        if key.parent == hkey {
            add(key.subkey.split('\\').next().unwrap_or_default());
        }
    }
    if let Some(parent_path) = registry_key_full_path(state, hkey) {
        let root = state.file_io.bottle_root.clone();
        let store = state.registry();
        store.ensure_loaded(root.as_deref());
        store.ensure_virtual_subtree(&parent_path);
        for child in store.subkeys(&parent_path) {
            add(&child);
        }
    }
    subkeys
}

/// Write a key's name into a buffer of `capacity` characters. Its length without
/// the NUL, or `None`, with nothing written, when the buffer is too small.
fn write_subkey_name(
    engine: &mut dyn wie_cpu::CpuEngine,
    buffer: u64,
    capacity: u32,
    name: &str,
    wide: bool,
) -> Result<Option<u32>> {
    let (length, bytes) = if wide {
        let units: Vec<u16> = name.encode_utf16().chain([0]).collect();
        (units.len(), crate::guest_string::utf16_units_to_le(&units))
    } else {
        let bytes: Vec<u8> = name.bytes().chain([0]).collect();
        (bytes.len(), bytes)
    };
    let length = u32::try_from(length).context("registry key name length")?;
    if length > capacity {
        return Ok(None);
    }
    engine.mem_write(buffer, &bytes)?;
    Ok(Some(length - 1))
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

    let path = registry_child_path(state, parent, &subkey);
    let handle = push_registry_key(state, parent, subkey)?;
    if exists {
        return Ok(Some((handle, REG_OPENED_EXISTING_KEY)));
    }
    if let Some(path) = path {
        let root = state.file_io.bottle_root.clone();
        state.registry().create_key(&path);
        state.registry().persist(root.as_deref());
    }
    Ok(Some((handle, REG_CREATED_NEW_KEY)))
}

/// Whether the store holds the key `parent` + `subkey` names.
fn store_has_key(state: &mut WinApiState, parent: u64, subkey: &str) -> bool {
    let Some(path) = registry_child_path(state, parent, subkey) else {
        return false;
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
