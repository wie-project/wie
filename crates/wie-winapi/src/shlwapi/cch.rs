//! The `PathCch*` and `PathAlloc*` family: the `Path*` functions of the parent
//! module with a buffer size and an `HRESULT`, exported by kernelbase.
//!
//! shortcut: the `MAX_PATH` limit of calls without `PATHCCH_ALLOW_LONG_PATHS` is
//! not enforced; add it when a program relies on the refusal.

use super::text::{
    BACKSLASH, COLON, DOT, canonical, extension_at, is_root, is_unc, root_length, text,
    without_file, write,
};
use super::unit_address;
use crate::HandlerContext;
use crate::guest_memory::write_u64;
use crate::kernel32::file_io::store_local_text;
use crate::win64_args::arg;

type Answer = anyhow::Result<crate::WinApiHandlerResult>;

const S_OK: u64 = 0;
const S_FALSE: u64 = 1;
const E_INVALIDARG: u64 = 0x8007_0057;
const E_OUTOFMEMORY: u64 = 0x8007_000E;
const INSUFFICIENT_BUFFER: u64 = 0x8007_007A;
const PATHCCH_ENSURE_TRAILING_SLASH: u64 = 0x20;

type Units = Vec<u16>;

/// Answer with `path` in the buffer at `va`, which holds `room` units.
fn store(ctx: &mut HandlerContext<'_>, va: u64, room: u64, path: &[u16]) -> Answer {
    let room = usize::try_from(room).unwrap_or(usize::MAX);
    if va == 0 || room == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    if path.len() >= room {
        return ctx.finish(INSUFFICIENT_BUFFER);
    }
    write::<true>(ctx, va, room, path)?;
    ctx.finish(S_OK)
}

/// Change the path in argument 0 in place; `S_FALSE` when nothing changes.
fn edit(ctx: &mut HandlerContext<'_>, change: impl Fn(&[u16]) -> Units) -> Answer {
    let (va, room) = (arg(ctx.engine, 0)?, arg(ctx.engine, 1)?);
    if va == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let path = text::<true>(ctx, va)?;
    let changed = change(&path);
    if changed == path {
        return ctx.finish(S_FALSE);
    }
    store(ctx, va, room, &changed)
}

fn with_backslash(path: &[u16]) -> Units {
    let mut path = path.to_vec();
    if path.last().is_some_and(|last| *last != BACKSLASH) {
        path.push(BACKSLASH);
    }
    path
}

fn cleaned(path: &[u16], flags: u64) -> Units {
    let path = canonical(path);
    if flags & PATHCCH_ENSURE_TRAILING_SLASH == 0 {
        return path;
    }
    with_backslash(&path)
}

/// `more` on top of `base`; a `more` with a root of its own replaces it.
fn joined(base: &[u16], more: &[u16]) -> Units {
    let has_drive = more.get(1) == Some(&COLON);
    if base.is_empty() || has_drive || is_unc(more) {
        return more.to_vec();
    }
    if more.first() == Some(&BACKSLASH) {
        let root = root_length(base).map_or(0, |root| root - 1);
        return [base.get(..root).unwrap_or_default(), more].concat();
    }
    if more.is_empty() {
        return base.to_vec();
    }
    [with_backslash(base).as_slice(), more].concat()
}

/// `PathCchAddBackslash(path, size)`.
pub(crate) fn add_backslash(ctx: &mut HandlerContext<'_>) -> Answer {
    edit(ctx, with_backslash)
}

/// `PathCchAddBackslashEx(path, size, end **, left *)`.
pub(crate) fn add_backslash_ex(ctx: &mut HandlerContext<'_>) -> Answer {
    ends(ctx, with_backslash)
}

/// `PathCchRemoveBackslashEx(path, size, end **, left *)`.
pub(crate) fn remove_backslash_ex(ctx: &mut HandlerContext<'_>) -> Answer {
    ends(ctx, without_backslash)
}

fn ends(ctx: &mut HandlerContext<'_>, change: fn(&[u16]) -> Units) -> Answer {
    let (va, room) = (arg(ctx.engine, 0)?, arg(ctx.engine, 1)?);
    let (end_va, left_va) = (arg(ctx.engine, 2)?, arg(ctx.engine, 3)?);
    if va != 0 {
        let length = change(&text::<true>(ctx, va)?).len();
        if end_va != 0 {
            write_u64(ctx.engine, end_va, unit_address(va, length, true))?;
        }
        if left_va != 0 {
            let left = room.saturating_sub(u64::try_from(length)?);
            write_u64(ctx.engine, left_va, left)?;
        }
    }
    edit(ctx, change)
}

fn without_backslash(path: &[u16]) -> Units {
    match path {
        [rest @ .., BACKSLASH] if !is_root(path) => rest.to_vec(),
        _ => path.to_vec(),
    }
}

/// `PathCchRemoveBackslash(path, size)`.
pub(crate) fn remove_backslash(ctx: &mut HandlerContext<'_>) -> Answer {
    edit(ctx, without_backslash)
}

/// `PathCchRemoveFileSpec(path, size)`.
pub(crate) fn remove_file_spec(ctx: &mut HandlerContext<'_>) -> Answer {
    edit(ctx, |path| without_file(path).to_vec())
}

/// `PathCchRemoveExtension(path, size)`.
pub(crate) fn remove_extension(ctx: &mut HandlerContext<'_>) -> Answer {
    edit(ctx, |path| {
        path.get(..extension_at(path)).unwrap_or(path).to_vec()
    })
}

/// `PathCchAddExtension` and, with `REPLACE`, `PathCchRenameExtension`:
/// `(path, size, extension)`.
pub(crate) fn set_extension<const REPLACE: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let extension_va = arg(ctx.engine, 2)?;
    let mut extension = text::<true>(ctx, extension_va)?;
    if extension.first().is_some_and(|first| *first != DOT) {
        extension.insert(0, DOT);
    }
    edit(ctx, |path| {
        let at = extension_at(path);
        if at < path.len() && !REPLACE {
            return path.to_vec();
        }
        [path.get(..at).unwrap_or(path), &extension].concat()
    })
}

/// `PathCchAppend(path, size, more)` and, with `EX`, a fourth argument of flags.
pub(crate) fn append<const EX: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let (va, room, more_va) = (
        arg(ctx.engine, 0)?,
        arg(ctx.engine, 1)?,
        arg(ctx.engine, 2)?,
    );
    let flags = if EX { arg(ctx.engine, 3)? } else { 0 };
    let (base, more) = (text::<true>(ctx, va)?, text::<true>(ctx, more_va)?);
    // Unlike a combine, a rooted `more` goes below the path too.
    let more = match more.as_slice() {
        [BACKSLASH, rest @ ..] if rest.first() != Some(&BACKSLASH) => rest,
        more => more,
    };
    store(ctx, va, room, &cleaned(&joined(&base, more), flags))
}

/// `PathCchCombine(out, size, base, more)` and, with `EX`, flags after them.
pub(crate) fn combine<const EX: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let (va, room) = (arg(ctx.engine, 0)?, arg(ctx.engine, 1)?);
    let (base_va, more_va) = (arg(ctx.engine, 2)?, arg(ctx.engine, 3)?);
    let flags = if EX { arg(ctx.engine, 4)? } else { 0 };
    if base_va == 0 && more_va == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let (base, more) = (text::<true>(ctx, base_va)?, text::<true>(ctx, more_va)?);
    store(ctx, va, room, &cleaned(&joined(&base, &more), flags))
}

/// `PathCchCanonicalize(out, size, path)` and, with `EX`, flags after them.
pub(crate) fn canonicalize<const EX: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let (va, room, path_va) = (
        arg(ctx.engine, 0)?,
        arg(ctx.engine, 1)?,
        arg(ctx.engine, 2)?,
    );
    let flags = if EX { arg(ctx.engine, 3)? } else { 0 };
    let path = text::<true>(ctx, path_va)?;
    store(ctx, va, room, &cleaned(&path, flags))
}

/// `PathAllocCanonicalize(path, flags, out **)`: the caller frees it with
/// `LocalFree`.
pub(crate) fn alloc_canonicalize(ctx: &mut HandlerContext<'_>) -> Answer {
    let (path_va, flags, out) = (
        arg(ctx.engine, 0)?,
        arg(ctx.engine, 1)?,
        arg(ctx.engine, 2)?,
    );
    if path_va == 0 || out == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let path = cleaned(&text::<true>(ctx, path_va)?, flags);
    let block = store_local_text(ctx, path)?;
    write_u64(ctx.engine, out, block)?;
    ctx.finish(if block == 0 { E_OUTOFMEMORY } else { S_OK })
}

/// Write the address of the unit of `va` at `at`, or refuse the path.
fn address(ctx: &mut HandlerContext<'_>, out: u64, va: u64, at: Option<usize>) -> Answer {
    if out == 0 || va == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let address = at.map_or(0, |at| unit_address(va, at, true));
    write_u64(ctx.engine, out, address)?;
    ctx.finish(if address == 0 { E_INVALIDARG } else { S_OK })
}

/// `PathCchFindExtension(path, size, extension **)`.
pub(crate) fn find_extension(ctx: &mut HandlerContext<'_>) -> Answer {
    let (va, out) = (arg(ctx.engine, 0)?, arg(ctx.engine, 2)?);
    let path = text::<true>(ctx, va)?;
    address(ctx, out, va, Some(extension_at(&path)))
}

/// `PathCchSkipRoot(path, rest **)`.
pub(crate) fn skip_root(ctx: &mut HandlerContext<'_>) -> Answer {
    let (va, out) = (arg(ctx.engine, 0)?, arg(ctx.engine, 1)?);
    let path = text::<true>(ctx, va)?;
    let root = root_length(&path).or_else(|| (path.first() == Some(&BACKSLASH)).then_some(1));
    address(ctx, out, va, root)
}

/// `BOOL PathCchIsRoot(path)`.
pub(crate) fn is_root_path(ctx: &mut HandlerContext<'_>) -> Answer {
    let va = arg(ctx.engine, 0)?;
    let path = text::<true>(ctx, va)?;
    ctx.finish(u64::from(va != 0 && is_root(&path)))
}

/// `PathCchStripToRoot(path, size)`.
pub(crate) fn strip_to_root(ctx: &mut HandlerContext<'_>) -> Answer {
    let va = arg(ctx.engine, 0)?;
    let path = text::<true>(ctx, va)?;
    if root_length(&path).is_none() && path.first() != Some(&BACKSLASH) {
        return ctx.finish(E_INVALIDARG);
    }
    edit(ctx, |path| {
        let root = root_length(path).unwrap_or(1);
        path.get(..root).unwrap_or(path).to_vec()
    })
}

/// `PathCchStripPrefix(path, size)`: without `\\?\` before a drive.
pub(crate) fn strip_prefix(ctx: &mut HandlerContext<'_>) -> Answer {
    const PREFIX: [u16; 4] = [BACKSLASH, BACKSLASH, b'?' as u16, BACKSLASH];
    edit(ctx, |path| match path.strip_prefix(&PREFIX) {
        Some(rest) if rest.get(1) == Some(&COLON) => rest.to_vec(),
        _ => path.to_vec(),
    })
}

/// `BOOL PathIsUNCEx(path, server **)`.
pub(crate) fn is_unc_ex(ctx: &mut HandlerContext<'_>) -> Answer {
    let (va, out) = (arg(ctx.engine, 0)?, arg(ctx.engine, 1)?);
    let path = text::<true>(ctx, va)?;
    let unc = is_unc(&path) && path.get(2) != Some(&u16::from(b'?'));
    if out != 0 {
        let server = if unc { unit_address(va, 2, true) } else { 0 };
        write_u64(ctx.engine, out, server)?;
    }
    ctx.finish(u64::from(unc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_joined_and_cleaned() {
        let case = |base: &str, more: &str, flags: u64| {
            let units = |text: &str| text.encode_utf16().collect::<Units>();
            let whole = cleaned(&joined(&units(base), &units(more)), flags);
            String::from_utf16_lossy(&whole)
        };
        assert_eq!(case(r"C:\a\b", r"..\c", 0), r"C:\a\c");
        assert_eq!(case(r"C:\a\", r"\c", 0), r"C:\c");
        assert_eq!(case(r"C:\a", r"D:\x\.\y", 0), r"D:\x\y");
        assert_eq!(case(r"\\s\share\a", r"\b", 0), r"\\s\share\b");
        assert_eq!(case(r"\\?\C:\a", r"..\..\b", 0), r"\\?\C:\b");
        assert_eq!(case("", "C:", 0), r"C:\");
        assert_eq!(
            case(r"C:\a", "b", PATHCCH_ENSURE_TRAILING_SLASH),
            r"C:\a\b\"
        );
    }
}
