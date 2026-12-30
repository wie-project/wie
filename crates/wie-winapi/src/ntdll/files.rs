//! `NtCreateFile`, `NtOpenFile` and `NtCreateNamedPipeFile`: `CreateFile` and
//! `CreateNamedPipe` with an `OBJECT_ATTRIBUTES` for the name.
//!
//! The Rust runtime opens the entries of a folder relative to the folder's handle
//! here, and makes its anonymous pipes from two nameless ends.

use anyhow::Result;

use super::registry::{OA_OBJECT_NAME, OA_ROOT_DIRECTORY, read_object_name};
use super::{STATUS_INVALID_HANDLE, STATUS_INVALID_PARAMETER, STATUS_SUCCESS};
use crate::guest_memory::{read_u32, read_u64, write_u32, write_u64};
use crate::kernel32::file_io::{Opened, find_open_file_mut, open_with};
use crate::kernel32::os_floor::{
    NewPipe, make_named_pipe, open_pipe_client, packet_ntstatus, pipe_name,
};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const STATUS_NOT_A_DIRECTORY: u64 = 0xC000_0103;
const STATUS_FILE_IS_A_DIRECTORY: u64 = 0xC000_00BA;
const STATUS_OBJECT_NAME_COLLISION: u64 = 0xC000_0035;
const STATUS_OBJECT_PATH_NOT_FOUND: u64 = super::STATUS_OBJECT_PATH_NOT_FOUND;

/// `OBJECT_ATTRIBUTES.Attributes`, and its `OBJ_INHERIT`.
const OA_ATTRIBUTES: u64 = 24;
const OBJ_INHERIT: u32 = 2;

// CreateOptions
const FILE_DIRECTORY_FILE: u64 = 0x1;
const FILE_SYNCHRONOUS_IO: u64 = 0x10 | 0x20;
const FILE_NON_DIRECTORY_FILE: u64 = 0x40;
const FILE_DELETE_ON_CLOSE: u64 = 0x1000;

// CreateDisposition
const FILE_SUPERSEDE: u64 = 0;
const FILE_OPEN: u64 = 1;
const FILE_CREATE: u64 = 2;
const FILE_OPEN_IF: u64 = 3;
const FILE_OVERWRITE: u64 = 4;
const FILE_OVERWRITE_IF: u64 = 5;

// IO_STATUS_BLOCK.Information
const FILE_OPENED: u64 = 1;
const FILE_CREATED: u64 = 2;
const FILE_OVERWRITTEN: u64 = 3;

// CreateFile's flags
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;

/// What an `OBJECT_ATTRIBUTES` names.
#[derive(Debug, PartialEq, Eq)]
enum Name {
    /// A path as `CreateFile` takes it.
    Path(String),
    /// The pipe file system itself, whose handle new pipes are named under.
    Pipes,
    /// No name below a pipe's handle: its other end.
    OtherEnd(String),
}

/// `\??\C:\x` as `C:\x`, `\??\pipe\x` and `\Device\NamedPipe\x` as `\\.\pipe\x`.
fn from_nt_path(path: &str) -> Option<Name> {
    let below = |prefix: &str| {
        let head = path.get(..prefix.len())?;
        head.eq_ignore_ascii_case(prefix)
            .then(|| path.get(prefix.len()..))?
    };
    let pipe = [r"\Device\NamedPipe", r"\??\pipe"]
        .iter()
        .find_map(|root| below(root));
    if let Some(pipe) = pipe {
        let pipe = pipe.trim_start_matches('\\');
        return Some(match pipe {
            "" => Name::Pipes,
            pipe => Name::Path(format!(r"\\.\pipe\{pipe}")),
        });
    }
    // The poll device keeps nothing in its handle: `ws2_32::afd` has the polls.
    if below(r"\Device\Null").is_some_and(str::is_empty) || below(r"\Device\Afd").is_some() {
        return Some(Name::Path("NUL".to_owned()));
    }
    let path = below(r"\??\").or_else(|| below(r"\DosDevices\"))?;
    let path = below(r"\??\UNC\").map_or_else(|| path.to_owned(), |share| format!(r"\\{share}"));
    Some(Name::Path(path))
}

/// The name and the attributes of the object at `attributes_va`.
fn object(ctx: &mut HandlerContext<'_>, attributes_va: u64) -> Result<Result<(Name, bool), u64>> {
    if attributes_va == 0 {
        return Ok(Err(STATUS_INVALID_PARAMETER));
    }
    let root = read_u64(ctx.engine, attributes_va + OA_ROOT_DIRECTORY)?;
    let name_va = read_u64(ctx.engine, attributes_va + OA_OBJECT_NAME)?;
    let inherit = read_u32(ctx.engine, attributes_va + OA_ATTRIBUTES)? & OBJ_INHERIT != 0;
    let name = read_object_name(ctx.engine, name_va)?.unwrap_or_default();
    if root == 0 {
        let name = from_nt_path(&name).ok_or(STATUS_OBJECT_PATH_NOT_FOUND);
        return Ok(name.map(|name| (name, inherit)));
    }
    if name.is_empty()
        && let Some(pipe) = pipe_name(ctx.state, root)
    {
        return Ok(Ok((Name::OtherEnd(pipe), inherit)));
    }
    let Some(folder) = find_open_file_mut(ctx.state, root) else {
        return Ok(Err(STATUS_INVALID_HANDLE));
    };
    let path = if name.is_empty() {
        folder.path.to_string()
    } else if folder.null_device {
        // The handle `NtOpenFile` gives for the pipe file system.
        format!(r"\\.\pipe\{name}")
    } else {
        format!(r"{}\{name}", folder.path.trim_end_matches('\\'))
    };
    Ok(Ok((Name::Path(path), inherit)))
}

/// End the call: the handle, the `IO_STATUS_BLOCK` and the status.
fn answer(
    ctx: &mut HandlerContext<'_>,
    (handle_va, io_status_va): (u64, u64),
    opened: Result<(u64, u64), u64>,
) -> Result<WinApiHandlerResult> {
    let status = opened.err().unwrap_or(STATUS_SUCCESS);
    let information = opened.map_or(0, |(_, information)| information);
    if let Ok((handle, _)) = opened {
        write_u64(ctx.engine, handle_va, handle)?;
    }
    if io_status_va != 0 {
        write_u32(ctx.engine, io_status_va, u32::try_from(status)?)?;
        write_u64(ctx.engine, io_status_va + 8, information)?;
    }
    ctx.finish(status)
}

/// Handles `NtCreateFile(handle *, access, attributes *, io status *, size *, file
/// attributes, share, disposition, options, …)`.
pub(super) fn handle_nt_create_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let attributes = arg(ctx.engine, 5)? & 0xffff;
    let disposition = arg(ctx.engine, 7)? & 0xffff_ffff;
    let options = arg(ctx.engine, 8)? & 0xffff_ffff;
    open(ctx, disposition, options, u32::try_from(attributes)?)
}

/// Handles `NtOpenFile(handle *, access, attributes *, io status *, share, options)`.
pub(super) fn handle_nt_open_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let options = arg(ctx.engine, 5)? & 0xffff_ffff;
    open(ctx, FILE_OPEN, options, 0)
}

fn open(
    ctx: &mut HandlerContext<'_>,
    disposition: u64,
    options: u64,
    attributes: u32,
) -> Result<WinApiHandlerResult> {
    let access = arg(ctx.engine, 1)? & 0xffff_ffff;
    let attributes_va = arg(ctx.engine, 2)?;
    let out = (arg(ctx.engine, 0)?, arg(ctx.engine, 3)?);
    let overlapped = options & FILE_SYNCHRONOUS_IO == 0;
    let (path, inherit) = match object(ctx, attributes_va)? {
        Err(status) => return answer(ctx, out, Err(status)),
        Ok((Name::Pipes, inherit)) => ("NUL".to_owned(), inherit),
        Ok((Name::Path(path), inherit)) if !crate::kernel32::os_floor::is_pipe_path(&path) => {
            (path, inherit)
        }
        Ok((Name::Path(pipe) | Name::OtherEnd(pipe), inherit)) => {
            let last_error = ctx.state.process.last_error;
            let handle = open_pipe_client(ctx.state, &pipe, overlapped);
            let refused = packet_ntstatus(ctx.state.process.last_error);
            ctx.state.process.last_error = last_error;
            if let Some(handle) = handle
                && inherit
            {
                ctx.state.kernel.sync.set_inheritable(handle, true);
            }
            let opened = handle.map(|handle| (handle, FILE_OPENED));
            return answer(ctx, out, opened.ok_or(refused));
        }
    };

    ctx.state.file_io.sync_volumes();
    let host = crate::vfs::guest_path_to_host(&ctx.state.file_io.volumes, &path);
    let host = host.map(|found| found.host);
    let is_folder = host.as_ref().is_some_and(|host| host.is_dir());
    let existed = is_folder || host.as_ref().is_some_and(|host| host.exists());
    let refused = match options & (FILE_DIRECTORY_FILE | FILE_NON_DIRECTORY_FILE) {
        FILE_DIRECTORY_FILE if existed && !is_folder => Some(STATUS_NOT_A_DIRECTORY),
        FILE_DIRECTORY_FILE if existed && disposition == FILE_CREATE => {
            Some(STATUS_OBJECT_NAME_COLLISION)
        }
        FILE_NON_DIRECTORY_FILE if is_folder => Some(STATUS_FILE_IS_A_DIRECTORY),
        _ => None,
    };
    if let Some(status) = refused {
        return answer(ctx, out, Err(status));
    }
    let makes_folder = options & FILE_DIRECTORY_FILE != 0
        && !existed
        && matches!(disposition, FILE_CREATE | FILE_OPEN_IF);
    if makes_folder && host.is_none_or(|host| std::fs::create_dir(host).is_err()) {
        return answer(ctx, out, Err(STATUS_OBJECT_PATH_NOT_FOUND));
    }

    let creation_disposition = match disposition {
        // An existing folder is only ever opened.
        _ if is_folder || makes_folder => 3,
        FILE_SUPERSEDE | FILE_OVERWRITE_IF => 2,
        FILE_OPEN => 3,
        FILE_CREATE => 1,
        FILE_OPEN_IF => 4,
        FILE_OVERWRITE => 5,
        _ => return answer(ctx, out, Err(STATUS_INVALID_PARAMETER)),
    };
    let mut flags = attributes;
    if is_folder || makes_folder {
        flags |= FILE_FLAG_BACKUP_SEMANTICS;
    }
    if overlapped {
        flags |= FILE_FLAG_OVERLAPPED;
    }
    if options & FILE_DELETE_ON_CLOSE != 0 {
        flags |= FILE_FLAG_DELETE_ON_CLOSE;
    }
    let information = match (existed, disposition) {
        (false, FILE_OPEN) => FILE_OPENED,
        (false, _) => FILE_CREATED,
        (true, FILE_SUPERSEDE) => 0,
        (true, FILE_OVERWRITE | FILE_OVERWRITE_IF) => FILE_OVERWRITTEN,
        (true, _) => FILE_OPENED,
    };
    let last_error = ctx.state.process.last_error;
    let opened = Opened {
        file_name: path,
        desired_access: access,
        creation_disposition,
        flags_and_attributes: flags,
        inherit,
        api: "NtCreateFile",
    };
    open_with(ctx, opened, move |ctx, handle| {
        let error = std::mem::replace(&mut ctx.state.process.last_error, last_error);
        let failed = handle == super::INVALID_HANDLE_VALUE;
        let opened = if failed {
            Err(packet_ntstatus(error))
        } else {
            Ok((handle, information))
        };
        answer(ctx, out, opened)
    })
}

/// Handles `NtCreateNamedPipeFile(handle *, access, attributes *, io status *, share,
/// disposition, options, type, read mode, completion mode, instances, in, out,
/// timeout *)`.
pub(super) fn handle_nt_create_named_pipe_file(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    static NAMELESS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let out = (arg(ctx.engine, 0)?, arg(ctx.engine, 3)?);
    let attributes_va = arg(ctx.engine, 2)?;
    let mut argument = |index| arg(ctx.engine, index).map(|value| value & 0xffff_ffff);
    let (options, message, message_mode) = (argument(6)?, argument(7)?, argument(8)?);
    let (nowait, instances) = (argument(9)?, argument(10)?);
    let buffers = (argument(12)?, argument(11)?);
    let (name, inherit) = match object(ctx, attributes_va)? {
        Err(status) => return answer(ctx, out, Err(status)),
        Ok((Name::Path(name), inherit)) if crate::kernel32::os_floor::is_pipe_path(&name) => {
            (name, inherit)
        }
        // No name below the pipe file system: only `NtOpenFile` on the new handle
        // finds the pipe.
        Ok((_, inherit)) => {
            let id = NAMELESS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let process = ctx.state.process.process_id;
            (format!(r"\\.\pipe\wie-nameless-{process}-{id}"), inherit)
        }
    };
    let pipe = NewPipe {
        byte_mode: message == 0,
        read_mode_byte: message_mode == 0,
        nowait: nowait != 0,
        overlapped: options & FILE_SYNCHRONOUS_IO == 0,
        inherit,
        max_instances: u32::try_from(instances)?,
        buffers,
    };
    let made = make_named_pipe(ctx.state, &name, &pipe);
    answer(
        ctx,
        out,
        made.map(|handle| (handle, FILE_CREATED))
            .map_err(packet_ntstatus),
    )
}

#[cfg(test)]
mod tests {
    use super::{Name, from_nt_path};

    #[test]
    fn nt_names_become_the_paths_create_file_takes() {
        let path = |name: &str| Some(Name::Path(name.to_owned()));
        assert_eq!(from_nt_path(r"\??\C:\a\b"), path(r"C:\a\b"));
        assert_eq!(
            from_nt_path(r"\??\UNC\server\share"),
            path(r"\\server\share")
        );
        assert_eq!(from_nt_path(r"\Device\NamedPipe\x"), path(r"\\.\pipe\x"));
        assert_eq!(from_nt_path(r"\??\pipe\x"), path(r"\\.\pipe\x"));
        assert_eq!(from_nt_path(r"\Device\NamedPipe\"), Some(Name::Pipes));
        assert_eq!(from_nt_path(r"\Registry\Machine"), None);
    }
}
