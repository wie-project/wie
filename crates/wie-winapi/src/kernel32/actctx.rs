//! Activation contexts: `CreateActCtxW`, `ActivateActCtx`, `DeactivateActCtx`,
//! `ReleaseActCtx`, `AddRefActCtx`, `GetCurrentActCtx`, and the delay-load
//! failure hook.
//!
//! WIE has no side-by-side (SxS) assembly store and never parses a manifest:
//! Wine's PE DLLs ask for an activation context to register their own manifest
//! resource at `DllMain` time and to pin the CRT version their code was built
//! against, and neither has any observable effect on WIE's guest. So the whole
//! surface is honoured as a handle: every successful `CreateActCtx*` returns
//! the same fake [`ACTCTX_HANDLE`] (`!= INVALID_HANDLE_VALUE`, and stable so a
//! caller that compares handles sees one context), activation writes a
//! non-zero cookie, and deactivation accepts any cookie it was given.
//!
//! A per-handle table would carry no information: nothing on this side reads a
//! context's flags, source path or module, and the only refcount question —
//! whether a second `ReleaseActCtx` is a mistake — has no consequence for a
//! guest that never observes the failure. That is why there is no table here
//! and no state in [`crate::WinApiState`] behind it.

use super::{
    Context, ERROR_INVALID_PARAMETER, HandlerContext, INVALID_HANDLE_VALUE, Result,
    WinApiHandlerResult,
};

/// The one activation-context handle WIE hands out. Chosen in the same
/// pointer-shaped band as the fake module handles so it cannot be confused
/// with `INVALID_HANDLE_VALUE` or a real guest pointer.
pub(crate) const ACTCTX_HANDLE: u64 = 0x0000_0000_6b00_0001;

/// The activation cookie `ActivateActCtx` writes. Windows' cookie is an opaque
/// `ULONG_PTR`; guests only hand it back to `DeactivateActCtx`.
const ACTCTX_COOKIE: u64 = 1;

/// `sizeof(ACTCTXW)` / `sizeof(ACTCTXA)` on x64 — the `cbSize` every caller must
/// set, and the only field WIE validates.
const ACTCTX_SIZE: u64 = 56;

/// Shared body of `CreateActCtxW` / `CreateActCtxA`: `RCX` is the
/// `ACTCTX{,W}*`.
///
/// `cbSize` below `sizeof(ACTCTX)` is `ERROR_INVALID_PARAMETER` with
/// `INVALID_HANDLE_VALUE`, which is the documented failure and the one a guest
/// can actually provoke.
fn create_act_ctx(ctx: &mut HandlerContext<'_>, api: &str) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let act_ctx_va = engine
        .read_rcx()
        .with_context(|| format!("failed to read rcx for {api}"))?;

    let cb_size = if act_ctx_va == 0 {
        0
    } else {
        u64::from(
            crate::guest_memory::read_u32(engine, act_ctx_va)
                .with_context(|| format!("failed to read cbSize for {api}"))?,
        )
    };

    let returned = if cb_size < ACTCTX_SIZE {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        INVALID_HANDLE_VALUE
    } else {
        ctx.state.process.last_error = 0;
        ACTCTX_HANDLE
    };

    ctx.finish(returned)
}

/// Handles `KERNEL32.dll!CreateActCtxW`.
pub fn handle_create_act_ctx_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_act_ctx(ctx, "CreateActCtxW")
}

/// Handles `KERNEL32.dll!CreateActCtxA`.
pub fn handle_create_act_ctx_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_act_ctx(ctx, "CreateActCtxA")
}

/// Handles `KERNEL32.dll!ActivateActCtx` — writes the cookie to
/// `lpCookie` (argument 2).
pub fn handle_activate_act_ctx(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let act_ctx_handle = engine
        .read_rcx()
        .context("failed to read rcx for ActivateActCtx")?;
    let cookie_va = engine
        .read_rdx()
        .context("failed to read rdx for ActivateActCtx")?;

    let activated = act_ctx_handle == ACTCTX_HANDLE && cookie_va != 0;
    if activated {
        super::write_guest_u64(engine, cookie_va, ACTCTX_COOKIE)
            .context("failed to write ActivateActCtx cookie")?;
        ctx.state.process.last_error = 0;
    } else {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
    }

    ctx.finish(u64::from(activated))
}

/// Handles `KERNEL32.dll!DeactivateActCtx` — `(dwFlags, ulCookie)`.
///
/// Any cookie is accepted: the context is a constant, so a stale or foreign
/// cookie cannot select the wrong one.
pub fn handle_deactivate_act_ctx(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _flags = engine
        .read_rcx()
        .context("failed to read rcx for DeactivateActCtx")?;
    let _cookie = engine
        .read_rdx()
        .context("failed to read rdx for DeactivateActCtx")?;

    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// Handles `KERNEL32.dll!ReleaseActCtx` — `void`, so `RAX` is unspecified and
/// left at 0.
pub fn handle_release_act_ctx(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _act_ctx_handle = ctx
        .engine
        .read_rcx()
        .context("failed to read rcx for ReleaseActCtx")?;
    ctx.finish(0)
}

/// Handles `KERNEL32.dll!AddRefActCtx` — returns the same handle back.
pub fn handle_add_ref_act_ctx(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _act_ctx_handle = ctx
        .engine
        .read_rcx()
        .context("failed to read rcx for AddRefActCtx")?;
    ctx.finish(ACTCTX_HANDLE)
}

/// Handles `KERNEL32.dll!GetCurrentActCtx` — writes the active context handle
/// to `*phActCtx` (argument 1).
///
/// Wine always has a process-default context active (`base.manifest`), so this
/// reports [`ACTCTX_HANDLE`] rather than NULL.
pub fn handle_get_current_act_ctx(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle_va = engine
        .read_rcx()
        .context("failed to read rcx for GetCurrentActCtx")?;

    if handle_va == 0 {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    super::write_guest_u64(engine, handle_va, ACTCTX_HANDLE)
        .context("failed to write GetCurrentActCtx out handle")?;
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// `ERROR_SXS_SECTION_NOT_FOUND` — the failure `FindActCtxSection*` documents
/// when the activation context holds no such section.
const ERROR_SXS_SECTION_NOT_FOUND: u32 = 14000;

/// Handles `KERNEL32.dll!FindActCtxSectionGuid(DWORD dwFlags, const GUID
/// *lpExtensionGuid, ULONG ulSectionId, const GUID *lpGuidToFind,
/// PACTCTX_SECTION_KEYED_DATA ReturnedData)`.
///
/// WIE's activation context is one fake handle with no manifest behind it (see
/// the module note), so no section exists to look up and the answer is the
/// documented failure: `FALSE` with `ERROR_SXS_SECTION_NOT_FOUND`. Returning
/// `TRUE` with an empty section would hand the caller a table it would then
/// index. Wine's `comctl32` is what reaches this, and its caller falls back to
/// the class list built into the DLL.
pub fn handle_find_act_ctx_section_guid(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _flags = engine
        .read_rcx()
        .context("failed to read rcx for FindActCtxSectionGuid")?;
    let _extension_guid = engine
        .read_rdx()
        .context("failed to read rdx for FindActCtxSectionGuid")?;
    let _section_id = engine
        .read_r8()
        .context("failed to read r8 for FindActCtxSectionGuid")?;
    let _guid_to_find = engine
        .read_r9()
        .context("failed to read r9 for FindActCtxSectionGuid")?;
    let _returned_data = crate::win64_args::arg(engine, 4)
        .context("failed to read ReturnedData for FindActCtxSectionGuid")?;

    ctx.state.process.last_error = ERROR_SXS_SECTION_NOT_FOUND;
    ctx.finish(0)
}

/// Handles `KERNEL32.dll!FindActCtxSectionStringW(DWORD dwFlags, const GUID
/// *lpExtensionGuid, ULONG ulSectionId, PCWSTR lpStringToFind,
/// PACTCTX_SECTION_KEYED_DATA ReturnedData)`.
///
/// The same answer as [`handle_find_act_ctx_section_guid`], for the same
/// reason: no section exists behind WIE's activation context.
pub fn handle_find_act_ctx_section_string_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    find_act_ctx_section_string(ctx, "FindActCtxSectionStringW")
}

/// Handles `KERNEL32.dll!FindActCtxSectionStringA`.
pub fn handle_find_act_ctx_section_string_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    find_act_ctx_section_string(ctx, "FindActCtxSectionStringA")
}

fn find_act_ctx_section_string(
    ctx: &mut HandlerContext<'_>,
    api: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _flags = engine
        .read_rcx()
        .with_context(|| format!("failed to read rcx for {api}"))?;
    let _extension_guid = engine
        .read_rdx()
        .with_context(|| format!("failed to read rdx for {api}"))?;
    let _section_id = engine
        .read_r8()
        .with_context(|| format!("failed to read r8 for {api}"))?;
    let _string_to_find = engine
        .read_r9()
        .with_context(|| format!("failed to read r9 for {api}"))?;
    let _returned_data = crate::win64_args::arg(engine, 4)
        .with_context(|| format!("failed to read ReturnedData for {api}"))?;

    ctx.state.process.last_error = ERROR_SXS_SECTION_NOT_FOUND;
    ctx.finish(0)
}

/// Handles `KERNEL32.dll!DelayLoadFailureHook` — the internal export the MSVC
/// delay-load helper calls with `(dllName, procName)` when a delay-loaded
/// import could not be resolved.
///
/// Returning NULL is the documented "no handler" answer, which leaves the
/// CRT's own not-found path in charge. WIE resolves delay imports itself, so a
/// call here means the guest genuinely asked for a missing export.
pub fn handle_delay_load_failure_hook(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _library_name_va = ctx
        .engine
        .read_rcx()
        .context("failed to read rcx for DelayLoadFailureHook")?;
    ctx.finish(0)
}
