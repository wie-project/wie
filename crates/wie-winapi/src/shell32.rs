//! `ShellExecute` for what the Mac opens: web pages and folders. The
//! notification area and the taskbar are in [`crate::desktop`].
//!
//! `shell32.dll` is Wine's PE build. Its `ShellExecute` starts Windows programs,
//! which is right for a document or an `.exe`, but there is no Windows browser or
//! file manager here to show the rest.
//!
//! A guest must not reach past that: a Mac program or another URL scheme can do
//! anything the user can, so only `http`, `https` and folders leave the sandbox.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Result;

use crate::guest_memory::{read_u32, read_u64, write_u64};
use crate::guest_string::read_arg_string;
use crate::vfs::VolumeConfig;
use crate::win64_args::{ArgReg, read_arg};
use crate::{HandlerContext, WinApiHandlerResult};

const LIBRARY: &str = "shell32.dll";
const EXPORTS: [&str; 9] = [
    "ShellExecuteA",
    "ShellExecuteW",
    "ShellExecuteExA",
    "ShellExecuteExW",
    "Shell_NotifyIconA",
    "Shell_NotifyIconW",
    "DllGetClassObject",
    "SetCurrentProcessExplicitAppUserModelID",
    "GetCurrentProcessExplicitAppUserModelID",
];

/// Any value above 32 is success.
const OPENED: u64 = 42;

/// `SHELLEXECUTEINFO`: where the fields read or written here are.
const INFO_SIZE: u32 = 112;
const INFO_VERB: u64 = 16;
const INFO_FILE: u64 = 24;
const INFO_INSTANCE: u64 = 56;
const INFO_PROCESS: u64 = 104;

/// Is `library!name` an export served here?
#[must_use]
pub(crate) fn is_host_export(library: &str, name: &str) -> bool {
    library.eq_ignore_ascii_case(LIBRARY) && export(name).is_some()
}

fn export(name: &str) -> Option<&'static str> {
    EXPORTS.into_iter().find(|it| it.eq_ignore_ascii_case(name))
}

/// Dispatch one of [`EXPORTS`]; `Ok(None)` for any other name.
pub(crate) fn dispatch(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    let Some(name) = export(name) else {
        return crate::desktop::dispatch_com(ctx, name);
    };
    let wide = name.ends_with('W');
    match name {
        "DllGetClassObject" => match crate::desktop::get_class_object(ctx)? {
            Some(answer) => Ok(answer),
            None => crate::host_exports::fall_through(ctx, LIBRARY, name),
        },
        "Shell_NotifyIconA" | "Shell_NotifyIconW" => crate::desktop::handle_notify_icon(ctx, wide),
        "SetCurrentProcessExplicitAppUserModelID" => set_app_user_model_id(ctx),
        "GetCurrentProcessExplicitAppUserModelID" => get_app_user_model_id(ctx),
        "ShellExecuteA" | "ShellExecuteW" => execute(ctx, name, wide),
        _ => execute_info(ctx, name, wide),
    }
    .map(Some)
}

/// `HRESULT SetCurrentProcessExplicitAppUserModelID(PCWSTR AppID)`.
fn set_app_user_model_id(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const S_OK: u64 = 0;
    const E_INVALIDARG: u64 = 0x8007_0057;
    let ptr = read_arg(
        ctx.engine,
        ArgReg::Rcx,
        "SetCurrentProcessExplicitAppUserModelID",
    )?;
    if ptr == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let id = read_arg_string(ctx.engine, ptr, true)?;
    ctx.state.desktop().app_user_model_id = Some(id);
    ctx.finish(S_OK)
}

/// `HRESULT GetCurrentProcessExplicitAppUserModelID(PWSTR *AppID)`.
fn get_app_user_model_id(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const S_OK: u64 = 0;
    const E_POINTER: u64 = 0x8000_4003;
    const E_FAIL: u64 = 0x8000_4005;
    const E_OUTOFMEMORY: u64 = 0x8007_000E;
    let out_ptr = read_arg(
        ctx.engine,
        ArgReg::Rcx,
        "GetCurrentProcessExplicitAppUserModelID",
    )?;
    if out_ptr == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(ctx.engine, out_ptr, 0)?;
    let id = ctx.state.desktop().app_user_model_id.clone().or_else(|| {
        let name = ctx.state.process.main_module_file_name.trim();
        (!name.is_empty()).then(|| name.to_owned())
    });
    let Some(id) = id else {
        return ctx.finish(E_FAIL);
    };
    let mut bytes = Vec::new();
    for unit in id.encode_utf16().chain(std::iter::once(0)) {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let address = ctx
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .alloc_coherent(ctx.engine, bytes.len() as u64);
    if address == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    crate::guest_memory::write_bytes(ctx.engine, address, &bytes)?;
    write_u64(ctx.engine, out_ptr, address)?;
    ctx.finish(S_OK)
}

/// `HINSTANCE ShellExecute(hwnd, verb, file, parameters, directory, show)`.
fn execute(ctx: &mut HandlerContext<'_>, name: &str, wide: bool) -> Result<WinApiHandlerResult> {
    let verb = read_arg(ctx.engine, ArgReg::Rdx, name)?;
    let file = read_arg(ctx.engine, ArgReg::R8, name)?;
    if opened_by_the_mac(ctx, verb, file, wide)? {
        return ctx.finish(OPENED);
    }
    crate::host_exports::fall_through(ctx, LIBRARY, name)
}

/// `BOOL ShellExecuteEx(SHELLEXECUTEINFO*)`.
fn execute_info(
    ctx: &mut HandlerContext<'_>,
    name: &str,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let info = read_arg(ctx.engine, ArgReg::Rcx, name)?;
    if info != 0 && read_u32(ctx.engine, info)? == INFO_SIZE {
        let verb = read_u64(ctx.engine, info.wrapping_add(INFO_VERB))?;
        let file = read_u64(ctx.engine, info.wrapping_add(INFO_FILE))?;
        if opened_by_the_mac(ctx, verb, file, wide)? {
            write_u64(ctx.engine, info.wrapping_add(INFO_INSTANCE), OPENED)?;
            write_u64(ctx.engine, info.wrapping_add(INFO_PROCESS), 0)?;
            return ctx.finish(1);
        }
    }
    crate::host_exports::fall_through(ctx, LIBRARY, name)
}

fn opened_by_the_mac(
    ctx: &mut HandlerContext<'_>,
    verb: u64,
    file: u64,
    wide: bool,
) -> Result<bool> {
    if file == 0 {
        return Ok(false);
    }
    let verb = if verb == 0 {
        String::new()
    } else {
        read_arg_string(ctx.engine, verb, wide)?
    };
    let file = read_arg_string(ctx.engine, file, wide)?;
    let Some(target) = target(&verb, &file, ctx.state.volumes()) else {
        return Ok(false);
    };
    if crate::mapi32::opens_nothing_on_host() {
        tracing::info!(target: "wiegui", ?target, "ShellExecute: captured, not opened");
        return Ok(true);
    }
    tracing::info!(target: "wiegui", ?target, "ShellExecute: opened by macOS");
    Ok(open(&target))
}

/// What macOS is asked to show.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    WebPage(String),
    /// The Finder shows what is in it.
    Folder(PathBuf),
    /// The Finder shows it in its parent: it may be a Mac program.
    Package(PathBuf),
}

fn target(verb: &str, file: &str, volumes: &VolumeConfig) -> Option<Target> {
    let file = file.trim();
    if !["", "open", "explore"].contains(&verb.to_ascii_lowercase().as_str()) {
        return None;
    }
    let scheme = file.split_once("://").map(|(scheme, _)| scheme);
    if scheme.is_some_and(|it| ["http", "https"].contains(&it.to_ascii_lowercase().as_str())) {
        return Some(Target::WebPage(file.to_owned()));
    }
    // A name without a drive is searched for along the path, as a program.
    if !file
        .as_bytes()
        .get(1..3)
        .is_some_and(|it| it == b":\\" || it == b":/")
    {
        return None;
    }
    let host = crate::vfs::guest_path_to_host(volumes, file)?.host;
    let host = host.canonicalize().ok().filter(|host| host.is_dir())?;
    Some(if is_package(&host) {
        Target::Package(host)
    } else {
        Target::Folder(host)
    })
}

/// Whether macOS may run this folder rather than list it.
fn is_package(folder: &Path) -> bool {
    folder.extension().is_some() || folder.join("Contents").exists()
}

/// Show a web page in the browser of macOS. No other URL.
pub(crate) fn open_web_page(url: &str) {
    if ["http://", "https://"]
        .iter()
        .any(|scheme| url.starts_with(scheme))
    {
        let _shown = open(&Target::WebPage(url.to_owned()));
    }
}

fn open(target: &Target) -> bool {
    let mut command = Command::new("/usr/bin/open");
    let command = match target {
        Target::WebPage(url) => command.arg(url),
        Target::Folder(path) => command.args(["-a", "Finder"]).arg(path),
        Target::Package(path) => command.arg("-R").arg(path),
    };
    let status = command.stdout(Stdio::null()).stderr(Stdio::null()).status();
    status.is_ok_and(|status| status.success())
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn only_web_pages_and_folders_reach_the_mac() {
        let root = std::env::temp_dir().join(format!("wie-shell32-{}", std::process::id()));
        let drive = root.join("drive_c");
        std::fs::create_dir_all(drive.join("docs")).expect("folder");
        std::fs::create_dir_all(drive.join("Evil.app/Contents")).expect("package");
        std::fs::write(drive.join("run.exe"), b"MZ").expect("file");
        let volumes = VolumeConfig {
            bottle_root: Some(root.clone()),
            ..VolumeConfig::default()
        };
        let open = |verb, file| target(verb, file, &volumes);

        let page = Target::WebPage("HTTPS://example.com/?a=b".to_owned());
        assert_eq!(open("", "HTTPS://example.com/?a=b"), Some(page));
        assert!(matches!(open("open", "C:\\docs"), Some(Target::Folder(_))));
        assert!(matches!(open("", "C:\\Evil.app"), Some(Target::Package(_))));
        for refused in [
            "file:///Applications/Mail.app",
            "ssh://host",
            "C:\\run.exe",
            "C:\\missing",
            "docs",
            "-a",
        ] {
            assert_eq!(open("", refused), None, "{refused}");
        }
        assert_eq!(open("runas", "https://example.com"), None);
        std::fs::remove_dir_all(&root).expect("clean up");
    }
}
