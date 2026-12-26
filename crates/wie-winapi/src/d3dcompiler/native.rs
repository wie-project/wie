//! `D3DCompile` answered by Wine's own `d3dcompiler_47.dll`, with loops marked.
//!
//! Microsoft's compiler keeps a loop that carries no attribute unless unrolling
//! pays. Wine's tries to unroll every one of them, up to a thousand turns: one
//! Godot shader takes 36 seconds and comes out six times too large. `[loop]`
//! asks for what Microsoft's compiler does, so the source reaches Wine's DLL
//! with that attribute on each bare loop. A few loops have to be unrolled (one
//! that indexes textures, say): when the marked source is refused, the call
//! runs again on the source the guest gave, so an error it reads is about its
//! own text.

use anyhow::{Context as _, Result};

use super::{alloc_guest, free_guest, read_guest_blob};
use crate::guest_memory::{read_u64, write_bytes, write_u64};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// The one module this applies to; older numbers have no pinned Wine build.
const LIBRARY: &str = "d3dcompiler_47.dll";
/// Where a marked compile returns to. Not an export: only this module asks for it.
const RETURN_POINT: &str = "WieMarkedCompileReturn";
/// The signature `winebuild` writes after the DOS header of every Wine module.
const WINE_SIGNATURE: &[u8; 16] = b"Wine builtin DLL";
/// `D3DCOMPILE_AVOID_FLOW_CONTROL`: the caller asks for unrolled loops.
const AVOID_FLOW_CONTROL: u64 = 0x200;
/// `D3DCompile2` takes the most arguments.
const MAX_ARGS: usize = 14;

/// A compile that runs on a marked copy of its source.
#[derive(Debug)]
pub(super) struct MarkedCompile {
    /// Stack pointer at the call; one thread's stack holds one call there.
    rsp: u64,
    return_address: u64,
    export: &'static str,
    /// The call's arguments: the callee may reuse their stack slots.
    args: [u64; MAX_ARGS],
    source: u64,
}

pub(crate) fn is_host_export(library: &str, name: &str) -> bool {
    library.eq_ignore_ascii_case(LIBRARY)
        && ["D3DCompile", "D3DCompile2"]
            .iter()
            .any(|export| export.eq_ignore_ascii_case(name))
}

/// Whether this process calls the module's own compiler.
pub(super) fn is_loaded(ctx: &HandlerContext<'_>) -> bool {
    ctx.state.module_state.loaded_modules.contains_key(LIBRARY)
}

/// Start `export`, on a marked source when there is a loop to mark.
pub(super) fn compile(
    ctx: &mut HandlerContext<'_>,
    export: &'static str,
) -> Result<WinApiHandlerResult> {
    let flags = arg(&mut *ctx.engine, 7)?;
    if flags & AVOID_FLOW_CONTROL == 0 && is_wine_build(ctx) {
        let (data, size) = (ctx.engine.read_rcx()?, ctx.engine.read_rdx()?);
        if let Some(marked) =
            read_guest_blob(ctx, data, size)?.and_then(|source| mark_loops(&source))
        {
            begin(ctx, export, &marked)?;
        }
    }
    crate::host_exports::fall_through(ctx, LIBRARY, export)
}

/// Point the call at `marked` and its return at [`finish`]. Leaves the call as
/// it is when the heap or the return point is missing.
fn begin(ctx: &mut HandlerContext<'_>, export: &'static str, marked: &[u8]) -> Result<()> {
    let Some(mut resolver) = ctx.state.module_state.import_resolver.clone() else {
        return Ok(());
    };
    let return_point = resolver.resolve(LIBRARY, RETURN_POINT, 0)?;
    let size = u64::try_from(marked.len()).context("shader source size")?;
    let source = alloc_guest(ctx, size);
    if source == 0 {
        return Ok(());
    }
    write_bytes(&mut *ctx.engine, source, marked)?;
    let rsp = ctx.engine.read_rsp()?;
    let mut args = [0; MAX_ARGS];
    for (index, value) in args.iter_mut().enumerate() {
        *value = arg(&mut *ctx.engine, index)?;
    }
    let return_address = read_u64(&mut *ctx.engine, rsp)?;
    write_u64(&mut *ctx.engine, rsp, return_point)?;
    ctx.engine.write_rcx(source)?;
    ctx.engine.write_rdx(size)?;
    let running = &mut ctx.state.d3dcompiler().marked;
    // A call that never came back (its thread died) left the slot behind.
    running.retain(|call| call.rsp != rsp);
    running.push(MarkedCompile {
        rsp,
        return_address,
        export,
        args,
        source,
    });
    Ok(())
}

/// A marked compile came back: return to its caller, or run it again on the
/// caller's own source when the marked one was refused.
pub(super) fn finish(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    if !name.eq_ignore_ascii_case(RETURN_POINT) {
        return Ok(None);
    }
    let result = ctx.engine.read_rax()?;
    // The callee's `ret` popped the return point.
    let rsp = ctx.engine.read_rsp()?.wrapping_sub(8);
    let running = &mut ctx.state.d3dcompiler().marked;
    let index = running
        .iter()
        .position(|call| call.rsp == rsp)
        .context("a shader compile returned that never started")?;
    let call = running.swap_remove(index);
    let _freed = free_guest(ctx, call.source);

    if result & 0x8000_0000 == 0 {
        ctx.engine.write_rip(call.return_address)?;
        return Ok(Some(WinApiHandlerResult {
            return_address: call.return_address,
            return_value: result,
        }));
    }
    // shortcut: the refused run's error blob is not released; free it if a
    // guest ever compiles refused loops by the thousand.
    ctx.engine.write_rsp(rsp)?;
    write_u64(&mut *ctx.engine, rsp, call.return_address)?;
    let [rcx, rdx, r8, r9, on_stack @ ..] = call.args;
    ctx.engine.write_rcx(rcx)?;
    ctx.engine.write_rdx(rdx)?;
    ctx.engine.write_r8(r8)?;
    ctx.engine.write_r9(r9)?;
    // `D3DCompile` has three arguments fewer; what it left above them is the
    // caller's own frame and went back unchanged.
    let count = if call.export == "D3DCompile" { 7 } else { 10 };
    for (slot, value) in (rsp.wrapping_add(0x28)..)
        .step_by(8)
        .zip(on_stack)
        .take(count)
    {
        write_u64(&mut *ctx.engine, slot, value)?;
    }
    crate::host_exports::fall_through(ctx, LIBRARY, call.export).map(Some)
}

/// Whether the loaded module is Wine's. Many programs ship Microsoft's.
fn is_wine_build(ctx: &mut HandlerContext<'_>) -> bool {
    let Some(module) = ctx.state.module_state.loaded_modules.get(LIBRARY) else {
        return false;
    };
    let mut signature = [0; WINE_SIGNATURE.len()];
    ctx.engine
        .mem_read(module.image_base.wrapping_add(0x40), &mut signature)
        .is_ok()
        && signature == *WINE_SIGNATURE
}

/// `source` with `[loop]` before each loop that starts a statement and carries
/// no attribute, or `None` when it has no such loop.
fn mark_loops(source: &[u8]) -> Option<Vec<u8>> {
    let is_word = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'_';
    let mut marked = Vec::new();
    let mut copied = 0;
    // The last byte that was neither space, comment nor directive.
    let mut before = b';';
    // Where ANGLE's `LOOP` stands, when it was the last word: a macro that is
    // `[loop]` or nothing, by a definition this text may not hold.
    let mut angle_loop = None;
    let mut has_do = false;
    let mut line_start = true;
    let mut at = 0;
    while let Some(rest) = source.get(at..).filter(|rest| !rest.is_empty()) {
        let until = |end: &[u8]| {
            rest.windows(end.len())
                .skip(1)
                .position(|window| window == end)
                .map_or(rest.len(), |index| index + 1 + end.len())
        };
        let first = rest.first().copied().unwrap_or_default();
        let length = if rest.starts_with(b"//") || (first == b'#' && line_start) {
            // shortcut: a directive continued with `\` ends here all the same;
            // follow it if a guest defines a macro holding a whole loop.
            until(b"\n") - usize::from(rest.contains(&b'\n'))
        } else if rest.starts_with(b"/*") {
            until(b"*/")
        } else if first == b'"' {
            before = first;
            until(b"\"")
        } else if first.is_ascii_whitespace() {
            line_start |= first == b'\n';
            at += 1;
            continue;
        } else {
            let length = rest.iter().take_while(|byte| is_word(byte)).count().max(1);
            let word = rest.get(..length).unwrap_or_default();
            has_do |= word == b"do";
            // After a `}`, a `while` may close a `do`.
            let from = angle_loop.unwrap_or(at);
            let starts = match before {
                _ if angle_loop.is_some() => true,
                b';' | b'{' | b')' => true,
                b'}' => word != b"while" || !has_do,
                _ => false,
            };
            if starts && [&b"for"[..], b"while", b"do"].contains(&word) {
                marked.extend_from_slice(source.get(copied..from).unwrap_or_default());
                marked.extend_from_slice(b"[loop]");
                copied = at;
            }
            angle_loop = (word == b"LOOP").then_some(at);
            before = word.last().copied().unwrap_or_default();
            length
        };
        line_start = false;
        at += length;
    }
    if copied == 0 && marked.is_empty() {
        return None;
    }
    marked.extend_from_slice(source.get(copied..).unwrap_or_default());
    Some(marked)
}

#[cfg(test)]
mod tests {
    use super::mark_loops;

    fn marked(source: &str) -> Option<String> {
        mark_loops(source.as_bytes()).map(|text| String::from_utf8(text).expect("text"))
    }

    #[test]
    fn every_bare_loop_is_marked_and_nothing_else() {
        assert_eq!(
            marked("{ for(;;){ while(a) b(); } if (c) for(;;){} }").as_deref(),
            Some("{ [loop]for(;;){ [loop]while(a) b(); } if (c) [loop]for(;;){} }")
        );
        assert_eq!(
            marked("#define F for\n// for\nx; /* ; */ for(;;){}").as_deref(),
            Some("#define F for\n// for\nx; /* ; */ [loop]for(;;){}")
        );
        assert_eq!(
            marked("{ do { a; } while (b); for(;;){} }").as_deref(),
            Some("{ [loop]do { a; } while (b); [loop]for(;;){} }"),
            "the `while` of a `do` is not a loop"
        );
        assert_eq!(
            marked("{LOOP for(;;){} }").as_deref(),
            Some("{[loop]for(;;){} }")
        );
    }

    #[test]
    fn a_loop_with_an_attribute_keeps_the_one_it_has() {
        for source in [
            "{ [unroll] for(;;){} }",
            "float format; // for",
            "",
            "/* open",
        ] {
            assert_eq!(marked(source), None, "{source:?}");
        }
    }
}
