//! Running managed code: the host side of a [`wie_clr::ClrVm`] call.
//!
//! `mscoree.dll` has two ways to start managed execution — `_CorExeMain` (run
//! the main module's entry point) and `ICLRRuntimeHost::
//! ExecuteInDefaultAppDomain` (run one named method of one named assembly) —
//! and both need the same five steps before the IL can run:
//!
//! 1. read the image (from state, from guest memory, or from a file through the
//!    volume map),
//! 2. decode the entry point's signature, because `Main()` and `Main(string[])`
//!    take a different argument list and getting it wrong is not recoverable
//!    after the call,
//! 3. build the arguments the signature asks for — including splitting the
//!    guest's own command line into `string[]`,
//! 4. hand the image to a fresh [`wie_clr::ClrVm`] over
//!    [`super::bridge::WieHostBridge`], and
//! 5. turn the returned value into a process exit code.
//!
//! That is this module. `mscoree` owns the DLL surface; this owns the run.

use anyhow::{Context as _, Result};

use crate::HandlerContext;

use super::bridge::WieHostBridge;

/// Run `image`'s managed entry point inside a fresh [`wie_clr::ClrVm`].
///
/// A fresh VM per entry point is deliberate: one CLR instance owns one managed
/// heap for the life of the process, and `_CorExeMain` runs exactly once.
/// `ExecuteInDefaultAppDomain`, which may run many times, goes through
/// [`run_managed_method`] and keeps nothing between calls either, so a second
/// call cannot observe the first call's objects — that limit is stated there.
pub(crate) fn run_entry_point(
    ctx: &mut HandlerContext<'_>,
    name: &str,
    image: Vec<u8>,
) -> Result<u32> {
    let argument = entry_argument(&image)?;
    let args_text = command_line_arguments(ctx)?;
    let mut vm = wie_clr::ClrVm::new(WieHostBridge::from_context(ctx));
    let module = vm
        .load_module_bytes(name, image)
        .with_context(|| format!("{name}: not a loadable managed image"))?;
    let entry = vm
        .entry_point(module)?
        .with_context(|| format!("{name}: the CLR header declares no managed entry point"))?;
    let args = argument.materialize(&mut vm, &args_text)?;
    let result = vm.invoke_method(entry, &args)?;
    let code = exit_code_of(&result);
    tracing::debug!(
        module = name,
        entry = argument.describe(),
        code,
        "managed entry point returned"
    );
    Ok(code)
}

/// Run one named method of one named assembly, as
/// `ICLRRuntimeHost::ExecuteInDefaultAppDomain` does.
///
/// Each call builds its own VM: `wie-clr` has no shared-instance handle and the
/// CLR's own `AppDomain` isolation is not modelled, so a second call starts from
/// an empty heap and an empty module list. That is the honest shape of a
/// single-entry-point host — the method runs, its result comes back, its state
/// goes away.
pub(crate) fn run_managed_method(
    ctx: &mut HandlerContext<'_>,
    assembly: &[u8],
    assembly_name: &str,
    type_name: &str,
    method: &str,
    argument_text: &str,
) -> Result<u32> {
    let mut vm = wie_clr::ClrVm::new(WieHostBridge::from_context(ctx));
    let module = vm
        .load_module_bytes(assembly_name, assembly.to_vec())
        .with_context(|| format!("{assembly_name}: not a loadable managed image"))?;
    let argument = vm.allocate_string(argument_text);
    let result = vm.invoke(
        module,
        type_name,
        method,
        &[wie_clr::ClrValue::ObjectRef(argument)],
    )?;
    Ok(exit_code_of(&result))
}

/// The exit code an `int32`-returning method produced.
///
/// A `void` entry point (and any non-integer return) means 0, which is what the
/// CLR reports for `Main` that returns nothing.
fn exit_code_of(value: &wie_clr::ClrValue) -> u32 {
    match value {
        wie_clr::ClrValue::I4(code) => u32::from_ne_bytes(code.to_ne_bytes()),
        wie_clr::ClrValue::Bool(value) => u32::from(*value),
        _ => 0,
    }
}

/// What a `Main` takes, decided from its signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryArgumentKind {
    /// `Main()`.
    None,
    /// `Main(string[])`.
    StringArray,
}

impl EntryArgumentKind {
    /// Build the argument slice for one call.
    fn materialize(
        self,
        vm: &mut wie_clr::ClrVm<WieHostBridge<'_>>,
        args: &[String],
    ) -> Result<Vec<wie_clr::ClrValue>> {
        match self {
            Self::None => Ok(Vec::new()),
            Self::StringArray => {
                let mut elements = Vec::with_capacity(args.len());
                for text in args {
                    let string = vm.allocate_string(text.clone());
                    elements.push(wie_clr::ClrValue::ObjectRef(string));
                }
                let element = vm.type_id_for("System.String");
                let array = vm.heap_mut().allocate(wie_clr::ClrObject::Array {
                    element,
                    items: elements,
                });
                Ok(vec![wie_clr::ClrValue::ObjectRef(array)])
            }
        }
    }

    /// The CLR signature this kind corresponds to, for diagnostics.
    const fn describe(self) -> &'static str {
        match self {
            Self::None => "Main()",
            Self::StringArray => "Main(string[])",
        }
    }
}

/// Read the entry point's parameter list.
///
/// The signature is decoded rather than guessed, because `invoke_method`
/// requires the exact argument count: passing an empty array to `Main()` and
/// nothing to `Main(string[])` are both wrong, and neither is recoverable from
/// an error string after the fact.
fn entry_argument(image: &[u8]) -> Result<EntryArgumentKind> {
    let header = wie_pe::clr_header_from_bytes(image)
        .context("reading IMAGE_COR20_HEADER")?
        .context("the image has no CLR header")?;
    if !header.entry_point_is_token() {
        anyhow::bail!("the CLR header declares a native entry point (RVA), not managed code");
    }
    let token = header.entry_point_token;
    let table_id = u8::try_from(token >> 24).unwrap_or(0);
    if table_id != wie_clr::table::METHOD_DEF {
        anyhow::bail!("entry point token {token:#010x} is not a MethodDef token");
    }
    let row = token & 0x00FF_FFFF;
    let metadata = metadata_bytes(image, &header)?;
    let parsed = wie_clr::Metadata::parse(metadata).context("parsing CLI metadata")?;
    let method = parsed
        .method_def(row)
        .context("entry point MethodDef row")?;
    let signature = wie_clr::MethodSignature::parse(method.signature, &parsed)
        .context("decoding the entry point signature")?;
    let Some(first) = signature.params.first() else {
        return Ok(EntryArgumentKind::None);
    };
    // The parameter *type* is checked, not only the count: `Main(int)` has one
    // parameter too, and handing it an array would fail inside the VM with a
    // type error that names a slot rather than the entry point.
    let is_string_array = matches!(
        first,
        wie_clr::ClrType::SzArray(element) if **element == wie_clr::ClrType::String
    );
    if signature.params.len() == 1 && is_string_array {
        Ok(EntryArgumentKind::StringArray)
    } else {
        anyhow::bail!(
            "entry point {} takes {} parameter(s); only Main() and Main(string[]) are supported",
            method.name,
            signature.params.len()
        )
    }
}

/// The CLI metadata root of `image`.
/// The libraries a managed image (64-bit or any-processor) calls into, as its
/// metadata spells them.
pub fn called_libraries(image: &[u8]) -> Result<Vec<String>> {
    let header = wie_pe::clr_header_from_bytes(image)
        .context("reading IMAGE_COR20_HEADER")?
        .context("the image has no CLR header")?;
    let metadata = wie_clr::Metadata::parse(metadata_bytes(image, &header)?)
        .context("parsing CLI metadata")?;
    (1..=metadata.row_count(wie_clr::table::MODULE_REF))
        .map(|row| Ok(metadata.module_ref(row)?.name))
        .collect()
}

fn metadata_bytes<'a>(image: &'a [u8], header: &wie_pe::ClrHeader) -> Result<&'a [u8]> {
    let (rva, size) = header
        .metadata_range()
        .context("the CLR header has no metadata directory")?;
    let pe = wie_pe::PE::parse(image).context("reading PE headers")?;
    let offset = wie_pe::rva_to_file_offset(&pe, rva)?;
    let end = offset
        .checked_add(usize::try_from(size).unwrap_or(0))
        .context("metadata range overflow")?;
    image
        .get(offset..end)
        .context("metadata extends past the image")
}

/// The guest command line, split into the arguments `Main(string[])` receives.
///
/// The guest's own `GetCommandLineA` text is the source of truth — it is what
/// the loader put there — and the first token is the program path, which the
/// CLR does not hand to `Main`. Quoting follows the Windows rule the CRT uses:
/// a quoted run is one token, doubled quotes inside it are a literal quote.
fn command_line_arguments(ctx: &mut HandlerContext<'_>) -> Result<Vec<String>> {
    let pointer = ctx.environment.command_line_a_ptr;
    if pointer == 0 {
        return Ok(Vec::new());
    }
    let text = crate::guest_string::read_ansi_lossy(&mut *ctx.engine, pointer, MAX_COMMAND_LINE)?;
    let mut tokens = split_command_line(&text);
    if !tokens.is_empty() {
        tokens.remove(0);
    }
    Ok(tokens)
}

/// Upper bound on the guest command line (32,767 ANSI characters, the Win32
/// limit plus its terminator).
const MAX_COMMAND_LINE: usize = 0x8000;

/// Split a Windows command line into arguments.
fn split_command_line(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut started = false;
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '"' => {
                if quoted && chars.peek() == Some(&'"') {
                    current.push('"');
                    let _ = chars.next();
                } else {
                    quoted = !quoted;
                }
                started = true;
            }
            ' ' | '\t' if !quoted => {
                if started {
                    tokens.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            other => {
                current.push(other);
                started = true;
            }
        }
    }
    if started {
        tokens.push(current);
    }
    tokens
}
