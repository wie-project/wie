use super::{
    ERROR_INVALID_PARAMETER, HandlerContext, OnceLock, Result, WinApiHandlerResult, WinApiState,
    write_capped_string_a, write_capped_string_w, write_guest_u32,
};

/// The computer's NetBIOS name: at most 15 capitals, digits and hyphens.
pub(crate) fn netbios_name() -> String {
    /// `MAX_COMPUTERNAME_LENGTH`, which callers size their buffers by.
    const LONGEST: usize = 15;
    let hostname = dns_hostname();
    let label = hostname.split('.').next().unwrap_or_default();
    label
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || *character == '-')
        .take(LONGEST)
        .collect::<String>()
        .trim_end_matches('-')
        .to_ascii_uppercase()
}
pub(crate) fn dns_hostname() -> String {
    static CACHE: OnceLock<String> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            if let Ok(name) = std::env::var("HOSTNAME") {
                return name;
            }
            wie_cpu::host::host_name().unwrap_or_else(|| "localhost".to_owned())
        })
        .clone()
}
/// Write `name` into a guest `(buffer, &size)` pair.
///
/// Shared tail of every "name to caller buffer" API: NULL buffer/size fails
/// with `ERROR_INVALID_PARAMETER`; truncation returns 0 leaving the size slot
/// untouched; success writes back the written count and returns 1.
///
/// NOTE: this always writes UTF-16 units (`write_capped_string_w`). The ANSI
/// variants that forward here (`GetComputerNameA`, `GetUserNameA`,
/// `GetUserProfileDirectoryA`) therefore receive UTF-16 bytes where real
/// Windows writes ACP characters — flagged as a follow-up ticket, not
/// changed here (behavior-preserving refactor).
pub(crate) fn write_name_to_buffer(
    ctx: &mut HandlerContext<'_>,
    name: &str,
    name_va: u64,
    size_va: u64,
) -> Result<WinApiHandlerResult> {
    if name_va == 0 || size_va == 0 {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    let mut size_buf = [0_u8; 4];
    ctx.engine.mem_read(size_va, &mut size_buf)?;
    let name_cap = u64::from(u32::from_le_bytes(size_buf));
    let written =
        write_capped_string_w(&mut *ctx.engine, &mut *ctx.state, name, name_va, name_cap)?;
    if written == 0 {
        return ctx.finish(0);
    }
    write_guest_u32(
        &mut *ctx.engine,
        size_va,
        u32::try_from(written).unwrap_or(0),
    )?;
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}
pub(crate) fn get_canonical_computer_name(
    ctx: &mut HandlerContext<'_>,
    name_va: u64,
    size_va: u64,
) -> Result<WinApiHandlerResult> {
    write_name_to_buffer(ctx, &netbios_name(), name_va, size_va)
}
/// Shared body of `GetUserNameW` / `GetUserNameA` (see the divergence note on
/// [`write_name_to_buffer`] for the A variant).
fn get_user_name(
    ctx: &mut HandlerContext<'_>,
    name_va: u64,
    size_va: u64,
    unicode: bool,
) -> Result<WinApiHandlerResult> {
    if name_va == 0 || size_va == 0 {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    let mut size_buf = [0_u8; 4];
    ctx.engine.mem_read(size_va, &mut size_buf)?;
    let name_cap = u64::from(u32::from_le_bytes(size_buf));
    let name = crate::state::GUEST_USER_NAME;
    let written = if unicode {
        write_capped_string_w(&mut *ctx.engine, &mut *ctx.state, name, name_va, name_cap)?
    } else {
        write_capped_string_a(&mut *ctx.engine, &mut *ctx.state, name, name_va, name_cap)?
    };
    if written == 0 {
        return ctx.finish(0);
    }
    // Unlike `GetComputerName`, the count here includes the NUL.
    write_guest_u32(
        &mut *ctx.engine,
        size_va,
        u32::try_from(written.saturating_add(1)).unwrap_or(0),
    )?;
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}
pub(crate) fn host_profile_dir(state: &WinApiState) -> String {
    if state.file_io.bottle_root.is_some() {
        format!("C:\\Users\\{}", crate::state::GUEST_USER_NAME)
    } else {
        "C:\\Users\\User".to_owned()
    }
}
pub(crate) fn get_user_profile_dir(
    ctx: &mut HandlerContext<'_>,
    name_va: u64,
    size_va: u64,
    unicode: bool,
) -> Result<WinApiHandlerResult> {
    if size_va == 0 {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    let mut size_buf = [0_u8; 4];
    ctx.engine.mem_read(size_va, &mut size_buf)?;
    let name_cap = u64::from(u32::from_le_bytes(size_buf));
    let dir = host_profile_dir(ctx.state);
    let required = if unicode {
        dir.encode_utf16().count().saturating_add(1)
    } else {
        dir.len().saturating_add(1)
    };
    let required_u32 = u32::try_from(required).unwrap_or(u32::MAX);
    // Size-query contract (`lpProfileDir == NULL` or buffer too small): report
    // the required length including NUL in `*lpcchSize` and fail with
    // `ERROR_INSUFFICIENT_BUFFER` (used by libuv's `uv_os_homedir`).
    if name_va == 0 || name_cap < u64::from(required_u32) {
        write_guest_u32(&mut *ctx.engine, size_va, required_u32)?;
        ctx.state.process.last_error = crate::kernel32::ERROR_INSUFFICIENT_BUFFER;
        return ctx.finish(0);
    }
    let written = if unicode {
        write_capped_string_w(&mut *ctx.engine, &mut *ctx.state, &dir, name_va, name_cap)?
    } else {
        write_capped_string_a(&mut *ctx.engine, &mut *ctx.state, &dir, name_va, name_cap)?
    };
    if written == 0 {
        return ctx.finish(0);
    }
    write_guest_u32(&mut *ctx.engine, size_va, required_u32)?;
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!GetComputerNameW` — friendly name (NetBIOS equivalent).
pub fn handle_get_computer_name_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_rcx()?;
    let size_va = ctx.engine.read_rdx()?;
    get_canonical_computer_name(ctx, name_va, size_va)
}
/// Handles `KERNEL32.dll!GetComputerNameA` — forwarded to the W variant.
///
/// Follow-up ticket (behavior NOT changed here): the shared writer emits
/// UTF-16 units where real Windows would write ANSI bytes for A-callers.
pub fn handle_get_computer_name_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_get_computer_name_w(ctx)
}
/// `ERROR_MORE_DATA`.
const ERROR_MORE_DATA: u32 = 234;

/// Handles `KERNEL32.dll!GetComputerNameExW` — returns appropriate name type.
pub fn handle_get_computer_name_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_type = ctx.engine.read_rcx()?;
    let name_va = ctx.engine.read_rdx()?;
    let size_va = ctx.engine.read_r8()?;
    let name = match name_type {
        // NetBIOS, and the physical one.
        0 | 4 => netbios_name(),
        // The DNS host name, the qualified one, and the physical ones.
        1 | 3 | 5 | 7 => dns_hostname(),
        _ => {
            // Unsupported type → ERROR_INVALID_PARAMETER
            ctx.last_error()
                .set_process_last_error(ERROR_INVALID_PARAMETER);
            return ctx.finish(0);
        }
    };
    // A small buffer, or none, is told the size to come with.
    let required = u32::try_from(name.encode_utf16().count().saturating_add(1))?;
    if size_va != 0 && (name_va == 0 || crate::kernel32::read_u32(ctx.engine, size_va)? < required)
    {
        write_guest_u32(ctx.engine, size_va, required)?;
        ctx.state.set_last_error(ERROR_MORE_DATA);
        return ctx.finish(0);
    }
    write_name_to_buffer(ctx, &name, name_va, size_va)
}
/// Handles `KERNEL32.dll!GetUserNameW` — return real user name.
pub fn handle_get_user_name_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let name_va = engine.read_rcx()?;
    let size_va = engine.read_rdx()?;
    get_user_name(ctx, name_va, size_va, true)
}
/// Handles `KERNEL32.dll!GetUserNameA` — return real user name.
pub fn handle_get_user_name_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let name_va = engine.read_rcx()?;
    let size_va = engine.read_rdx()?;
    get_user_name(ctx, name_va, size_va, false)
}
/// Handles `KERNEL32.dll!QueryFullProcessImageNameW` — the program of the process a handle names.
pub fn handle_query_full_process_image_name_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let process = engine.read_rcx()?;
    let _flags = engine.read_rdx()?;
    let name_va = engine.read_r8()?;
    let size_va = engine.read_r9()?;
    if name_va == 0 || size_va == 0 {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    let mut size_buf = [0_u8; 4];
    engine.mem_read(size_va, &mut size_buf)?;
    let name_cap = u64::from(u32::from_le_bytes(size_buf));
    let path = crate::kernel32::process_image_path(state, process);
    let written = write_capped_string_w(engine, state, &path, name_va, name_cap)?;
    if written == 0 {
        return ctx.finish(0);
    }
    let count = u32::try_from(written).unwrap_or(0);
    write_guest_u32(engine, size_va, count)?;
    state.process.last_error = 0;
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!QueryFullProcessImageNameA` — the program of the process a handle names.
pub fn handle_query_full_process_image_name_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let process = engine.read_rcx()?;
    let _flags = engine.read_rdx()?;
    let name_va = engine.read_r8()?;
    let size_va = engine.read_r9()?;
    if name_va == 0 || size_va == 0 {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    let mut size_buf = [0_u8; 4];
    engine.mem_read(size_va, &mut size_buf)?;
    let name_cap = u64::from(u32::from_le_bytes(size_buf));
    let path = crate::kernel32::process_image_path(state, process);
    let written = write_capped_string_a(engine, state, &path, name_va, name_cap)?;
    if written == 0 {
        return ctx.finish(0);
    }
    let count = u32::try_from(written).unwrap_or(0);
    write_guest_u32(engine, size_va, count)?;
    state.process.last_error = 0;
    ctx.finish(1)
}
/// `APPMODEL_ERROR_NO_PACKAGE`: the process has no package identity.
///
/// The package-model error family starts at 15700; this is the one that means
/// "unpackaged", which is what every WIE guest is.
const APPMODEL_ERROR_NO_PACKAGE: u64 = 15700;

/// Handles `KERNEL32.dll!GetPackageFamilyName`.
///
/// `LONG GetPackageFamilyName(HANDLE hProcess, UINT32 *length, PWSTR name)`.
/// WIE runs unpackaged binaries, so the truthful answer is
/// `APPMODEL_ERROR_NO_PACKAGE` with `*length` set to 0 and nothing written:
/// returning success would claim a package family name that does not exist,
/// and Chromium/Electron branch on exactly this to decide whether the process
/// is packaged. The handle argument is not validated — every process in the
/// session is this one.
pub fn handle_get_package_family_name(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let length_va = ctx.engine.read_rdx()?;
    no_package_identity(ctx, length_va)
}

/// Handles `KERNEL32.dll!GetCurrentPackageFamilyName`.
///
/// The same answer as [`handle_get_package_family_name`], without the handle:
/// `LONG GetCurrentPackageFamilyName(UINT32 *length, PWSTR name)`.
pub fn handle_get_current_package_family_name(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let length_va = ctx.engine.read_rcx()?;
    no_package_identity(ctx, length_va)
}

/// The shared body of the package-family-name pair: clear the caller's length
/// and report "no package identity".
fn no_package_identity(
    ctx: &mut HandlerContext<'_>,
    length_va: u64,
) -> Result<WinApiHandlerResult> {
    if length_va != 0 {
        write_guest_u32(ctx.engine, length_va, 0)?;
    }
    ctx.state.process.last_error = 0;
    ctx.finish(APPMODEL_ERROR_NO_PACKAGE)
}

/// Handles `KERNEL32.dll!GetComputerNameExA`: the `W` call's names, which have
/// only ASCII characters.
pub fn handle_get_computer_name_ex_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let kind = ctx.engine.read_rcx()?;
    let name_va = ctx.engine.read_rdx()?;
    let size_va = ctx.engine.read_r8()?;
    let mut name = match kind {
        0 | 4 => netbios_name(),
        1 | 3 | 5 | 7 => dns_hostname(),
        _ => String::new(),
    }
    .into_bytes();
    if name.is_empty() || size_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    name.push(0);
    let needed = u32::try_from(name.len())?;
    if name_va == 0 || crate::kernel32::read_u32(ctx.engine, size_va)? < needed {
        write_guest_u32(ctx.engine, size_va, needed)?;
        ctx.state.set_last_error(ERROR_MORE_DATA);
        return ctx.finish(0);
    }
    ctx.engine.mem_write(name_va, &name)?;
    write_guest_u32(ctx.engine, size_va, needed - 1)?;
    ctx.finish(1)
}
