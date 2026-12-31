//! Small advapi32 calls: the `A` forms of calls that exist, and what a machine with
//! one user and no other machine answers.

use anyhow::Result;

use super::security::{handle_convert_sid_to_string_sid, handle_is_well_known_sid};
use super::{etw, handle_lookup_account_sid, handle_set_entries_in_acl_w};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

type Answer = Result<WinApiHandlerResult>;

crate::soft_dispatch::soft_exports! {
    ("changeserviceconfig2a", accept),
    ("changeserviceconfig2w", accept),
    ("convertsidtostringsida", handle_convert_sid_to_string_sid::<false>),
    ("getsididentifierauthority", get_sid_identifier_authority),
    ("istextunicode", super::handle_istextunicode),
    ("iswellknownsid", handle_is_well_known_sid),
    ("lookupaccountsida", handle_lookup_account_sid::<false>),
    ("lsantstatustowinerror", crate::ntdll::handle_rtl_nt_status_to_dos_error),
    ("regconnectregistrya", reg_connect_registry),
    ("regconnectregistryw", reg_connect_registry),
    ("registereventsourcea", etw::handle_register_event_source_w),
    ("regloadkeya", privilege_not_held),
    ("regloadkeyw", privilege_not_held),
    ("reporteventa", etw::handle_event_log_call),
    // Only entries that name a SID count, and those have no text.
    ("setentriesinacla", handle_set_entries_in_acl_w),
    ("allocatelocallyuniqueid", allocate_locally_unique_id),
    ("changeserviceconfigw", accept),
    ("createprivateobjectsecurityex", create_private_object_security_ex),
    ("createprocesswithtokenw", create_process_with_token_w),
    ("creddeletea", super::credentials::handle_cred_delete::<false>),
    ("creddeletew", super::credentials::handle_cred_delete::<true>),
    ("credenumeratea", super::credentials::handle_cred_enumerate::<false>),
    ("credenumeratew", super::credentials::handle_cred_enumerate::<true>),
    ("credfree", super::credentials::handle_cred_free),
    ("credreada", super::credentials::handle_cred_read::<false>),
    ("credreadw", super::credentials::handle_cred_read::<true>),
    ("credwritea", super::credentials::handle_cred_write::<false>),
    ("credwritew", super::credentials::handle_cred_write::<true>),
    ("destroyprivateobjectsecurity", accept),
    ("gettraceenableflags", success),
    ("gettraceenablelevel", success),
    ("gettraceloggerhandle", no_trace_session),
    ("logonuserw", logon_failure),
    ("lsaaddaccountrights", nt_access_denied),
    ("regcreatekeytransactedw", super::handle_reg_create_key_ex_w),
    ("regdeletekeyvaluew", reg_delete_key_value_w),
    ("registertraceguidsw", register_trace_guids_w),
    ("regsetkeyvaluew", reg_set_key_value_w),
    ("traceevent", trace_event),
    ("tracemessage", trace_event),
    ("unregistertraceguids", success),
    ("regloadmuistringa", mui_string_a),
    ("cryptsetprovparam", accept),
    ("cryptsignhasha", not_implemented),
    ("derivecapabilitysidsfromname", not_implemented),
    ("geteffectiverightsfromaclw", get_effective_rights_from_acl_w),
    ("getcurrenthwprofilew", get_current_hw_profile_w),
    ("queryserviceconfig2w", query_service_config_2_w),
    ("reggetvaluea", super::handle_reg_get_value_a),
    ("regloadmuistringw", reg_load_mui_string_w),
    ("regsetvaluew", reg_set_value_w),
    ("closethreadwaitchainsession", success),
    ("convertstringsecuritydescriptortosecuritydescriptora", not_implemented),
    ("createprocesswithlogonw", logon_failure),
    ("enabletraceex2", success),
    ("enumdependentservicesw", enum_dependent_services_w),
    ("getinheritancesourcew", mui_string_a),
    ("getthreadwaitchain", not_implemented),
    ("getwindowsaccountdomainsid", not_implemented),
    ("initiateshutdownw", privilege_not_held),
    ("lsaenumerateaccounts", nt_no_more_entries),
    ("lsaenumerateprivileges", nt_no_more_entries),
    ("lsalookupnames2", nt_none_mapped),
    ("lsalookupprivilegedisplayname", nt_no_such_privilege),
    ("lsalookupprivilegename", nt_no_such_privilege),
    ("lsalookupprivilegevalue", nt_no_such_privilege),
    ("lsaquerysecurityobject", nt_access_denied),
    ("lsasetsecurityobject", nt_access_denied),
    ("openthreadwaitchainsession", not_implemented),
    ("perfaddcounters", mui_string_a),
    ("perfclosequeryhandle", success),
    ("perfopenqueryhandle", mui_string_a),
    ("perfquerycounterdata", mui_string_a),
    ("registerwaitchaincomcallback", success),
    ("setsecuritydescriptorsacl", accept),
}

/// `RegLoadMUIStringA`: Windows only has the `W` form. The answer is the error
/// itself, as from every registry call.
fn mui_string_a(ctx: &mut HandlerContext<'_>) -> Answer {
    const ERROR_CALL_NOT_IMPLEMENTED: u64 = 120;
    ctx.finish(ERROR_CALL_NOT_IMPLEMENTED)
}

fn accept(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(1)
}

/// `ERROR_PRIVILEGE_NOT_HELD`, as for every user who is not a backup operator.
fn privilege_not_held(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(1314)
}

/// `GetSidIdentifierAuthority(sid)`: the address of its six bytes.
fn get_sid_identifier_authority(ctx: &mut HandlerContext<'_>) -> Answer {
    let sid = arg(ctx.engine, 0)?;
    ctx.finish(sid.wrapping_add(2))
}

/// `RegConnectRegistry(machine, key, out *)`: this machine only.
fn reg_connect_registry(ctx: &mut HandlerContext<'_>) -> Answer {
    const ERROR_BAD_NETPATH: u64 = 53;
    let (machine, key, out) = (
        arg(ctx.engine, 0)?,
        arg(ctx.engine, 1)?,
        arg(ctx.engine, 2)?,
    );
    if machine != 0 {
        return ctx.finish(ERROR_BAD_NETPATH);
    }
    crate::guest_memory::write_u64(ctx.engine, out, key)?;
    ctx.finish(0)
}

/// `ERROR_SUCCESS`, or a count of 0: nobody traces a program in WIE.
fn success(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(0)
}

fn fail(ctx: &mut HandlerContext<'_>, error: u32) -> Answer {
    ctx.state.set_last_error(error);
    ctx.finish(0)
}

fn not_implemented(ctx: &mut HandlerContext<'_>) -> Answer {
    fail(ctx, 120)
}

/// `ERROR_LOGON_FAILURE`: the one user has no password to give.
fn logon_failure(ctx: &mut HandlerContext<'_>) -> Answer {
    fail(ctx, 1326)
}

/// `STATUS_ACCESS_DENIED`: rights are for an administrator to give.
fn nt_access_denied(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(0xC000_0022)
}

/// `STATUS_NO_MORE_ENTRIES`: LSA enumeration has no further items.
fn nt_no_more_entries(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(0x8000_001A)
}

/// `STATUS_NONE_MAPPED`: no account name matched.
fn nt_none_mapped(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(0xC000_0073)
}

/// `STATUS_NO_SUCH_PRIVILEGE`: privilege lookup not present on single-user WIE.
fn nt_no_such_privilege(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(0xC000_0060)
}

/// `BOOL EnumDependentServicesW(hService, dwServiceState, lpServices, cbBufSize, pcbBytesNeeded, lpServicesReturned)`.
fn enum_dependent_services_w(ctx: &mut HandlerContext<'_>) -> Answer {
    let needed_va = arg(ctx.engine, 4)?;
    let returned_va = arg(ctx.engine, 5)?;
    if needed_va != 0 {
        crate::guest_memory::write_u32(ctx.engine, needed_va, 0)?;
    }
    if returned_va != 0 {
        crate::guest_memory::write_u32(ctx.engine, returned_va, 0)?;
    }
    ctx.finish(1)
}

/// `INVALID_HANDLE_VALUE`: there is no trace session.
fn no_trace_session(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(u64::MAX)
}

/// `ERROR_INVALID_HANDLE`, for an event sent to no session.
fn trace_event(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(6)
}

/// `RegisterTraceGuidsW(…, *RegistrationHandle)`: registered, and never asked.
fn register_trace_guids_w(ctx: &mut HandlerContext<'_>) -> Answer {
    let handle = arg(ctx.engine, 7)?;
    if handle != 0 {
        crate::guest_memory::write_u64(ctx.engine, handle, 1)?;
    }
    ctx.finish(0)
}

/// `AllocateLocallyUniqueId(PLUID)`: a number no other call in this run of WIE got.
fn allocate_locally_unique_id(ctx: &mut HandlerContext<'_>) -> Answer {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0x1_0000);
    let luid = arg(ctx.engine, 0)?;
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::guest_memory::write_u64(ctx.engine, luid, id)?;
    ctx.finish(1)
}

/// `CreateProcessWithTokenW(token, logon flags, application, command line,
/// creation flags, environment, directory, startup, information)`: like
/// `CreateProcessAsUserW`, with the token dropped.
fn create_process_with_token_w(ctx: &mut HandlerContext<'_>) -> Answer {
    let mut from = [0_u64; 9];
    for (index, value) in from.iter_mut().enumerate() {
        *value = arg(ctx.engine, index)?;
    }
    let [
        _,
        _,
        application,
        command,
        flags,
        environment,
        directory,
        startup,
        information,
    ] = from;
    crate::kernel32::process_thread::create_process(
        ctx,
        true,
        application,
        command,
        environment,
        directory,
        information,
        "CreateProcessWithTokenW",
        false,
        flags,
        startup,
        None,
    )
}

/// The key `RegSetKeyValueW` and its like name: `key`, or `subkey` under it.
fn key_under(ctx: &mut HandlerContext<'_>, create: bool) -> Result<Option<u64>> {
    let (key, subkey) = (arg(ctx.engine, 0)?, arg(ctx.engine, 1)?);
    let subkey = super::read_optional_utf16_string(ctx.engine, subkey)?;
    if subkey.is_empty() {
        return Ok(Some(key));
    }
    let opened = super::open_or_create_registry_key(ctx.state, key, subkey, create)?;
    Ok(opened.map(|(handle, _)| handle))
}

/// `RegSetKeyValueW(key, subkey, name, type, data, size)`.
fn reg_set_key_value_w(ctx: &mut HandlerContext<'_>) -> Answer {
    const ERROR_INVALID_HANDLE: u64 = 6;
    let Some(key) = key_under(ctx, true)? else {
        return ctx.finish(ERROR_INVALID_HANDLE);
    };
    let name = arg(ctx.engine, 2)?;
    let name = super::read_optional_utf16_string(ctx.engine, name)?;
    let kind = u32::try_from(arg(ctx.engine, 3)? & 0xFFFF_FFFF)?;
    let data = arg(ctx.engine, 4)?;
    let size = u32::try_from(arg(ctx.engine, 5)? & 0xFFFF_FFFF)?;
    super::set_registry_value(ctx.engine, ctx.state, key, name, kind, data, size)
}

/// `RegDeleteKeyValueW(key, subkey, name)`.
fn reg_delete_key_value_w(ctx: &mut HandlerContext<'_>) -> Answer {
    const ERROR_FILE_NOT_FOUND: u64 = 2;
    let Some(key) = key_under(ctx, false)? else {
        return ctx.finish(ERROR_FILE_NOT_FOUND);
    };
    let name = arg(ctx.engine, 2)?;
    let name = super::read_optional_utf16_string(ctx.engine, name)?;
    super::delete_registry_value(ctx.engine, ctx.state, key, &name)
}

/// `DWORD GetEffectiveRightsFromAclW(PACL, PTRUSTEE_W, PACCESS_MASK)`:
/// grants full file/object rights (`FILE_ALL_ACCESS`) under WIE's single-user
/// model so callers like `Qt5Core` see readable/writable/executable entries.
fn get_effective_rights_from_acl_w(ctx: &mut HandlerContext<'_>) -> Answer {
    const ERROR_INVALID_PARAMETER: u64 = 87;
    const FILE_ALL_ACCESS: u32 = 0x001F_01FF;
    let rights_va = arg(ctx.engine, 2)?;
    if rights_va == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    crate::guest_memory::write_u32(ctx.engine, rights_va, FILE_ALL_ACCESS)?;
    ctx.finish(0)
}

/// `BOOL CreatePrivateObjectSecurityEx(..., PSECURITY_DESCRIPTOR *NewDescriptor, ...)`:
/// allocates a 20-byte self-relative `SECURITY_DESCRIPTOR` (revision 1,
/// `SE_SELF_RELATIVE`) and stores it in `*NewDescriptor` (arg 2).
fn create_private_object_security_ex(ctx: &mut HandlerContext<'_>) -> Answer {
    let out_va = arg(ctx.engine, 2)?;
    if out_va == 0 {
        return fail(ctx, 87);
    }
    let sd_va = crate::kernel32::allocate_fake_heap_block(ctx.engine, &ctx.heap, 20);
    if sd_va == 0 {
        return fail(ctx, 8);
    }
    let mut sd = [0_u8; 20];
    sd[0] = 1; // SECURITY_DESCRIPTOR_REVISION
    sd[2..4].copy_from_slice(&0x8000_u16.to_le_bytes()); // SE_SELF_RELATIVE
    ctx.engine.mem_write(sd_va, &sd)?;
    crate::guest_memory::write_u64(ctx.engine, out_va, sd_va)?;
    ctx.finish(1)
}

/// `BOOL GetCurrentHwProfileW(LPHW_PROFILE_INFOW lpHwProfileInfo)`.
fn get_current_hw_profile_w(ctx: &mut HandlerContext<'_>) -> Answer {
    // HW_PROFILE_INFOW: dwDockInfo (4) + szHwProfileGuid[39] (78) + szHwProfileName[80] (160) = 242 bytes (padded to 244).
    let out_va = arg(ctx.engine, 0)?;
    if out_va == 0 {
        return fail(ctx, 87);
    }
    let mut buf = [0_u8; 244];
    buf[0..4].copy_from_slice(&1_u32.to_le_bytes()); // DOCKINFO_UNDOCKED
    let guid: Vec<u16> = "{00000000-0000-0000-0000-000000000001}\0"
        .encode_utf16()
        .collect();
    let guid_bytes = crate::guest_string::utf16_units_to_le(&guid);
    buf[4..4 + guid_bytes.len()].copy_from_slice(&guid_bytes);
    let name: Vec<u16> = "Default\0".encode_utf16().collect();
    let name_bytes = crate::guest_string::utf16_units_to_le(&name);
    buf[82..82 + name_bytes.len()].copy_from_slice(&name_bytes);
    ctx.engine.mem_write(out_va, &buf)?;
    ctx.finish(1)
}

/// `BOOL QueryServiceConfig2W(hService, dwInfoLevel, lpBuffer, cbBufSize, pcbBytesNeeded)`.
fn query_service_config_2_w(ctx: &mut HandlerContext<'_>) -> Answer {
    let buf_va = arg(ctx.engine, 2)?;
    let buf_size = arg(ctx.engine, 3)? & 0xffff_ffff;
    let needed_va = arg(ctx.engine, 4)?;
    const MIN_SIZE: u32 = 8;
    if needed_va != 0 {
        crate::guest_memory::write_u32(ctx.engine, needed_va, MIN_SIZE)?;
    }
    if buf_va == 0 || buf_size < u64::from(MIN_SIZE) {
        return fail(ctx, 122); // ERROR_INSUFFICIENT_BUFFER
    }
    ctx.engine.mem_write(buf_va, &[0_u8; MIN_SIZE as usize])?;
    ctx.finish(1)
}

/// `LSTATUS RegLoadMUIStringW(hKey, pszValue, pszOutBuf, cbOutBuf, pcbData, Flags, pszDirectory)`.
fn reg_load_mui_string_w(ctx: &mut HandlerContext<'_>) -> Answer {
    let key = arg(ctx.engine, 0)?;
    let value_va = arg(ctx.engine, 1)?;
    let out_va = arg(ctx.engine, 2)?;
    let pcb_data = arg(ctx.engine, 4)?;
    let value_name = super::read_optional_utf16_string(ctx.engine, value_va)?;
    let Some(path) = super::registry_key_full_path(ctx.state, key) else {
        return ctx.finish(6); // ERROR_INVALID_HANDLE
    };
    super::query_registry_value_at(
        ctx.engine,
        ctx.state,
        &path,
        &value_name,
        0,
        out_va,
        pcb_data,
    )
}

/// `LSTATUS RegSetValueW(hKey, lpSubKey, dwType, lpData, cbData)`.
fn reg_set_value_w(ctx: &mut HandlerContext<'_>) -> Answer {
    const ERROR_INVALID_HANDLE: u64 = 6;
    let Some(key) = key_under(ctx, true)? else {
        return ctx.finish(ERROR_INVALID_HANDLE);
    };
    let kind = u32::try_from(arg(ctx.engine, 2)? & 0xFFFF_FFFF)?;
    let data = arg(ctx.engine, 3)?;
    let size = u32::try_from(arg(ctx.engine, 4)? & 0xFFFF_FFFF)?;
    super::set_registry_value(ctx.engine, ctx.state, key, String::new(), kind, data, size)
}
