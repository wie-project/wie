//! OpenCL C → Metal Shading Language translation.
//!
//! `clBuildProgram` translates a program's source here, hands the result to
//! Metal's own compiler (`super::CompiledLibrary`), and keeps the per-kernel
//! parameter description [`translate`] also returns: a kernel can only be
//! dispatched if the host knows which arguments are `[[buffer(n)]]` slots and
//! which are threadgroup memory, and that is a fact about the *source*, not about
//! Metal.
//!
//! # What the rewrite covers
//!
//! - Address spaces: `__global` → `device`, `__local` → `threadgroup`,
//!   `__constant` → `constant`, `__private` → `thread`, and the access hints
//!   (`__read_only`, `__write_only`, `restrict`) are dropped — MSL has no
//!   spelling for them and no need for one.
//! - Kernel signatures: each `__kernel` becomes a `kernel void`, every pointer
//!   parameter is annotated with the buffer slot equal to its argument index,
//!   every `__local` parameter with a threadgroup index, and every value
//!   parameter becomes a `constant T&` (the MSL form of a scalar argument).
//! - Work-item builtins: the six `get_*_{id,size}` queries plus `get_num_groups`
//!   and `get_work_dim` become methods on a value-struct the kernel builds from
//!   the `[[thread_position_in_grid]]` family of attributes. A barrier or a
//!   builtin inside a device function works because every non-kernel function
//!   gains that struct as its first parameter and every call site passes it.
//! - Barriers: `barrier(CLK_LOCAL_MEM_FENCE)` → `threadgroup_barrier`, with the
//!   OpenCL fence flags mapped onto `mem_flags`; `mem_fence` and friends, which
//!   are fences rather than barriers, become `atomic_thread_fence`.
//! - Atomics: `atomic_add(p, v)` and its siblings become small overloads that
//!   cast the `device int*` OpenCL hands a kernel to the `device atomic_int*`
//!   Metal's `atomic_fetch_*` family takes. Only the overloads the source
//!   actually calls are emitted.
//! - Vector and scalar types: `uchar`/`uint`/`long`/`half` and `float2`/`float4`
//!   are already MSL names. OpenCL's two-part cast constructor `(float4)(…)`
//!   collapses to `float4(…)`, `.s01` swizzles become `.xy`, and
//!   `convert_float4` / `as_int` become the MSL functional cast / `as_type<T>`.
//!
//! # What it does not cover
//!
//! It is a token rewrite, not a front end. Images and samplers are not bound to
//! Metal textures (`ParamKind::Unbound`), so a kernel that reads an
//! `image2d_t` translates but cannot be dispatched; `printf`, `vload`/`vstore`,
//! and the replayed-buffer builtins are left as written and therefore fail
//! Metal's compile, which the build log reports. A translation that Metal
//! rejects leaves the program built but un-dispatched — never a guest-visible
//! build failure, because the OpenCL gate ([`super::gate_source`]) is what
//! decides whether a program compiled.

use std::collections::BTreeSet;

use foldhash::{HashMap, HashMapExt};

/// How one kernel parameter reaches Metal.
///
/// The variant is decided from the source by [`translate`] and drives argument
/// binding at dispatch (`super::execute`): a [`Self::Buffer`] argument must name
/// a `cl_mem`, a [`Self::Local`] argument carries only its size, and a
/// [`Self::Value`] argument carries its bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ParamKind {
    /// A `__global` or `__constant` pointer: bound as an `MTLBuffer` at the
    /// parameter's own index.
    Buffer,
    /// A scalar, vector or struct passed by value: bound as inline bytes at the
    /// parameter's own index, zero-filled when the guest never set it.
    Value {
        /// The declared size of the type, when it is a scalar or vector WIE can
        /// size; `None` for a struct, which can only come from `clSetKernelArg`.
        bytes: Option<u32>,
    },
    /// A `__local` pointer: threadgroup memory, sized by the `clSetKernelArg`
    /// that supplied no value, and bound at the running threadgroup index.
    Local,
    /// An image or sampler: translated out of the signature, because WIE binds
    /// no textures to a compute kernel.
    Unbound,
}

/// A program translated to the Metal shading language.
#[derive(Debug, Clone, Default)]
pub(super) struct Translation {
    /// The MSL source, ready for `Library::from_source`.
    pub(super) msl: String,
    /// One entry per declared kernel, in source order.
    pub(super) signatures: HashMap<String, Vec<ParamKind>>,
}

/// Translate `source` into MSL and describe every kernel's parameters.
///
/// Infallible on purpose: a source this rewrite cannot map still produces MSL
/// (Metal's diagnostic, logged by the caller, says where), and a source with no
/// kernels at all produces just the prelude.
pub(super) fn translate(source: &str) -> Translation {
    let tokens = tokenize(source);
    let mut rewriter = Rewriter::new(source, device_function_names(&tokens));
    let mut body = String::new();
    let mut signatures = HashMap::new();
    let mut statement = 0usize;
    let mut index = 0usize;
    // End of the last token emitted, so the source between two items — its
    // comments, its indentation, the space that keeps `} pair_t;` one piece —
    // survives the rewrite instead of collapsing onto the previous line.
    let mut emitted = 0usize;
    while let Some(token) = tokens.get(index).copied() {
        match token.kind {
            Kind::Directive => {
                copy_gap(source, emitted, token.start, &mut body);
                // `#pragma OPENCL EXTENSION …` is an OpenCL-only instruction;
                // Metal's preprocessor rejects the ones it does not know, so the
                // pragma lines are the one directive the rewrite drops.
                if !token.text.trim_start().starts_with("#pragma") {
                    body.push_str(token.text);
                }
                emitted = token.end;
                index += 1;
                statement = index;
            }
            Kind::Punct if token.text == ";" => {
                let span = tokens.get(statement..=index).unwrap_or(&[]);
                emitted = copy_span(&mut rewriter, source, span, emitted, &mut body);
                index += 1;
                statement = index;
            }
            Kind::Punct if token.text == "{" => {
                let Some(close) = matching(&tokens, index, "{", "}") else {
                    // Unbalanced braces: leave the remainder verbatim instead of
                    // guessing a structure. `gate_source` has already refused
                    // this program, so nothing downstream sees the output.
                    let span = tokens.get(statement..).unwrap_or(&[]);
                    copy_span(&mut rewriter, source, span, emitted, &mut body);
                    break;
                };
                match function_shape(&tokens, statement, index) {
                    Some(shape) => {
                        if let Some(first) = tokens.get(statement) {
                            copy_gap(source, emitted, first.start, &mut body);
                        }
                        let text = if shape.kernel {
                            let (text, kinds) = rewriter.emit_kernel(&tokens, &shape);
                            signatures.insert(shape.name.clone(), kinds);
                            text
                        } else {
                            rewriter.emit_device(&tokens, &shape)
                        };
                        body.push_str(&text);
                        if let Some(last) = tokens.get(close) {
                            emitted = last.end;
                        }
                    }
                    None => {
                        // A struct, an initialised global, or an `extern "C"`
                        // block: not a function, so it is copied through.
                        let span = tokens.get(statement..=close).unwrap_or(&[]);
                        emitted = copy_span(&mut rewriter, source, span, emitted, &mut body);
                    }
                }
                index = close + 1;
                statement = index;
            }
            _ => index += 1,
        }
    }
    let mut msl = String::from(PRELUDE);
    for op in &rewriter.helpers {
        msl.push_str(atomic_helper(*op));
    }
    msl.push_str(&body);
    Translation { msl, signatures }
}

/// Copy the source between two spans, so the rewrite keeps the program's own
/// whitespace and comments between items.
fn copy_gap(source: &str, from: usize, to: usize, out: &mut String) {
    if from < to
        && let Some(gap) = source.get(from..to)
    {
        out.push_str(gap);
    }
}

/// Translate one top-level span into `out` after copying the gap before it, and
/// return the byte offset the next span's gap starts from.
fn copy_span<'source>(
    rewriter: &mut Rewriter<'source>,
    source: &str,
    span: &[Token<'source>],
    emitted: usize,
    out: &mut String,
) -> usize {
    let (Some(first), Some(last)) = (span.first(), span.last()) else {
        return emitted;
    };
    copy_gap(source, emitted, first.start, out);
    rewriter.rewrite(span, out);
    last.end
}

// ── Tokens ──────────────────────────────────────────────────────────────

/// One token of an OpenCL C program.
///
/// The byte range is what lets a rewrite copy the source *between* tokens
/// verbatim: whitespace, comments and preprocessor layout survive, so a body that
/// spans forty lines still looks like the guest wrote it.
#[derive(Debug, Clone, Copy)]
struct Token<'a> {
    text: &'a str,
    kind: Kind,
    start: usize,
    end: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ident,
    Number,
    Literal,
    Punct,
    /// A whole `#…` line, kept together because a directive is line-shaped and
    /// must not be confused with the declaration around it.
    Directive,
}

/// Split `source` into tokens, skipping whitespace and comments.
fn tokenize(source: &str) -> Vec<Token<'_>> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut index = 0usize;
    let mut at_line_start = true;
    while index < len {
        let Some(&byte) = bytes.get(index) else {
            break;
        };
        if byte == b'\n' {
            at_line_start = true;
            index += 1;
            continue;
        }
        if byte.is_ascii_whitespace() {
            index += 1;
            continue;
        }
        if byte == b'/' && bytes.get(index + 1) == Some(&b'/') {
            while index < len && bytes.get(index) != Some(&b'\n') {
                index += 1;
            }
            continue;
        }
        if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            index = index.saturating_add(2);
            while index < len
                && !(bytes.get(index) == Some(&b'*') && bytes.get(index + 1) == Some(&b'/'))
            {
                index += 1;
            }
            index = index.saturating_add(2).min(len);
            continue;
        }
        let start = index;
        let kind = if byte == b'#' && at_line_start {
            while index < len && bytes.get(index) != Some(&b'\n') {
                index += 1;
            }
            Kind::Directive
        } else if byte == b'"' || byte == b'\'' {
            let quote = byte;
            index += 1;
            while index < len {
                match bytes.get(index) {
                    Some(b'\\') => index = index.saturating_add(2),
                    Some(&found) if found == quote => {
                        index += 1;
                        break;
                    }
                    Some(_) => index += 1,
                    None => break,
                }
            }
            Kind::Literal
        } else if byte.is_ascii_alphabetic() || byte == b'_' {
            while index < len
                && bytes
                    .get(index)
                    .is_some_and(|found| found.is_ascii_alphanumeric() || *found == b'_')
            {
                index += 1;
            }
            Kind::Ident
        } else if byte.is_ascii_digit()
            || (byte == b'.' && bytes.get(index + 1).is_some_and(u8::is_ascii_digit))
        {
            index += 1;
            while index < len
                && bytes
                    .get(index)
                    .is_some_and(|found| found.is_ascii_alphanumeric() || *found == b'.')
            {
                index += 1;
            }
            Kind::Number
        } else {
            index += 1;
            Kind::Punct
        };
        at_line_start = false;
        let Some(text) = source.get(start..index) else {
            break;
        };
        tokens.push(Token {
            text,
            kind,
            start,
            end: index,
        });
    }
    tokens
}

/// Index of the token closing the bracket opened at `open`.
fn matching(tokens: &[Token<'_>], open: usize, opener: &str, closer: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        if token.kind != Kind::Punct {
            continue;
        }
        if token.text == opener {
            depth = depth.saturating_add(1);
        } else if token.text == closer {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

/// Index of the token opening the bracket closed at `close`, scanning backwards.
fn matching_back(tokens: &[Token<'_>], close: usize, opener: &str, closer: &str) -> Option<usize> {
    let mut depth = 0usize;
    for index in (0..=close).rev() {
        let Some(token) = tokens.get(index) else {
            continue;
        };
        if token.kind != Kind::Punct {
            continue;
        }
        if token.text == closer {
            depth = depth.saturating_add(1);
        } else if token.text == opener {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

/// The argument tokens of the call whose `(` follows `index`, and the index just
/// past its `)`.
fn call_span<'tokens, 'source>(
    tokens: &'tokens [Token<'source>],
    index: usize,
) -> Option<(&'tokens [Token<'source>], usize)> {
    if tokens.get(index.checked_add(1)?)?.text != "(" {
        return None;
    }
    let open = index.checked_add(1)?;
    let close = matching(tokens, open, "(", ")")?;
    let args = tokens.get(open.checked_add(1)?..close)?;
    Some((args, close.saturating_add(1)))
}

/// Whether the token after `index` opens a call.
fn calls_next(tokens: &[Token<'_>], index: usize) -> bool {
    tokens
        .get(index.saturating_add(1))
        .is_some_and(|token| token.text == "(")
}

// ── Function shapes ─────────────────────────────────────────────────────

/// Where one top-level function's parts sit in the token stream.
#[derive(Debug, Clone)]
struct FunctionShape {
    name: String,
    /// Tokens of the return type and qualifiers.
    prefix: std::ops::Range<usize>,
    /// One range per comma-separated parameter.
    params: Vec<std::ops::Range<usize>>,
    /// The body, braces excluded.
    body: std::ops::Range<usize>,
    /// Whether the declaration carries `__kernel` (or its `kernel` alias).
    kernel: bool,
}

/// Recognise a function definition whose body opens at `open`.
///
/// `statement` is the first token of the enclosing declaration, which is where
/// the return type and qualifiers start.
fn function_shape(tokens: &[Token<'_>], statement: usize, open: usize) -> Option<FunctionShape> {
    let close_paren = open.checked_sub(1)?;
    if tokens.get(close_paren)?.text != ")" {
        return None;
    }
    let paren_open = matching_back(tokens, close_paren, "(", ")")?;
    let name_index = paren_open.checked_sub(1)?;
    let name = tokens.get(name_index)?;
    if name.kind != Kind::Ident {
        return None;
    }
    let prefix = tokens.get(statement..name_index)?;
    let kernel = prefix.iter().any(|token| {
        token.kind == Kind::Ident && (token.text == "__kernel" || token.text == "kernel")
    });
    let close = matching(tokens, open, "{", "}")?;
    Some(FunctionShape {
        name: name.text.to_string(),
        prefix: statement..name_index,
        params: split_params(tokens, paren_open.saturating_add(1), close_paren),
        body: open.saturating_add(1)..close,
        kernel,
    })
}

/// Split a parameter list into one token range per parameter.
fn split_params(tokens: &[Token<'_>], from: usize, to: usize) -> Vec<std::ops::Range<usize>> {
    let mut ranges = Vec::new();
    let mut depth = 0usize;
    let mut start = from;
    for index in from..to {
        let Some(token) = tokens.get(index) else {
            continue;
        };
        match token.text {
            "(" | "[" => depth = depth.saturating_add(1),
            ")" | "]" => depth = depth.saturating_sub(1),
            "," if depth == 0 => {
                ranges.push(start..index);
                start = index.saturating_add(1);
            }
            _ => {}
        }
    }
    if start < to {
        ranges.push(start..to);
    }
    ranges
}

/// Names of the program's non-kernel functions, which take the work-item struct
/// as their first MSL parameter.
fn device_function_names(tokens: &[Token<'_>]) -> Vec<String> {
    let mut names = Vec::new();
    let mut statement = 0usize;
    let mut index = 0usize;
    while let Some(token) = tokens.get(index).copied() {
        match token.kind {
            Kind::Directive => {
                index += 1;
                statement = index;
            }
            Kind::Punct if token.text == ";" => {
                index += 1;
                statement = index;
            }
            Kind::Punct if token.text == "{" => {
                let Some(close) = matching(tokens, index, "{", "}") else {
                    break;
                };
                if let Some(shape) = function_shape(tokens, statement, index)
                    && !shape.kernel
                {
                    names.push(shape.name.clone());
                }
                index = close.saturating_add(1);
                statement = index;
            }
            _ => index += 1,
        }
    }
    names
}

// ── Emission ────────────────────────────────────────────────────────────

/// The Metal-visible thread position parameters every kernel signature carries.
///
/// They are `uint3` because a kernel that indexes with `get_global_id(1)` needs
/// the second component; an unused attribute parameter costs nothing.
const THREAD_PARAMS: &str = "uint3 wie_gid [[thread_position_in_grid]], \
     uint3 wie_lid [[thread_position_in_threadgroup]], \
     uint3 wie_grp [[threadgroup_position_in_grid]], \
     uint3 wie_lsize [[threads_per_threadgroup]], \
     uint3 wie_gsize [[threads_per_grid]]";

/// The struct a kernel body reads its work-item identity from, plus the atomic
/// overloads the source may call.
///
/// Everything the rewrite needs at compile time lives here, so a translated
/// program is self-contained: no Metal bindings beyond the buffers the kernel
/// declares.
const PRELUDE: &str = r#"// Translated from OpenCL C by WIE.
#include <metal_stdlib>
using namespace metal;

struct wie_cl_ctx {
    uint3 gid;
    uint3 lid;
    uint3 grp;
    uint3 lsize;
    uint3 gsize;

    uint get_global_id(uint d) const { return d == 0u ? gid.x : (d == 1u ? gid.y : gid.z); }
    uint get_local_id(uint d) const { return d == 0u ? lid.x : (d == 1u ? lid.y : lid.z); }
    uint get_group_id(uint d) const { return d == 0u ? grp.x : (d == 1u ? grp.y : grp.z); }
    uint get_global_size(uint d) const { return d == 0u ? gsize.x : (d == 1u ? gsize.y : gsize.z); }
    uint get_local_size(uint d) const { return d == 0u ? lsize.x : (d == 1u ? lsize.y : lsize.z); }
    uint get_global_offset(uint) const { return 0u; }
    uint get_num_groups(uint d) const {
        uint size = get_global_size(d);
        uint local = get_local_size(d);
        return local == 0u ? 0u : (size + local - 1u) / local;
    }
    uint get_work_dim() const {
        if (gsize.z > 1u || lsize.z > 1u || grp.z > 0u) { return 3u; }
        if (gsize.y > 1u || lsize.y > 1u || grp.y > 0u) { return 2u; }
        return 1u;
    }
};

"#;

/// The work-item builtins that become methods on `wie_cl_ctx`.
const CTX_BUILTINS: [&str; 8] = [
    "get_global_id",
    "get_local_id",
    "get_group_id",
    "get_global_size",
    "get_local_size",
    "get_num_groups",
    "get_global_offset",
    "get_work_dim",
];

/// OpenCL's fence-flag names and the MSL `mem_flags` they mean.
const FENCE_FLAGS: [(&str, &str); 2] = [
    ("CLK_LOCAL_MEM_FENCE", "mem_flags::mem_threadgroup"),
    ("CLK_GLOBAL_MEM_FENCE", "mem_flags::mem_device"),
];

/// The `atomic_*` builtins the rewrite maps onto [`atomic_helper`] overloads.
const ATOMIC_OPS: [(&str, AtomicOp); 8] = [
    ("atomic_add", AtomicOp::Add),
    ("atomic_sub", AtomicOp::Sub),
    ("atomic_xchg", AtomicOp::Xchg),
    ("atomic_min", AtomicOp::Min),
    ("atomic_max", AtomicOp::Max),
    ("atomic_inc", AtomicOp::Inc),
    ("atomic_dec", AtomicOp::Dec),
    ("atomic_cmpxchg", AtomicOp::Cmpxchg),
];

/// One OpenCL atomic builtin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum AtomicOp {
    Add,
    Sub,
    Xchg,
    Min,
    Max,
    Inc,
    Dec,
    Cmpxchg,
}

/// The MSL overloads for one atomic builtin, emitted only when a program calls it.
///
/// The cast is the whole point: an OpenCL kernel declares `__global int *counter`
/// and calls `atomic_add(counter, 1)`, while Metal's `atomic_fetch_*` family
/// takes `device atomic_int*`. Both `int` and `uint` forms are emitted, and the
/// `volatile` forms exist because `volatile __global int*` is how OpenCL spells
/// the same intent.
fn atomic_helper(op: AtomicOp) -> &'static str {
    match op {
        AtomicOp::Add => {
            "inline int wie_cl_atomic_add(device int* p, int v) {\n    return atomic_fetch_add_explicit((device atomic_int*)p, v, memory_order_relaxed);\n}\n\
             inline int wie_cl_atomic_add(volatile device int* p, int v) {\n    return wie_cl_atomic_add((device int*)p, v);\n}\n\
             inline uint wie_cl_atomic_add(device uint* p, uint v) {\n    return atomic_fetch_add_explicit((device atomic_uint*)p, v, memory_order_relaxed);\n}\n\
             inline uint wie_cl_atomic_add(volatile device uint* p, uint v) {\n    return wie_cl_atomic_add((device uint*)p, v);\n}\n"
        }
        AtomicOp::Sub => {
            "inline int wie_cl_atomic_sub(device int* p, int v) {\n    return atomic_fetch_sub_explicit((device atomic_int*)p, v, memory_order_relaxed);\n}\n\
             inline int wie_cl_atomic_sub(volatile device int* p, int v) {\n    return wie_cl_atomic_sub((device int*)p, v);\n}\n\
             inline uint wie_cl_atomic_sub(device uint* p, uint v) {\n    return atomic_fetch_sub_explicit((device atomic_uint*)p, v, memory_order_relaxed);\n}\n"
        }
        AtomicOp::Xchg => {
            "inline int wie_cl_atomic_xchg(device int* p, int v) {\n    return atomic_exchange_explicit((device atomic_int*)p, v, memory_order_relaxed);\n}\n\
             inline uint wie_cl_atomic_xchg(device uint* p, uint v) {\n    return atomic_exchange_explicit((device atomic_uint*)p, v, memory_order_relaxed);\n}\n"
        }
        AtomicOp::Min => {
            "inline int wie_cl_atomic_min(device int* p, int v) {\n    return atomic_fetch_min_explicit((device atomic_int*)p, v, memory_order_relaxed);\n}\n\
             inline uint wie_cl_atomic_min(device uint* p, uint v) {\n    return atomic_fetch_min_explicit((device atomic_uint*)p, v, memory_order_relaxed);\n}\n"
        }
        AtomicOp::Max => {
            "inline int wie_cl_atomic_max(device int* p, int v) {\n    return atomic_fetch_max_explicit((device atomic_int*)p, v, memory_order_relaxed);\n}\n\
             inline uint wie_cl_atomic_max(device uint* p, uint v) {\n    return atomic_fetch_max_explicit((device atomic_uint*)p, v, memory_order_relaxed);\n}\n"
        }
        AtomicOp::Inc => {
            "inline int wie_cl_atomic_inc(device int* p) {\n    return atomic_fetch_add_explicit((device atomic_int*)p, 1, memory_order_relaxed);\n}\n\
             inline uint wie_cl_atomic_inc(device uint* p) {\n    return atomic_fetch_add_explicit((device atomic_uint*)p, 1u, memory_order_relaxed);\n}\n"
        }
        AtomicOp::Dec => {
            "inline int wie_cl_atomic_dec(device int* p) {\n    return atomic_fetch_sub_explicit((device atomic_int*)p, 1, memory_order_relaxed);\n}\n\
             inline uint wie_cl_atomic_dec(device uint* p) {\n    return atomic_fetch_sub_explicit((device atomic_uint*)p, 1u, memory_order_relaxed);\n}\n"
        }
        AtomicOp::Cmpxchg => {
            "inline int wie_cl_atomic_cmpxchg(device int* p, int cmp, int v) {\n    int expected = cmp;\n    atomic_compare_exchange_strong_explicit((device atomic_int*)p, &expected, v, memory_order_relaxed, memory_order_relaxed);\n    return expected;\n}\n\
             inline uint wie_cl_atomic_cmpxchg(device uint* p, uint cmp, uint v) {\n    uint expected = cmp;\n    atomic_compare_exchange_strong_explicit((device atomic_uint*)p, &expected, v, memory_order_relaxed, memory_order_relaxed);\n    return expected;\n}\n"
        }
    }
}

/// One kernel parameter, as Metal will see it.
struct ParamEmission {
    /// The MSL parameter text, or `None` when the parameter is not bound at all.
    text: Option<String>,
    kind: ParamKind,
}

/// A source rewriter: holds the program text, the device functions a call must
/// pass the work-item struct to, and the atomic overloads emitted so far.
struct Rewriter<'source> {
    source: &'source str,
    devices: Vec<String>,
    helpers: BTreeSet<AtomicOp>,
}

impl<'source> Rewriter<'source> {
    fn new(source: &'source str, devices: Vec<String>) -> Self {
        Self {
            source,
            devices,
            helpers: BTreeSet::new(),
        }
    }

    /// Translate `tokens` into `out`, copying the source between them verbatim.
    fn rewrite(&mut self, tokens: &[Token<'source>], out: &mut String) {
        let Some(first) = tokens.first() else {
            return;
        };
        let mut cursor = first.start;
        let mut index = 0usize;
        while let Some(token) = tokens.get(index).copied() {
            if let Some(gap) = self.source.get(cursor..token.start) {
                out.push_str(gap);
            }
            match self.substitute(tokens, index) {
                Some((text, next)) => {
                    out.push_str(&text);
                    // A substitution may swallow tokens (a cast's parentheses,
                    // a fence's argument list); the gap after it starts at the
                    // end of the last token it consumed.
                    cursor = match next.checked_sub(1).and_then(|last| tokens.get(last)) {
                        Some(last) => last.end,
                        None => token.end,
                    };
                    index = next;
                }
                None => {
                    out.push_str(token.text);
                    cursor = token.end;
                    index += 1;
                }
            }
        }
    }

    /// What `tokens[index]` becomes, plus the index to continue from.
    fn substitute(&mut self, tokens: &[Token<'source>], index: usize) -> Option<(String, usize)> {
        let token = tokens.get(index).copied()?;
        match token.kind {
            Kind::Ident => self.substitute_ident(tokens, index, token),
            Kind::Punct if token.text == "." => {
                // `.s01` is an OpenCL swizzle; MSL spells only the x/y/z/w parts
                // of it, and a swizzle is glued to the `.` that introduces it.
                let next = tokens.get(index.checked_add(1)?).copied()?;
                if next.kind != Kind::Ident || next.start != token.end {
                    return None;
                }
                Some((format!(".{}", swizzle(next.text)?), index.saturating_add(2)))
            }
            Kind::Punct if token.text == "(" => {
                // OpenCL's cast constructor comes in two parts: `(float4)(a)`
                // is one functional cast, `float4(a)`, in MSL.
                let type_token = tokens.get(index.checked_add(1)?).copied()?;
                let close = tokens.get(index.checked_add(2)?).copied()?;
                let args = tokens.get(index.checked_add(3)?).copied()?;
                if type_token.kind == Kind::Ident
                    && type_bytes(type_token.text).is_some()
                    && close.text == ")"
                    && args.text == "("
                {
                    return Some((type_token.text.to_string(), index.saturating_add(3)));
                }
                None
            }
            _ => None,
        }
    }

    /// Identifiers: keywords, builtins, atomics, and calls into device functions.
    fn substitute_ident(
        &mut self,
        tokens: &[Token<'source>],
        index: usize,
        token: Token<'source>,
    ) -> Option<(String, usize)> {
        let text = token.text;
        if let Some(mapped) = keyword(text) {
            return Some((mapped.to_string(), index.saturating_add(1)));
        }
        if let Some((_, fence)) = FENCE_FLAGS.iter().find(|(opencl, _)| *opencl == text) {
            return Some(((*fence).to_string(), index.saturating_add(1)));
        }
        if (text == "barrier" || text == "work_group_barrier") && calls_next(tokens, index) {
            let (args, next) = call_span(tokens, index)?;
            let mut flags = String::new();
            self.rewrite(args, &mut flags);
            let flags = flags.trim();
            let flags = if flags.is_empty() || flags == "0" {
                "mem_flags::mem_none"
            } else {
                flags
            };
            return Some((format!("threadgroup_barrier({flags})"), next));
        }
        // A fence orders memory; it does not synchronise the threadgroup, so it
        // is a fence in Metal too.
        if matches!(
            text,
            "mem_fence" | "read_mem_fence" | "write_mem_fence" | "work_group_fence"
        ) && calls_next(tokens, index)
        {
            let (_, next) = call_span(tokens, index)?;
            return Some((
                "atomic_thread_fence(memory_order_seq_cst)".to_string(),
                next,
            ));
        }
        if CTX_BUILTINS.contains(&text) && calls_next(tokens, index) {
            return Some((format!("wie_cl.{text}"), index.saturating_add(1)));
        }
        if let Some((_, op)) = ATOMIC_OPS.iter().find(|(opencl, _)| *opencl == text)
            && calls_next(tokens, index)
        {
            self.helpers.insert(*op);
            return Some((format!("wie_cl_{text}"), index.saturating_add(1)));
        }
        if text == "mad" && calls_next(tokens, index) {
            return Some(("fma".to_string(), index.saturating_add(1)));
        }
        if let Some(rest) = text.strip_prefix("convert_")
            && type_bytes(rest).is_some()
            && calls_next(tokens, index)
        {
            return Some((rest.to_string(), index.saturating_add(1)));
        }
        if let Some(rest) = text.strip_prefix("as_")
            && type_bytes(rest).is_some()
            && calls_next(tokens, index)
        {
            return Some((format!("as_type<{rest}>"), index.saturating_add(1)));
        }
        if self.devices.iter().any(|device| device == text) && calls_next(tokens, index) {
            // Every device function takes the work-item struct first, so every
            // call has to pass it. `foo()` needs no separating comma.
            let open = index.saturating_add(1);
            let closes_immediately = tokens
                .get(open.saturating_add(1))
                .is_some_and(|token| token.text == ")");
            let separator = if closes_immediately { "" } else { ", " };
            return Some((format!("{text}(wie_cl{separator}"), index.saturating_add(2)));
        }
        None
    }

    /// One `__kernel` as an MSL `kernel void`, plus its parameter description.
    fn emit_kernel(
        &mut self,
        tokens: &[Token<'source>],
        shape: &FunctionShape,
    ) -> (String, Vec<ParamKind>) {
        let mut kinds = Vec::new();
        let mut params = Vec::new();
        let mut threadgroup = 0u32;
        for (index, range) in shape.params.iter().enumerate() {
            let slice = tokens.get(range.clone()).unwrap_or(&[]);
            let emission = emit_param(slice, index, threadgroup);
            if emission.kind == ParamKind::Local {
                threadgroup = threadgroup.saturating_add(1);
            }
            if let Some(text) = emission.text {
                params.push(text);
            }
            kinds.push(emission.kind);
        }
        let body = tokens.get(shape.body.clone()).unwrap_or(&[]);
        let uses_ctx = body_uses_ctx(body, &self.devices);
        let mut text = String::from("kernel void ");
        text.push_str(&shape.name);
        text.push('(');
        for (index, param) in params.iter().enumerate() {
            if index > 0 {
                text.push_str(", ");
            }
            text.push_str(param);
        }
        if !params.is_empty() {
            text.push_str(", ");
        }
        text.push_str(THREAD_PARAMS);
        text.push_str(") {");
        if uses_ctx {
            text.push_str(
                "\n    wie_cl_ctx wie_cl = { wie_gid, wie_lid, wie_grp, wie_lsize, wie_gsize };\n    ",
            );
        }
        self.rewrite(body, &mut text);
        text.push_str("\n}\n");
        (text, kinds)
    }

    /// One non-kernel function as an MSL `inline` function with the work-item
    /// struct as its first parameter.
    fn emit_device(&mut self, tokens: &[Token<'source>], shape: &FunctionShape) -> String {
        let mut prefix = String::new();
        self.rewrite(tokens.get(shape.prefix.clone()).unwrap_or(&[]), &mut prefix);
        // Qualifiers that only make sense for OpenCL's own linkage rules.
        let return_type = prefix
            .split_whitespace()
            .filter(|word| {
                !matches!(
                    *word,
                    "static"
                        | "inline"
                        | "extern"
                        | "__inline"
                        | "kernel"
                        | "__kernel"
                        | "constexpr"
                )
            })
            .collect::<Vec<_>>()
            .join(" ");
        let mut text = String::from("inline ");
        if !return_type.is_empty() {
            text.push_str(&return_type);
            text.push(' ');
        }
        text.push_str(&shape.name);
        text.push_str("(wie_cl_ctx wie_cl");
        for range in &shape.params {
            let slice = tokens.get(range.clone()).unwrap_or(&[]);
            if slice.is_empty() {
                continue;
            }
            text.push_str(", ");
            self.rewrite(slice, &mut text);
        }
        text.push_str(") {");
        self.rewrite(tokens.get(shape.body.clone()).unwrap_or(&[]), &mut text);
        text.push_str("\n}\n");
        text
    }
}

/// Translate one parameter into its MSL declaration and its [`ParamKind`].
fn emit_param(tokens: &[Token<'_>], index: usize, threadgroup: u32) -> ParamEmission {
    let unbound = ParamEmission {
        text: None,
        kind: ParamKind::Unbound,
    };
    // An empty list and a lone `void` both mean "no parameters".
    if tokens.is_empty() || (tokens.len() == 1 && tokens.first().is_some_and(|t| t.text == "void"))
    {
        return unbound;
    }
    let kept = strip_qualifiers(tokens);
    let identifiers = kept
        .iter()
        .filter(|token| token.kind == Kind::Ident)
        .copied()
        .collect::<Vec<_>>();
    if identifiers.is_empty() {
        return unbound;
    }
    // The declared name is the last identifier; C declarator syntax puts the
    // type before it. A single identifier is an unnamed parameter, which OpenCL
    // only allows for a prototype, so it is named positionally.
    let (name, type_tokens) = match identifiers.split_last() {
        Some((last, rest)) if !rest.is_empty() => (last.text.to_string(), rest.to_vec()),
        _ => (format!("arg{index}"), identifiers.clone()),
    };
    if type_tokens.iter().any(|token| {
        token.text.starts_with("image") || matches!(token.text, "sampler_t" | "event_t")
    }) {
        // A texture binding WIE cannot supply: leaving the parameter out keeps
        // the rest of the kernel compilable.
        return unbound;
    }
    let pointer =
        kept.iter().any(|token| token.text == "*") || kept.iter().any(|token| token.text == "[");
    // Read the address space from the parameter *as written*: the qualifiers are
    // exactly what `strip_qualifiers` removes, so `kept` no longer carries them,
    // and losing them would bind threadgroup memory as if it were a buffer.
    let address_space = tokens.iter().find_map(|token| match token.text {
        "__local" => Some("threadgroup"),
        "__constant" => Some("constant"),
        _ => None,
    });
    let type_text = type_tokens
        .iter()
        .map(|token| token.text)
        .collect::<Vec<_>>()
        .join(" ");
    let kind = if pointer {
        match address_space {
            Some("threadgroup") => ParamKind::Local,
            _ => ParamKind::Buffer,
        }
    } else {
        ParamKind::Value {
            bytes: type_tokens.last().and_then(|token| type_bytes(token.text)),
        }
    };
    let text = match (kind, address_space) {
        (ParamKind::Local, _) => {
            format!("threadgroup {type_text}* {name} [[threadgroup({threadgroup})]]")
        }
        (ParamKind::Buffer, Some("constant")) => {
            format!("constant {type_text}* {name} [[buffer({index})]]")
        }
        (ParamKind::Buffer, _) => format!("device {type_text}* {name} [[buffer({index})]]"),
        // A by-value argument is a `constant T&` binding: the one MSL shape
        // `setBytes:length:atIndex:` can fill. `const` on the pointee is implied.
        _ => {
            let type_text = type_tokens
                .iter()
                .filter(|token| token.text != "const")
                .map(|token| token.text)
                .collect::<Vec<_>>()
                .join(" ");
            format!("constant {type_text}& {name} [[buffer({index})]]")
        }
    };
    ParamEmission {
        text: Some(text),
        kind,
    }
}

/// Drop the address-space and access qualifiers MSL spells differently or not at
/// all, plus any `__attribute__((…))` group.
fn strip_qualifiers<'a>(tokens: &[Token<'a>]) -> Vec<Token<'a>> {
    const DROPPED: [&str; 7] = [
        "__global",
        "__local",
        "__constant",
        "__private",
        "restrict",
        "__restrict",
        "__restrict__",
    ];
    let mut kept = Vec::new();
    let mut index = 0usize;
    while let Some(token) = tokens.get(index).copied() {
        index += 1;
        if token.text == "__attribute__" {
            let mut depth = 0usize;
            let mut opened = false;
            while let Some(next) = tokens.get(index).copied() {
                index += 1;
                if next.text == "(" {
                    depth = depth.saturating_add(1);
                    opened = true;
                } else if next.text == ")" {
                    depth = depth.saturating_sub(1);
                }
                if opened && depth == 0 {
                    break;
                }
            }
            continue;
        }
        if DROPPED.contains(&token.text) {
            continue;
        }
        kept.push(token);
    }
    kept
}

/// Whether a kernel body has to build the work-item struct.
///
/// A body that never asks for its position and calls no device function does not
/// need it, and Metal warns about nothing it could otherwise avoid.
fn body_uses_ctx(tokens: &[Token<'_>], devices: &[String]) -> bool {
    tokens
        .windows(2)
        .any(|pair| match (pair.first(), pair.get(1)) {
            (Some(first), Some(second)) => {
                first.kind == Kind::Ident
                    && second.text == "("
                    && (CTX_BUILTINS.contains(&first.text)
                        || devices.iter().any(|device| device == first.text))
            }
            _ => false,
        })
}

// ── Vocabulary ──────────────────────────────────────────────────────────

/// The OpenCL C keywords MSL spells differently, or not at all.
fn keyword(text: &str) -> Option<&'static str> {
    Some(match text {
        "__kernel" => "",
        "__global" => "device",
        "__local" => "threadgroup",
        "__constant" => "constant",
        "__private" => "thread",
        "__read_only" | "__write_only" | "__read_write" => "",
        "restrict" | "__restrict" | "__restrict__" => "",
        _ => return None,
    })
}

/// Translate an OpenCL swizzle (`s0`, `s10`, …) into its x/y/z/w spelling.
fn swizzle(text: &str) -> Option<String> {
    let digits = text.strip_prefix('s')?;
    if digits.is_empty() {
        return None;
    }
    digits
        .chars()
        .map(|digit| match digit {
            '0' => Some('x'),
            '1' => Some('y'),
            '2' => Some('z'),
            '3' => Some('w'),
            _ => None,
        })
        .collect()
}

/// The scalar types WIE can size, with their byte width.
const SCALAR_TYPES: [(&str, u32); 16] = [
    ("char", 1),
    ("uchar", 1),
    ("short", 2),
    ("ushort", 2),
    ("int", 4),
    ("uint", 4),
    ("long", 8),
    ("ulong", 8),
    ("float", 4),
    ("half", 2),
    ("double", 8),
    ("bool", 1),
    ("size_t", 8),
    ("ptrdiff_t", 8),
    ("intptr_t", 8),
    ("uintptr_t", 8),
];

/// Bytes in one value of `name`, for a scalar or a vector of one.
///
/// `None` for a name this module does not know — a struct, or a guest typedef —
/// which only means its zero-fill size has to come from `clSetKernelArg`.
fn type_bytes(name: &str) -> Option<u32> {
    let lane_digits = name
        .len()
        .saturating_sub(name.trim_end_matches(|c: char| c.is_ascii_digit()).len());
    let (base, lanes) = name.split_at(name.len().saturating_sub(lane_digits));
    let lanes: u32 = if lanes.is_empty() {
        1
    } else {
        lanes.parse().ok()?
    };
    if !matches!(lanes, 1 | 2 | 3 | 4 | 8 | 16) {
        return None;
    }
    let width = SCALAR_TYPES
        .iter()
        .find(|(known, _)| *known == base)
        .map(|(_, width)| *width)?;
    width.checked_mul(lanes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The MSL text of one kernel, for assertions that name its signature.
    fn kernel_msl(source: &str) -> String {
        let translation = translate(source);
        translation
            .msl
            .split("kernel void ")
            .nth(1)
            .map(|tail| format!("kernel void {tail}"))
            .unwrap_or_default()
    }

    #[test]
    fn address_spaces_and_qualifiers_become_their_msl_spelling() {
        let msl = kernel_msl(
            "__kernel void k(__global float* out, __local float* tile, __constant int* n) {}",
        );
        assert!(msl.contains("device float* out [[buffer(0)]]"), "{msl}");
        assert!(
            msl.contains("threadgroup float* tile [[threadgroup(0)]]"),
            "{msl}"
        );
        assert!(msl.contains("constant int* n [[buffer(2)]]"), "{msl}");
    }

    #[test]
    fn a_value_parameter_is_a_constant_reference() {
        let msl = kernel_msl("__kernel void k(__global float* out, const int n) {}");
        assert!(
            msl.contains("constant int& n [[buffer(1)]]"),
            "a scalar argument is a constant reference: {msl}"
        );
        assert!(msl.contains("kernel void k("), "{msl}");
    }

    #[test]
    fn work_item_builtins_become_ctx_methods() {
        let msl = kernel_msl(
            "__kernel void k(__global int* out) {
                 int i = get_global_id(0) + get_local_id(1) + get_group_id(2);
                 out[i] = get_global_size(0) + get_local_size(1) + get_num_groups(0) + get_work_dim();
             }",
        );
        assert!(msl.contains("wie_cl.get_global_id(0)"), "{msl}");
        assert!(msl.contains("wie_cl.get_local_id(1)"), "{msl}");
        assert!(msl.contains("wie_cl.get_group_id(2)"), "{msl}");
        assert!(msl.contains("wie_cl.get_global_size(0)"), "{msl}");
        assert!(msl.contains("wie_cl.get_local_size(1)"), "{msl}");
        assert!(msl.contains("wie_cl.get_num_groups(0)"), "{msl}");
        assert!(msl.contains("wie_cl.get_work_dim()"), "{msl}");
        assert!(
            msl.contains(
                "wie_cl_ctx wie_cl = { wie_gid, wie_lid, wie_grp, wie_lsize, wie_gsize };"
            ),
            "the struct is built from the thread attributes: {msl}"
        );
        assert!(msl.contains("[[thread_position_in_grid]]"), "{msl}");
    }

    #[test]
    fn a_body_without_builtins_does_not_build_the_ctx() {
        let msl = kernel_msl("__kernel void k(__global float* out) { out[0] = 1.0f; }");
        assert!(!msl.contains("wie_cl_ctx wie_cl ="), "{msl}");
    }

    #[test]
    fn barriers_map_their_fence_flags() {
        let local = kernel_msl(
            "__kernel void k(__local float* tile) {
                 barrier(CLK_LOCAL_MEM_FENCE);
             }",
        );
        assert!(
            local.contains("threadgroup_barrier(mem_flags::mem_threadgroup)"),
            "{local}"
        );
        let both = kernel_msl(
            "__kernel void k(__global float* out) {
                 barrier(CLK_LOCAL_MEM_FENCE | CLK_GLOBAL_MEM_FENCE);
                 barrier(0);
             }",
        );
        assert!(
            both.contains(
                "threadgroup_barrier(mem_flags::mem_threadgroup | mem_flags::mem_device)"
            ),
            "{both}"
        );
        assert!(
            both.contains("threadgroup_barrier(mem_flags::mem_none)"),
            "{both}"
        );
    }

    #[test]
    fn a_fence_is_not_a_barrier() {
        let msl =
            kernel_msl("__kernel void k(__global int* out) { mem_fence(CLK_GLOBAL_MEM_FENCE); }");
        assert!(
            msl.contains("atomic_thread_fence(memory_order_seq_cst)"),
            "{msl}"
        );
        assert!(!msl.contains("threadgroup_barrier"), "{msl}");
    }

    #[test]
    fn math_builtins_keep_their_names_and_mad_becomes_fma() {
        let msl = kernel_msl(
            "__kernel void k(__global float* out, float x) {
                 out[0] = sqrt(x) + sin(x) + cos(x) + fabs(x) + fma(x, x, x) + mad(x, x, x);
                 out[1] = min(max(clamp(x, 0.0f, 1.0f), -1.0f), 2.0f);
             }",
        );
        for builtin in [
            "sqrt(", "sin(", "cos(", "fabs(", "fma(", "min(", "max(", "clamp(",
        ] {
            assert!(msl.contains(builtin), "{builtin} must survive: {msl}");
        }
        assert_eq!(msl.matches("fma(").count(), 2, "{msl}");
        assert!(!msl.contains("mad("), "{msl}");
    }

    #[test]
    fn atomics_become_overloads_and_only_the_used_ones_are_emitted() {
        let translation =
            translate("__kernel void k(__global int* counter) { atomic_add(counter, 1); }");
        assert!(
            translation.msl.contains("wie_cl_atomic_add(counter, 1)"),
            "{}",
            translation.msl
        );
        assert!(
            translation
                .msl
                .contains("inline int wie_cl_atomic_add(device int* p, int v)"),
            "the helper is emitted before the kernel"
        );
        assert!(
            !translation.msl.contains("wie_cl_atomic_max"),
            "unused overloads stay out"
        );
        let incremented = translate("__kernel void k(__global int* c) { atomic_inc(c); }");
        assert!(incremented.msl.contains("wie_cl_atomic_inc(c)"));
        assert!(
            incremented
                .msl
                .contains("inline int wie_cl_atomic_inc(device int* p)")
        );
    }

    #[test]
    fn vector_types_and_opencl_cast_constructors_translate() {
        let msl = kernel_msl(
            "__kernel void k(__global float4* out, float4 scale) {
                 float4 v = (float4)(1.0f);
                 out[0] = v * scale + (float4)(1.0f, 2.0f, 3.0f, 4.0f);
                 out[1] = convert_float4(1);
                 float2 pair = (float2)(1.0f, 2.0f);
                 out[2] = v.s01.xyxy + pair.xyxy.yx;
             }",
        );
        assert!(msl.contains("float4 v = float4(1.0f);"), "{msl}");
        assert!(msl.contains("float4(1.0f, 2.0f, 3.0f, 4.0f)"), "{msl}");
        assert!(msl.contains("float4(1)"), "convert_float4 is a cast: {msl}");
        assert!(msl.contains(".xy.xyxy"), "s01 is an xy swizzle: {msl}");
        assert!(msl.contains("float2(1.0f, 2.0f)"), "{msl}");
        assert!(
            msl.contains("constant float4& scale [[buffer(1)]]"),
            "{msl}"
        );
    }

    #[test]
    fn device_functions_take_the_work_item_struct() {
        let translation = translate(
            "inline float twice(__global const float* values, int i) {
                 return values[i] * 2.0f + get_global_id(0) * 0.0f;
             }
             __kernel void k(__global const float* values, __global float* out) {
                 out[get_global_id(0)] = twice(values, get_global_id(0));
             }",
        );
        assert!(
            translation.msl.contains(
                "inline float twice(wie_cl_ctx wie_cl, device const float* values, int i)"
            ),
            "{}",
            translation.msl
        );
        assert!(
            translation
                .msl
                .contains("twice(wie_cl, values, wie_cl.get_global_id(0))"),
            "{}",
            translation.msl
        );
        assert!(translation.signatures.contains_key("k"));
    }

    #[test]
    fn signatures_describe_every_parameter() {
        let translation = translate(
            "__kernel void k(__global float* out, __local float* tile, int n, float4 scale) {
                 tile[0] = out[0];
             }",
        );
        let signature = translation.signatures.get("k").cloned().unwrap_or_default();
        assert_eq!(
            signature,
            vec![
                ParamKind::Buffer,
                ParamKind::Local,
                ParamKind::Value { bytes: Some(4) },
                ParamKind::Value { bytes: Some(16) },
            ]
        );
    }

    #[test]
    fn threadgroup_indices_count_local_parameters_only() {
        let msl = kernel_msl(
            "__kernel void k(__global float* a, __local float* first, __local float* second,
                             __global float* b) {
                 first[0] = a[0];
                 second[1] = b[1];
             }",
        );
        assert!(msl.contains("[[threadgroup(0)]]"), "{msl}");
        assert!(msl.contains("[[threadgroup(1)]]"), "{msl}");
        assert!(msl.contains("device float* b [[buffer(3)]]"), "{msl}");
    }

    #[test]
    fn pragmas_are_dropped_and_preprocessor_lines_kept() {
        let translation = translate(
            "#pragma OPENCL EXTENSION cl_khr_fp64 : enable
             #define WIDTH 16
             __kernel void k(__global float* out) { out[0] = WIDTH; }",
        );
        assert!(!translation.msl.contains("#pragma"), "{}", translation.msl);
        assert!(
            translation.msl.contains("#define WIDTH 16"),
            "{}",
            translation.msl
        );
    }

    #[test]
    fn several_kernels_share_one_translation() {
        let translation = translate(
            "__kernel void first(__global float* out) { out[0] = 1.0f; }
             __kernel void second(__global float* out) { out[0] = 2.0f; }",
        );
        assert_eq!(translation.msl.matches("kernel void ").count(), 2);
        assert!(translation.signatures.contains_key("first"));
        assert!(translation.signatures.contains_key("second"));
    }

    #[test]
    fn a_struct_declaration_is_copied_through() {
        let translation = translate(
            "typedef struct { float x; float y; } pair_t;
             __kernel void k(__global float* out) { pair_t p; p.x = 1.0f; out[0] = p.x; }",
        );
        assert!(
            translation
                .msl
                .contains("typedef struct { float x; float y; } pair_t;")
        );
        assert!(translation.signatures.contains_key("k"));
    }

    #[test]
    fn only_referenced_helpers_reach_the_prelude() {
        let msl = translate("__kernel void k(__global float* out) { out[0] = 1.0f; }").msl;
        assert!(msl.starts_with("// Translated from OpenCL C by WIE."));
        assert!(msl.contains("struct wie_cl_ctx {"));
        assert!(!msl.contains("wie_cl_atomic_"), "{}", msl);
    }

    #[test]
    fn type_sizes_cover_scalars_and_vectors() {
        assert_eq!(type_bytes("float"), Some(4));
        assert_eq!(type_bytes("float4"), Some(16));
        assert_eq!(type_bytes("uchar16"), Some(16));
        assert_eq!(type_bytes("double"), Some(8));
        assert_eq!(type_bytes("pair_t"), None);
        assert_eq!(type_bytes("float5"), None);
    }

    #[test]
    fn swizzles_map_only_the_components_msl_has() {
        assert_eq!(swizzle("s0"), Some("x".to_string()));
        assert_eq!(swizzle("s321"), Some("wzy".to_string()));
        assert_eq!(swizzle("s4"), None);
        assert_eq!(swizzle("x"), None);
    }
}
