//! `conpty.dll`, the console host that programs ship beside themselves to have
//! a newer one than Windows does. VSCodium's terminal uses it by default.
//!
//! The real one starts `OpenConsole.exe` on the Windows console driver, which
//! WIE has not. The console here is WIE's own, so the names of this DLL lead to
//! the same functions as those of `kernel32.dll`.

use anyhow::Result;

use super::pty;
use crate::soft_dispatch::soft_exports;
use crate::{HandlerContext, WinApiHandlerResult};

soft_exports! {
    ("createpseudoconsole", pty::handle_create_pseudo_console),
    ("resizepseudoconsole", pty::handle_resize_pseudo_console),
    ("closepseudoconsole", pty::handle_close_pseudo_console),
    ("clearpseudoconsole", handle_clear_pseudo_console),
    ("releasepseudoconsole", handle_release_pseudo_console),
    ("conptycreatepseudoconsole", pty::handle_create_pseudo_console),
    ("conptyresizepseudoconsole", pty::handle_resize_pseudo_console),
    ("conptyclosepseudoconsole", pty::handle_close_pseudo_console),
    ("conptyclearpseudoconsole", handle_clear_pseudo_console),
    ("conptyreleasepseudoconsole", handle_release_pseudo_console),
}

/// `HRESULT ConptyClearPseudoConsole(HPCON hPC)`
fn handle_clear_pseudo_console(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    with_console(ctx, pty::PseudoConsole::clear)
}

/// `HRESULT ConptyReleasePseudoConsole(HPCON hPC)`: the console ends with its
/// last program from now on.
fn handle_release_pseudo_console(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    with_console(ctx, pty::PseudoConsole::release)
}

fn with_console(
    ctx: &mut HandlerContext<'_>,
    act: impl FnOnce(&pty::PseudoConsole),
) -> Result<WinApiHandlerResult> {
    let Some(console) = pty::find(ctx.engine.read_rcx()?) else {
        return ctx.finish(pty::E_HANDLE);
    };
    act(&console);
    ctx.finish(pty::S_OK)
}
