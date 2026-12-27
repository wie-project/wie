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
//!
//! What came out is kept for the next run ([`super::kept`]). Only Wine's blob
//! knows where its bytes are, so its own `GetBufferPointer` is called for them.

use anyhow::{Context as _, Result};

use super::{
    MAX_ANSI_CHARS, alloc_guest, blob_out, free_guest, kept, read_ansi_opt, read_defines,
    read_guest_blob,
};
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

/// Bumped when the same call would lead to another shader.
const KEPT_FORMAT: &[u8] = b"1";
/// Byte offset of `GetBufferPointer` in `ID3DBlob`'s table.
const GET_BUFFER_POINTER: u64 = 3 * 8;

/// What a call that returns to [`RETURN_POINT`] was doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Compiling the marked source.
    Marked,
    /// Compiling the caller's own source.
    Unmarked,
    /// Asking the blob for its bytes.
    Reading,
}

/// A compile that comes back here before it returns to its caller.
#[derive(Debug)]
pub(super) struct MarkedCompile {
    /// Stack pointer at the call; one thread's stack holds one call there.
    rsp: u64,
    return_address: u64,
    export: &'static str,
    /// The call's arguments: the callee may reuse their stack slots.
    args: [u64; MAX_ARGS],
    /// The guest copy of the marked source, or 0.
    source: u64,
    stage: Stage,
    /// What to keep the result as.
    name: Option<String>,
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
    if is_wine_build(ctx) {
        let (data, size) = (ctx.engine.read_rcx()?, ctx.engine.read_rdx()?);
        let source = read_guest_blob(ctx, data, size)?.unwrap_or_default();
        let name = name_of(ctx, export, &source)?;
        if let Some(shader) = name.as_deref().and_then(kept::find) {
            let (code, errors) = outputs(export);
            let (code, errors) = (arg(&mut *ctx.engine, code)?, arg(&mut *ctx.engine, errors)?);
            if errors != 0 {
                write_u64(&mut *ctx.engine, errors, 0)?;
            }
            return blob_out(ctx, code, &shader);
        }
        let flags = arg(&mut *ctx.engine, 7)?;
        let renamed = rename_distances(&source);
        let marked = if flags & AVOID_FLOW_CONTROL == 0 {
            mark_loops(renamed.as_deref().unwrap_or(&source))
        } else {
            None
        }
        .or(renamed);
        if name.is_some() || marked.is_some() {
            begin(ctx, export, marked.as_deref(), name)?;
        }
    }
    crate::host_exports::fall_through(ctx, LIBRARY, export)
}

/// Where `ppCode` and `ppErrorMsgs` are among the arguments of `export`.
fn outputs(export: &str) -> (usize, usize) {
    if export == "D3DCompile" {
        (9, 10)
    } else {
        (12, 13)
    }
}

/// The name this call's result is kept under, or `None` when the result depends
/// on more than its arguments, or on one too long to read.
fn name_of(ctx: &mut HandlerContext<'_>, export: &str, source: &[u8]) -> Result<Option<String>> {
    let has = |word: &[u8]| source.windows(word.len()).any(|window| window == word);
    if !kept::is_on() || source.is_empty() || has(b"include") {
        return Ok(None);
    }
    if arg(&mut *ctx.engine, outputs(export).0)? == 0 {
        return Ok(None);
    }
    let mut numbers = vec![
        arg(&mut *ctx.engine, 7)? & 0xFFFF_FFFF,
        arg(&mut *ctx.engine, 8)? & 0xFFFF_FFFF,
    ];
    if export == "D3DCompile2" {
        // Secondary data: a pointer nobody passes.
        if arg(&mut *ctx.engine, 10)? != 0 {
            return Ok(None);
        }
        numbers.push(arg(&mut *ctx.engine, 9)? & 0xFFFF_FFFF);
    }
    let defines = arg(&mut *ctx.engine, 3)?;
    let defines = read_defines(ctx, defines)?;
    let mut texts: Vec<String> = Vec::new();
    for index in [2, 5, 6] {
        let address = arg(&mut *ctx.engine, index)?;
        texts.push(read_ansi_opt(ctx, address)?.unwrap_or_default());
    }
    texts.extend(
        defines
            .iter()
            .flat_map(|(name, value)| [name, value])
            .cloned(),
    );
    // `read_defines` stops at 64, and a string at its limit was cut.
    if defines.len() >= 64 || texts.iter().any(|text| text.len() >= MAX_ANSI_CHARS) {
        return Ok(None);
    }
    let compiler = crate::vfs::managed_guest_dll(LIBRARY).map_or("", |dll| dll.sha256);
    let numbers: Vec<u8> = numbers
        .iter()
        .flat_map(|number| number.to_le_bytes())
        .collect();
    let parts = [KEPT_FORMAT, compiler.as_bytes(), numbers.as_slice(), source];
    Ok(Some(kept::name_of(
        parts.into_iter().chain(texts.iter().map(String::as_bytes)),
    )))
}

/// Point the call at `marked`, if given, and its return at [`finish`]. Leaves
/// the call as it is when the heap or the return point is missing.
fn begin(
    ctx: &mut HandlerContext<'_>,
    export: &'static str,
    marked: Option<&[u8]>,
    name: Option<String>,
) -> Result<()> {
    let Some(mut resolver) = ctx.state.module_state.import_resolver.clone() else {
        return Ok(());
    };
    let return_point = resolver.resolve(LIBRARY, RETURN_POINT, 0)?;
    let size = u64::try_from(marked.map_or(0, <[u8]>::len)).context("shader source size")?;
    let mut source = 0;
    if let Some(marked) = marked {
        source = alloc_guest(ctx, size);
        if source == 0 {
            return Ok(());
        }
        write_bytes(&mut *ctx.engine, source, marked)?;
    }
    let rsp = ctx.engine.read_rsp()?;
    let mut args = [0; MAX_ARGS];
    for (index, value) in args.iter_mut().enumerate() {
        *value = arg(&mut *ctx.engine, index)?;
    }
    let return_address = read_u64(&mut *ctx.engine, rsp)?;
    write_u64(&mut *ctx.engine, rsp, return_point)?;
    if source != 0 {
        ctx.engine.write_rcx(source)?;
        ctx.engine.write_rdx(size)?;
    }
    let running = &mut ctx.state.d3dcompiler().marked;
    // A call that never came back (its thread died) left the slot behind.
    running.retain(|call| call.rsp != rsp);
    running.push(MarkedCompile {
        rsp,
        return_address,
        export,
        args,
        source,
        stage: if source == 0 {
            Stage::Unmarked
        } else {
            Stage::Marked
        },
        name,
    });
    Ok(())
}

/// A compile came back: keep what came out and return to its caller, or run it
/// again on the caller's own source when the marked one was refused.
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
    let mut call = running.swap_remove(index);
    if call.source != 0 {
        let _freed = free_guest(ctx, call.source);
        call.source = 0;
    }
    if call.stage == Stage::Reading {
        if let Some(name) = &call.name {
            keep(ctx, name, result)?;
        }
        return leave(ctx, &call, 0).map(Some);
    }
    let refused = result & 0x8000_0000 != 0;
    if refused && call.stage == Stage::Marked {
        return run_unmarked(ctx, call, rsp).map(Some);
    }
    if refused || result != 0 || call.name.is_none() {
        return leave(ctx, &call, result).map(Some);
    }

    let code = call.args.get(outputs(call.export).0).copied();
    let blob = read_u64(&mut *ctx.engine, code.context("no output argument")?)?;
    let table = read_u64(&mut *ctx.engine, blob)?;
    let method = read_u64(&mut *ctx.engine, table.wrapping_add(GET_BUFFER_POINTER))?;
    call_back(ctx, rsp)?;
    ctx.engine.write_rcx(blob)?;
    ctx.engine.write_rip(method)?;
    call.stage = Stage::Reading;
    ctx.state.d3dcompiler().marked.push(call);
    Ok(Some(WinApiHandlerResult {
        return_address: method,
        return_value: result,
    }))
}

/// Return `result` to the caller of `call`.
fn leave(
    ctx: &mut HandlerContext<'_>,
    call: &MarkedCompile,
    result: u64,
) -> Result<WinApiHandlerResult> {
    ctx.engine.write_rax(result)?;
    ctx.engine.write_rip(call.return_address)?;
    Ok(WinApiHandlerResult {
        return_address: call.return_address,
        return_value: result,
    })
}

/// Set the stack up for another call that returns to [`finish`].
fn call_back(ctx: &mut HandlerContext<'_>, rsp: u64) -> Result<()> {
    let mut resolver = ctx
        .state
        .module_state
        .import_resolver
        .clone()
        .context("no import resolver")?;
    let return_point = resolver.resolve(LIBRARY, RETURN_POINT, 0)?;
    ctx.engine.write_rsp(rsp)?;
    write_u64(&mut *ctx.engine, rsp, return_point)
}

/// Keep the shader at `address` as `name`.
fn keep(ctx: &mut HandlerContext<'_>, name: &str, address: u64) -> Result<()> {
    let mut header = [0; kept::HEADER_BYTES];
    if ctx.engine.mem_read(address, &mut header).is_err() {
        return Ok(());
    }
    let Some(size) = kept::size_of(&header) else {
        return Ok(());
    };
    let size = u64::try_from(size).context("shader size")?;
    if let Some(shader) = read_guest_blob(ctx, address, size)? {
        kept::keep(name, &shader);
    }
    Ok(())
}

/// Start the refused `call` over on the source the guest gave.
fn run_unmarked(
    ctx: &mut HandlerContext<'_>,
    mut call: MarkedCompile,
    rsp: u64,
) -> Result<WinApiHandlerResult> {
    // shortcut: the refused run's error blob is not released; free it if a
    // guest ever compiles refused loops by the thousand.
    call_back(ctx, rsp)?;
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
    let export = call.export;
    call.stage = Stage::Unmarked;
    ctx.state.d3dcompiler().marked.push(call);
    crate::host_exports::fall_through(ctx, LIBRARY, export)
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

/// `source` with `SV_ClipDistance` and `SV_CullDistance` as plain semantics, or
/// `None` when it has neither. Wine's compiler refuses both names; the shader
/// translation knows them by the new one ([`crate::gpu::shader::is_clip_distance`]).
fn rename_distances(source: &[u8]) -> Option<Vec<u8>> {
    let mut renamed = None;
    for (at, word) in source.windows(b"SV_ClipDistance".len()).enumerate() {
        if word.eq_ignore_ascii_case(b"SV_ClipDistance")
            || word.eq_ignore_ascii_case(b"SV_CullDistance")
        {
            let text = renamed.get_or_insert_with(|| source.to_vec());
            if let Some(prefix) = text.get_mut(at..at + 2) {
                prefix.copy_from_slice(b"WI");
            }
        }
    }
    renamed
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
    use super::{mark_loops, rename_distances};

    #[test]
    fn the_distance_semantics_get_a_name_wine_accepts() {
        let source =
            b"float2 c : SV_ClipDistance; float d : sv_culldistance1; float4 p : SV_Position;";
        let expected =
            b"float2 c : WI_ClipDistance; float d : WI_culldistance1; float4 p : SV_Position;";
        assert_eq!(rename_distances(source).as_deref(), Some(&expected[..]));
        assert_eq!(rename_distances(b"float4 p : SV_Position;"), None);
    }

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
