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
