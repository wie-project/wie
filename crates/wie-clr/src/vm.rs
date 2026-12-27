//! The CIL execution engine: modules, call frames, and call resolution.
//!
//! [`ClrVm`] owns the managed heap, a stack of call frames, one flat slot arena
//! holding every live frame's locals and arguments, and an address table that
//! gives every managed pointer a name. A managed pointer (`ldloca`, `ldarga`,
//! `ldflda`, `ldelema`, `unbox`) is an index into that address table, which is
//! why `ldind`/`stind` need no raw addresses and the crate stays `unsafe`-free.
//!
//! Execution is an explicit loop over frames ([`crate::dispatch`]), never host
//! recursion, so a guest call depth cannot overflow the host stack. A nested
//! loop (`run_from`) exists for the one construct that runs *inside* an
//! instruction: a type's `.cctor`, which must complete before the field or call
//! that triggered it continues.
//!
//! # Where the CLR semantics live
//!
//! | concern | module |
//! |---|---|
//! | type identity, base chains, vtables, layouts, generics | [`crate::typesystem`] |
//! | `AssemblyRef`/`TypeRef`/`MemberRef` and `MethodSpec` resolution | [`crate::resolve`] |
//! | static fields, `.cctor`, `FieldRVA` seed data | [`crate::statics`] |
//! | instruction semantics | [`crate::exec`], [`crate::objects`], [`crate::exceptions`] |
//! | delegates and their invocation lists | [`crate::delegates`] |
//! | the built-in `System.*` surface | [`crate::intrinsics`] |

use std::rc::Rc;

use foldhash::HashMap;

use crate::cil::{MethodBody, Operand};
use crate::error::{ClrError, ClrResult};
use crate::heap::{ClrObject, GcHeap, GcId, GcStats};
use crate::metadata::{Metadata, table};
use crate::types::{Addr, ClrType, ClrValue, LocalVarSig, MethodSignature, StaticKey, TypeId};
use crate::typesystem::{InitState, TypeRegistry};

/// Services the CLR needs from the Windows side of the emulator.
///
/// Implemented by `wie-winapi`; `wie-clr` never depends on it, which keeps the
/// dependency arrow pointing one way (see `scripts/check.sh`). Every method that
/// is not obviously needed by pure managed code has a default, so a test bridge
/// implements three methods and a real one overrides what it can serve.
pub trait HostBridge {
    /// Call an unmanaged function (`kernel32.dll!GetTickCount`, ...).
    fn invoke_pinvoke(&mut self, dll: &str, func: &str, args: &[ClrValue]) -> ClrResult<ClrValue>;

    /// Write to the guest console (`System.Console.Write*`).
    fn write_console(&mut self, text: &str);

    /// Load an assembly by name; `None` when the host cannot find it.
    fn load_assembly(&mut self, name: &str) -> Option<Vec<u8>>;

    /// Read a file for `System.IO`.
    ///
    /// `None` is "no such file, or the host cannot reach it": `System.IO` turns
    /// that into a `FileNotFoundException`, which is what a guest can handle.
    fn read_file(&mut self, path: &str) -> Option<Vec<u8>> {
        let _ = path;
        None
    }

    /// Write a file for `System.IO`; `false` when the host cannot.
    fn write_file(&mut self, path: &str, bytes: &[u8]) -> bool {
        let _ = (path, bytes);
        false
    }

    /// Whether a file exists, for `System.IO.File.Exists`.
    fn file_exists(&mut self, path: &str) -> bool {
        let _ = path;
        false
    }

    /// The guest's current directory, for `System.IO.Directory`.
    fn current_directory(&mut self) -> Option<String> {
        None
    }

    /// One environment variable, for `System.Environment.GetEnvironmentVariable`.
    fn environment_variable(&mut self, name: &str) -> Option<String> {
        let _ = name;
        None
    }
}

/// A [`HostBridge`] that satisfies nothing: P/Invoke fails, console writes are
/// dropped, and no assembly resolves. Enough for pure managed code and tests.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NullHost;

impl HostBridge for NullHost {
    fn invoke_pinvoke(&mut self, dll: &str, func: &str, _args: &[ClrValue]) -> ClrResult<ClrValue> {
        Err(ClrError::host(format!("{dll}!{func} cannot be resolved")))
    }

    fn write_console(&mut self, _text: &str) {}

    fn load_assembly(&mut self, _name: &str) -> Option<Vec<u8>> {
        None
    }
}

/// A loaded module (one managed PE image).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ModuleHandle(pub usize);

/// A method: which module, which one-based `MethodDef` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MethodHandle {
    /// Index into the VM's module list.
    pub module: usize,
    /// `MethodDef` row.
    pub row: u32,
}

/// One section of a loaded image, kept for RVA → file offset mapping.
#[derive(Debug, Clone, Copy)]
struct SectionMap {
    virtual_address: u32,
    virtual_size: u32,
    pointer_to_raw_data: u32,
    size_of_raw_data: u32,
}

/// A loaded module's bytes plus the location of its metadata.
#[derive(Debug, Clone)]
pub(crate) struct LoadedModule {
    name: String,
    assembly_name: String,
    bytes: Vec<u8>,
    metadata_offset: usize,
    metadata_size: usize,
    sections: Vec<SectionMap>,
}

impl LoadedModule {
    pub(crate) fn metadata(&self) -> ClrResult<Metadata<'_>> {
        let end = self
            .metadata_offset
            .checked_add(self.metadata_size)
            .ok_or_else(|| ClrError::metadata("metadata range overflow"))?;
        let slice = self.bytes.get(self.metadata_offset..end).ok_or_else(|| {
            ClrError::metadata(format!("{}: metadata runs past the image", self.name))
        })?;
        Metadata::parse(slice)
    }

    /// The module's own name (`test.exe`).
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// The assembly name the module declares, or its file name.
    pub(crate) fn assembly_name(&self) -> &str {
        &self.assembly_name
    }

    pub(crate) fn rva_to_offset(&self, rva: u32) -> ClrResult<usize> {
        map_rva(&self.sections, rva).ok_or_else(|| {
            ClrError::metadata(format!(
                "{}: RVA {rva:#010x} is not inside any section",
                self.name
            ))
        })
    }

    fn method_body(&self, rva: u32) -> ClrResult<MethodBody> {
        let offset = self.rva_to_offset(rva)?;
        let tail = self.bytes.get(offset..).ok_or_else(|| {
            ClrError::cil(format!("{}: method body is past the image", self.name))
        })?;
        MethodBody::parse(tail)
    }

    /// `len` bytes of image data at `rva` (`FieldRVA` seed data).
    pub(crate) fn data_at(&self, rva: u32, len: usize) -> ClrResult<&[u8]> {
        let offset = self.rva_to_offset(rva)?;
        let end = offset
            .checked_add(len)
            .ok_or_else(|| ClrError::metadata("field data range overflow"))?;
        self.bytes.get(offset..end).ok_or_else(|| {
            ClrError::metadata(format!(
                "{}: {len} bytes at RVA {rva:#010x} run past the image",
                self.name
            ))
        })
    }
}

/// Map an RVA through the section table, using `wie_pe`'s rule: the mapped
/// extent is `max(VirtualSize, SizeOfRawData)`.
fn map_rva(sections: &[SectionMap], rva: u32) -> Option<usize> {
    for section in sections {
        let Some(delta) = rva.checked_sub(section.virtual_address) else {
            continue;
        };
        if delta >= section.virtual_size.max(section.size_of_raw_data) {
            continue;
        }
        return usize::try_from(section.pointer_to_raw_data.checked_add(delta)?).ok();
    }
    None
}

/// A pre-resolved call: the method, its instantiated signature, and the generic
/// arguments its body runs with.
///
/// One struct serves all three call flavours so that the dispatcher, the frame
/// bookkeeping and the intrinsics agree about what is being called: a
/// `MethodSpec`'s instantiation is visible to the callee, and an intrinsic sees
/// the *constructed* type name (`List<int32>`, not `List`1`).
#[derive(Debug, Clone)]
pub(crate) struct CallSite {
    /// The `MethodDef` that will execute, when there is one.
    pub(crate) handle: Option<MethodHandle>,
    /// The declaring type's instantiated name.
    pub(crate) type_name: String,
    /// The declaring type, when it is a registered type.
    pub(crate) type_id: Option<TypeId>,
    /// The method name.
    pub(crate) method: String,
    /// The signature, with the type's and the method's arguments substituted.
    pub(crate) signature: MethodSignature,
    /// Reified type arguments of the declaring type.
    pub(crate) type_args: Vec<TypeId>,
    /// Reified type arguments of the method itself.
    pub(crate) method_args: Vec<TypeId>,
}

impl CallSite {
    /// Whether the called method returns anything.
    pub(crate) fn returns_value(&self) -> bool {
        self.signature.ret != ClrType::Void
    }

    /// How many arguments the call consumes (`this` included).
    pub(crate) fn arg_count(&self) -> usize {
        self.signature.params.len() + usize::from(self.signature.has_this)
    }
}

/// What a call token resolved to.
#[derive(Debug, Clone)]
pub(crate) enum CallTarget {
    /// A CIL method in a loaded module.
    Method(CallSite),
    /// A P/Invoke into an unmanaged DLL.
    PInvoke {
        /// DLL name as the metadata spells it.
        dll: String,
        /// Entry point name (or `#ordinal`).
        func: String,
        /// The call it implements.
        site: CallSite,
    },
    /// A CLR intrinsic implemented in Rust (`System.Console::WriteLine`).
    Intrinsic(CallSite),
}

impl CallTarget {
    /// The site this target describes.
    pub(crate) fn site(&self) -> &CallSite {
        match self {
            Self::Method(site) | Self::Intrinsic(site) => site,
            Self::PInvoke { site, .. } => site,
        }
    }
}

/// What the caller should do with a frame's result when it returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReturnAction {
    /// Push a copy of the value now in this slot (`newobj` on a struct, whose
    /// constructor writes into a slot the caller owns).
    CopySlot(usize),
    /// Put the returned value in [`ClrVm::return_value`] instead of on the
    /// caller's stack, which is how a nested run (a delegate's invocation list)
    /// collects each call's result.
    Capture,
}

/// The exception filter currently running in a frame.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FilterState {
    /// The exception being filtered.
    pub(crate) exception: GcId,
    /// The clause whose filter is running.
    pub(crate) clause: usize,
}

/// One call frame.
///
/// Exception handlers are entered by moving `ip` inside the same frame — the
/// handler is code in the same method body — so a frame never has to remember a
/// "handler mode". What it does remember is where to resume after a `finally`
/// (`resume_ip`) and, when that `finally` is running because an exception is
/// unwinding, which exception to keep unwinding (`unwinding`).
#[derive(Debug)]
pub(crate) struct Frame {
    pub(crate) method: MethodHandle,
    pub(crate) body: Rc<MethodBody>,
    pub(crate) ip: usize,
    pub(crate) last_offset: u32,
    pub(crate) stack: Vec<ClrValue>,
    pub(crate) slot_base: usize,
    pub(crate) addr_base: usize,
    pub(crate) local_count: usize,
    pub(crate) arg_count: usize,
    pub(crate) returns_void: bool,
    /// Whether the callee's result is dropped instead of pushed (`newobj` runs a
    /// constructor whose object it already pushed).
    pub(crate) discard_return: bool,
    /// Instruction index to jump to when the running `finally` ends.
    pub(crate) resume_ip: Option<usize>,
    /// The exception still unwinding once the running `finally` ends.
    pub(crate) unwinding: Option<GcId>,
    /// Clause indices whose `finally` already ran, so it cannot run twice.
    pub(crate) finished_finallys: Vec<usize>,
    /// The `constrained.` prefix's type token, consumed by the next call.
    pub(crate) constrained: Option<u32>,
    /// Whether the next call is a `tail.` call.
    pub(crate) tail: bool,
    /// The exception filter running in this frame, if any.
    pub(crate) filter: Option<FilterState>,
    /// Reified type arguments of the executing method's declaring type.
    pub(crate) type_args: Vec<TypeId>,
    /// Reified type arguments of the executing method.
    pub(crate) method_args: Vec<TypeId>,
    /// The exception the innermost `catch` handler is handling (`rethrow`).
    pub(crate) handler_exception: Option<GcId>,
    /// The instantiated type that declares the executing method.
    pub(crate) owner: Option<TypeId>,
    /// What the caller does with this frame's result.
    pub(crate) on_return: Option<ReturnAction>,
}

/// An internal step failure: a managed exception or a runtime error.
pub(crate) enum Control {
    Guest(GcId),
    Error(ClrError),
}

impl From<ClrError> for Control {
    fn from(error: ClrError) -> Self {
        Self::Error(error)
    }
}

impl Control {
    /// A stack-shaped runtime error.
    pub(crate) fn stack(message: impl Into<String>) -> Self {
        Self::Error(ClrError::Stack(message.into()))
    }
}

/// Maximum call depth before the VM reports an overflow.
pub(crate) const MAX_FRAMES: usize = 4096;

/// The CLR virtual machine.
#[derive(Debug)]
pub struct ClrVm<H: HostBridge> {
    pub(crate) heap: GcHeap,
    pub(crate) host: H,
    pub(crate) modules: Vec<LoadedModule>,
    bodies: HashMap<(usize, u32), Rc<MethodBody>>,
    /// Type identities, base chains, vtables and layouts.
    pub(crate) types: TypeRegistry,
    /// The address table managed pointers index.
    pub(crate) addrs: Vec<Addr>,
    /// Static field storage, keyed by declaring type instance and field row.
    pub(crate) statics: HashMap<StaticKey, ClrValue>,
    /// `FieldRVA` seed data, keyed by `(module, field row)`.
    pub(crate) rva_data: HashMap<(usize, u32), Vec<u8>>,
    /// Which types have run their `.cctor`.
    pub(crate) initialized: HashMap<TypeId, InitState>,
    /// Assembly simple name → loaded module (`None` once a load failed).
    pub(crate) assembly_cache: HashMap<String, Option<usize>>,
    /// `(module, TypeRef row)` → the resolved type.
    pub(crate) type_ref_cache: HashMap<(usize, u32), TypeId>,
    pub(crate) frames: Vec<Frame>,
    pub(crate) slots: Vec<ClrValue>,
    pub(crate) return_value: Option<ClrValue>,
    pub(crate) current_exception: Option<GcId>,
    /// Where the next exception search resumes inside the current frame.
    pub(crate) exception_cursor: usize,
    /// An exception an intrinsic raised, turned into an unwind by the caller.
    pub(crate) pending_exception: Option<GcId>,
    /// The frame count a nested run must not unwind below.
    pub(crate) unwind_floor: usize,
}

impl<H: HostBridge> ClrVm<H> {
    /// A VM with an empty heap and no modules.
    pub fn new(host: H) -> Self {
        Self {
            heap: GcHeap::new(),
            host,
            modules: Vec::new(),
            bodies: HashMap::default(),
            types: TypeRegistry::new(),
            addrs: Vec::new(),
            statics: HashMap::default(),
            rva_data: HashMap::default(),
            initialized: HashMap::default(),
            assembly_cache: HashMap::default(),
            type_ref_cache: HashMap::default(),
            frames: Vec::new(),
            slots: Vec::new(),
            return_value: None,
            current_exception: None,
            exception_cursor: 0,
            pending_exception: None,
            unwind_floor: 0,
        }
    }

    /// The managed heap.
    #[must_use]
    pub fn heap(&self) -> &GcHeap {
        &self.heap
    }

    /// The managed heap, mutably.
    pub fn heap_mut(&mut self) -> &mut GcHeap {
        &mut self.heap
    }

    /// The host bridge.
    #[must_use]
    pub fn host(&self) -> &H {
        &self.host
    }

    /// The host bridge, mutably.
    pub fn host_mut(&mut self) -> &mut H {
        &mut self.host
    }

    /// How many call frames are live (0 between guest calls).
    #[must_use]
    pub fn frame_depth(&self) -> usize {
        self.frames.len()
    }

    /// Number of loaded modules.
    #[must_use]
    pub fn module_count(&self) -> usize {
        self.modules.len()
    }

    /// A loaded module's name.
    #[must_use]
    pub fn module_name(&self, module: ModuleHandle) -> Option<&str> {
        self.modules.get(module.0).map(|loaded| loaded.name())
    }

    /// Register (or look up) a runtime type by name.
    pub fn type_id_for(&mut self, full_name: &str) -> TypeId {
        self.types.id_for_name(full_name)
    }

    /// The name of a registered type.
    #[must_use]
    pub fn type_name(&self, id: TypeId) -> Option<&str> {
        self.types.name_of(id)
    }

    /// Allocate a managed string.
    pub fn allocate_string(&mut self, text: impl Into<String>) -> GcId {
        self.heap.allocate(ClrObject::String(text.into()))
    }

    /// The text of a managed string.
    #[must_use]
    pub fn string_value(&self, id: GcId) -> Option<&str> {
        self.heap.try_get(id)?.as_str()
    }

    /// Load a managed PE image (a .NET assembly) from memory.
    pub fn load_module_bytes(&mut self, name: &str, bytes: Vec<u8>) -> ClrResult<ModuleHandle> {
        let (metadata_offset, metadata_size, sections, entry, assembly_name) = {
            let image = wie_pe::PeImage::parse(&bytes)
                .map_err(|error| ClrError::metadata(format!("{name}: not a PE image ({error})")))?;
            let header = image.clr_header().ok_or_else(|| {
                ClrError::metadata(format!(
                    "{name}: no IMAGE_COR20_HEADER (not a .NET assembly)"
                ))
            })?;
            let (metadata_rva, metadata_size) = header.metadata_range().ok_or_else(|| {
                ClrError::metadata(format!("{name}: CLR header has no metadata directory"))
            })?;
            let plan = wie_pe::pe_map_plan_from_bytes(&bytes).map_err(|error| {
                ClrError::metadata(format!("{name}: failed to map sections ({error})"))
            })?;
            let sections: Vec<SectionMap> = plan
                .sections
                .iter()
                .map(|section| SectionMap {
                    virtual_address: section.va,
                    virtual_size: section.virtual_size,
                    pointer_to_raw_data: section.pointer_to_raw_data,
                    size_of_raw_data: section.size_of_raw_data,
                })
                .collect();
            let metadata_offset = map_rva(&sections, metadata_rva).ok_or_else(|| {
                ClrError::metadata(format!(
                    "{name}: metadata RVA {metadata_rva:#010x} is outside every section"
                ))
            })?;
            let entry = if header.entry_point_is_token() {
                Some(header.entry_point_token)
            } else {
                None
            };
            (
                metadata_offset,
                usize::try_from(metadata_size).unwrap_or(0),
                sections,
                entry,
                name.to_owned(),
            )
        };

        let mut module = LoadedModule {
            name: name.to_owned(),
            assembly_name,
            bytes,
            metadata_offset,
            metadata_size,
            sections,
        };
        // Parse eagerly: a malformed image must fail at load, not at first call.
        if let Ok(metadata) = module.metadata()
            && let Ok(Some(assembly)) = metadata.assembly()
        {
            module.assembly_name = assembly.name;
        }
        module.metadata()?;
        self.modules.push(module);
        // A new module can define a type every cache already said was missing.
        self.invalidate_resolution_caches();
        tracing::debug!(module = name, ?entry, "loaded .NET assembly");
        Ok(ModuleHandle(self.modules.len() - 1))
    }

    /// Forget the negative caches a new module invalidates.
    fn invalidate_resolution_caches(&mut self) {
        self.types.clear_definitions();
        self.assembly_cache.clear();
        self.type_ref_cache.clear();
    }

    /// Ask the host for an assembly by name and load it.
    pub fn load_assembly(&mut self, name: &str) -> ClrResult<Option<ModuleHandle>> {
        let Some(bytes) = self.host.load_assembly(name) else {
            return Ok(None);
        };
        self.load_module_bytes(name, bytes).map(Some)
    }

    /// Invoke a method by type and method name.
    ///
    /// `args` must match the method's parameters (`this` first for an instance
    /// method).
    pub fn invoke(
        &mut self,
        module: ModuleHandle,
        type_name: &str,
        method: &str,
        args: &[ClrValue],
    ) -> ClrResult<ClrValue> {
        let type_id = self.resolve_type_by_name(module.0, type_name)?;
        let site = self.site_for_named_method(type_id, method, args.len())?;
        self.invoke_site(site, args)
    }

    /// Invoke a method by handle.
    pub fn invoke_method(
        &mut self,
        method: MethodHandle,
        args: &[ClrValue],
    ) -> ClrResult<ClrValue> {
        let site = self.site_for_handle(method)?;
        self.invoke_site(site, args)
    }

    /// Invoke a resolved call site with ready-made arguments.
    pub(crate) fn invoke_site(&mut self, site: CallSite, args: &[ClrValue]) -> ClrResult<ClrValue> {
        if !self.frames.is_empty() {
            return Err(ClrError::stack(
                "invoke called while a guest call is in progress",
            ));
        }
        let expected = site.arg_count();
        if args.len() != expected {
            return Err(ClrError::type_error(format!(
                "method takes {expected} arguments, {} given",
                args.len()
            )));
        }
        let handle = site
            .handle
            .ok_or_else(|| ClrError::not_found(format!("{}::{}", site.type_name, site.method)))?;
        let rva = {
            let loaded = self.module(handle.module)?;
            let metadata = loaded.metadata()?;
            metadata.method_def(handle.row)?.rva
        };
        if rva == 0 {
            let target =
                self.resolve_method_def(handle.module, handle.row, site.type_id, Vec::new())?;
            let value = self.invoke_leaf(target, args.to_vec());
            // There is no guest frame left to unwind into: report the exception
            // the intrinsic raised rather than its placeholder result.
            if let Some(exception) = self.take_pending_exception() {
                return Err(ClrError::UnhandledException(
                    self.describe_exception(exception)?,
                ));
            }
            return value;
        }
        self.ensure_type_initialized(site.type_id)
            .map_err(control_to_error)?;
        self.push_frame(site, args.to_vec(), false)?;
        let value = self.run()?;
        if let Some(exception) = self.take_pending_exception() {
            return Err(ClrError::UnhandledException(
                self.describe_exception(exception)?,
            ));
        }
        Ok(value)
    }

    /// The CLR entry point of an image, when it declares a managed one.
    pub fn entry_point(&mut self, module: ModuleHandle) -> ClrResult<Option<MethodHandle>> {
        let loaded = self.module(module.0)?;
        let image = wie_pe::PeImage::parse(&loaded.bytes)
            .map_err(|error| ClrError::metadata(format!("failed to re-parse image: {error}")))?;
        let Some(header) = image.clr_header() else {
            return Ok(None);
        };
        if !header.entry_point_is_token() {
            return Ok(None);
        }
        let token = header.entry_point_token;
        if token >> 24 != u32::from(table::METHOD_DEF) {
            return Ok(None);
        }
        Ok(Some(MethodHandle {
            module: module.0,
            row: token & 0x00FF_FFFF,
        }))
    }

    /// The managed call stack, innermost last, as `Type::Method` names.
    ///
    /// A diagnostic for the host: an error raised deep inside a guest call is
    /// only actionable with the frames that led to it.
    #[must_use]
    pub fn stack_trace(&self) -> Vec<String> {
        let mut frames = Vec::with_capacity(self.frames.len());
        for frame in &self.frames {
            let name = self
                .modules
                .get(frame.method.module)
                .and_then(|loaded| loaded.metadata().ok())
                .and_then(|metadata| {
                    metadata
                        .method_def(frame.method.row)
                        .ok()
                        .map(|method| method.name.clone())
                })
                .unwrap_or_else(|| format!("row {}", frame.method.row));
            let owner = self
                .types
                .name_of(frame.owner.unwrap_or(TypeId(0)))
                .unwrap_or("?")
                .to_owned();
            frames.push(format!("{owner}::{name}"));
        }
        frames
    }

    /// Collect unreachable managed objects.
    pub fn collect_garbage(&mut self) -> GcStats {
        let mut roots = self.slots.clone();
        roots.extend(self.statics.values().cloned());
        for frame in &self.frames {
            roots.extend(frame.stack.iter().cloned());
        }
        if let Some(value) = &self.return_value {
            roots.push(value.clone());
        }
        if let Some(exception) = self.current_exception {
            roots.push(ClrValue::ObjectRef(exception));
        }
        self.heap.collect(&roots)
    }

    // ── module and metadata helpers ──────────────────────────────────────────

    pub(crate) fn module(&self, index: usize) -> ClrResult<&LoadedModule> {
        self.modules
            .get(index)
            .ok_or_else(|| ClrError::not_found(format!("module {index} is not loaded")))
    }

    pub(crate) fn current_module(&self) -> ClrResult<usize> {
        self.frames
            .last()
            .map(|frame| frame.method.module)
            .ok_or_else(|| ClrError::Stack("no frame is executing".to_owned()))
    }

    /// The metadata root of one module.
    pub(crate) fn metadata(&self, module: usize) -> ClrResult<Metadata<'_>> {
        self.module(module)?.metadata()
    }

    pub(crate) fn method_signature(&self, method: MethodHandle) -> ClrResult<MethodSignature> {
        let metadata = self.metadata(method.module)?;
        let definition = metadata.method_def(method.row)?;
        MethodSignature::parse(definition.signature, &metadata)
    }

    /// Decode a method body once and cache it.
    pub(crate) fn method_body(
        &mut self,
        method: MethodHandle,
        rva: u32,
    ) -> ClrResult<Rc<MethodBody>> {
        let key = (method.module, method.row);
        if let Some(body) = self.bodies.get(&key) {
            return Ok(body.clone());
        }
        let body = Rc::new(self.module(method.module)?.method_body(rva)?);
        self.bodies.insert(key, body.clone());
        Ok(body)
    }

    /// The type that declares a `MethodDef` row.
    pub(crate) fn method_owner(&self, module: usize, row: u32) -> ClrResult<String> {
        let metadata = self.metadata(module)?;
        for type_def in 1..=metadata.row_count(table::TYPE_DEF) {
            let (start, end) = metadata.method_range(type_def)?;
            if row >= start && row < end {
                return metadata.type_def_full_name(type_def);
            }
        }
        Err(ClrError::not_found(format!(
            "method row {row} has no declaring type"
        )))
    }

    /// Pop a signature's arguments off the current frame's stack, in order.
    pub(crate) fn pop_args(&mut self, signature: &MethodSignature) -> ClrResult<Vec<ClrValue>> {
        let total = signature.params.len() + usize::from(signature.has_this);
        let mut args = vec![ClrValue::Null; total];
        for index in (0..total).rev() {
            let value = self.pop()?;
            if let Some(slot) = args.get_mut(index) {
                *slot = value;
            }
        }
        Ok(args)
    }

    /// Execute a target that has no CIL body of its own.
    ///
    /// An intrinsic that fails parks a managed exception rather than returning
    /// one, and this leaves it parked: the caller decides whether it can turn
    /// that into an unwind (`calli` can, a host entry point can only report
    /// it), so dropping it here would lose a guest's exception.
    pub(crate) fn invoke_leaf(
        &mut self,
        target: CallTarget,
        args: Vec<ClrValue>,
    ) -> ClrResult<ClrValue> {
        match target {
            CallTarget::PInvoke { dll, func, .. } => self.host.invoke_pinvoke(&dll, &func, &args),
            CallTarget::Intrinsic(site) => {
                let value = crate::intrinsics::dispatch(self, &site, &args)?;
                value.ok_or_else(|| {
                    ClrError::not_found(format!(
                        "no intrinsic for {}::{}",
                        site.type_name, site.method
                    ))
                })
            }
            CallTarget::Method(site) => {
                self.push_frame(site, args, false)?;
                self.run()
            }
        }
    }

    // ── frame management ─────────────────────────────────────────────────────

    pub(crate) fn push_frame(
        &mut self,
        site: CallSite,
        args: Vec<ClrValue>,
        discard_return: bool,
    ) -> ClrResult<()> {
        self.push_frame_with(site, args, discard_return, None)
    }

    /// Push a frame, also recording what the caller does with its result.
    pub(crate) fn push_frame_with(
        &mut self,
        site: CallSite,
        args: Vec<ClrValue>,
        discard_return: bool,
        on_return: Option<ReturnAction>,
    ) -> ClrResult<()> {
        if self.frames.len() >= MAX_FRAMES {
            return Err(ClrError::stack(format!(
                "call depth {} exceeds {MAX_FRAMES}",
                self.frames.len()
            )));
        }
        let handle = site
            .handle
            .ok_or_else(|| ClrError::not_found(format!("{}::{}", site.type_name, site.method)))?;
        let rva = {
            let metadata = self.metadata(handle.module)?;
            metadata.method_def(handle.row)?.rva
        };
        if rva == 0 {
            return Err(ClrError::not_found(format!(
                "method `{}` has no body",
                site.method
            )));
        }
        let body = self.method_body(handle, rva)?;
        let defaults = self.local_defaults(handle.module, &body, &site)?;

        let local_count = defaults.len();
        let slot_base = self.slots.len();
        let addr_base = self.addrs.len();
        self.slots.extend(defaults);
        self.slots.extend(args.iter().cloned());
        let arg_count = args.len();
        let returns_void = site.signature.ret == ClrType::Void;

        self.frames.push(Frame {
            method: handle,
            body,
            ip: 0,
            last_offset: 0,
            stack: Vec::new(),
            slot_base,
            addr_base,
            local_count,
            arg_count,
            returns_void,
            discard_return,
            resume_ip: None,
            unwinding: None,
            finished_finallys: Vec::new(),
            constrained: None,
            tail: false,
            filter: None,
            type_args: site.type_args,
            method_args: site.method_args,
            handler_exception: None,
            owner: site.type_id,
            on_return,
        });
        Ok(())
    }

    pub(crate) fn pop_frame(&mut self) -> Option<Frame> {
        let frame = self.frames.pop()?;
        self.slots.truncate(frame.slot_base);
        self.addrs.truncate(frame.addr_base);
        Some(frame)
    }

    pub(crate) fn frame(&self) -> ClrResult<&Frame> {
        self.frames
            .last()
            .ok_or_else(|| ClrError::Stack("no frame is executing".to_owned()))
    }

    pub(crate) fn frame_mut(&mut self) -> Result<&mut Frame, Control> {
        self.frames
            .last_mut()
            .ok_or_else(|| Control::stack("no frame is executing"))
    }

    pub(crate) fn pop(&mut self) -> ClrResult<ClrValue> {
        self.frames
            .last_mut()
            .ok_or_else(|| ClrError::Stack("no frame is executing".to_owned()))?
            .stack
            .pop()
            .ok_or_else(|| ClrError::Stack("evaluation stack underflow".to_owned()))
    }

    pub(crate) fn push(&mut self, value: ClrValue) -> ClrResult<()> {
        self.frames
            .last_mut()
            .ok_or_else(|| ClrError::Stack("no frame is executing".to_owned()))?
            .stack
            .push(value);
        Ok(())
    }

    /// The absolute slot index of local (or, with `arg`, argument) `index`.
    pub(crate) fn slot_index(&self, index: u32, arg: bool) -> ClrResult<usize> {
        let frame = self.frame()?;
        let index = usize::try_from(index).map_err(|_| ClrError::stack("slot index overflow"))?;
        if arg {
            if index >= frame.arg_count {
                return Err(ClrError::Stack(format!("argument {index} is out of range")));
            }
            Ok(frame.slot_base + frame.local_count + index)
        } else {
            if index >= frame.local_count {
                return Err(ClrError::Stack(format!("local {index} is out of range")));
            }
            Ok(frame.slot_base + index)
        }
    }

    pub(crate) fn slot(&self, index: usize) -> ClrResult<ClrValue> {
        self.slots
            .get(index)
            .cloned()
            .ok_or_else(|| ClrError::stack(format!("slot {index} is out of range")))
    }

    pub(crate) fn set_slot(&mut self, index: usize, value: ClrValue) -> ClrResult<()> {
        let slot = self
            .slots
            .get_mut(index)
            .ok_or_else(|| ClrError::stack(format!("slot {index} is out of range")))?;
        *slot = value;
        Ok(())
    }

    // ── the address table ────────────────────────────────────────────────────

    /// Register an address and return the handle a `ManagedPtr` carries.
    ///
    /// Identical addresses inside the current frame share a handle, so
    /// `ldloca` twice for the same local compares equal, as an address does.
    pub(crate) fn address(&mut self, addr: Addr) -> ClrResult<u32> {
        let base = self.frames.last().map_or(0, |frame| frame.addr_base);
        if let Some(offset) = self
            .addrs
            .get(base..)
            .and_then(|live| live.iter().position(|candidate| *candidate == addr))
        {
            let index = base.saturating_add(offset);
            if let Ok(handle) = u32::try_from(index) {
                return Ok(handle);
            }
        }
        let index = u32::try_from(self.addrs.len())
            .map_err(|_| ClrError::stack("address table is full"))?;
        self.addrs.push(addr);
        Ok(index)
    }

    /// Resolve a `ManagedPtr` handle to its address.
    pub(crate) fn resolve_address(&self, handle: u32) -> ClrResult<Addr> {
        self.addrs
            .get(usize::try_from(handle).unwrap_or(usize::MAX))
            .copied()
            .ok_or_else(|| ClrError::stack(format!("managed pointer {handle} is out of range")))
    }

    /// Read through a managed pointer.
    pub(crate) fn read_address(&mut self, handle: u32) -> ClrResult<ClrValue> {
        let addr = self.resolve_address(handle)?;
        match addr {
            Addr::Slot(index) => self.slot(index),
            Addr::Field { object, index } => {
                let object = self.heap.get(object)?;
                object
                    .fields()
                    .and_then(|fields| fields.get(index).cloned())
                    .ok_or_else(|| ClrError::heap(format!("field {index} is outside the instance")))
            }
            Addr::Element { array, index } => {
                let object = self.heap.get(array)?;
                object
                    .elements()
                    .and_then(|items| items.get(index).cloned())
                    .ok_or_else(|| ClrError::Heap(format!("array index {index} is out of range")))
            }
            Addr::Static(key) => Ok(self.static_value(key)),
            Addr::Boxed(object) => {
                let object = self.heap.get(object)?;
                object
                    .boxed_value()
                    .cloned()
                    .ok_or_else(|| ClrError::type_error("unboxed pointer to a non-boxed object"))
            }
            Addr::Nested { base, index } => {
                let value = self.read_address(base)?;
                let ClrValue::Struct { fields, .. } = value else {
                    return Err(ClrError::type_error(
                        "pointer into a value that is not a struct",
                    ));
                };
                fields
                    .get(index)
                    .cloned()
                    .ok_or_else(|| ClrError::heap(format!("field {index} is outside the struct")))
            }
        }
    }

    /// Write through a managed pointer.
    pub(crate) fn write_address(&mut self, handle: u32, value: ClrValue) -> ClrResult<()> {
        let addr = self.resolve_address(handle)?;
        match addr {
            Addr::Slot(index) => self.set_slot(index, value),
            Addr::Field { object, index } => {
                let object = self.heap.get_mut(object)?;
                match object.fields_mut().and_then(|fields| fields.get_mut(index)) {
                    Some(slot) => {
                        *slot = value;
                        Ok(())
                    }
                    None => Err(ClrError::heap(format!(
                        "field {index} is outside the instance"
                    ))),
                }
            }
            Addr::Element { array, index } => {
                let object = self.heap.get_mut(array)?;
                match object.elements_mut().and_then(|items| items.get_mut(index)) {
                    Some(slot) => {
                        *slot = value;
                        Ok(())
                    }
                    None => Err(ClrError::Heap(format!(
                        "array index {index} is out of range"
                    ))),
                }
            }
            Addr::Static(key) => {
                self.statics.insert(key, value);
                Ok(())
            }
            Addr::Boxed(object) => {
                let object = self.heap.get_mut(object)?;
                match object.boxed_value_mut() {
                    Some(slot) => {
                        *slot = value;
                        Ok(())
                    }
                    None => Err(ClrError::type_error(
                        "unboxed pointer to a non-boxed object",
                    )),
                }
            }
            Addr::Nested { base, index } => {
                let mut container = self.read_address(base)?;
                let ClrValue::Struct { fields, .. } = &mut container else {
                    return Err(ClrError::type_error(
                        "pointer into a value that is not a struct",
                    ));
                };
                let Some(slot) = fields.get_mut(index) else {
                    return Err(ClrError::heap(format!(
                        "field {index} is outside the struct"
                    )));
                };
                *slot = value;
                self.write_address(base, container)
            }
        }
    }
}

impl<H: HostBridge> ClrVm<H> {
    /// Raise a managed exception from an intrinsic.
    ///
    /// The intrinsic cannot return a [`Control`], so the exception is parked and
    /// the call site (`enter_call`) turns it into an unwind. A guest can catch
    /// it; a host-only error it could not.
    pub(crate) fn raise_guest(&mut self, type_name: &str, message: &str) {
        let exception = self.allocate_exception(type_name, message);
        self.pending_exception = Some(exception);
    }

    /// Box a value under a known type identity.
    pub(crate) fn box_value_as(&mut self, type_id: TypeId, value: ClrValue) -> GcId {
        self.heap.allocate(ClrObject::Boxed { type_id, value })
    }

    /// Take an exception an intrinsic raised, if any.
    pub(crate) fn take_pending_exception(&mut self) -> Option<GcId> {
        self.pending_exception.take()
    }
}

/// Convert a [`Control`] into a [`ClrError`] for call sites outside the loop.
pub(crate) fn control_to_error(control: Control) -> ClrError {
    match control {
        Control::Error(error) => error,
        Control::Guest(exception) => {
            ClrError::UnhandledException(format!("managed exception {}", exception.raw()))
        }
    }
}

/// The arithmetic operations the interpreter implements.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Arith {
    Add,
    Sub,
    Mul,
    Div,
    DivUn,
    Rem,
    RemUn,
    And,
    Or,
    Xor,
    Shl,
    Shr,
    ShrUn,
    AddOvf,
    AddOvfUn,
    SubOvf,
    SubOvfUn,
    MulOvf,
    MulOvfUn,
}

/// The comparison operations, signed and unsigned variants.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Compare {
    Eq,
    NeUn,
    Gt,
    GtUn,
    GtEq,
    GtEqUn,
    Lt,
    LtUn,
    LtEq,
    LtEqUn,
}

impl<H: HostBridge> ClrVm<H> {
    /// The defaulted locals a method body declares, under one instantiation.
    fn local_defaults(
        &mut self,
        module: usize,
        body: &MethodBody,
        site: &CallSite,
    ) -> ClrResult<Vec<ClrValue>> {
        let Some(token) = body.local_var_sig_token else {
            return Ok(Vec::new());
        };
        if token >> 24 != u32::from(table::STAND_ALONE_SIG) {
            return Err(ClrError::cil(format!(
                "local variable signature token {token:#010x} is not a StandAloneSig"
            )));
        }
        let signature = {
            let metadata = self.metadata(module)?;
            let row = metadata.stand_alone_sig(token & 0x00FF_FFFF)?;
            LocalVarSig::parse(row.signature, &metadata)?
        };
        let type_args = self.types.clr_types(&site.type_args);
        let method_args = self.types.clr_types(&site.method_args);
        let mut defaults = Vec::with_capacity(signature.locals.len());
        for local in &signature.locals {
            let local = local.substitute(&type_args, &method_args);
            let value = if body.init_locals {
                self.default_value(&local)?
            } else {
                ClrValue::Null
            };
            defaults.push(value);
        }
        Ok(defaults)
    }
}

/// Reader helpers for operands the decoder already validated.
pub(crate) fn i1(operand: &Operand) -> Result<i8, Control> {
    match operand {
        Operand::I1(value) => Ok(*value),
        other => Err(bad_operand("a 1-byte value", other)),
    }
}

pub(crate) fn u1(operand: &Operand) -> Result<u8, Control> {
    match operand {
        Operand::U1(value) => Ok(*value),
        other => Err(bad_operand("a 1-byte index", other)),
    }
}

pub(crate) fn u2(operand: &Operand) -> Result<u16, Control> {
    match operand {
        Operand::U2(value) => Ok(*value),
        other => Err(bad_operand("a 2-byte index", other)),
    }
}

pub(crate) fn i4(operand: &Operand) -> Result<i32, Control> {
    match operand {
        Operand::I4(value) => Ok(*value),
        other => Err(bad_operand("a 4-byte value", other)),
    }
}

pub(crate) fn i8(operand: &Operand) -> Result<i64, Control> {
    match operand {
        Operand::I8(value) => Ok(*value),
        other => Err(bad_operand("an 8-byte value", other)),
    }
}

pub(crate) fn r4(operand: &Operand) -> Result<f32, Control> {
    match operand {
        Operand::R4(value) => Ok(*value),
        other => Err(bad_operand("a float32 value", other)),
    }
}

pub(crate) fn r8(operand: &Operand) -> Result<f64, Control> {
    match operand {
        Operand::R8(value) => Ok(*value),
        other => Err(bad_operand("a float64 value", other)),
    }
}

pub(crate) fn token(operand: &Operand) -> Result<u32, Control> {
    match operand {
        Operand::Token(value) => Ok(*value),
        other => Err(bad_operand("a metadata token", other)),
    }
}

fn bad_operand(expected: &str, actual: &Operand) -> Control {
    Control::Error(ClrError::cil(format!(
        "expected {expected}, got {actual:?}"
    )))
}
