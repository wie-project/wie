//! Small kernel32 calls: `A` forms of calls that exist, and honest failures for
//! devices and debugging WIE does not have.

use anyhow::{Context, Result};

use super::file_io::finish_copy_file;
use super::sync::handle_interlocked_push_list_slist_ex;
use super::{ERROR_INVALID_PARAMETER, misc};
use crate::guest_memory::{read_u64, write_u16, write_u32, write_u64};
use crate::guest_string::{read_ansi_lossy, read_utf16_lossy, utf16_units_to_le};
use crate::shlwapi::cch;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

type Answer = Result<WinApiHandlerResult>;

crate::soft_dispatch::soft_exports! {
    ("apppolicygetwindowingmodel", app_policy_get_windowing_model),
    ("beginupdateresourcew", not_implemented),
    ("buildcommdcbw", not_implemented),
    ("clearcommerror", no_serial_port),
    ("closepackageinfo", zero),
    ("continuedebugevent", not_implemented),
    ("convertfibertothread", not_implemented),
    ("convertthreadtofiber", not_implemented),
    ("convertthreadtofiberex", not_implemented),
    ("copyfile2", copy_file_2),
    ("createfiber", not_implemented),
    ("createfiberex", not_implemented),
    ("createfile2", create_file_2),
    ("createremotethreadex", not_implemented),
    ("debugactiveprocess", not_implemented),
    ("debugactiveprocessstop", not_implemented),
    ("deletefiber", zero),
    ("endupdateresourcew", not_implemented),
    ("escapecommfunction", no_serial_port),
    ("findfirstfileexa", super::file_io::handle_find_first_file_ex_a),
    ("findfirstvolumew", find_first_volume_w),
    ("findnextvolumew", no_more_files),
    ("findpackagesbypackagefamily", no_current_application),
    ("findvolumeclose", accept),
    ("foldstringw", fold_string_w),
    ("generateconsolectrlevent", not_implemented),
    ("getapplicationrestartsettings", not_registered),
    ("getapplicationusermodelid", no_application),
    ("getcommmodemstatus", no_serial_port),
    ("getcommstate", no_serial_port),
    ("getcommtimeouts", no_serial_port),
    ("getcurrencyformatex", get_currency_format_w),
    ("getcurrencyformatw", get_currency_format_w),
    ("getcurrentapplicationusermodelid", no_current_application),
    ("getcurrentpackageid", misc::handle_get_current_package_family_name),
    ("getcurrentpackageinfo", no_current_application),
    ("getdiskfreespaceexa", super::file_io::handle_get_disk_free_space_ex_w),
    ("getfinalpathnamebyhandlea", super::file_io::handle_get_final_path_name_by_handle_a),
    ("getlogicaldrivestringsa", get_logical_drive_strings_a),
    ("getnamedpipehandlestatea", super::os_floor::handle_get_named_pipe_handle_state_w),
    ("getnumanodeprocessormask", get_numa_node_processor_mask),
    ("getpackagefullname", misc::handle_get_package_family_name),
    ("getpackageinfo", no_current_application),
    ("getphysicallyinstalledsystemmemory", get_physically_installed_system_memory),
    ("getprivateprofileintw", get_private_profile_int_w),
    ("getstringtypea", get_string_type_a),
    ("getstringtypeexa", get_string_type_a),
    ("getstringtypeexw", get_string_type_ex_w),
    ("gettimezoneinformationforyear", get_time_zone_information_for_year),
    ("globalfindatoma", find_atom::<false>),
    ("globalfindatomw", find_atom::<true>),
    ("globalgetatomnamea", get_atom_name_a),
    ("globalgetatomnamew", super::heap::handle_get_atom_name_w),
    ("globalhandle", super::heap::handle_global_lock),
    ("isvalidlanguagegroup", accept),
    ("openpackageinfobyfullname", no_current_application),
    ("packagefamilynamefromfullname", no_current_application),
    ("packagefamilynamefromid", no_current_application),
    ("packageidfromfullname", no_current_application),
    ("lcmapstringa", lc_map_string_a),
    ("pathalloccanonicalize", cch::alloc_canonicalize),
    ("pathcchaddbackslash", cch::add_backslash),
    ("pathcchaddbackslashex", cch::add_backslash_ex),
    ("pathcchaddextension", cch::set_extension::<false>),
    ("pathcchappend", cch::append::<false>),
    ("pathcchappendex", cch::append::<true>),
    ("pathcchcanonicalize", cch::canonicalize::<false>),
    ("pathcchcanonicalizeex", cch::canonicalize::<true>),
    ("pathcchcombine", cch::combine::<false>),
    ("pathcchcombineex", cch::combine::<true>),
    ("pathcchfindextension", cch::find_extension),
    ("pathcchisroot", cch::is_root_path),
    ("pathcchremovebackslash", cch::remove_backslash),
    ("pathcchremovebackslashex", cch::remove_backslash_ex),
    ("pathcchremoveextension", cch::remove_extension),
    ("pathcchremovefilespec", cch::remove_file_spec),
    ("pathcchrenameextension", cch::set_extension::<true>),
    ("pathcchskiproot", cch::skip_root),
    ("pathcchstripprefix", cch::strip_prefix),
    ("pathcchstriptoroot", cch::strip_to_root),
    ("pathisuncex", cch::is_unc_ex),
    ("psscapturesnapshot", snapshot_not_supported),
    ("pssfreesnapshot", snapshot_not_supported),
    ("pssquerysnapshot", snapshot_not_supported),
    ("psswalkmarkercreate", snapshot_not_supported),
    ("psswalkmarkerfree", snapshot_not_supported),
    ("psswalksnapshot", snapshot_not_supported),
    ("purgecomm", no_serial_port),
    ("queryactctxw", not_implemented),
    ("readfileex", super::os_floor::handle_read_file_ex),
    ("setthreadpoolwaitex", super::os_floor::handle_tp_set_wait),
    ("setcommstate", no_serial_port),
    ("setcommtimeouts", no_serial_port),
    ("setcriticalsectionspincount", zero),
    ("setdlldirectorya", set_dll_directory_a),
    ("setprocessworkingsetsize", accept),
    ("setsearchpathmode", accept),
    ("setupcomm", no_serial_port),
    ("switchtofiber", not_implemented),
    ("thread32first", no_more_files),
    ("thread32next", no_more_files),
    ("unregisterapplicationrestart", zero),
    ("updateresourcew", not_implemented),
    ("verifyversioninfoa", misc::handle_verify_version_info_a),
    ("waitfordebugevent", not_implemented),
    ("wow64getthreadcontext", not_implemented),
    ("writeconsoleinputw", not_implemented),
    ("writefileex", super::os_floor::handle_write_file_ex),
    ("createwaitabletimerexa", super::waitable_timer::handle_create_waitable_timer_ex_w),
    ("getcomputernameexa", misc::handle_get_computer_name_ex_a),
    ("getconsoledisplaymode", get_console_display_mode),
    ("getenvironmentstrings", super::environment::handle_get_environment_strings_a),
    ("getfirmwaretype", get_firmware_type),
    ("getprocessidofthread", get_process_id_of_thread),
    ("getsystemcpusetinformation", get_system_cpu_set_information),
    ("getsystemfirmwaretable", not_implemented),
    ("k32getmappedfilenamew", get_mapped_file_name_w),
    ("k32queryworkingset", not_implemented),
    ("querydosdevicew", query_dos_device_w),
    ("queryinterrupttime", misc::handle_query_unbiased_interrupt_time),
    ("queryinterrupttimeprecise", misc::handle_query_unbiased_interrupt_time),
    ("werunregisterruntimeexceptionmodule", zero),
    ("wine_get_dos_file_name", wine_get_dos_file_name),
    ("isprocesscritical", is_process_critical),
    ("clearcommbreak", no_serial_port),
    ("createdirectoryexw", create_directory_ex_w),
    ("createtapepartition", no_serial_port),
    ("erasetape", no_serial_port),
    ("getcurrentconsolefont", get_current_console_font),
    ("gettapeparameters", no_serial_port),
    ("gettapeposition", no_serial_port),
    ("gettapestatus", no_serial_port),
    ("interlockedpushlistslistex", handle_interlocked_push_list_slist_ex),
    ("openfile", open_file_not_implemented),
    ("preparetape", no_serial_port),
    ("readconsoleoutputw", not_implemented),
    ("scrollconsolescreenbuffera", scroll_console_screen_buffer_a),
    ("setcommbreak", no_serial_port),
    ("setcommmask", no_serial_port),
    ("setcomputernameexw", not_implemented),
    ("settapeparameters", no_serial_port),
    ("settapeposition", no_serial_port),
    ("transmitcommchar", no_serial_port),
    ("virtualalloc2", virtual_alloc_2),
    ("waitcommevent", no_serial_port),
    ("writetapemark", no_serial_port),
    ("apisetqueryapisetpresence", api_set_query_presence),
    ("findatomw", find_atom::<true>),
    ("geteffectivepackagestatusforusersid", no_current_application),
    ("getfeatureenabledstate", zero),
    ("getfeaturevariant", zero),
    ("getsystemmetadatapathforpackage", no_current_application),
    ("isapisetimplemented", zero),
    ("powerregisterforeffectivepowermodenotifications", zero),
    ("powerregistersuspendresumenotification", zero),
    ("powerunregisterfromeffectivepowermodenotifications", zero),
    ("powerunregistersuspendresumenotification", zero),
    ("recordfeatureerror", zero),
    ("__chkstk", chkstk),
    ("createwaitabletimera", super::waitable_timer::handle_create_waitable_timer_w),
    ("debugsetprocesskillonexit", accept),
    ("getdlldirectoryw", get_dll_directory_w),
    ("getsystemdefaultlocalename", super::locale::handle_get_user_default_locale_name),
    ("getvolumeinformationbyhandlew", get_volume_information_by_handle_w),
    ("getwritewatch", get_write_watch),
    ("mapviewoffile3", map_view_of_file_3),
    ("module32first", module32_first_a),
    ("module32next", module32_next_a),
    ("querydosdevicea", query_dos_device_a),
    ("querymemoryresourcenotification", query_memory_resource_notification),
    ("quirkisenabled", quirk_is_enabled),
    ("unmapviewoffile2", unmap_view_of_file_2),
    ("werregistercustommetadata", zero),
    ("werunregistercustommetadata", zero),
    ("recordfeatureusage", zero),
    ("setprocesspreferreduilanguages", accept),
    ("subscribefeaturestatechangenotification", zero),
    ("unsubscribefeaturestatechangenotification", zero),
    ("verifypackagefamilyname", no_current_application),
    ("verifypackagefullname", no_current_application),
    ("copyfileexa", copy_file_ex_a),
    ("deletevolumemountpointw", not_implemented),
    ("fatalappexita", fatal_app_exit_a),
    ("getbinarytypea", not_implemented),
    ("getprofileintw", get_profile_int_w),
    ("setfileattributesa", set_file_attributes_a),
    ("setprocessdeppolicy", accept),
    ("setthreaduilanguage", set_thread_ui_language),
}

/// `AppPolicyGetWindowingModel(processToken, policy *)`: ClassicDesktop (1).
fn app_policy_get_windowing_model(ctx: &mut HandlerContext<'_>) -> Answer {
    let out = arg(ctx.engine, 1)?;
    if out == 0 {
        return ctx.finish(u64::from(ERROR_INVALID_PARAMETER));
    }
    write_u32(ctx.engine, out, 1)?; // AppPolicyWindowingModel_ClassicDesktop
    ctx.finish(0)
}

/// `IsProcessCritical(process, BOOL *)`: Windows does not stop when this one ends.
fn is_process_critical(ctx: &mut HandlerContext<'_>) -> Answer {
    let out = arg(ctx.engine, 1)?;
    if out == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    write_u32(ctx.engine, out, 0)?;
    ctx.finish(1)
}

/// `BOOL CopyFileExA(lpExistingFileName, lpNewFileName, lpProgressRoutine, lpData, pbCancel, dwCopyFlags)`.
fn copy_file_ex_a(ctx: &mut HandlerContext<'_>) -> Answer {
    const COPY_FILE_FAIL_IF_EXISTS: u64 = 0x1;
    let src_va = arg(ctx.engine, 0)?;
    let dst_va = arg(ctx.engine, 1)?;
    let flags = arg(ctx.engine, 5)?;
    let src = read_ansi_lossy(ctx.engine, src_va, 4096)?;
    let dst = read_ansi_lossy(ctx.engine, dst_va, 4096)?;
    let ok = finish_copy_file(ctx.state, &src, &dst, flags & COPY_FILE_FAIL_IF_EXISTS != 0);
    ctx.finish(ok)
}

/// `void FatalAppExitA(UINT uAction, LPCSTR lpMessageText)`: terminate process with exit code 1.
fn fatal_app_exit_a(_ctx: &mut HandlerContext<'_>) -> Answer {
    Err(crate::WinApiControlSignal::TerminateProcess { code: 1 }.into())
}

/// `UINT GetProfileIntW(LPCWSTR lpAppName, LPCWSTR lpKeyName, INT nDefault)`: returns `nDefault`.
fn get_profile_int_w(ctx: &mut HandlerContext<'_>) -> Answer {
    let default = arg(ctx.engine, 2)? & 0xffff_ffff;
    ctx.finish(default)
}

/// `BOOL SetFileAttributesA(LPCSTR lpFileName, DWORD dwFileAttributes)`.
fn set_file_attributes_a(ctx: &mut HandlerContext<'_>) -> Answer {
    let path_va = arg(ctx.engine, 0)?;
    if path_va == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    ctx.finish(1)
}

/// `LANGID SetThreadUILanguage(LANGID LangId)`: returns en-US (0x0409) when 0, else echoes `LangId`.
fn set_thread_ui_language(ctx: &mut HandlerContext<'_>) -> Answer {
    let lang_id = arg(ctx.engine, 0)? & 0xffff;
    ctx.finish(if lang_id == 0 { 0x0409 } else { lang_id })
}

/// Wine's `WCHAR *wine_get_dos_file_name(const char *)`, asked by its
/// `shell32.dll`: the Windows path of a host file, in a block the caller frees.
/// A file outside the guest's drives has none.
fn wine_get_dos_file_name(ctx: &mut HandlerContext<'_>) -> Answer {
    let path = arg(ctx.engine, 0)?;
    let path = read_ansi_lossy(ctx.engine, path, 4096)?;
    let Some(path) = crate::vfs::host_path_to_guest(ctx.state.volumes(), path.as_ref()) else {
        return ctx.finish(0);
    };
    let units: Vec<u16> = path.encode_utf16().chain([0]).collect();
    let size = u64::try_from(units.len())
        .context("path length")?
        .saturating_mul(2);
    let block = super::allocate_fake_heap_block(ctx.engine, &ctx.heap, size);
    if block != 0 {
        ctx.engine.mem_write(block, &utf16_units_to_le(&units))?;
    }
    ctx.finish(block)
}

fn accept(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(1)
}

fn zero(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(0)
}

fn fail(ctx: &mut HandlerContext<'_>, error: u32) -> Answer {
    ctx.state.set_last_error(error);
    ctx.finish(0)
}

/// `ERROR_CALL_NOT_IMPLEMENTED`: fibers, debugging, writing resources, input for
/// the console and completion routines. A program that has a second way takes
/// it.
fn not_implemented(ctx: &mut HandlerContext<'_>) -> Answer {
    fail(ctx, 120)
}

/// `ERROR_INVALID_HANDLE`: no handle of WIE is a serial port.
fn no_serial_port(ctx: &mut HandlerContext<'_>) -> Answer {
    fail(ctx, 6)
}

/// `ERROR_NO_MORE_FILES`: the end of a list.
fn no_more_files(ctx: &mut HandlerContext<'_>) -> Answer {
    fail(ctx, 18)
}

/// `ERROR_NOT_SUPPORTED`, which the `Pss` calls return.
fn snapshot_not_supported(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(50)
}

/// `HRESULT_FROM_WIN32(ERROR_NOT_FOUND)`
fn not_registered(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(0x8007_0490)
}

/// `LONG GetApplicationUserModelId(HANDLE, UINT32 *, PWSTR)`.
fn no_application(ctx: &mut HandlerContext<'_>) -> Answer {
    no_application_at(ctx, 1)
}

/// `LONG GetCurrentApplicationUserModelId(UINT32 *, PWSTR)`.
fn no_current_application(ctx: &mut HandlerContext<'_>) -> Answer {
    no_application_at(ctx, 0)
}

fn no_application_at(ctx: &mut HandlerContext<'_>, length: usize) -> Answer {
    const APPMODEL_ERROR_NO_APPLICATION: u64 = 15703;
    let length = arg(ctx.engine, length)?;
    if length != 0 {
        write_u32(ctx.engine, length, 0)?;
    }
    ctx.finish(APPMODEL_ERROR_NO_APPLICATION)
}

/// `HANDLE CreateFile2(LPCWSTR, DWORD access, DWORD share, DWORD disposition,
/// LPCREATEFILE2_EXTENDED_PARAMETERS)`: `CreateFileW` with its last arguments in
/// a structure, `DWORD dwSize, dwFileAttributes, dwFileFlags,
/// dwSecurityQosFlags; LPSECURITY_ATTRIBUTES` @16.
fn create_file_2(ctx: &mut HandlerContext<'_>) -> Answer {
    let disposition = arg(ctx.engine, 3)?;
    let extended = arg(ctx.engine, 4)?;
    let (mut flags, mut security) = (0, 0);
    if extended != 0 {
        let both = read_u64(ctx.engine, extended.wrapping_add(4))?;
        flags = u32::try_from((both | both >> 32) & 0xffff_ffff)?;
        security = read_u64(ctx.engine, extended.wrapping_add(16))?;
    }
    super::file_io::create_file_as(ctx, true, security, disposition & 0xffff_ffff, flags)
}

/// `HRESULT CopyFile2(PCWSTR, PCWSTR, COPYFILE2_EXTENDED_PARAMETERS *)`: `DWORD
/// dwSize, dwCopyFlags`.
fn copy_file_2(ctx: &mut HandlerContext<'_>) -> Answer {
    const COPY_FILE_FAIL_IF_EXISTS: u32 = 1;
    const MAX_PATH: usize = 32_768;
    let (from, to) = (arg(ctx.engine, 0)?, arg(ctx.engine, 1)?);
    let extended = arg(ctx.engine, 2)?;
    let flags = match extended {
        0 => 0,
        va => crate::guest_memory::read_u32(ctx.engine, va.wrapping_add(4))?,
    };
    let from = read_utf16_lossy(ctx.engine, from, MAX_PATH)?;
    let to = read_utf16_lossy(ctx.engine, to, MAX_PATH)?;
    let fail_if_exists = flags & COPY_FILE_FAIL_IF_EXISTS != 0;
    if finish_copy_file(ctx.state, &from, &to, fail_if_exists) != 0 {
        return ctx.finish(0);
    }
    let error = u64::from(ctx.state.process.last_error) & 0xffff;
    ctx.finish(0x8007_0000 | error)
}

/// `HANDLE FindFirstVolumeW(LPWSTR, DWORD)`: the bottle's system volume, and no
/// other.
fn find_first_volume_w(ctx: &mut HandlerContext<'_>) -> Answer {
    const ERROR_FILENAME_EXCED_RANGE: u32 = 206;
    const INVALID_HANDLE_VALUE: u64 = u64::MAX;
    /// Any value but NULL and the invalid one: only `FindNextVolumeW` and
    /// `FindVolumeClose` take it back.
    const VOLUME_SEARCH: u64 = 0x6A00_0010;
    let guid = super::file_io::volume_guid_for_drive(Some('C'));
    let name = format!("\\\\?\\Volume{{{guid}}}\\\0");
    let (out, room) = (arg(ctx.engine, 0)?, arg(ctx.engine, 1)? & 0xffff_ffff);
    let bytes: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
    if out == 0 || room * 2 < u64::try_from(bytes.len())? {
        ctx.state.set_last_error(ERROR_FILENAME_EXCED_RANGE);
        return ctx.finish(INVALID_HANDLE_VALUE);
    }
    ctx.engine.mem_write(out, &bytes)?;
    ctx.finish(VOLUME_SEARCH)
}

/// `int FoldStringW(DWORD, LPCWCH, int, LPWSTR, int)`: the text itself, which is
/// how most of it folds.
fn fold_string_w(ctx: &mut HandlerContext<'_>) -> Answer {
    let source = arg(ctx.engine, 1)?;
    let count = arg(ctx.engine, 2)?;
    let dest = arg(ctx.engine, 3)?;
    let room = arg(ctx.engine, 4)? & 0xffff_ffff;
    let units = super::read_utf16_units(ctx.engine, source, count)?;
    let length = u64::try_from(units.len())?;
    if room != 0 {
        if room < length {
            return fail(ctx, super::ERROR_INSUFFICIENT_BUFFER);
        }
        let bytes = crate::guest_string::utf16_units_to_le(&units);
        ctx.engine.mem_write(dest, &bytes)?;
    }
    ctx.finish(length)
}

/// `DWORD GetLogicalDriveStringsA(DWORD, LPSTR)`.
fn get_logical_drive_strings_a(ctx: &mut HandlerContext<'_>) -> Answer {
    const DRIVES: &[u8] = b"C:\\\0\0";
    let (room, out) = (arg(ctx.engine, 0)? & 0xffff_ffff, arg(ctx.engine, 1)?);
    let needed = u64::try_from(DRIVES.len())?;
    if out == 0 || room < needed {
        return ctx.finish(needed);
    }
    ctx.engine.mem_write(out, DRIVES)?;
    ctx.finish(needed - 1)
}

/// `BOOL GetNumaNodeProcessorMask(UCHAR, PULONGLONG)`: node 0 has every
/// processor.
fn get_numa_node_processor_mask(ctx: &mut HandlerContext<'_>) -> Answer {
    let (node, out) = (arg(ctx.engine, 0)? & 0xff, arg(ctx.engine, 1)?);
    if node != 0 || out == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    let processors = std::thread::available_parallelism().map_or(1, usize::from);
    let mask = u64::MAX >> 64_usize.saturating_sub(processors).min(63);
    write_u64(ctx.engine, out, mask)?;
    ctx.finish(1)
}

/// `BOOL GetPhysicallyInstalledSystemMemory(PULONGLONG)`, in kilobytes.
fn get_physically_installed_system_memory(ctx: &mut HandlerContext<'_>) -> Answer {
    let out = arg(ctx.engine, 0)?;
    if out == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    write_u64(ctx.engine, out, super::heap::MEM_TOTAL_PHYS / 1024)?;
    ctx.finish(1)
}

/// `UINT GetPrivateProfileIntW(LPCWSTR, LPCWSTR, INT, LPCWSTR)`.
fn get_private_profile_int_w(ctx: &mut HandlerContext<'_>) -> Answer {
    const MAX_TEXT: usize = 1024;
    let mut text = |index| {
        let va = arg(ctx.engine, index)?;
        read_utf16_lossy(ctx.engine, va, MAX_TEXT)
    };
    let (app, key, file) = (text(0)?, text(1)?, text(3)?);
    let default = arg(ctx.engine, 2)? & 0xffff_ffff;
    let value = misc::profile_value(ctx.state, &app, &key, "", &file);
    let value = value.trim();
    if value.is_empty() {
        return ctx.finish(default);
    }
    ctx.finish(u64::from(leading_number(value).cast_unsigned()))
}

/// The number a value starts with, 0 when it starts with none.
fn leading_number(text: &str) -> i32 {
    let digits = text.strip_prefix('-').unwrap_or(text);
    let end = digits
        .find(|digit: char| !digit.is_ascii_digit())
        .unwrap_or(digits.len());
    let sign = text.len() - digits.len();
    let number = text.get(..sign + end).unwrap_or_default();
    number.parse().unwrap_or(0)
}

/// `BOOL GetStringTypeA(LCID, DWORD, LPCSTR, int, LPWORD)` and
/// `GetStringTypeExA`, which are the same call.
fn get_string_type_a(ctx: &mut HandlerContext<'_>) -> Answer {
    let source = arg(ctx.engine, 2)?;
    let count = arg(ctx.engine, 3)?;
    if source == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    let bytes = super::read_multibyte_bytes(ctx.engine, source, count)?;
    let units = crate::vfs::multibyte_to_wide(crate::vfs::CP_ACP, &bytes);
    string_types(ctx, &units)
}

/// `BOOL GetStringTypeExW(LCID, DWORD, LPCWCH, int, LPWORD)`: `GetStringTypeW`
/// after a locale.
fn get_string_type_ex_w(ctx: &mut HandlerContext<'_>) -> Answer {
    let source = arg(ctx.engine, 2)?;
    let count = arg(ctx.engine, 3)?;
    if source == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    let units = super::read_utf16_units(ctx.engine, source, count)?;
    string_types(ctx, &units)
}

fn string_types(ctx: &mut HandlerContext<'_>, units: &[u16]) -> Answer {
    const CT_CTYPE1: u64 = 1;
    let kind = arg(ctx.engine, 1)? & 0xffff_ffff;
    let out = arg(ctx.engine, 4)?;
    if out == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    for (index, unit) in (0_u64..).zip(units) {
        let flags = if kind == CT_CTYPE1 {
            super::classify_ctype1(*unit)
        } else {
            0
        };
        write_u16(ctx.engine, out.wrapping_add(index * 2), flags)?;
    }
    ctx.finish(1)
}

/// `int LCMapStringA(LCID, DWORD, LPCSTR, int, LPSTR, int)`: the upper or lower
/// case of a text, or the text.
fn lc_map_string_a(ctx: &mut HandlerContext<'_>) -> Answer {
    const LCMAP_LOWERCASE: u64 = 0x100;
    const LCMAP_UPPERCASE: u64 = 0x200;
    const LCMAP_SORTKEY: u64 = 0x400;
    let flags = arg(ctx.engine, 1)?;
    let source = arg(ctx.engine, 2)?;
    let count = arg(ctx.engine, 3)?;
    let dest = arg(ctx.engine, 4)?;
    let room = arg(ctx.engine, 5)? & 0xffff_ffff;
    if source == 0 || flags & LCMAP_SORTKEY != 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    let bytes = super::read_multibyte_bytes(ctx.engine, source, count)?;
    let mut units = crate::vfs::multibyte_to_wide(crate::vfs::CP_ACP, &bytes);
    if flags & LCMAP_LOWERCASE != 0 {
        units = super::map_case(&units, char::to_lowercase);
    } else if flags & LCMAP_UPPERCASE != 0 {
        units = super::map_case(&units, char::to_uppercase);
    }
    let mapped = crate::vfs::wide_to_multibyte(crate::vfs::CP_ACP, &units);
    let mapped = mapped.unwrap_or(bytes);
    let length = u64::try_from(mapped.len())?;
    if room != 0 {
        if room < length {
            return fail(ctx, super::ERROR_INSUFFICIENT_BUFFER);
        }
        ctx.engine.mem_write(dest, &mapped)?;
    }
    ctx.finish(length)
}

/// `BOOL GetTimeZoneInformationForYear(USHORT, PDYNAMIC_TIME_ZONE_INFORMATION,
/// LPTIME_ZONE_INFORMATION)`: this year's rules, which are every year's here.
fn get_time_zone_information_for_year(ctx: &mut HandlerContext<'_>) -> Answer {
    let out = arg(ctx.engine, 2)?;
    misc::fill_time_zone_information(ctx.engine, out)?;
    ctx.finish(1)
}

/// `BOOL SetDllDirectoryA(LPCSTR)`.
fn set_dll_directory_a(ctx: &mut HandlerContext<'_>) -> Answer {
    let path = match arg(ctx.engine, 0)? {
        0 => String::new(),
        va => read_ansi_lossy(ctx.engine, va, 32_768)?,
    };
    ctx.state.module_state.dll_directory = (!path.is_empty()).then_some(path);
    ctx.finish(1)
}

/// `ATOM GlobalFindAtomA/W(LPCTSTR)`.
fn find_atom<const WIDE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    let name = arg(ctx.engine, 0)?;
    // A number in place of a name is its own atom.
    if name >> 16 == 0 {
        return ctx.finish(name);
    }
    let name = if WIDE {
        read_utf16_lossy(ctx.engine, name, 255)?
    } else {
        read_ansi_lossy(ctx.engine, name, 255)?
    };
    let atoms = &ctx.state.window_state().global_atoms;
    let found = atoms
        .iter()
        .find(|record| record.name.eq_ignore_ascii_case(&name));
    match found.map(|record| record.atom) {
        Some(atom) => ctx.finish(u64::from(atom)),
        None => fail(ctx, ERROR_FILE_NOT_FOUND),
    }
}

/// `UINT GlobalGetAtomNameA(ATOM, LPSTR, int)`.
fn get_atom_name_a(ctx: &mut HandlerContext<'_>) -> Answer {
    let atom = u16::try_from(arg(ctx.engine, 0)? & 0xffff)?;
    let (out, room) = (arg(ctx.engine, 1)?, arg(ctx.engine, 2)? & 0xffff_ffff);
    let atoms = &ctx.state.window_state().global_atoms;
    let name = atoms.iter().find(|record| record.atom == atom);
    let Some(name) = name.map(|record| record.name.clone()) else {
        return fail(ctx, super::ERROR_INVALID_HANDLE);
    };
    if out == 0 || room == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    let units: Vec<u16> = name.encode_utf16().collect();
    let bytes = crate::vfs::wide_to_multibyte(crate::vfs::CP_ACP, &units);
    let mut bytes = bytes.unwrap_or_default();
    bytes.truncate(usize::try_from(room - 1)?);
    let length = u64::try_from(bytes.len())?;
    bytes.push(0);
    ctx.engine
        .mem_write(out, &bytes)
        .context("failed to write the GlobalGetAtomNameA name")?;
    ctx.finish(length)
}

/// `GetConsoleDisplayMode(*flags)`: a window, never the whole screen.
fn get_console_display_mode(ctx: &mut HandlerContext<'_>) -> Answer {
    let flags = arg(ctx.engine, 0)?;
    write_u32(ctx.engine, flags, 0)?;
    ctx.finish(1)
}

/// `GetFirmwareType(*type)`: UEFI, as on every machine with Windows 11.
fn get_firmware_type(ctx: &mut HandlerContext<'_>) -> Answer {
    const FIRMWARE_TYPE_UEFI: u32 = 2;
    let kind = arg(ctx.engine, 0)?;
    write_u32(ctx.engine, kind, FIRMWARE_TYPE_UEFI)?;
    ctx.finish(1)
}

/// `GetProcessIdOfThread(thread)`: this process, whose threads are the only ones
/// a handle here names.
fn get_process_id_of_thread(ctx: &mut HandlerContext<'_>) -> Answer {
    let thread = arg(ctx.engine, 0)?;
    let known = thread == u64::MAX - 1 || ctx.state.kernel.sync.thread_by_handle(thread).is_some();
    if !known {
        return fail(ctx, 6);
    }
    let pid = ctx.state.process.process_id;
    ctx.finish(u64::from(pid))
}

/// `GetSystemCpuSetInformation(*information, length, *returned, process, flags)`:
/// one `SYSTEM_CPU_SET_INFORMATION` per processor, all of one kind.
fn get_system_cpu_set_information(ctx: &mut HandlerContext<'_>) -> Answer {
    /// What Windows numbers its first CPU set.
    const FIRST_ID: u32 = 0x100;
    const SIZE: u32 = 32;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    let information = arg(ctx.engine, 0)?;
    let length = u32::try_from(arg(ctx.engine, 1)? & 0xFFFF_FFFF)?;
    let returned = arg(ctx.engine, 2)?;
    let count = misc::processor_count();
    let needed = count * SIZE;
    if returned != 0 {
        write_u32(ctx.engine, returned, needed)?;
    }
    if information == 0 || length < needed {
        return fail(ctx, ERROR_INSUFFICIENT_BUFFER);
    }
    for index in 0..count {
        // Size @0, Type @4 (CpuSetInformation), Id @8, Group @12,
        // LogicalProcessorIndex @14, CoreIndex @15, the rest zero.
        let mut set = [0_u8; 32];
        set[..4].copy_from_slice(&SIZE.to_le_bytes());
        set[8..12].copy_from_slice(&(FIRST_ID + index).to_le_bytes());
        set[14..16].fill(u8::try_from(index).unwrap_or(u8::MAX));
        let at = information.wrapping_add(u64::from(index * SIZE));
        ctx.engine.mem_write(at, &set)?;
    }
    ctx.finish(1)
}

/// The NT device a drive letter stands for.
fn device_of_drive(letter: char) -> String {
    let number = u32::from(letter.to_ascii_uppercase()) - u32::from('A') + 1;
    format!(r"\Device\HarddiskVolume{number}")
}

/// Write `text` and its NULs to `buffer` of `room` characters: how many that is,
/// or 0 and `ERROR_INSUFFICIENT_BUFFER`.
fn write_counted(ctx: &mut HandlerContext<'_>, buffer: u64, room: u64, text: &str) -> Answer {
    let units: Vec<u16> = text.encode_utf16().collect();
    let count = u64::try_from(units.len())?;
    if count > room & 0xFFFF_FFFF {
        return fail(ctx, 122);
    }
    let bytes = crate::guest_string::utf16_units_to_le(&units);
    ctx.engine.mem_write(buffer, &bytes)?;
    ctx.finish(count)
}

/// `QueryDosDeviceW(name, target, characters)`: the drives, or what one is.
fn query_dos_device_w(ctx: &mut HandlerContext<'_>) -> Answer {
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    let (name, target, room) = (
        arg(ctx.engine, 0)?,
        arg(ctx.engine, 1)?,
        arg(ctx.engine, 2)?,
    );
    let mask = crate::vfs::logical_drives_mask(&ctx.state.file_io.volumes);
    let drives: String = ('A'..='Z')
        .zip(0..)
        .filter(|(_, bit)| mask & (1 << bit) != 0)
        .map(|(letter, _)| letter)
        .collect();
    if name == 0 {
        let list: String = drives
            .chars()
            .map(|letter| format!("{letter}:\0"))
            .collect();
        return write_counted(ctx, target, room, &format!("{list}\0"));
    }
    let name = read_utf16_lossy(ctx.engine, name, 260)?.to_ascii_uppercase();
    match name.strip_suffix(':').and_then(|name| name.chars().next()) {
        Some(letter) if name.len() == 2 && drives.contains(letter) => {
            let device = device_of_drive(letter);
            write_counted(ctx, target, room, &format!("{device}\0\0"))
        }
        _ => fail(ctx, ERROR_FILE_NOT_FOUND),
    }
}

/// `K32GetMappedFileNameW(process, address, name, characters)`: the file of the
/// module or view there, by its device. The count leaves out the NUL.
fn get_mapped_file_name_w(ctx: &mut HandlerContext<'_>) -> Answer {
    const ERROR_UNEXP_NET_ERR: u32 = 59;
    let (address, name, room) = (
        arg(ctx.engine, 1)?,
        arg(ctx.engine, 2)?,
        arg(ctx.engine, 3)?,
    );
    let path = super::module::module_containing(ctx.state, ctx.environment, address)
        .and_then(|(base, _)| super::module::module_image_path(ctx.state, ctx.environment, base))
        .or_else(|| {
            let view = super::file_io::coherence::view_containing(ctx.state, address)?;
            let view = ctx.state.file_io.file_views.get(&view)?;
            Some(view.path.to_string())
        });
    let Some((drive, rest)) = path.as_deref().and_then(|path| path.split_once(':')) else {
        return fail(ctx, ERROR_UNEXP_NET_ERR);
    };
    let device = device_of_drive(drive.chars().next().unwrap_or('C'));
    let answer = write_counted(ctx, name, room, &format!("{device}{rest}\0"))?;
    let length = answer.return_value.saturating_sub(1);
    ctx.engine.write_rax(length)?;
    Ok(WinApiHandlerResult {
        return_value: length,
        ..answer
    })
}

/// `BOOL CreateDirectoryExW(lpTemplateDirectory, lpNewDirectory, lpSecurityAttributes)`:
/// ignores the template directory and delegates to `CreateDirectoryW`.
fn create_directory_ex_w(ctx: &mut HandlerContext<'_>) -> Answer {
    let new_dir = arg(ctx.engine, 1)?;
    let security = arg(ctx.engine, 2)?;
    ctx.engine.write_rcx(new_dir)?;
    ctx.engine.write_rdx(security)?;
    super::file_io::handle_create_directory_w(ctx)
}

/// `BOOL GetCurrentConsoleFont(hConsoleOutput, bMaximumWindow, lpConsoleCurrentFont)`:
/// writes a default 8x16 cell font descriptor (`CONSOLE_FONT_INFO`).
fn get_current_console_font(ctx: &mut HandlerContext<'_>) -> Answer {
    let out_va = arg(ctx.engine, 2)?;
    if out_va == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    write_u32(ctx.engine, out_va, 0)?; // nFont
    write_u16(ctx.engine, out_va.saturating_add(4), 8)?; // dwFontSize.X
    write_u16(ctx.engine, out_va.saturating_add(6), 16)?; // dwFontSize.Y
    ctx.finish(1)
}

/// `HFILE OpenFile(...)`: legacy 16-bit API; returns `HFILE_ERROR` (-1).
fn open_file_not_implemented(ctx: &mut HandlerContext<'_>) -> Answer {
    const HFILE_ERROR: u64 = 0xffff_ffff;
    ctx.state.set_last_error(120);
    ctx.finish(HFILE_ERROR)
}

/// `PVOID VirtualAlloc2(Process, BaseAddress, Size, AllocationType, PageProtection, ExtendedParameters, ParameterCount)`:
/// honors `MemExtendedParameterAddressRequirements` (`LowestStartingAddress`,
/// `HighestEndingAddress`, `Alignment`) and placeholder flags when targeting
/// the current process; falls back to `VirtualAllocEx` for cross-process calls.
fn virtual_alloc_2(ctx: &mut HandlerContext<'_>) -> Answer {
    const MEM_EXTENDED_PARAMETER_ADDRESS_REQUIREMENTS: u64 = 1;
    let process = arg(ctx.engine, 0)?;
    if process == 0 {
        ctx.engine.write_rcx(u64::MAX)?;
    }
    let addr = arg(ctx.engine, 1)?;
    let size = arg(ctx.engine, 2)?;
    let alloc_type = u32::try_from(arg(ctx.engine, 3)? & 0xffff_ffff).unwrap_or(0);
    let protect = u32::try_from(arg(ctx.engine, 4)? & 0xffff_ffff).unwrap_or(0);
    let ext_ptr = arg(ctx.engine, 5)?;
    let ext_count = (arg(ctx.engine, 6)? & 0xffff_ffff).min(16);

    let mut lowest = 0_u64;
    let mut highest = 0_u64;
    let mut alignment = 0_u64;
    if ext_ptr != 0 {
        for i in 0..ext_count {
            let entry = ext_ptr.wrapping_add(i.saturating_mul(16));
            let kind = read_u64(ctx.engine, entry)? & 0xff;
            if kind == MEM_EXTENDED_PARAMETER_ADDRESS_REQUIREMENTS {
                let req_ptr = read_u64(ctx.engine, entry.wrapping_add(8))?;
                if req_ptr != 0 {
                    lowest = read_u64(ctx.engine, req_ptr)?;
                    highest = read_u64(ctx.engine, req_ptr.wrapping_add(8))?;
                    alignment = read_u64(ctx.engine, req_ptr.wrapping_add(16))?;
                }
            }
        }
    }

    if (process == 0 || process == u64::MAX) && (lowest != 0 || highest != 0 || alignment != 0) {
        let Some(size_usize) = usize::try_from(size).ok().filter(|&s| s != usize::MAX) else {
            return fail(ctx, ERROR_INVALID_PARAMETER);
        };
        return match ctx.engine.virtual_alloc_with_requirements(
            addr, size_usize, alloc_type, protect, lowest, highest, alignment,
        ) {
            Ok(base) => {
                ctx.state.set_last_error(0);
                ctx.finish(base)
            }
            Err(error) => {
                let code = wie_cpu::win32_from_cpu_error(&error).unwrap_or(ERROR_INVALID_PARAMETER);
                fail(ctx, code)
            }
        };
    }
    super::memory::handle_virtual_alloc_ex(ctx)
}

/// `NTSTATUS ApiSetQueryApiSetPresence(PCUNICODE_STRING, PBOOLEAN Present)`:
/// writes `FALSE` to `*Present` and returns `STATUS_SUCCESS`.
fn api_set_query_presence(ctx: &mut HandlerContext<'_>) -> Answer {
    let present_va = arg(ctx.engine, 1)?;
    if present_va != 0 {
        ctx.engine.mem_write(present_va, &[0])?;
    }
    ctx.finish(0)
}

/// `GetCurrencyFormatW` / `GetCurrencyFormatEx`: formats a numeric string as
/// `$<value>` in the default en-US locale.
fn get_currency_format_w(ctx: &mut HandlerContext<'_>) -> Answer {
    let value_va = arg(ctx.engine, 2)?;
    let out_va = arg(ctx.engine, 4)?;
    let cap = arg(ctx.engine, 5)? & 0xffff_ffff;
    if value_va == 0 {
        return fail(ctx, ERROR_INVALID_PARAMETER);
    }
    let raw = read_utf16_lossy(ctx.engine, value_va, 256)?;
    let trimmed = raw.trim();
    let formatted = if let Some(rest) = trimmed.strip_prefix('-') {
        format!("-${rest}")
    } else {
        format!("${trimmed}")
    };
    let units: Vec<u16> = formatted.encode_utf16().chain([0]).collect();
    let needed = u64::try_from(units.len()).unwrap_or(0);
    if cap == 0 {
        return ctx.finish(needed);
    }
    if out_va == 0 || cap < needed {
        return fail(ctx, 122); // ERROR_INSUFFICIENT_BUFFER
    }
    ctx.engine.mem_write(out_va, &utf16_units_to_le(&units))?;
    ctx.finish(needed)
}

/// `ScrollConsoleScreenBufferA`: delegates to the W handler.
fn scroll_console_screen_buffer_a(ctx: &mut HandlerContext<'_>) -> Answer {
    super::handle_scroll_console_screen_buffer_w(&mut ctx.console())
}

/// `__chkstk`: stack probe helper; preserves `RAX` (requested stack size).
fn chkstk(ctx: &mut HandlerContext<'_>) -> Answer {
    let size = ctx.engine.read_rax()?;
    ctx.finish(size)
}

/// `DWORD GetDllDirectoryW(DWORD nBufferLength, LPWSTR lpBuffer)`.
fn get_dll_directory_w(ctx: &mut HandlerContext<'_>) -> Answer {
    let cap = arg(ctx.engine, 0)? & 0xffff_ffff;
    let buf = arg(ctx.engine, 1)?;
    if buf != 0 && cap > 0 {
        write_u16(ctx.engine, buf, 0)?;
    }
    ctx.finish(0)
}

/// `BOOL GetVolumeInformationByHandleW(...)`: reports WIE's virtual NTFS volume.
fn get_volume_information_by_handle_w(ctx: &mut HandlerContext<'_>) -> Answer {
    let vol_name_va = arg(ctx.engine, 1)?;
    let vol_name_cap = arg(ctx.engine, 2)? & 0xffff_ffff;
    let serial_va = arg(ctx.engine, 3)?;
    let max_comp_va = arg(ctx.engine, 4)?;
    let fs_flags_va = arg(ctx.engine, 5)?;
    let fs_name_va = arg(ctx.engine, 6)?;
    let fs_name_cap = arg(ctx.engine, 7)? & 0xffff_ffff;

    if vol_name_va != 0 && vol_name_cap > 0 {
        let units: Vec<u16> = "WIE"
            .encode_utf16()
            .take(usize::try_from(vol_name_cap).unwrap_or(1).saturating_sub(1))
            .chain([0])
            .collect();
        ctx.engine
            .mem_write(vol_name_va, &utf16_units_to_le(&units))?;
    }
    if serial_va != 0 {
        write_u32(ctx.engine, serial_va, 0x5749_4501)?;
    }
    if max_comp_va != 0 {
        write_u32(ctx.engine, max_comp_va, 255)?;
    }
    if fs_flags_va != 0 {
        // FILE_CASE_PRESERVED_NAMES | FILE_UNICODE_ON_DISK
        write_u32(ctx.engine, fs_flags_va, 0x0000_0006)?;
    }
    if fs_name_va != 0 && fs_name_cap > 0 {
        let units: Vec<u16> = "NTFS"
            .encode_utf16()
            .take(usize::try_from(fs_name_cap).unwrap_or(1).saturating_sub(1))
            .chain([0])
            .collect();
        ctx.engine
            .mem_write(fs_name_va, &utf16_units_to_le(&units))?;
    }
    ctx.finish(1)
}

/// `UINT GetWriteWatch(dwFlags, lpBaseAddress, dwRegionSize, lpAddresses, lpdwCount, lpdwGranularity)`.
fn get_write_watch(ctx: &mut HandlerContext<'_>) -> Answer {
    let count_va = arg(ctx.engine, 4)?;
    let gran_va = arg(ctx.engine, 5)?;
    if count_va != 0 {
        write_u64(ctx.engine, count_va, 0)?;
    }
    if gran_va != 0 {
        write_u32(ctx.engine, gran_va, 4096)?;
    }
    ctx.finish(0)
}

/// `PVOID MapViewOfFile3(FileMapping, Process, BaseAddress, Offset, ViewSize, AllocationType, PageProtection, ...)`.
fn map_view_of_file_3(ctx: &mut HandlerContext<'_>) -> Answer {
    const MEM_REPLACE_PLACEHOLDER: u64 = 0x4000;
    const MEM_RELEASE: u32 = 0x8000;
    let mapping = arg(ctx.engine, 0)?;
    let base = arg(ctx.engine, 2)?;
    let offset = arg(ctx.engine, 3)?;
    let view_size = arg(ctx.engine, 4)?;
    let alloc_type = arg(ctx.engine, 5)? & 0xffff_ffff;
    let page_prot = arg(ctx.engine, 6)? & 0xffff_ffff;
    if alloc_type & MEM_REPLACE_PLACEHOLDER != 0 && base != 0 {
        drop(ctx.engine.virtual_free(base, 0, MEM_RELEASE));
    }
    // PAGE_READWRITE (0x04) / PAGE_EXECUTE_READWRITE (0x40) -> FILE_MAP_WRITE (2), else FILE_MAP_READ (4).
    let desired_access = if matches!(page_prot & 0xff, 0x04 | 0x40) {
        2
    } else {
        4
    };
    let view = super::memory::map_view_of_file(
        ctx,
        mapping,
        desired_access,
        offset >> 32,
        offset & 0xffff_ffff,
        view_size,
        base,
    )?;
    ctx.finish(view)
}

/// `BOOL UnmapViewOfFile2(HANDLE Process, PVOID BaseAddress, ULONG UnmapFlags)`.
fn unmap_view_of_file_2(ctx: &mut HandlerContext<'_>) -> Answer {
    let base = arg(ctx.engine, 1)?;
    ctx.engine.write_rcx(base)?;
    super::memory::handle_unmap_view_of_file(ctx)
}

fn module32_first_a(ctx: &mut HandlerContext<'_>) -> Answer {
    super::process_list::handle_module32_a(ctx, true)
}

fn module32_next_a(ctx: &mut HandlerContext<'_>) -> Answer {
    super::process_list::handle_module32_a(ctx, false)
}

/// `DWORD QueryDosDeviceA(LPCSTR lpDeviceName, LPSTR lpTargetPath, DWORD ucchMax)`.
fn query_dos_device_a(ctx: &mut HandlerContext<'_>) -> Answer {
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    let name_va = arg(ctx.engine, 0)?;
    let target = arg(ctx.engine, 1)?;
    let room = usize::try_from(arg(ctx.engine, 2)? & 0xffff_ffff).unwrap_or(0);
    let mask = crate::vfs::logical_drives_mask(&ctx.state.file_io.volumes);
    let drives: String = ('A'..='Z')
        .zip(0..)
        .filter(|(_, bit)| mask & (1 << bit) != 0)
        .map(|(letter, _)| letter)
        .collect();
    let payload = if name_va == 0 {
        let mut s: String = drives
            .chars()
            .map(|letter| format!("{letter}:\0"))
            .collect();
        s.push('\0');
        s
    } else {
        let name = read_ansi_lossy(ctx.engine, name_va, 260)?.to_ascii_uppercase();
        match name.strip_suffix(':').and_then(|n| n.chars().next()) {
            Some(letter) if name.len() == 2 && drives.contains(letter) => {
                format!("{}\0\0", device_of_drive(letter))
            }
            _ => return fail(ctx, ERROR_FILE_NOT_FOUND),
        }
    };
    let bytes = payload.as_bytes();
    if target == 0 || room < bytes.len() {
        return fail(ctx, ERROR_INSUFFICIENT_BUFFER);
    }
    ctx.engine.mem_write(target, bytes)?;
    ctx.finish(u64::try_from(bytes.len()).unwrap_or(0))
}

/// `BOOL QueryMemoryResourceNotification(HANDLE, PBOOL ResourceState)`: not low memory.
fn query_memory_resource_notification(ctx: &mut HandlerContext<'_>) -> Answer {
    let state_va = arg(ctx.engine, 1)?;
    if state_va != 0 {
        write_u32(ctx.engine, state_va, 0)?;
    }
    ctx.finish(1)
}

/// `BOOL QuirkIsEnabled(ULONG quirkId, BOOL *enabled)`: quirk disabled, call succeeds.
fn quirk_is_enabled(ctx: &mut HandlerContext<'_>) -> Answer {
    let enabled_va = arg(ctx.engine, 1)?;
    if enabled_va != 0 {
        write_u32(ctx.engine, enabled_va, 0)?;
    }
    ctx.finish(1)
}

#[cfg(test)]
mod tests {
    use super::leading_number;

    #[test]
    fn a_profile_number_ends_at_the_first_other_character() {
        for (text, number) in [
            ("12", 12),
            ("-7 ; note", -7),
            ("3px", 3),
            ("on", 0),
            ("-", 0),
        ] {
            assert_eq!(leading_number(text), number, "{text}");
        }
    }
}
